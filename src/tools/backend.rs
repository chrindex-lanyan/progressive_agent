//! Linux tool backend: workspace-confined file access and registered command execution.
//! Only commands explicitly bound to the Linux profile are OS-isolated.
use super::*;
use crate::permission::PermissionMode;
mod files;
mod host;
use self::files::SearchMatcher;
mod process;
mod protection;
mod workspace_sandbox;
pub(crate) use self::protection::CredentialProtection;
use self::protection::{ProtectedPath, Protection, ProtectionSnapshot, overlaps};
use cap_std::fs::{
    Dir, File, Metadata, MetadataExt, OpenOptions, OpenOptionsExt, Permissions, PermissionsExt,
};
use nix::errno::Errno;
use nix::sys::signal::{Signal, killpg};
use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
use nix::unistd::Pid;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt as StdMetadataExt;
use std::path::Component;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Identity {
    dev: u64,
    ino: u64,
}
fn identity(m: &Metadata) -> Identity {
    Identity {
        dev: m.dev(),
        ino: m.ino(),
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    id: Identity,
    size: u64,
    mode: u32,
    links: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}
fn stamp(m: &Metadata) -> Stamp {
    Stamp {
        id: identity(m),
        size: m.len(),
        mode: m.mode(),
        links: m.nlink(),
        modified: (m.mtime(), m.mtime_nsec()),
        changed: (m.ctime(), m.ctime_nsec()),
    }
}
#[derive(Clone)]
struct Target {
    requested: PathBuf,
    resolved: PathBuf,
    parent: PathBuf,
    name: OsString,
    parent_id: Identity,
    entry: Option<Stamp>,
}
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct LockKey {
    parent: Identity,
    name: OsString,
}
type LockMap = BTreeMap<LockKey, Weak<AsyncMutex<()>>>;
static WRITERS: OnceLock<Mutex<LockMap>> = OnceLock::new();
fn target_lock(t: &Target) -> Result<Arc<AsyncMutex<()>>, ToolError> {
    let mut locks = WRITERS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .map_err(|_| err("coordination_unavailable"))?;
    locks.retain(|_, v| v.strong_count() != 0);
    let key = LockKey {
        parent: t.parent_id,
        name: t.name.clone(),
    };
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return Ok(lock);
    }
    let lock = Arc::new(AsyncMutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    Ok(lock)
}

#[cfg(test)]
include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/unit/tools/linux_support.rs"
));

fn check_start(
    cancel: &CancellationToken,
    not_after: Option<std::time::Instant>,
) -> Result<(), ToolError> {
    if cancel.is_cancelled() {
        return Err(err("cancelled"));
    }
    if not_after.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
        return Err(err("timeout"));
    }
    Ok(())
}

fn check_command_start(
    cancel: &CancellationToken,
    deadline: Instant,
    revoked: Option<&AtomicBool>,
) -> Result<(), ToolError> {
    // Cancellation and the tighter deadline retain their existing precedence.
    check_start(cancel, Some(deadline.into_std()))?;
    if revoked.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(err("admission_revoked"));
    }
    Ok(())
}

fn before_start_failure(error: ToolError) -> ToolOutcome {
    if error.code == "cancelled" {
        cancelled("none")
    } else {
        failure(error, "none")
    }
}

async fn wait_deadline(not_after: Option<std::time::Instant>) {
    match not_after {
        Some(deadline) => tokio::time::sleep_until(Instant::from_std(deadline)).await,
        None => std::future::pending::<()>().await,
    }
}

struct Inner {
    selected_read_file: Option<PathBuf>,
    read_only_external_dir: bool,
    excluded_external_roots: Vec<PathBuf>,
    blackboard_only: bool,
    root: Dir,
    root_path: PathBuf,
    root_alias: PathBuf,
    protection: Arc<std::sync::RwLock<Protection>>,
    settings: ToolSettings,
    executor_sources: BTreeMap<String, &'static str>,
    host_id: Uuid,
    #[cfg(test)]
    spawn_hook: Option<Arc<SpawnHook>>,
    #[cfg(test)]
    sandbox_probe_ready: Option<bool>,
    #[cfg(test)]
    search_interleave_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    search_snapshot_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    #[cfg(test)]
    list_reads: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    content_reads: std::sync::atomic::AtomicUsize,
}
pub struct ToolHost {
    inner: Arc<Inner>,
}
struct DirectoryTarget {
    requested: String,
    resolved: PathBuf,
    id: Identity,
    dir: Dir,
}
struct Script {
    spec: ExecutorSpec,
    args: Vec<String>,
    program_id: (u64, u64),
    program_stamp: (u64, u32, i64, i64, i64, i64),
    program_path: PathBuf,
    cwd: DirectoryTarget,
    timeout_ms: u64,
    env: BTreeMap<String, String>,
    risk_reasons: Vec<String>,
    sandbox_scope: Option<workspace_sandbox::Scope>,
    root_rejection: Option<&'static str>,
    allow_network: bool,
}

impl Script {
    fn execution_boundary(&self) -> &'static str {
        self.sandbox_scope
            .map_or("host_no_os_sandbox", workspace_sandbox::Scope::boundary)
    }
}

enum SearchTarget {
    Directory(DirectoryTarget),
    File(Target),
}

