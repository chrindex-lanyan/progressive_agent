//! Planning and binding Linux workspace views for both Core and pa-helper.
//! The caller supplies its protected-path checks and scan deadline.
use cap_std::fs::{Dir, Metadata, MetadataExt};
use nix::fcntl::{OFlag, openat};
use nix::sys::stat::Mode;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt as StdMetadataExt;
use std::path::{Component, Path, PathBuf};

pub const SCAN_LIMIT: std::time::Duration = std::time::Duration::from_secs(2);
pub const PROJECT: &str = "/workspace";
const SCAN_ENTRIES: usize = 250_000;
const MAX_VIEW_MOUNTS: usize = 256;

fn boundary(scope: Scope) -> &'static str {
    match scope {
        Scope::ReadOnlyView => "bubblewrap_read_only_workspace_view",
        Scope::RuntimeOnly => "bubblewrap_runtime_only",
        Scope::ReadOnlyWorkspace => "bubblewrap_read_only_workspace",
        Scope::StrictWorkspace | Scope::Workspace => "bubblewrap_writable_workspace",
        Scope::WorkingDirectory => "bubblewrap_writable_cwd_only",
        Scope::BashWorkspace => "bubblewrap_writable_bash_workspace",
        Scope::WorkspaceRepositories => "bubblewrap_workspace_repositories",
        Scope::BashWorkspaceRepositories => "bubblewrap_bash_workspace_repositories",
        Scope::ProjectFiles {
            nested_git: false, ..
        } => "bubblewrap_project_files",
        Scope::ProjectFiles {
            nested_git: true, ..
        } => "bubblewrap_project_files_and_git",
        Scope::BashWorkingDirectory => "bubblewrap_writable_bash_cwd_only",
        Scope::MaskedHost | Scope::BashMaskedHost => "bubblewrap_masked_host",
    }
}

pub const BASH_GIT_METADATA_UNSUPPORTED: &str = "workspace_sandbox_bash_git_metadata_unsupported";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scope {
    RuntimeOnly,
    ReadOnlyWorkspace,
    ReadOnlyView,
    // Without explicit workspace-write permission, preserve the original
    // all-or-nothing check both at planning and immediately before spawn.
    StrictWorkspace,
    Workspace,
    WorkingDirectory,
    BashWorkspace,
    WorkspaceRepositories,
    BashWorkspaceRepositories,
    ProjectFiles { bash: bool, nested_git: bool },
    BashWorkingDirectory,
    MaskedHost,
    BashMaskedHost,
}

