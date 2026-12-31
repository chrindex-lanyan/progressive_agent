//! Prepare and then revalidate the Linux workspace view for commands and jobs.
use std::collections::BTreeSet;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use cap_std::fs::Dir;
use pa_linux_sandbox::workspace::{
    Identity, Mounts, SCAN_LIMIT, Scope, Workspace, identity, secret_component,
};
use pa_plugin_protocol::{
    NOT_READY, RpcError,
    workspace::{MAX_PROC_BATCH, ProcMount, ProcPrepareParams, ProcScope},
};

use crate::fs_ops::{coded_error, normalize_rel_path, resolve_existing_confined};

fn failed(code: &str) -> RpcError {
    coded_error(NOT_READY, code, "could not verify the workspace mount")
}

fn pair(id: Identity) -> [u64; 2] {
    [id.dev, id.ino]
}

pub struct Directories {
    root: Dir,
    path: PathBuf,
    cwd: Dir,
    relative: PathBuf,
    root_id: Identity,
    cwd_id: Identity,
}

impl Directories {
    pub fn open(root: &Path, raw: &str) -> Result<Self, RpcError> {
        let (requested, _) = normalize_rel_path(raw, true)?;
        let canonical = resolve_existing_confined(root, &requested)?;
        let relative = canonical
            .strip_prefix(root)
            .map_err(|_| failed("outside_workspace"))?;
        if requested
            .iter()
            .chain(relative.iter())
            .any(|c| c.to_str().is_some_and(secret_component))
        {
            return Err(failed("sensitive_path_denied"));
        }
        let relative = if relative.as_os_str().is_empty() {
            Path::new(".")
        } else {
            relative
        };
        let dir = Dir::open_ambient_dir(root, cap_std::ambient_authority())
            .map_err(|_| failed("fs_unavailable"))?;
        let cwd = dir
            .open_dir(relative)
            .map_err(|_| failed("invalid_workspace_path"))?;
        let id = |dir: &Dir| {
            dir.dir_metadata()
                .map(|m| identity(&m))
                .map_err(|_| failed("fs_unavailable"))
        };
        let dirs = Self {
            root_id: id(&dir)?,
            cwd_id: id(&cwd)?,
            root: dir,
            cwd,
            path: root.to_owned(),
            relative: relative.to_owned(),
        };
        dirs.verify(dirs.cwd.as_raw_fd(), relative)
            .map_err(failed)?;
        Ok(dirs)
    }

    fn verify(&self, fd: i32, expected: &Path) -> Result<(), &'static str> {
        let actual = std::fs::read_link(format!("/proc/self/fd/{fd}"))
            .map_err(|_| "handle_location_unavailable")?;
        if actual != self.path.join(expected) {
            return Err("conflict");
        }
        Ok(())
    }

    fn inspect(&self, scope: Scope) -> Result<Mounts, &'static str> {
        let end = Instant::now() + SCAN_LIMIT;
        Workspace {
            root: &self.root,
            root_path: &self.path,
            verify: &|fd, path, _| self.verify(fd, path),
        }
        .inspect(
            scope,
            &self.relative,
            self.cwd_id,
            Default::default(),
            &|| {
                if Instant::now() >= end {
                    Err("workspace_sandbox_scan_timeout")
                } else {
                    Ok(())
                }
            },
        )
    }

    fn plan(&self, scope: ProcScope) -> ProcMount {
        ProcMount {
            scope,
            root: pair(self.root_id),
            cwd: pair(self.cwd_id),
            host_uid: (scope == ProcScope::HostOnce)
                .then(pa_linux_sandbox::host_env::effective_uid),
        }
    }

    pub fn bind_host_once(&self, cmd: &mut Command, mount: ProcMount) -> Result<(), RpcError> {
        if mount != self.plan(ProcScope::HostOnce) {
            return Err(failed("conflict"));
        }
        // Use the verified directory handle through spawn, never re-resolve its name.
        let fd = self.cwd.as_raw_fd();
        self.verify(fd, &self.relative).map_err(failed)?;
        cmd.current_dir(format!("/proc/self/fd/{fd}"));
        Ok(())
    }

    pub fn bind(
        &self,
        cmd: &mut Command,
        mount: Option<ProcMount>,
        read_only: bool,
        network: bool,
    ) -> Result<(), RpcError> {
        // Launch only the prepared scope. Never discover a wider grant here.
        let scope = if let Some(mount) = mount {
            if mount != self.plan(mount.scope) {
                return Err(failed("conflict"));
            }
            mount.scope
        } else if read_only {
            ProcScope::ReadOnlyView
        } else {
            ProcScope::Workspace
        };
        if read_only != (scope == ProcScope::ReadOnlyView) {
            return Err(failed("workspace_sandbox_scope_unsupported"));
        }
        let scope = match scope {
            ProcScope::ReadOnlyView => Scope::ReadOnlyView,
            ProcScope::Workspace => Scope::Workspace,
            ProcScope::WorkingDirectory => Scope::WorkingDirectory,
            ProcScope::NestedGit if !network => Scope::WorkspaceRepositories,
            ProcScope::ProjectFiles | ProcScope::ProjectFilesAndGit if !network => {
                Scope::ProjectFiles {
                    bash: false,
                    nested_git: scope == ProcScope::ProjectFilesAndGit,
                }
            }
            _ => return Err(failed("workspace_sandbox_scope_unsupported")),
        };
        let mounts = self.inspect(scope).map_err(failed)?;
        self.verify(self.cwd.as_raw_fd(), &self.relative)
            .map_err(failed)?;
        mounts
            .bind(cmd, scope, &self.root, &self.cwd, &self.relative)
            .map_err(failed)
    }
}