enum Plan {
    GetSystemTime,
    List {
        args: ListArgs,
        target: DirectoryTarget,
    },
    Glob {
        args: GlobArgs,
        pattern: GlobPattern,
        target: DirectoryTarget,
    },
    Search {
        args: SearchArgs,
        matcher: SearchMatcher,
        glob: Option<GlobPattern>,
        exclude_globs: Vec<GlobPattern>,
        target: SearchTarget,
    },
    Edit {
        args: EditArgs,
        target: Target,
    },
    Read {
        args: ReadArgs,
        target: Target,
    },
    Write {
        args: WriteArgs,
        target: Target,
    },
    Command {
        scripts: Vec<Script>,
        timeout_ms: u64,
        mode: Option<PermissionMode>,
        escalation: Option<CommandEscalationPlan>,
    },
    Help {
        names: Option<Vec<String>>,
    },
}
pub struct PreparedTool {
    pub call_id: Uuid,
    pub name: String,
    pub arguments: Value,
    pub instruction_scopes: Vec<InstructionScope>,
    pub risk: Risk,
    pub risk_reasons: Vec<String>,
    pub summary: String,
    pub digest: String,
    plan: Plan,
    host_id: Uuid,
    seal: String,
    // Not serialized or included in the stable plan seal.
    _credential_protection: CredentialProtection,
}
impl ToolHost {
    pub(crate) fn approval_command_execution_boundaries(
        &self,
        prepared: &PreparedTool,
    ) -> Option<Vec<&'static str>> {
        let Plan::Command { scripts, .. } = &prepared.plan else {
            return None;
        };
        (prepared.host_id == self.inner.host_id)
            .then(|| scripts.iter().map(Script::execution_boundary).collect())
    }

    pub(crate) fn approval_command_cwds(&self, prepared: &PreparedTool) -> Option<Vec<PathBuf>> {
        let Plan::Command { scripts, .. } = &prepared.plan else {
            return None;
        };
        if prepared.host_id != self.inner.host_id {
            return None;
        }
        // cap-std's canonical path is relative to the bound host root.
        Some(
            scripts
                .iter()
                .map(|script| {
                    if script.sandbox_scope == Some(workspace_sandbox::Scope::RuntimeOnly) {
                        // This is the isolated filesystem root, not the host root.
                        PathBuf::from("/")
                    } else if script.cwd.resolved == Path::new(".") {
                        self.inner.root_path.clone()
                    } else {
                        self.inner.root_path.join(&script.cwd.resolved)
                    }
                })
                .collect(),
        )
    }

    pub(crate) fn approval_command_escalation(
        &self,
        prepared: &PreparedTool,
    ) -> Option<CommandEscalationPlan> {
        let Plan::Command { escalation, .. } = &prepared.plan else {
            return None;
        };
        (prepared.host_id == self.inner.host_id)
            .then(|| escalation.clone())
            .flatten()
    }

    pub(crate) fn approval_command_network_access(
        &self,
        prepared: &PreparedTool,
    ) -> Option<Vec<bool>> {
        let Plan::Command { scripts, .. } = &prepared.plan else {
            return None;
        };
        (prepared.host_id == self.inner.host_id)
            .then(|| scripts.iter().map(|script| script.allow_network).collect())
    }
}

impl PreparedTool {
    /// Full access waives only the ordinary host-execution approval. Any
    /// additional or unknown risk reason keeps the entire batch manual.
    pub(crate) fn allows_full_access_host_command(&self) -> bool {
        let Plan::Command {
            scripts,
            mode: Some(PermissionMode::DangerFullAccess),
            escalation: None,
            ..
        } = &self.plan
        else {
            return false;
        };
        if scripts.is_empty() || scripts.iter().any(|script| script.sandbox_scope.is_some()) {
            return false;
        }
        let (risk, reasons) = plan_policy(&self.plan);
        risk == Risk::Manual
            && self.risk == risk
            && self.risk_reasons == reasons
            && reasons
                .iter()
                .any(|reason| reason == "danger_full_access_host_execution")
            && reasons.iter().all(|reason| {
                matches!(
                    reason.as_str(),
                    "danger_full_access_host_execution"
                        | "command_without_os_sandbox"
                        | "command_opaque_interpreter"
                        | "command_workspace_program"
                )
            })
    }

    pub(crate) fn command_authority(&self) -> Option<CommandAuthority> {
        use workspace_sandbox::Scope;
        if self.allows_full_access_host_command() {
            return Some(CommandAuthority::FullAccess);
        }
        if let Plan::Command {
            scripts,
            mode: Some(PermissionMode::WorkspaceWrite),
            escalation: Some(escalation),
            ..
        } = &self.plan
        {
            // The typed plan already checked the reason. Every script must
            // keep ordinary file isolation and have no additional risks.
            return (escalation.scope == CommandEscalation::Network
                && self.risk == Risk::Manual
                && !scripts.is_empty()
                && scripts.iter().all(|s| {
                    s.allow_network
                        && s.risk_reasons.is_empty()
                        && matches!(
                            s.sandbox_scope,
                            Some(
                                Scope::RuntimeOnly
                                    | Scope::ReadOnlyWorkspace
                                    | Scope::ReadOnlyView
                                    | Scope::StrictWorkspace
                                    | Scope::Workspace
                                    | Scope::BashWorkspace
                                    | Scope::WorkingDirectory
                                    | Scope::BashWorkingDirectory
                            )
                        )
                }))
            .then_some(CommandAuthority::Network);
        }
        let scope = self.workspace_command_scope()?;
        Some(CommandAuthority::Sandbox {
            reason: scope.rule_reason(),
            project_files: matches!(scope, Scope::ProjectFiles { .. }),
            nested_git: scope.includes_nested_git(),
        })
    }

    #[cfg(test)]
    pub(crate) fn workspace_command_rule_reason(&self) -> Option<&'static str> {
        self.workspace_command_scope()
            .map(workspace_sandbox::Scope::rule_reason)
    }

    /// Only an offline sandbox plan can qualify for a standing workspace rule.
    fn workspace_command_scope(&self) -> Option<workspace_sandbox::Scope> {
        use workspace_sandbox::Scope;
        let Plan::Command {
            scripts,
            mode: Some(mode),
            escalation: None,
            ..
        } = &self.plan
        else {
            return None;
        };
        if self.risk != Risk::Ask
            || *mode == PermissionMode::DangerFullAccess
            || scripts.is_empty()
            || scripts.iter().any(|script| {
                !script.risk_reasons.is_empty()
                    || script.sandbox_scope.is_none_or(|scope| {
                        *mode == PermissionMode::ReadOnly && scope.permits_workspace_writes()
                    })
            })
        {
            return None;
        }
        // A mixed batch must request the union, even when two scans observed
        // different files. A Git grant alone cannot approve project secrets.
        let scopes = scripts.iter().filter_map(|s| s.sandbox_scope);
        if scopes
            .clone()
            .any(|scope| matches!(scope, Scope::ProjectFiles { .. }))
        {
            return Some(Scope::ProjectFiles {
                bash: false,
                nested_git: scopes.clone().any(Scope::includes_nested_git),
            });
        }
        [
            Scope::WorkspaceRepositories,
            Scope::BashWorkspaceRepositories,
            Scope::Workspace,
            Scope::BashWorkspace,
            Scope::WorkingDirectory,
            Scope::BashWorkingDirectory,
            Scope::ReadOnlyWorkspace,
            Scope::ReadOnlyView,
            Scope::RuntimeOnly,
        ]
        .into_iter()
        .find(|scope| {
            scripts
                .iter()
                .any(|script| script.sandbox_scope == Some(*scope))
        })
    }

    pub(crate) fn confined_builtin_mutation_reason(&self) -> Option<&'static str> {
        match self.plan {
            Plan::Write { .. } | Plan::Edit { .. } => Some("confined_workspace_text_mutation"),
            _ => None,
        }
    }
}