impl Scope {
    pub fn mounted_relative(self, cwd: &Path) -> Result<Option<&Path>, &'static str> {
        Ok(match self {
            Scope::RuntimeOnly => None,
            Scope::ReadOnlyView
            | Scope::ReadOnlyWorkspace
            | Scope::StrictWorkspace
            | Scope::Workspace
            | Scope::WorkspaceRepositories
            | Scope::BashWorkspaceRepositories
            | Scope::ProjectFiles { .. }
            | Scope::BashWorkspace => Some(Path::new(".")),
            Scope::WorkingDirectory | Scope::BashWorkingDirectory => {
                if cwd.as_os_str().is_empty()
                    || !cwd.components().all(|c| matches!(c, Component::Normal(_)))
                {
                    return Err(unsupported());
                }
                Some(cwd)
            }
            Scope::MaskedHost | Scope::BashMaskedHost => return Err(unsupported()),
        })
    }

    pub fn discovery(self, allow_network: bool) -> Self {
        if !allow_network && matches!(self, Self::Workspace | Self::BashWorkspace) {
            Self::ProjectFiles {
                bash: self.bash(),
                nested_git: true,
            }
        } else {
            self
        }
    }

    pub fn with_grants(self, mounts: &Mounts) -> Self {
        if mounts.project_files {
            Self::ProjectFiles {
                bash: self.bash(),
                nested_git: mounts.nested_git,
            }
        } else if mounts.nested_git {
            if self.bash() {
                Self::BashWorkspaceRepositories
            } else {
                Self::WorkspaceRepositories
            }
        } else {
            self
        }
    }

    /// A verified child directory can be used on its own when its parent
    /// cannot be mounted. A missing or changed target is never retried.
    pub fn narrower(self, cwd: &Path, reason: &str) -> Option<Self> {
        if !matches!(self, Self::Workspace | Self::BashWorkspace)
            || cwd == Path::new(".")
            || !matches!(
                reason,
                "workspace_sandbox_protected_workspace_overlap"
                    | "workspace_sandbox_git_metadata_requires_approval"
                    | "workspace_sandbox_sensitive_workspace_path"
                    | BASH_GIT_METADATA_UNSUPPORTED
                    | "workspace_sandbox_scope_unsupported"
                    | "workspace_sandbox_scan_timeout"
            )
        {
            return None;
        }
        Some(if self.bash() {
            Self::BashWorkingDirectory
        } else {
            Self::WorkingDirectory
        })
    }

    pub fn is_masked_host(self) -> bool {
        matches!(self, Self::MaskedHost | Self::BashMaskedHost)
    }

    pub fn permits_workspace_writes(self) -> bool {
        self.whole_workspace_writable() || self.directory_only() || self.is_masked_host()
    }

    pub fn whole_workspace_writable(self) -> bool {
        matches!(
            self,
            Self::StrictWorkspace
                | Self::Workspace
                | Self::BashWorkspace
                | Self::ProjectFiles { .. }
        ) || self.includes_nested_git()
    }

    pub fn includes_nested_git(self) -> bool {
        matches!(
            self,
            Self::WorkspaceRepositories
                | Self::BashWorkspaceRepositories
                | Self::ProjectFiles {
                    nested_git: true,
                    ..
                }
        )
    }

    pub fn directory_only(self) -> bool {
        matches!(self, Self::WorkingDirectory | Self::BashWorkingDirectory)
    }

    pub fn bash(self) -> bool {
        matches!(
            self,
            Self::ReadOnlyView
                | Self::BashWorkspace
                | Self::BashWorkspaceRepositories
                | Self::ProjectFiles { bash: true, .. }
                | Self::BashWorkingDirectory
                | Self::BashMaskedHost
        )
    }

    pub fn boundary(self) -> &'static str {
        boundary(self)
    }

    pub fn rule_reason(self) -> &'static str {
        match self {
            Self::RuntimeOnly => "os_sandboxed_runtime_only_command",
            Self::ReadOnlyWorkspace | Self::ReadOnlyView => {
                "os_sandboxed_read_only_workspace_command"
            }
            Self::StrictWorkspace | Self::Workspace | Self::BashWorkspace => {
                "os_sandboxed_workspace_command"
            }
            Self::WorkspaceRepositories | Self::BashWorkspaceRepositories => {
                "workspace_sandbox_git_metadata_requires_approval"
            }
            Self::ProjectFiles {
                nested_git: true, ..
            } => "workspace_project_files_and_git",
            Self::ProjectFiles { .. } => "workspace_project_files",
            Self::WorkingDirectory | Self::BashWorkingDirectory => {
                "os_sandboxed_working_directory_command"
            }
            Self::MaskedHost | Self::BashMaskedHost => "command_escalated_host",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
}
pub fn identity(m: &Metadata) -> Identity {
    Identity {
        dev: m.dev(),
        ino: m.ino(),
    }
}
pub fn secret_component(value: &str) -> bool {
    let s = value.to_ascii_lowercase();
    s == ".git" || private_component(&s) || project_file_pattern(&s)
}

fn private_component(s: &str) -> bool {
    matches!(
        s,
        ".ssh"
            | ".gnupg"
            | ".aws"
            | ".azure"
            | ".kube"
            | ".netrc"
            | ".pypirc"
            | ".git-credentials"
            | "id_rsa"
    ) || s.starts_with("id_rsa.")
        || s.starts_with("id_ed25519")
        || s.starts_with("id_ecdsa")
        || s.starts_with("id_dsa")
        || s.starts_with(".progressive-agent-tmp-")
}

