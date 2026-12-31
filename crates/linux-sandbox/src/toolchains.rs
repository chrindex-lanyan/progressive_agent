//! Read-only host toolchains, sensitive overlays and the sandbox executable path.
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Pragmatic blacklist of sensitive directories under host `$HOME`.
/// Host `$HOME` is mounted read-only so user-installed toolchains (`xmake`,
/// `cargo`, `node`, `pyenv`, `go`, etc.) work inside the sandbox while common
/// credential stores and PA's own data directories remain inaccessible.
pub const SENSITIVE_HOME_DIRS: &[&str] = &[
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
pub const SENSITIVE_HOME_FILES: &[&str] = &[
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

/// Bounded discovery for version-manager toolchain bin directories under `$HOME`
/// (`nvm`, `fnm`, `sdkman`) when launched without login shell init.
fn discover_versioned_home_bins(home: &ResolvedRoot) -> Vec<PathBuf> {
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

#[derive(Debug)]
pub struct ResolvedRoot {
    pub raw: PathBuf,
    pub canon: PathBuf,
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

impl ResolvedRoot {
    pub fn contains(&self, path: &Path) -> bool {
        path.starts_with(&self.raw) || path.starts_with(&self.canon)
    }
}

// An ordinary /usr/local is already mounted. For a link, retain its first
// destination as well as the real directory, e.g. current -> version-2.
fn external_local(usr: &Path) -> Option<ResolvedRoot> {
    let target = usr.join(std::fs::read_link(usr.join("local")).ok()?);
    let raw = if target
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        target
            .parent()?
            .canonicalize()
            .ok()?
            .join(target.file_name()?)
    } else {
        target
    };
    usable_host_home(Some(&raw))
}

pub fn toolchain_roots(masks: &[PathBuf]) -> Vec<ResolvedRoot> {
    let opt = std::fs::canonicalize("/opt")
        .ok()
        .filter(|path| {
            path.is_dir() && (path == Path::new("/opt") || !is_disallowed_home_path(path))
        })
        .map(|canon| ResolvedRoot {
            raw: "/opt".into(),
            canon,
        });
    opt.into_iter()
        .chain(external_local(Path::new(crate::USR)))
        .filter(|root| !masks.iter().any(|m| root.canon.starts_with(m)))
        .collect()
}

pub fn usable_host_home(raw: Option<&Path>) -> Option<ResolvedRoot> {
    let raw = raw?;
    if is_disallowed_home_path(raw) || !raw.is_dir() {
        return None;
    }
    let canon = std::fs::canonicalize(raw).ok()?;
    if is_disallowed_home_path(&canon) || !canon.is_dir() {
        return None;
    }
    Some(ResolvedRoot {
        raw: raw.to_path_buf(),
        canon,
    })
}

pub(crate) fn canonicalize_masks(extra_masks: &[PathBuf]) -> Vec<PathBuf> {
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

fn mount_ro_tree(cmd: &mut std::process::Command, raw: &Path, canon: &Path) {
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

pub(crate) fn apply_ro_blacklist_and_masks(
    cmd: &mut std::process::Command,
    host_home: Option<&ResolvedRoot>,
    canonical_masks: &[PathBuf],
    toolchains: &[ResolvedRoot],
    allow_network: bool,
) {
    let mut ro_roots: Vec<PathBuf> = Vec::new();
    ro_roots.push(PathBuf::from(crate::USR));
    for root in toolchains.iter().chain(host_home) {
        mount_ro_tree(cmd, &root.raw, &root.canon);
        ro_roots.push(root.canon.clone());
    }
    if allow_network {
        for net_dir in ["/etc/ssl", "/etc/ca-certificates", "/etc/pki"] {
            if let Ok(canon) = std::fs::canonicalize(net_dir)
                && canon.is_dir()
            {
                ro_roots.push(canon);
            }
        }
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

pub fn build_sandbox_path(
    host_home: Option<&ResolvedRoot>,
    host_path: Option<&OsStr>,
    canonical_masks: &[PathBuf],
    toolchains: &[ResolvedRoot],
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
        let mounted = |path: &Path| {
            crate::in_system_runtime(path)
                || toolchains
                    .iter()
                    .chain(host_home)
                    .any(|root| root.contains(path))
        };
        if !mounted(dir) || !mounted(&canon) {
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
        push_if_valid(Path::new(base_bin));
    }
    entries.join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_local_tree_uses_the_real_toolchain_and_preserves_its_alias() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let usr = root.join("usr");
        let current = root.join("current");
        let target = root.join("v2");
        std::fs::create_dir(&usr).unwrap();
        std::fs::create_dir_all(target.join("bin")).unwrap();
        std::os::unix::fs::symlink("../current", usr.join("local")).unwrap();
        std::os::unix::fs::symlink("v2", &current).unwrap();
        let linked = external_local(&usr).unwrap();
        assert_eq!(linked.raw, current);
        assert_eq!(linked.canon, target);
        let mut cmd = std::process::Command::new("bwrap");
        let hidden = target.join("bin");
        apply_ro_blacklist_and_masks(
            &mut cmd,
            None,
            std::slice::from_ref(&hidden),
            &[linked],
            false,
        );
        let args: Vec<_> = cmd.get_args().collect();
        assert!(args.windows(3).any(|w| w[0] == "--symlink"
            && w[1] == target.as_os_str()
            && w[2] == current.as_os_str()));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--tmpfs" && w[1] == hidden.as_os_str())
        );
    }

    #[test]
    fn discover_versioned_home_bins_resolves_nvm_fnm_and_sdkman() {
        let tmp = tempfile::tempdir().unwrap();
        let raw = tmp.path().to_path_buf();
        let canon = std::fs::canonicalize(&raw).unwrap();
        std::fs::create_dir_all(raw.join(".nvm/alias")).unwrap();
        std::fs::create_dir_all(raw.join(".nvm/versions/node/v18.20.0/bin")).unwrap();
        std::fs::create_dir_all(raw.join(".nvm/versions/node/v20.11.1/bin")).unwrap();
        std::fs::create_dir_all(raw.join(".nvm/versions/node/v20.9.0/bin")).unwrap();
        std::fs::write(raw.join(".nvm/alias/default"), "20\n").unwrap();
        std::fs::create_dir_all(raw.join(".fnm/aliases/default/bin")).unwrap();
        std::fs::create_dir_all(raw.join(".sdkman/candidates/java/current/bin")).unwrap();

        let home = ResolvedRoot {
            raw: raw.clone(),
            canon,
        };
        let bins = discover_versioned_home_bins(&home);
        assert!(
            bins.contains(&raw.join(".nvm/versions/node/v20.11.1/bin")),
            "{bins:?}"
        );
        assert!(
            bins.contains(&raw.join(".fnm/aliases/default/bin")),
            "{bins:?}"
        );
        assert!(
            bins.contains(&raw.join(".sdkman/candidates/java/current/bin")),
            "{bins:?}"
        );
        // Verify strict total-order transitivity on mixed numeric/non-numeric names.
        let mut mixed = [
            "v20.0.1",
            "system-1.0",
            "v18.2.0",
            "v20.10.0-rc.1",
            "v20.10.0-0.2",
            "v20.10.0-1.0",
            "v20.1.0",
            "v20.1.0-alpha",
        ];
        mixed.sort_by(|a, b| compare_version_names(a, b));
        for i in 0..mixed.len() {
            for j in 0..mixed.len() {
                for k in 0..mixed.len() {
                    let ab = compare_version_names(mixed[i], mixed[j]);
                    let bc = compare_version_names(mixed[j], mixed[k]);
                    let ac = compare_version_names(mixed[i], mixed[k]);
                    if ab.is_le() && bc.is_le() {
                        assert!(
                            ac.is_le(),
                            "non-transitive: {} <= {} <= {}",
                            mixed[i],
                            mixed[j],
                            mixed[k]
                        );
                    }
                }
            }
        }
    }
}