impl fmt::Debug for PreparedTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Even public fields can be modified by a caller. Never print them.
        f.debug_struct("PreparedTool")
            .field("call_id", &self.call_id)
            .field("risk", &self.risk)
            .finish_non_exhaustive()
    }
}
fn plan_policy(plan: &Plan) -> (Risk, Vec<String>) {
    match plan {
        Plan::GetSystemTime => (Risk::Allow, vec!["host_clock_read_only".into()]),
        Plan::Command {
            scripts,
            mode,
            escalation,
            ..
        } => {
            let mut reasons: Vec<String> = scripts
                .iter()
                .flat_map(|s| s.risk_reasons.iter().cloned())
                .collect();
            if let Some(esc) = escalation {
                reasons.push(esc.scope.risk_reason().into());
            }
            if scripts.iter().any(|s| s.sandbox_scope.is_none()) {
                reasons.push("command_without_os_sandbox".into());
            }
            if *mode == Some(PermissionMode::ReadOnly)
                && scripts.iter().any(|s| {
                    s.sandbox_scope
                        .is_some_and(workspace_sandbox::Scope::permits_workspace_writes)
                })
            {
                reasons.push("read_only_workspace_write_requires_approval".into());
            }
            reasons.sort();
            reasons.dedup();
            if reasons.is_empty() {
                let reasons: BTreeSet<_> = scripts
                    .iter()
                    .filter_map(|script| {
                        script
                            .sandbox_scope
                            .map(workspace_sandbox::Scope::rule_reason)
                    })
                    .collect();
                (Risk::Ask, reasons.into_iter().map(str::to_owned).collect())
            } else {
                // A host execution plan has no OS sandbox. Do not infer
                // safety from the absence of a string heuristic match: the
                // command still runs with the service account's permissions
                // and must remain subject to human review.
                (Risk::Manual, reasons)
            }
        }
        Plan::Write { .. } | Plan::Edit { .. } => (Risk::Ask, vec!["workspace_mutation".into()]),
        _ => (Risk::Allow, vec!["workspace_read_only".into()]),
    }
}
fn directory_binding(t: &DirectoryTarget) -> Value {
    json!({"requested":t.requested,"resolved":t.resolved,"dev":t.id.dev,"ino":t.id.ino})
}
fn target_binding(t: &Target) -> Value {
    json!({"requested":t.requested,"resolved":t.resolved,
            "parent_dev":t.parent_id.dev,"parent_ino":t.parent_id.ino,
            "entry":t.entry.as_ref().map(|s| json!({"dev":s.id.dev,"ino":s.id.ino,
                "size":s.size,"mode":s.mode,"links":s.links,"modified":s.modified,"changed":s.changed}))})
}
fn plan_binding(plan: &Plan) -> Value {
    match plan {
        Plan::Search {
            target: SearchTarget::File(target),
            ..
        }
        | Plan::Read { target, .. }
        | Plan::Write { target, .. }
        | Plan::Edit { target, .. } => target_binding(target),
        Plan::List { target, .. }
        | Plan::Glob { target, .. }
        | Plan::Search {
            target: SearchTarget::Directory(target),
            ..
        } => directory_binding(target),
        Plan::Command {
            scripts,
            timeout_ms,
            mode,
            escalation,
        } => json!({"timeout_ms":timeout_ms,"permission_mode":mode,"escalation":escalation,
                "scripts":scripts.iter().map(|s| {
                    use workspace_sandbox::Scope;
                    let mut binding = json!({"spec":s.spec,"program_path":s.program_path,
                        "program_id":s.program_id,"program_stamp":s.program_stamp,"args":s.args,"cwd":directory_binding(&s.cwd),
                        "timeout_ms":s.timeout_ms,"env":s.env,"risk_reasons":s.risk_reasons,"workspace_sandbox":s.sandbox_scope.is_some(),
                        "workspace_mounted":s.sandbox_scope.map(|scope| scope != Scope::RuntimeOnly),
                        "allow_network":s.allow_network,
                        "execution_boundary":s.execution_boundary()});
                    if s.sandbox_scope.is_some_and(Scope::directory_only) { binding["working_directory_only"] = json!(true); }
                    if let Some(code) = s.root_rejection { binding["workspace_root_rejection"] = json!(code); }
                    binding
                }).collect::<Vec<_>>()}),
        Plan::GetSystemTime | Plan::Help { .. } => json!({}),
    }
}
fn instruction_scopes(plan: &Plan) -> Vec<InstructionScope> {
    let mut scopes = BTreeSet::new();
    let directory = |kind, path: &Path| InstructionScope {
        kind,
        dir: path.to_string_lossy().into_owned(),
    };
    match plan {
        Plan::Read { target, .. }
        | Plan::Search {
            target: SearchTarget::File(target),
            ..
        } => {
            scopes.insert(directory(InstructionScopeKind::Read, &target.parent));
        }
        Plan::List { target, .. }
        | Plan::Glob { target, .. }
        | Plan::Search {
            target: SearchTarget::Directory(target),
            ..
        } => {
            scopes.insert(directory(InstructionScopeKind::Read, &target.resolved));
        }
        Plan::Write { target, .. } | Plan::Edit { target, .. } => {
            scopes.insert(directory(InstructionScopeKind::Write, &target.parent));
        }
        Plan::Command { scripts, .. } => {
            for script in scripts {
                scopes.insert(directory(InstructionScopeKind::Cwd, &script.cwd.resolved));
            }
        }
        Plan::GetSystemTime | Plan::Help { .. } => {}
    }
    scopes.into_iter().collect()
}