fn project_file_pattern(s: &str) -> bool {
    s == ".npmrc"
        || s == ".env"
        || s.starts_with(".env.")
        || s == "credentials"
        || s.starts_with("credentials.")
        || s == "secrets"
        || s.starts_with("secrets.")
        || s.ends_with(".pem")
        || s.ends_with(".key")
        || s.ends_with(".p12")
        || s.ends_with(".pfx")
        || s.ends_with(".keystore")
}

pub fn project_file_candidate(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !private_component(&lower) && project_file_pattern(&lower)
}

fn mount_path(value: &[u8]) -> Result<PathBuf, &'static str> {
    // Linux mountinfo escapes precisely these four byte values.
    let mut path = Vec::with_capacity(value.len());
    let mut rest = value;
    while let Some((&byte, next)) = rest.split_first() {
        rest = next;
        if byte == b'\\' {
            path.push(match next.get(..3) {
                Some(b"040") => b' ',
                Some(b"011") => b'\t',
                Some(b"012") => b'\n',
                Some(b"134") => b'\\',
                _ => return Err("workspace_sandbox_scope_unsupported"),
            });
            rest = &next[3..];
        } else {
            path.push(byte);
        }
    }
    let path = Path::new(std::ffi::OsStr::from_bytes(&path));
    if !path.is_absolute() {
        return Err("workspace_sandbox_scope_unsupported");
    }
    Ok(path.to_owned())
}

fn is_submount(path: &Path, root: &Path) -> bool {
    path != root && path.starts_with(root)
}

struct ViewMount {
    name: OsString,
    source: std::fs::File,
}

#[derive(Default)]
pub struct Mounts {
    view: Vec<ViewMount>,
    masks: Vec<WorkspaceMask>,
    project_files: bool,
    nested_git: bool,
}

enum WorkspaceMask {
    File(PathBuf),
    Directory(PathBuf),
}

fn mask_workspace_entries(
    cmd: &mut std::process::Command,
    masks: Vec<WorkspaceMask>,
) -> Result<(), &'static str> {
    let mut sources = Vec::new();
    for mask in masks {
        // Inaccessible, not a readable empty file: git add must never stage
        // placeholder contents for a tracked path.
        cmd.args(["--perms", "0000"]);
        match mask {
            WorkspaceMask::Directory(path) => {
                cmd.arg("--tmpfs").arg(&path).arg("--remount-ro").arg(path);
            }
            WorkspaceMask::File(path) => {
                let empty = std::fs::File::open("/dev/null").map_err(|_| unsupported())?;
                cmd.arg("--ro-bind-data")
                    .arg(empty.as_raw_fd().to_string())
                    .arg(path);
                sources.push(empty);
            }
        }
    }
    crate::pass_to_bwrap(cmd, sources);
    Ok(())
}

/// Exercise the same fd-based read-only mounts used for real commands.
/// A working basic Bubblewrap installation may lack this operation.
pub fn configure_view_probe(
    cmd: &mut std::process::Command,
    program: &Path,
) -> Result<&'static str, &'static str> {
    let source = nix::fcntl::open(program, OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty())
        .map_err(|_| "workspace_sandbox_unavailable")?;
    configure_view(
        cmd,
        vec![ViewMount {
            name: "probe".into(),
            source: source.into(),
        }],
    );
    Ok("/workspace/probe")
}

fn configure_view(cmd: &mut std::process::Command, mounts: Vec<ViewMount>) {
    cmd.args(["--tmpfs", PROJECT]);
    let mut sources = Vec::with_capacity(mounts.len());
    for ViewMount { name, source } in mounts {
        cmd.arg("--ro-bind-fd")
            .arg(source.as_raw_fd().to_string())
            .arg(Path::new(PROJECT).join(name));
        sources.push(source);
    }
    cmd.args(["--remount-ro", PROJECT]);
    crate::pass_to_bwrap(cmd, sources);
}

