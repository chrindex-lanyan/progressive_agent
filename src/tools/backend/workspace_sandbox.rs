//! Frozen command sandbox scopes and the platform preparation entry points.
use super::*;

mod linux;
use linux::prepare_scope;
pub(super) use linux::{
    available, bash_view_candidate, prepare_launch, scope, workspace_write_candidate,
};

pub(super) use pa_linux_sandbox::workspace::BASH_GIT_METADATA_UNSUPPORTED;

pub(super) const CWD_ONLY_HINT: &str = concat!(
    "Only the requested cwd is mounted at /workspace. The project root and its .git are absent. ",
    "For a requested repository operation that needs the root, use cwd=\".\" and request ",
    "one-time human approval with escalate=\"host\" and justification. Check prior effects first."
);

pub(super) fn preflight_error(error: ToolError, ordinal: usize) -> ToolError {
    match rejection_hint(error.code) {
        Some(hint) => error.with_command_preflight(ordinal, hint),
        None => error,
    }
}

fn rejection_hint(code: &str) -> Option<&'static str> {
    match code {
        BASH_GIT_METADATA_UNSUPPORTED => Some(
            "This mount cannot include Git metadata. The root may have failed a separate check. File tools cannot read .git. No approval is pending.",
        ),
        "workspace_sandbox_protected_path_unavailable" => Some(
            "PA could not verify a protected host path. This is independent of Git permissions. No command ran for this item. Do not retry by requesting host access.",
        ),
        "workspace_sandbox_protected_workspace_overlap"
        | "workspace_sandbox_sensitive_workspace_path"
        | "workspace_sandbox_scope_unsupported"
        | "workspace_sandbox_scan_timeout" => Some(concat!(
            "Cannot verify this writable mount. No approval is pending. Use native file tools or ",
            "read-only mode for ordinary file inspection. Neither exposes .git. ",
            "A clean child cwd excludes the project root and its .git. ",
            "If the requested operation needs the root, use cwd=\".\" and request one-time human ",
            "approval with escalate=\"host\" and justification. Protected paths stay masked."
        )),
        _ => None,
    }
}

#[derive(Debug)]
pub(super) struct Launch {
    pub(super) command: Command,
    pub(super) bash_receipt: Option<BashReceipt>,
}

#[derive(Debug)]
pub(super) struct BashReceipt(std::fs::File);

impl BashReceipt {
    const MARKER: u8 = b'!';

    pub(super) fn confirmed(self) -> bool {
        Self::read_confirmed(self.0)
    }

    fn read_confirmed<R: std::io::Read>(mut reader: R) -> bool {
        // The supervised process is already reaped. Never wait for EOF or
        // forward control bytes into the bounded stdout/stderr collectors.
        let mut bytes = [0; 2];
        loop {
            match reader.read(&mut bytes) {
                Ok(1) => return bytes[0] == Self::MARKER,
                Ok(_) => return false,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return false,
            }
        }
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::BashReceipt;
    use std::io::{self, Read};

    struct FlakyReceipt {
        interrupts_left: usize,
        payload: &'static [u8],
    }

    impl Read for FlakyReceipt {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.interrupts_left > 0 {
                self.interrupts_left -= 1;
                return Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR"));
            }
            let n = self.payload.len().min(buf.len());
            buf[..n].copy_from_slice(&self.payload[..n]);
            Ok(n)
        }
    }

    #[test]
    fn bash_receipt_confirmed_retries_eintr() {
        assert!(BashReceipt::read_confirmed(FlakyReceipt {
            interrupts_left: 3,
            payload: b"!",
        }));
        assert!(!BashReceipt::read_confirmed(FlakyReceipt {
            interrupts_left: 2,
            payload: b"!!",
        }));
        assert!(!BashReceipt::read_confirmed(FlakyReceipt {
            interrupts_left: 1,
            payload: b"x",
        }));
    }
}

pub(super) use pa_linux_sandbox::workspace::Scope;

pub(super) fn candidate(program: &Path, args: &[String], env: &BTreeMap<String, String>) -> bool {
    scope(program, args, env).is_some()
}

#[derive(Default)]
pub(super) struct BatchPreflight {
    read_only_workspace: Option<Result<Scope, ToolError>>,
    workspace: Option<Result<Scope, ToolError>>,
    bash_workspace: Option<Result<Scope, ToolError>>,
    runtime: Option<Result<Scope, ToolError>>,
    masked_host: Option<Result<Scope, ToolError>>,
    bash_masked_host: Option<Result<Scope, ToolError>>,
}

impl BatchPreflight {
    pub(super) fn root_rejection(&self, scope: Scope) -> Option<&'static str> {
        let root = match scope {
            Scope::BashWorkingDirectory => &self.bash_workspace,
            Scope::WorkingDirectory => &self.workspace,
            _ => return None,
        };
        Some(root.as_ref()?.as_ref().err()?.code)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn verify(
        &mut self,
        inner: &Inner,
        candidate: Scope,
        cwd: &DirectoryTarget,
        mode: Option<PermissionMode>,
        allow_network: bool,
        cancel: &CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<Scope, ToolError> {
        let scope = match (mode, candidate) {
            (None, Scope::ReadOnlyWorkspace | Scope::Workspace)
            | (Some(PermissionMode::ReadOnly), Scope::Workspace) => Scope::StrictWorkspace,
            _ => candidate,
        };
        let ready = match scope {
            Scope::ReadOnlyView => {
                // An earlier item may have a different cwd in the filtered view.
                return prepare_scope(inner, scope, cwd, allow_network, cancel, deadline);
            }
            Scope::RuntimeOnly => &mut self.runtime,
            Scope::ReadOnlyWorkspace => &mut self.read_only_workspace,
            Scope::StrictWorkspace | Scope::Workspace => &mut self.workspace,
            Scope::BashWorkspace => &mut self.bash_workspace,
            Scope::MaskedHost => &mut self.masked_host,
            Scope::BashMaskedHost => &mut self.bash_masked_host,
            Scope::WorkspaceRepositories
            | Scope::BashWorkspaceRepositories
            | Scope::ProjectFiles { .. }
            | Scope::WorkingDirectory
            | Scope::BashWorkingDirectory => {
                unreachable!("only selected during workspace preflight")
            }
        };
        let prepared = ready.get_or_insert_with(|| {
            prepare_scope(inner, scope, cwd, allow_network, cancel, deadline)
        });
        match prepared {
            Ok(scope) => Ok(*scope),
            Err(error) => {
                let Some(narrower) = candidate.narrower(&cwd.resolved, error.code) else {
                    return Err(ToolError::new(error.code, error.format_error));
                };
                // A second failure at a nested .git must not hide the reason
                // the requested repository root couldn't be mounted.
                if let Err(child) =
                    prepare_scope(inner, narrower, cwd, allow_network, cancel, deadline)
                {
                    if mode == Some(PermissionMode::WorkspaceWrite)
                        && matches!(
                            child.code,
                            BASH_GIT_METADATA_UNSUPPORTED
                                | "workspace_sandbox_git_metadata_requires_approval"
                        )
                    {
                        return Err(ToolError::new(error.code, error.format_error));
                    }
                    return Err(child);
                }
                Ok(narrower)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_linux_sandbox::workspace::PROJECT;

    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/unit/tools/permission_sandbox.rs"
    ));
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/unit/tools/bash_sandbox.rs"
    ));
}