fn seal(p: &PreparedTool) -> String {
    hash(
            &serde_json::to_vec(&json!({"host":p.host_id,"id":p.call_id,
            "name":p.name,"arguments":p.arguments,"instruction_scopes":&p.instruction_scopes,"risk":p.risk,"risk_reasons":p.risk_reasons,
            "derived_policy":plan_policy(&p.plan),"plan":plan_binding(&p.plan),"summary":p.summary}))
            .expect("JSON Value is serializable"),
        )
}
pub(crate) fn secret_component(value: &str) -> bool {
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

fn project_file_candidate(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !private_component(&lower) && project_file_pattern(&lower)
}

fn check_search_start_path(path: &Path) -> Result<(), ToolError> {
    for component in path.components() {
        if let Component::Normal(name) = component {
            let name = name
                .to_str()
                .ok_or_else(|| err("unsupported_path_encoding"))?;
            if name.starts_with('.') {
                return Err(err("sensitive_path_denied"));
            }
        }
    }
    Ok(())
}

pub(crate) fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

pub(crate) fn expand_home_path(raw: &str) -> PathBuf {
    if raw == "~"
        && let Some(home) = user_home_dir()
    {
        return home;
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = user_home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn is_safe_baseline_env_key(name: &str) -> bool {
    // Only inherited-only baseline keys rejected by `safe_environment_name` may
    // skip the cross-workspace absolute-path environment risk check.
    matches!(name, "PATH" | "CARGO_HOME" | "RUSTUP_HOME" | "GOPATH")
}

fn is_non_sensitive_home_path(path: &Path, protection: &Protection) -> bool {
    let Some(home) = user_home_dir() else {
        return false;
    };
    let home_canon = std::fs::canonicalize(&home).unwrap_or_else(|_| home.clone());
    if !path.is_absolute()
        || path.components().any(|c| matches!(c, Component::ParentDir))
        || (!path.starts_with(&home) && !path.starts_with(&home_canon))
    {
        return false;
    }
    if check_external_file_path(path).is_err() || protection.contains(path) {
        return false;
    }
    let resolved = match std::fs::canonicalize(path) {
        Ok(canon) => canon,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut tail = Vec::new();
            let mut cur = path;
            let canon_ancestor = loop {
                if let Ok(canon) = std::fs::canonicalize(cur) {
                    break Some(canon);
                }
                // Fail closed if any non-canonicalizable component exists as a
                // dangling symlink (or cannot be inspected cleanly).
                match std::fs::symlink_metadata(cur) {
                    Ok(_) => return false,
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return false,
                    Err(_) => {}
                }
                let Some(name) = cur.file_name() else {
                    break None;
                };
                tail.push(name.to_os_string());
                let Some(parent) = cur.parent() else {
                    break None;
                };
                cur = parent;
            };
            let Some(mut resolved) = canon_ancestor else {
                return false;
            };
            for part in tail.into_iter().rev() {
                resolved.push(part);
            }
            resolved
        }
        Err(_) => return false,
    };
    if (!resolved.starts_with(&home) && !resolved.starts_with(&home_canon))
        || check_external_file_path(&resolved).is_err()
        || protection.contains(&resolved)
    {
        return false;
    }
    true
}

fn check_external_file_path(path: &Path) -> Result<(), ToolError> {
    check_sensitive(path)?;
    if [
        "/proc",
        "/sys",
        "/dev",
        "/run",
        "/etc",
        "/var/lib",
        "/var/log",
        "/var/spool",
    ]
    .iter()
    .any(|root| path.starts_with(root))
    {
        return Err(err("sensitive_path_denied"));
    }
    // Protect critical privacy directories and credential files under $HOME.
    if let Some(home) = user_home_dir() {
        let home_canon = std::fs::canonicalize(&home).unwrap_or_else(|_| home.clone());
        let rel = path
            .strip_prefix(&home)
            .or_else(|_| path.strip_prefix(&home_canon))
            .ok();
        if let Some(rel) = rel {
            const SENSITIVE_HOME_REL: &[&str] = &[
                ".ssh",
                ".gnupg",
                ".aws",
                ".azure",
                ".kube",
                ".docker",
                ".gcloud",
                ".config/gcloud",
                ".config/gh",
                ".config/hub",
                ".password-store",
                ".local/share/keyrings",
                ".local/share/kwalletd",
                ".local/share/kcookiejar",
                ".mozilla",
                ".config/google-chrome",
                ".config/chromium",
                ".config/BraveSoftware",
                ".config/microsoft-edge",
                ".cargo/credentials",
                ".cargo/credentials.toml",
                ".gem/credentials",
                ".bash_history",
                ".zsh_history",
                ".python_history",
                ".local/share/app.progressiveagent.desktop",
                ".local/state/progressive-agent",
                ".progressive-agent",
                ".progressive-agent-server",
                ".progressive_agent",
            ];
            if SENSITIVE_HOME_REL.iter().any(|p| rel.starts_with(p)) {
                return Err(err("sensitive_path_denied"));
            }
        }
    }
    // Workbenches may live outside this process's own configured data directory.
    for ancestor in path.ancestors() {
        if matches!(
            ancestor.file_name().and_then(|name| name.to_str()),
            Some(
                ".progressive-agent"
                    | ".progressive-agent-server"
                    | ".progressive_agent"
                    | "provider-keys"
            )
        ) || ancestor.join("instance.lock").is_file()
            && ancestor.join("storage.sqlite3").is_file()
            || ancestor.join("registry.lock").is_file() && ancestor.join("registry.json").is_file()
        {
            return Err(err("harness_path_protected"));
        }
    }
    Ok(())
}

fn check_sensitive(path: &Path) -> Result<(), ToolError> {
    check_sensitive_components(path, None)
}

fn check_sensitive_components(
    path: &Path,
    scan: Option<workspace_sandbox::Scope>,
) -> Result<(), ToolError> {
    for c in path.components() {
        if let Component::Normal(v) = c {
            let s = v.to_str().ok_or_else(|| err("unsupported_path_encoding"))?;
            if secret_component(s)
                && !(s == ".git"
                    && scan.is_some_and(workspace_sandbox::Scope::whole_workspace_writable))
                && !(matches!(scan, Some(workspace_sandbox::Scope::ProjectFiles { .. }))
                    && project_file_candidate(s))
            {
                return Err(err("sensitive_path_denied"));
            }
        }
    }
    Ok(())
}
#[derive(Clone, Debug)]
struct GlobPattern {
    components: Vec<String>,
}

fn compile_glob(value: &str) -> Result<GlobPattern, ToolError> {
    if value.is_empty()
        || value.len() > MAX_SEARCH_PATTERN_BYTES
        || value.starts_with('/')
        || value.contains('\0')
        || value.chars().any(char::is_control)
    {
        return Err(format_err("invalid_glob"));
    }
    let mut components = Vec::new();
    for part in value.split('/') {
        if part.is_empty() || part == ".." {
            return Err(format_err("invalid_glob"));
        }
        if part == "." {
            continue;
        }
        if part.contains("**") && part != "**" {
            return Err(format_err("invalid_glob"));
        }
        if part.chars().count() > 255 {
            return Err(format_err("invalid_glob"));
        }
        components.push(part.to_owned());
    }
    if components.is_empty() || components.len() > MAX_SEARCH_DEPTH {
        return Err(format_err("invalid_glob"));
    }
    Ok(GlobPattern { components })
}

fn component_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; text.len() + 1]; pattern.len() + 1];
    dp[0][0] = true;
    let mut index = 0;
    while index < pattern.len() {
        let mut position = 0;
        while position <= text.len() {
            if !dp[index][position] {
                position += 1;
                continue;
            }
            match pattern[index] {
                '*' => {
                    dp[index + 1][position] = true;
                    if position < text.len() {
                        dp[index][position + 1] = true;
                    }
                }
                '?' => {
                    if position < text.len() {
                        dp[index + 1][position + 1] = true;
                    }
                }
                literal => {
                    if position < text.len() && text[position] == literal {
                        dp[index + 1][position + 1] = true;
                    }
                }
            }
            position += 1;
        }
        index += 1;
    }
    dp[pattern.len()][text.len()]
}