fn unsupported() -> &'static str {
    "workspace_sandbox_scope_unsupported"
}

fn open_view_entry(
    dir: impl AsFd,
    name: &OsStr,
    flags: OFlag,
) -> Result<std::fs::File, &'static str> {
    openat(
        dir,
        name,
        OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | flags,
        Mode::empty(),
    )
    .map(std::fs::File::from)
    .map_err(|_| unsupported())
}

pub fn exclude_child(path: &Path, root: &Path, excluded: &mut BTreeSet<OsString>) -> bool {
    if let Ok(relative) = path.strip_prefix(root)
        && let Some(Component::Normal(name)) = relative.components().next()
    {
        excluded.insert(name.to_owned());
        true
    } else {
        false
    }
}

fn name_exclusion(name: &OsStr) -> Option<&'static str> {
    match name.to_str() {
        None => Some("workspace_sandbox_scope_unsupported"),
        Some(name) if name.eq_ignore_ascii_case(".git") => {
            Some("workspace_sandbox_git_metadata_requires_approval")
        }
        Some(name) if secret_component(name) => Some("workspace_sandbox_sensitive_workspace_path"),
        Some(_) => None,
    }
}

fn scan_entry(
    remaining: &mut usize,
    check: &impl Fn() -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    check()?;
    *remaining = remaining.checked_sub(1).ok_or_else(unsupported)?;
    Ok(())
}

type VerifyHandle<'a> = dyn Fn(i32, &Path, Option<Scope>) -> Result<(), &'static str> + 'a;

pub struct Workspace<'a> {
    pub root: &'a Dir,
    pub root_path: &'a Path,
    pub verify: &'a VerifyHandle<'a>,
}