pub fn prepare(root: &Path, params: ProcPrepareParams) -> Result<Vec<ProcMount>, RpcError> {
    if params.host_once {
        if params.read_only || !params.allow_network || params.cwds.len() != 1 {
            return Err(RpcError::invalid_params("invalid host_once request"));
        }
        let dirs = Directories::open(root, &params.cwds[0])?;
        return Ok(vec![dirs.plan(ProcScope::HostOnce)]);
    }
    if !(1..=MAX_PROC_BATCH).contains(&params.cwds.len()) {
        return Err(RpcError::invalid_params("invalid command count"));
    }
    // A writable root is independent of cwd. A filtered view must also
    // contain each distinct cwd. Both checks expire at the end of this batch.
    let mut whole = None;
    let mut views = BTreeSet::new();
    let mut prepare_one = |cwd: &str| {
        let dirs = Directories::open(root, cwd)?;
        if params.read_only {
            if views.insert((dirs.root_id, dirs.cwd_id)) {
                dirs.inspect(Scope::ReadOnlyView).map_err(failed)?;
            }
            return Ok(dirs.plan(ProcScope::ReadOnlyView));
        }
        let (id, result) = whole.get_or_insert_with(|| {
            let scope = Scope::Workspace;
            (
                dirs.root_id,
                dirs.inspect(scope.discovery(params.allow_network))
                    .map(|mounts| scope.with_grants(&mounts)),
            )
        });
        if *id != dirs.root_id {
            return Err(failed("conflict"));
        }
        let scope = match *result {
            Ok(Scope::Workspace) => ProcScope::Workspace,
            Ok(Scope::WorkspaceRepositories) => ProcScope::NestedGit,
            Ok(Scope::ProjectFiles {
                nested_git: true, ..
            }) => ProcScope::ProjectFilesAndGit,
            Ok(Scope::ProjectFiles {
                nested_git: false, ..
            }) => ProcScope::ProjectFiles,
            Ok(_) => return Err(failed("workspace_sandbox_scope_unsupported")),
            Err(code) => {
                let narrower = Scope::Workspace
                    .narrower(&dirs.relative, code)
                    .ok_or_else(|| failed(code))?;
                dirs.inspect(narrower).map_err(failed)?;
                ProcScope::WorkingDirectory
            }
        };
        Ok(dirs.plan(scope))
    };
    params
        .cwds
        .iter()
        .enumerate()
        .map(|(i, cwd)| {
            prepare_one(cwd).map_err(|mut err| {
                if let Some(data) = &mut err.data {
                    data["ordinal"] = i.into();
                }
                err
            })
        })
        .collect()
}