impl GlobPattern {
    /// Returns true if every file inside `relative` directory is guaranteed to
    /// match this glob (e.g. `target/**` or `**/node_modules/**`), allowing the
    /// walker to prune the directory before opening or enumerating it.
    fn prunes_dir(&self, relative: &Path) -> bool {
        if self.components.last().map(String::as_str) != Some("**") || self.components.len() < 2 {
            return false;
        }
        let prefix = GlobPattern {
            components: self.components[..self.components.len() - 1].to_vec(),
        };
        prefix.matches(relative)
    }

    fn matches(&self, path: &Path) -> bool {
        let Some(path) = path.to_str() else {
            return false;
        };
        let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        let mut memo = BTreeMap::new();
        fn walk(
            pattern: &[String],
            path: &[&str],
            pattern_index: usize,
            path_index: usize,
            memo: &mut BTreeMap<(usize, usize), bool>,
        ) -> bool {
            if let Some(value) = memo.get(&(pattern_index, path_index)) {
                return *value;
            }
            let matched = if pattern_index == pattern.len() {
                path_index == path.len()
            } else if pattern[pattern_index] == "**" {
                walk(pattern, path, pattern_index + 1, path_index, memo)
                    || (path_index < path.len()
                        && walk(pattern, path, pattern_index, path_index + 1, memo))
            } else {
                path_index < path.len()
                    && component_matches(&pattern[pattern_index], path[path_index])
                    && walk(pattern, path, pattern_index + 1, path_index + 1, memo)
            };
            memo.insert((pattern_index, path_index), matched);
            matched
        }
        walk(&self.components, &parts, 0, 0, &mut memo)
    }
}

fn validate_search_query(value: &str) -> Result<(), ToolError> {
    if value.is_empty()
        || value.len() > MAX_SEARCH_QUERY_BYTES
        || value.contains('\0')
        || value.contains('\r')
        || value.contains('\n')
    {
        return Err(format_err("invalid_query"));
    }
    Ok(())
}

fn check_regular(m: &Metadata, max: usize) -> Result<(), ToolError> {
    if !m.is_file() {
        return Err(err("not_regular_file"));
    }
    // Hard-link aliases can hide sensitive names and defeat per-entry CAS.
    if m.nlink() != 1 {
        return Err(err("hard_link_unsupported"));
    }
    if m.len() > max as u64 {
        return Err(err("file_too_large"));
    }
    Ok(())
}
fn io_error(e: io::Error) -> ToolError {
    err(match e.kind() {
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::NotADirectory => "not_directory",
        io::ErrorKind::PermissionDenied => "path_or_permission_denied",
        io::ErrorKind::AlreadyExists => "conflict",
        _ => "filesystem_error",
    })
}
impl Inner {
    fn check_handle_location(&self, fd: i32, expected: &Path) -> Result<(), ToolError> {
        self.check_scanned_handle_location(fd, expected, None)
    }

    fn is_excluded_external_path(&self, absolute: &Path) -> bool {
        self.read_only_external_dir
            && (check_external_file_path(absolute).is_err()
                || self
                    .excluded_external_roots
                    .iter()
                    .any(|root| absolute.starts_with(root)))
    }