impl Workspace<'_> {
    pub fn inspect(
        &self,
        scope: Scope,
        cwd: &Path,
        cwd_id: Identity,
        mut excluded: BTreeSet<OsString>,
        check: &impl Fn() -> Result<(), &'static str>,
    ) -> Result<Mounts, &'static str> {
        check()?;
        let mut plan = Mounts::default();
        let view = scope == Scope::ReadOnlyView;
        let mounted_relative = scope.mounted_relative(cwd)?;
        let mounted = mounted_relative.map(|root| self.root_path.join(root));
        let root = mounted.as_deref();
        if let Some(root) = root {
            let home_covered = std::env::var_os("HOME").is_some_and(|home| {
                let raw = PathBuf::from(&home);
                raw.starts_with(root)
                    || std::fs::canonicalize(&raw).is_ok_and(|canon| canon.starts_with(root))
            });
            if [
                "/usr", "/bin", "/lib", "/lib64", "/etc", "/dev", "/proc", "/sys", "/run", "/var",
                "/root", "/opt",
            ]
            .iter()
            .map(Path::new)
            .any(|p| p.starts_with(root) || root.starts_with(p))
                || home_covered
            {
                return Err(unsupported());
            }
            (self.verify)(self.root.as_raw_fd(), Path::new("."), None)?;
        }
        // A recursive bind of a host submount could expose data from elsewhere.
        use std::io::Read;
        const MAX_MOUNTINFO: u64 = 4 * 1024 * 1024;
        let mut table = Vec::new();
        std::fs::File::open("/proc/self/mountinfo")
            .and_then(|file| file.take(MAX_MOUNTINFO + 1).read_to_end(&mut table))
            .map_err(|_| unsupported())?;
        if table.len() as u64 > MAX_MOUNTINFO || table.is_empty() {
            return Err(unsupported());
        }
        for line in table.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            check()?;
            let path = mount_path(line.split(|b| *b == b' ').nth(4).ok_or_else(unsupported)?)?;
            if is_submount(&path, Path::new("/usr")) {
                return Err(unsupported());
            }
            if let Some(root) = root {
                if is_submount(&path, root) {
                    if !view || !exclude_child(&path, root, &mut excluded) {
                        return Err(unsupported());
                    }
                } else if scope.directory_only()
                    && is_submount(&path, self.root_path)
                    && root.starts_with(&path)
                {
                    return Err(unsupported());
                }
            }
        }
        if view {
            plan.view = self.view_mounts(excluded, cwd, cwd_id, check)?;
            return Ok(plan);
        }
        let Some(relative) = mounted_relative else {
            check()?;
            return Ok(plan);
        };
        // Keep traversal relative to the directory capability, not a path in
        // the host's ambient namespace. Check the opened cwd is the same inode
        // that will serve as the bind source (the workspace root is already pinned).
        let root_dir = self.root.open_dir(relative).map_err(|_| unsupported())?;
        let root_id = identity(&root_dir.dir_metadata().map_err(|_| unsupported())?);
        if scope.directory_only() && root_id != cwd_id {
            return Err("conflict");
        }
        let mut remaining = SCAN_ENTRIES;
        if let Some(reason) = self.scan_tree(
            (&root_dir, root_id),
            relative,
            scope,
            &mut remaining,
            &mut plan,
            check,
        )? {
            // Bash refuses this scope rather than creating an unsandboxed
            // plan for human approval. Registered native executors retain
            // their existing approval reason and decision path.
            if scope.bash() && reason == "workspace_sandbox_git_metadata_requires_approval" {
                return Err(BASH_GIT_METADATA_UNSUPPORTED);
            }
            return Err(reason);
        }
        Ok(plan)
    }

    fn scan_tree(
        &self,
        (root_dir, root_id): (&Dir, Identity),
        relative: &Path,
        scope: Scope,
        remaining: &mut usize,
        plan: &mut Mounts,
        check: &impl Fn() -> Result<(), &'static str>,
    ) -> Result<Option<&'static str>, &'static str> {
        // Do not follow symlinks. Direct aliases to outside inodes and filesystem
        // endpoints are unsupported. The trusted host must not insert these or
        // move/copy private files into the mounted tree during execution.
        // Cargo and other build tools hard-link outputs inside the checkout.
        // A full writable mount is safe only if every name for such an inode
        // is accounted for by this scan. Filtered views stay conservative.
        let whole_workspace_writable = scope.whole_workspace_writable();
        let mut links = BTreeMap::new();
        let mut dirs = vec![(PathBuf::from("."), root_id)];
        while let Some((subdir, expected_id)) = dirs.pop() {
            check()?;
            let dir = root_dir.open_dir(&subdir).map_err(|_| unsupported())?;
            let expected_path = relative.join(&subdir);
            (self.verify)(dir.as_raw_fd(), &expected_path, Some(scope))?;
            if identity(&dir.dir_metadata().map_err(|_| unsupported())?) != expected_id {
                return Err("conflict");
            }
            for entry in dir.entries().map_err(|_| unsupported())? {
                scan_entry(remaining, check)?;
                let entry = entry.map_err(|_| unsupported())?;
                let name = entry.file_name();
                let m = dir.symlink_metadata(&name).map_err(|_| unsupported())?;
                if let Some(reason) = name_exclusion(&name) {
                    if whole_workspace_writable
                        && name == ".git"
                        && (scope.includes_nested_git() || subdir == Path::new("."))
                    {
                        plan.nested_git |= subdir != Path::new(".");
                    } else if matches!(scope, Scope::ProjectFiles { .. })
                        && (m.is_dir() || m.is_file() && m.nlink() == 1)
                        && name.to_str().is_some_and(project_file_candidate)
                    {
                        // An approved directory still needs the normal traversal:
                        // private children and nested Git have independent rules.
                        plan.project_files = true;
                    } else if whole_workspace_writable
                        && scope != Scope::StrictWorkspace
                        && reason == "workspace_sandbox_sensitive_workspace_path"
                    {
                        // Omit the subtree from the link census. A visible hard
                        // link into it will consequently fail the final count.
                        let path = Path::new(PROJECT).join(&subdir).join(&name);
                        let mask = if m.is_dir() {
                            WorkspaceMask::Directory(path)
                        } else if m.is_file() && m.nlink() == 1 {
                            WorkspaceMask::File(path)
                        } else {
                            return Ok(Some(reason));
                        };
                        if plan.masks.len() == MAX_VIEW_MOUNTS {
                            return Err("workspace_sandbox_view_mount_limit");
                        }
                        plan.masks.push(mask);
                        continue;
                    } else {
                        return Ok(Some(reason));
                    }
                }
                if m.is_dir() {
                    dirs.push((subdir.join(name), identity(&m)));
                } else if whole_workspace_writable && m.is_file() && m.nlink() > 1 {
                    let (expected, seen) = links.entry(identity(&m)).or_insert((m.nlink(), 0u64));
                    if *expected != m.nlink() {
                        return Err("conflict");
                    }
                    *seen += 1;
                } else if !(m.is_symlink() || m.is_file() && m.nlink() == 1) {
                    return Ok(Some("workspace_sandbox_scope_unsupported"));
                }
            }
            (self.verify)(dir.as_raw_fd(), &expected_path, Some(scope))?;
        }
        if links.values().any(|(expected, seen)| expected != seen) {
            return Ok(Some("workspace_sandbox_scope_unsupported"));
        }
        check()?;
        Ok(None)
    }

    fn view_mounts(
        &self,
        excluded: BTreeSet<OsString>,
        cwd: &Path,
        cwd_id: Identity,
        check: &impl Fn() -> Result<(), &'static str>,
    ) -> Result<Vec<ViewMount>, &'static str> {
        let mut mounts = Vec::new();
        let mut remaining = SCAN_ENTRIES;
        for entry in self.root.entries().map_err(|_| unsupported())? {
            scan_entry(&mut remaining, check)?;
            let name = entry.map_err(|_| unsupported())?.file_name();
            if excluded.contains(&name) || name_exclusion(&name).is_some() {
                continue;
            }
            // O_PATH inspects special entries without opening their endpoints;
            // O_NOFOLLOW keeps top-level symlinks out of the view.
            let source = open_view_entry(self.root, &name, OFlag::empty())?;
            let m = source.metadata().map_err(|_| unsupported())?;
            if !(m.is_dir() || m.is_file() && m.nlink() == 1) {
                continue;
            }
            let relative = Path::new(&name);
            (self.verify)(source.as_raw_fd(), relative, None)?;
            if m.is_dir() {
                let dir = Dir::from_std_file(source.try_clone().map_err(|_| unsupported())?);
                let id = Identity {
                    dev: m.dev(),
                    ino: m.ino(),
                };
                if self
                    .scan_tree(
                        (&dir, id),
                        relative,
                        Scope::ReadOnlyView,
                        &mut remaining,
                        &mut Mounts::default(),
                        check,
                    )?
                    .is_some()
                {
                    continue;
                }
            }
            if mounts.len() == MAX_VIEW_MOUNTS {
                return Err("workspace_sandbox_view_mount_limit");
            }
            mounts.push(ViewMount { name, source });
        }
        self.verify_view_cwd(&mounts, cwd, cwd_id)?;
        check()?;
        Ok(mounts)
    }

    fn verify_view_cwd(
        &self,
        mounts: &[ViewMount],
        cwd: &Path,
        cwd_id: Identity,
    ) -> Result<(), &'static str> {
        if cwd == Path::new(".") {
            return Ok(());
        }
        let unavailable = || "workspace_sandbox_view_cwd_unavailable";
        let mut components = cwd.components();
        let Some(Component::Normal(top)) = components.next() else {
            return Err(unavailable());
        };
        let source = &mounts
            .iter()
            .find(|mount| mount.name == top)
            .ok_or_else(unavailable)?
            .source;
        let mut subdir = None;
        for component in components {
            let Component::Normal(name) = component else {
                return Err(unavailable());
            };
            subdir = Some(
                open_view_entry(subdir.as_ref().unwrap_or(source), name, OFlag::O_DIRECTORY)
                    .map_err(|_| unavailable())?,
            );
        }
        let opened = subdir.as_ref().unwrap_or(source);
        let m = opened.metadata().map_err(|_| unavailable())?;
        if !m.is_dir() || (m.dev(), m.ino()) != (cwd_id.dev, cwd_id.ino) {
            return Err(unavailable());
        }
        (self.verify)(opened.as_raw_fd(), cwd, None)
    }
}

impl Mounts {
    /// Bubblewrap binds a pinned directory, then sets the in-sandbox cwd.
    pub fn bind(
        self,
        cmd: &mut std::process::Command,
        scope: Scope,
        root: &Dir,
        cwd: &Dir,
        relative: &Path,
    ) -> Result<(), &'static str> {
        let project_cwd = || {
            // Bubblewrap also uses the chdir argument verbatim as PWD.
            if relative == Path::new(".") {
                PathBuf::from(PROJECT)
            } else {
                Path::new(PROJECT).join(relative)
            }
        };
        match scope {
            Scope::ReadOnlyView => {
                configure_view(cmd, self.view);
                cmd.arg("--chdir").arg(project_cwd());
            }
            Scope::ReadOnlyWorkspace
            | Scope::StrictWorkspace
            | Scope::Workspace
            | Scope::BashWorkspace
            | Scope::WorkspaceRepositories
            | Scope::ProjectFiles { .. }
            | Scope::BashWorkspaceRepositories => {
                let mount = if scope.permits_workspace_writes() {
                    "--bind"
                } else {
                    "--ro-bind"
                };
                cmd.current_dir(format!("/proc/self/fd/{}", root.as_raw_fd()))
                    .args([mount, ".", PROJECT]);
                mask_workspace_entries(cmd, self.masks)?;
                cmd.arg("--chdir").arg(project_cwd());
            }
            Scope::WorkingDirectory | Scope::BashWorkingDirectory => {
                // Bind the prepared directory handle itself. The repo root,
                // siblings and parent directories are not mounted at all.
                cmd.current_dir(format!("/proc/self/fd/{}", cwd.as_raw_fd()))
                    .args(["--bind", ".", PROJECT, "--chdir", PROJECT]);
            }
            _ => return Err(unsupported()),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn workspace_sandbox_mounts_reject_only_strict_descendants() {
        let root = mount_path(br"/media/project\040one").unwrap();
        assert_eq!(root, Path::new("/media/project one"));
        assert!(!is_submount(&root, &root));
        assert!(!is_submount(Path::new("/media/project one-other"), &root));
        assert!(!is_submount(Path::new("/media"), &root));
        assert!(is_submount(&root.join("nested"), &root));
        assert!(mount_path(br"/media/project\999").is_err());

        let mut excluded = BTreeSet::new();
        assert!(exclude_child(
            &root.join("nested/mount"),
            &root,
            &mut excluded
        ));
        assert!(!exclude_child(&root, &root, &mut excluded));
        assert_eq!(excluded, BTreeSet::from([OsString::from("nested")]));
    }

    #[test]
    fn bash_view_cwd_uses_the_actual_mount_handle() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src/nested")).unwrap();
        let dir = Dir::open_ambient_dir(root.path(), cap_std::ambient_authority()).unwrap();
        let tree = Workspace {
            root: &dir,
            root_path: root.path(),
            verify: &|_, _, _| Ok(()),
        };
        let cwd = Path::new("src/nested");
        let cwd_id = || identity(&dir.metadata(cwd).unwrap());
        let source = open_view_entry(&dir, OsStr::new("src"), OFlag::O_DIRECTORY).unwrap();
        let mounts = [ViewMount {
            name: "src".into(),
            source,
        }];

        tree.verify_view_cwd(&mounts, cwd, cwd_id()).unwrap();

        std::fs::rename(root.path().join("src"), root.path().join("old-src")).unwrap();
        std::fs::create_dir_all(root.path().join("src/nested")).unwrap();

        assert_eq!(
            tree.verify_view_cwd(&mounts, cwd, cwd_id()).unwrap_err(),
            "workspace_sandbox_view_cwd_unavailable"
        );
    }
}