    fn check_scanned_handle_location(
        &self,
        fd: i32,
        expected: &Path,
        scan: Option<workspace_sandbox::Scope>,
    ) -> Result<(), ToolError> {
        // Kernel-provided handle metadata, NOT a path used to reopen a user
        // file. This catches ancestor relocation and sensitive-directory
        // alias races in addition to cap-std's root-bounded resolution.
        let actual = std::fs::read_link(format!("/proc/self/fd/{fd}"))
            .map_err(|_| err("handle_location_unavailable"))?;
        if self.selected_read_file.is_some() || self.read_only_external_dir {
            check_external_file_path(&actual)?;
            if self.read_only_external_dir
                && self
                    .excluded_external_roots
                    .iter()
                    .any(|root| actual.starts_with(root))
            {
                return Err(err("sensitive_path_denied"));
            }
        }
        if self.protection()?.contains(&actual) {
            return Err(err("harness_path_protected"));
        }
        let relative = actual
            .strip_prefix(&self.root_path)
            .map_err(|_| err("outside_workspace"))?;
        // The scanner verifies the allowed .git depth before descending.
        check_sensitive_components(relative, scan)?;
        if actual != self.root_path.join(expected) {
            return Err(err("conflict"));
        }
        Ok(())
    }
    fn relative(&self, value: &str) -> Result<PathBuf, ToolError> {
        if value.is_empty() || value.len() > MAX_PATH || value.contains('\0') {
            return Err(format_err("invalid_path"));
        }
        let path = Path::new(value);
        let rel = if path.is_absolute() {
            path.strip_prefix(&self.root_path)
                .or_else(|_| path.strip_prefix(&self.root_alias))
                .map_err(|_| err("outside_workspace"))?
        } else {
            path
        };
        let mut depth = 0usize;
        for c in rel.components() {
            match c {
                Component::Normal(_) => depth += 1,
                Component::CurDir => {}
                Component::ParentDir if depth > 0 => depth -= 1,
                _ => return Err(err("outside_workspace")),
            }
        }
        if depth == 0 || rel.file_name().is_none() {
            return Err(format_err("invalid_path"));
        }
        check_sensitive(rel)?;
        // Preserve .. for cap-std resolution (do not lexically erase symlinks).
        Ok(rel.to_path_buf())
    }
    fn directory(&self, value: &str) -> Result<DirectoryTarget, ToolError> {
        // Root is valid for directories, unlike regular-file requests.
        if value.is_empty() || value.len() > MAX_PATH || value.contains('\0') {
            return Err(format_err("invalid_path"));
        }
        let requested = if value == "."
            || Path::new(value) == self.root_path
            || Path::new(value) == self.root_alias
        {
            PathBuf::from(".")
        } else {
            self.relative(value)?
        };
        let resolved = self.root.canonicalize(&requested).map_err(io_error)?;
        let resolved = if resolved.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            resolved
        };
        check_sensitive(&resolved)?;
        let dir = self.root.open_dir(&resolved).map_err(io_error)?;
        self.check_handle_location(dir.as_raw_fd(), &resolved)?;
        let id = identity(&dir.dir_metadata().map_err(io_error)?);
        Ok(DirectoryTarget {
            requested: value.into(),
            resolved,
            id,
            dir,
        })
    }
    fn verify_directory(&self, t: &DirectoryTarget) -> Result<(), ToolError> {
        self.check_handle_location(t.dir.as_raw_fd(), &t.resolved)?;
        let now = self.directory(&t.requested)?;
        if now.id != t.id || now.resolved != t.resolved {
            return Err(err("conflict"));
        }
        Ok(())
    }
    fn resolve(&self, requested: PathBuf, create: bool) -> Result<Target, ToolError> {
        let resolved = if create {
            match self.root.symlink_metadata(&requested) {
                Ok(_) => return Err(err("conflict")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_error(e)),
            }
            let parent = requested
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            self.root.canonicalize(parent).map_err(io_error)?.join(
                requested
                    .file_name()
                    .ok_or_else(|| format_err("invalid_path"))?,
            )
        } else {
            self.root.canonicalize(&requested).map_err(io_error)?
        };
        // Normalize only the capability-resolved path. A root-level create
        // can yield ./name while canonicalizing the published entry yields name.
        // Never erase components from the original request across symlinks.
        let resolved: PathBuf = resolved
            .components()
            .filter(|component| !matches!(component, Component::CurDir))
            .collect();
        check_sensitive(&resolved)?;
        let absolute = self.root_path.join(&resolved);
        if self.snapshot_live_protection()?.contains(&absolute) {
            return Err(err("harness_path_protected"));
        }
        let parent = resolved
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_path_buf();
        let name = resolved
            .file_name()
            .ok_or_else(|| err("not_regular_file"))?
            .to_os_string();
        let dir = self.root.open_dir(&parent).map_err(io_error)?;
        self.check_handle_location(dir.as_raw_fd(), &parent)?;
        let parent_id = identity(&dir.dir_metadata().map_err(io_error)?);
        let entry = match dir.symlink_metadata(&name) {
            Ok(m) if !create => {
                check_regular(&m, self.settings.max_file_bytes)?;
                Some(stamp(&m))
            }
            Ok(_) => return Err(err("conflict")),
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_error(e)),
        };
        Ok(Target {
            requested,
            resolved,
            parent,
            name,
            parent_id,
            entry,
        })
    }
    fn verify(&self, target: &Target, create: bool) -> Result<Dir, ToolError> {
        let now = self.resolve(target.requested.clone(), create)?;
        if now.resolved != target.resolved
            || now.parent_id != target.parent_id
            || now.entry != target.entry
        {
            return Err(err("conflict"));
        }
        let dir = self.root.open_dir(&target.parent).map_err(io_error)?;
        self.check_handle_location(dir.as_raw_fd(), &target.parent)?;
        if identity(&dir.dir_metadata().map_err(io_error)?) != target.parent_id {
            return Err(err("conflict"));
        }
        Ok(dir)
    }
    fn still_parent(&self, t: &Target) -> Result<(), ToolError> {
        let current = self.root.open_dir(&t.parent).map_err(io_error)?;
        self.check_handle_location(current.as_raw_fd(), &t.parent)?;
        if identity(&current.dir_metadata().map_err(io_error)?) != t.parent_id {
            return Err(err("parent_changed"));
        }
        // Re-resolve original alias as well; a renamed ancestor must not
        // silently move an approved operation into a different directory.
        let original_parent = t
            .requested
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let resolved_parent = self.root.canonicalize(original_parent).map_err(io_error)?;
        check_sensitive(&resolved_parent)?;
        Ok(())
    }
}

pub(super) fn freeze_environment(
    spec: &ExecutorSpec,
    explicit: BTreeMap<String, String>,
    lookup: impl Fn(&str) -> Result<Option<String>, ToolError>,
) -> Result<BTreeMap<String, String>, ToolError> {
    let mut frozen = BTreeMap::new();
    for name in &spec.env_allowlist {
        if !super::safe_inherited_environment_name(name) {
            return Err(err("unsafe_environment_allowlist"));
        }
        if let Some(value) = lookup(name)? {
            if value.len() > MAX_ARG || value.contains('\0') {
                return Err(format_err("invalid_environment"));
            }
            frozen.insert(name.clone(), value);
        }
    }
    for (name, value) in explicit {
        if !super::safe_environment_name(&name) || !spec.env_allowlist.contains(&name) {
            return Err(err("environment_denied"));
        }
        if value.len() > MAX_ARG || value.contains('\0') {
            return Err(format_err("invalid_environment"));
        }
        frozen.insert(name, value);
    }
    if frozen.len() > MAX_ENV
        || frozen.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>() > MAX_ENV_BYTES
    {
        return Err(format_err("environment_too_large"));
    }
    Ok(frozen)
}

fn registered_executor<'a>(
    settings: &'a ToolSettings,
    name: &str,
) -> Result<&'a ExecutorSpec, ToolError> {
    if let Some(spec) = settings.executors.get(name) {
        return Ok(spec);
    }
    if !Path::new(name).is_absolute() {
        return Err(format_err("unknown_executor"));
    }
    let mut matches = settings
        .executors
        .values()
        .filter(|s| s.program == Path::new(name));
    let spec = matches
        .next()
        .ok_or_else(|| format_err("unknown_executor"))?;
    let policy = |s: &ExecutorSpec| {
        let mut names = s.env_allowlist.clone();
        names.sort();
        names.dedup();
        names
    };
    if matches.any(|other| policy(other) != policy(spec)) {
        return Err(err("ambiguous_executor"));
    }
    Ok(spec)
}
fn command_context_risks(
    program: &Path,
    env: &BTreeMap<String, String>,
    root: &Path,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if program.starts_with(root) {
        reasons.push("command_workspace_program".into());
    }
    if env.iter().any(|(name, v)| {
        v.contains("://")
            || v.contains("$(")
            || v.contains(char::from(96))
            // Host PATH is frozen/overwritten by the sandbox and may legitimately
            // contain relative parent segments like `/opt/foo/../bar`.
            || (name != "PATH"
                && Path::new(v)
                    .components()
                    .any(|c| matches!(c, Component::ParentDir)))
            // PATH and baseline user-home/toolchain env vars are safe host
            // prefixes; model overrides remain rejected by freeze_environment.
            || (!is_safe_baseline_env_key(name)
                && Path::new(v).is_absolute()
                && !Path::new(v).starts_with(root))
    }) {
        reasons.push("command_environment_risk".into());
    }
    reasons
}

// Heuristic only: never execute/read scripts or rewrite argv to classify them.
// This is NOT a sandbox, authorization, or proof of absence of hidden effects.
fn command_risks(
    program: &Path,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: &DirectoryTarget,
    root: &Path,
    protection: &Protection,
) -> Vec<String> {
    let mut reasons = command_context_risks(program, env, root);
    let mut add = |reason: &str| reasons.push(reason.to_owned());
    let base = program
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let raw = args.join(" ");
    let raw_words: Vec<&str> = raw
        .split(|c: char| c.is_whitespace() || "\"'();|&=,<>[]{}".contains(c))
        .filter(|s| !s.is_empty())
        .collect();
    let path_words: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(raw_words.iter().copied())
        .collect();
    let text = raw.to_ascii_lowercase();
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || "\"'();|&=,<>[]{}".contains(c))
        .filter(|s| !s.is_empty())
        .collect();
    let named = |names: &[&str]| {
        names.contains(&base.as_str())
            || words.iter().any(|w| {
                names.contains(
                    &Path::new(w)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(w),
                )
            })
    };
    if named(&[
        "rm",
        "rmdir",
        "unlink",
        "shred",
        "delete",
        "remove",
        "remove_dir_all",
    ]) || [
        ".unlink",
        ".rmtree",
        ".remove(",
        ".rmdir",
        ".rm(",
        ".rmsync",
        "remove_dir",
        "--delete",
    ]
    .iter()
    .any(|v| text.contains(v))
    {
        add("command_deletion");
    }
    if named(&[
        "sudo", "su", "doas", "pkexec", "chmod", "chown", "chgrp", "setfacl", "mount", "umount",
    ]) || text.contains(".chmod")
        || text.contains(".chown")
    {
        add("command_privilege_or_permissions");
    }
    if base == "git" {
        if words
            .iter()
            .any(|w| ["push", "pull", "fetch", "clone", "ls-remote", "submodule"].contains(w))
        {
            add("command_network_or_url");
        }
        if words
            .iter()
            .any(|w| ["clean", "reset", "checkout", "restore", "gc", "prune", "-d"].contains(w))
        {
            add("command_deletion");
        }
        if words
            .iter()
            .any(|w| ["-c", "--config-env", "credential", "config"].contains(w))
        {
            add("command_indirect_execution");
        }
    }
    if named(&[
        "curl", "wget", "ssh", "scp", "sftp", "rsync", "nc", "ncat", "netcat", "telnet", "ftp",
        "ping",
    ]) || text.contains("://")
        || text.contains("www.")
        || ["http:", "https:", "ftp:", "file:", "data:", "mailto:"]
            .iter()
            .any(|v| text.contains(v))
        || [
            "socket",
            "requests.",
            "urllib",
            "fetch(",
            "http.",
            "https.",
            "git push",
            "git pull",
            "git fetch",
            "git clone",
        ]
        .iter()
        .any(|v| text.contains(v))
    {
        add("command_network_or_url");
    }
    if words.iter().any(|w| {
        Path::new(w)
            .components()
            .any(|c| matches!(c, Component::Normal(v) if v.to_str().is_some_and(secret_component)))
    }) || [
        "password",
        "credential",
        "api_key",
        "private_key",
        "access_token",
        "secret",
        "keychain",
    ]
    .iter()
    .any(|v| text.contains(v))
    {
        add("command_credentials");
    }
    if path_words.iter().any(|word| {
        let p = Path::new(word);
        let candidate = if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(&cwd.resolved).join(p)
        };
        protection.contains(&candidate)
    }) {
        add("command_protected_target");
    }
    // Outside path arguments may hide writes in a nominally read-oriented
    // program; non-sensitive user-home toolchain/file paths are exempted here
    // while sensitive privacy paths remain caught by command_credentials /
    // command_protected_target / bwrap masks.
    if path_words.iter().any(|w| {
        let p = Path::new(w);
        p.components().any(|c| matches!(c, Component::ParentDir))
            || (p.is_absolute()
                && !p.starts_with(root)
                && !is_non_sensitive_home_path(p, protection))
    }) {
        add("command_cross_workspace");
    }
    if named(&["eval", "exec", "xargs", "env", "nohup", "setsid", "source"])
        || text.contains(char::from(96))
        || [
            "$(",
            "__",
            "getattr(",
            "compile(",
            "eval(",
            "exec(",
            "subprocess",
            "os.system",
            "child_process",
            "base64",
            "importlib",
            "require(",
            "import(",
        ]
        .iter()
        .any(|v| text.contains(v))
    {
        add("command_indirect_execution");
    }
    if named(&["dd", "mkfs", "fdisk", "truncate", "tee", "install", "mv"])
        || [
            "open(",
            "writefile",
            ".write(",
            "write_text",
            "write_bytes",
            "--exec",
            "-exec",
            "--upload",
            "--output",
            "-o/",
            "lambda ",
            "system(",
        ]
        .iter()
        .any(|v| text.contains(v))
    {
        add("command_ambiguous_side_effects");
    }
    let shell = ["sh", "bash", "dash", "zsh", "ksh", "ash"].contains(&base.as_str());
    let python = base.starts_with("python");
    let javascript = ["node", "nodejs"].contains(&base.as_str());
    let ruby = base.starts_with("ruby");
    let perl = base.starts_with("perl");
    let lua = base.starts_with("lua");
    let php = base.starts_with("php");
    let powershell = ["pwsh", "powershell"].contains(&base.as_str());
    if shell || python || javascript || ruby || perl || lua || php || powershell {
        let option = if powershell {
            "-command"
        } else if php {
            "-r"
        } else if javascript || ruby || perl || lua {
            "-e"
        } else {
            "-c"
        };
        let inline = args.first().is_some_and(|s| {
            if powershell {
                s.eq_ignore_ascii_case(option)
            } else {
                s == option
            }
        }) && args.len() == 2;
        let code = args.get(1).map(|s| s.trim()).unwrap_or("");
        let simple = if shell {
            let first = code.split_whitespace().next().unwrap_or("");
            (["printf", "echo", "pwd", "true", "false"].contains(&first)
                || (first == "git" && code.split_whitespace().nth(1) == Some("status")))
                && !code
                    .chars()
                    .any(|c| ";|&<>$\n\r".contains(c) || c == char::from(96))
        } else if python {
            code.starts_with("print(")
                && code.ends_with(')')
                && !code.contains(';')
                && !code.contains('\n')
                && !code.contains("import ")
        } else if ruby || perl || php || powershell {
            let prefix = if ruby {
                "puts "
            } else if perl {
                "print "
            } else if php {
                "echo "
            } else {
                "write-output "
            };
            code.to_ascii_lowercase().starts_with(prefix)
                && !code.trim_end_matches(';').contains(';')
                && !code
                    .chars()
                    .any(|c| "|&<>$\n\r".contains(c) || c == char::from(96))
        } else if lua {
            code.starts_with("print(")
                && code.ends_with(')')
                && !code.contains(';')
                && !code.contains('\n')
        } else {
            code.starts_with("console.log(")
                && (code.ends_with(')') || code.ends_with(");"))
                && !code.trim_end_matches(';').contains(';')
                && !code.contains('\n')
        };
        if !inline || !simple {
            add("command_opaque_interpreter");
        }
    }
    if ["busybox", "make", "cmake", "npm", "npx", "pip", "pip3"].contains(&base.as_str())
        && !workspace_sandbox::candidate(program, args, env)
    {
        add("command_indirect_execution");
    }
    reasons.sort();
    reasons.dedup();
    reasons
}
#[cfg(test)]
include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/unit/tools/linux_tests.rs"
));

fn open_existing(inner: &Inner, dir: &Dir, target: &Target, max: usize) -> Result<File, ToolError> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    let file = dir.open_with(&target.name, &options).map_err(io_error)?;
    inner.check_handle_location(file.as_raw_fd(), &target.resolved)?;
    let m = file.metadata().map_err(io_error)?;
    check_regular(&m, max)?;
    if target.entry.as_ref() != Some(&stamp(&m)) {
        return Err(err("conflict"));
    }
    Ok(file)
}
fn snapshot(
    file: &mut File,
    max: usize,
    cancel: &CancellationToken,
) -> Result<(Vec<u8>, Stamp), ToolError> {
    snapshot_with_deadline(
        file,
        max,
        cancel,
        None,
        #[cfg(test)]
        None,
    )
}

fn snapshot_with_deadline(
    file: &mut File,
    max: usize,
    cancel: &CancellationToken,
    not_after: Option<std::time::Instant>,
    #[cfg(test)] after_chunk: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<(Vec<u8>, Stamp), ToolError> {
    snapshot_with_preflight(
        file,
        max,
        || check_start(cancel, not_after),
        #[cfg(test)]
        after_chunk,
    )
}

fn snapshot_with_preflight(
    file: &mut File,
    max: usize,
    check: impl Fn() -> Result<(), ToolError>,
    #[cfg(test)] mut after_chunk: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<(Vec<u8>, Stamp), ToolError> {
    check()?;
    let before = file.metadata().map_err(io_error)?;
    check_regular(&before, max)?;
    let mut bytes = Vec::with_capacity((before.len() as usize).min(max));
    let mut buf = [0u8; 8192];
    loop {
        check()?;
        let n = file.read(&mut buf).map_err(io_error)?;
        if n == 0 {
            break;
        }
        if bytes.len() + n > max {
            return Err(err("file_too_large"));
        }
        bytes.extend_from_slice(&buf[..n]);
        #[cfg(test)]
        if let Some(hook) = after_chunk.take() {
            hook();
        }
    }
    check()?;
    let after = file.metadata().map_err(io_error)?;
    if stamp(&before) != stamp(&after) || bytes.len() as u64 != after.len() {
        return Err(err("conflict"));
    }
    Ok((bytes, stamp(&after)))
}
fn preview_text(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
fn clipped(text: &str, limit: usize) -> (String, bool) {
    let preview = preview_text(text, limit);
    (preview.to_owned(), preview.len() != text.len())
}
fn artifact(bytes: Vec<u8>, media_type: &str) -> Artifact {
    Artifact {
        sha256: hash(&bytes),
        bytes,
        media_type: media_type.into(),
    }
}
fn sync_dir(dir: &Dir) -> Result<(), ToolError> {
    // Dir may hold an O_PATH descriptor, which cannot be fsync'ed.
    // Reopen dot through the same capability, not an ambient path.
    dir.open(".")
        .map_err(io_error)?
        .sync_all()
        .map_err(io_error)
}
struct PrivateTemp<'a> {
    dir: &'a Dir,
    name: OsString,
    id: Identity,
    file: File,
    active: bool,
}
impl PrivateTemp<'_> {
    fn cleanup(&mut self) -> Result<(), ToolError> {
        if self.active {
            let m = self.dir.symlink_metadata(&self.name).map_err(io_error)?;
            if identity(&m) != self.id {
                return Err(err("temporary_identity_changed"));
            }
            self.dir.remove_file(&self.name).map_err(io_error)?;
            self.active = false;
        }
        Ok(())
    }
}
impl Drop for PrivateTemp<'_> {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

// Keep the leader unreaped until all group signalling is complete. WNOWAIT
// observes termination without making its PID available for reuse. Do NOT
// replace this with Child::try_wait followed by killpg on its remembered PID.
