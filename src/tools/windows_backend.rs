//! Windows tool backend: workspace-confined file operations and Win32 Job Object
//! supervised command execution.
//!
//! Security model (aligned with native Windows developer workflows):
//! - File tools enforce canonical workspace confinement, reject symlinks/NTFS
//!   reparse points (junctions), block sensitive names (`.git`, `.env`, `.ssh`,
//!   keys, etc.) and harness/credential protected paths, and serialize writers.
//! - Commands run with registered executors under a Win32 Job Object
//!   (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) and `CREATE_NO_WINDOW`, preserving
//!   minimal Windows baseline env vars alongside operator-allowlisted env vars.
//! - Because Windows has no Bubblewrap OS sandbox, commands are classified as
//!   `host_no_os_sandbox` (`Risk::Manual`) so human approval or explicit
//!   `danger-full-access` governs execution without fighting developer toolchains.

use super::*;
use crate::permission::PermissionMode;
use crate::platform::{
    WINDOWS_BASELINE_ENV_KEYS, WindowsJob, canonicalize_normalized, configure_no_window_tokio,
    inherit_windows_baseline_env_tokio, is_reparse_point, normalize_canonical_path,
    path_within_root, paths_equal, replace_file,
};
use crate::provider_settings::resolve_credential_reference;
use crate::tools::process_observation::{ObservationLease, ScriptObservation};
use pa_plugin_protocol::workspace::BoundedOutput;
use regex::{Regex, RegexBuilder};
use std::collections::{BTreeSet, VecDeque};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::Component;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, SystemTime};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;

const MAX_PROTECTED_PATHS: usize = 8192;
const SEARCH_REGEX_SIZE_LIMIT: usize = 4 * 1024 * 1024;
const SEARCH_REGEX_DFA_SIZE_LIMIT: usize = 2 * 1024 * 1024;
const MAX_WINDOWS_COMMAND_LINE_UTF16: usize = 32_767;
const MAX_WINDOWS_ENVIRONMENT_UTF16: usize = 32_767;

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    readonly: bool,
    modified: Option<SystemTime>,
}

fn file_stamp(meta: &Metadata) -> FileStamp {
    FileStamp {
        size: meta.len(),
        readonly: meta.permissions().readonly(),
        modified: meta.modified().ok(),
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ProtectedPath {
    original: PathBuf,
    registered: PathBuf,
    kind: ProtectionKind,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ProtectionKind {
    File,
    Directory,
    Credential,
    Reservation,
}

impl ProtectedPath {
    fn existing(path: &Path) -> Result<Self, ToolError> {
        let original = normalize_canonical_path(std::path::absolute(path).map_err(io_error)?);
        let registered = canonicalize_normalized(&original).map_err(io_error)?;
        let kind = if registered.metadata().map_err(io_error)?.is_dir() {
            ProtectionKind::Directory
        } else {
            ProtectionKind::File
        };
        Ok(Self {
            original,
            registered,
            kind,
        })
    }

    fn credential(path: &Path) -> Result<Self, ToolError> {
        let original = normalize_canonical_path(std::path::absolute(path).map_err(io_error)?);
        let registered = resolve_credential_reference(&original)
            .map(normalize_canonical_path)
            .map_err(|_| err("credential_reference_unavailable"))?;
        Ok(Self {
            original,
            registered,
            kind: ProtectionKind::Credential,
        })
    }

    fn paths(&self) -> impl Iterator<Item = &Path> {
        [self.original.as_path(), self.registered.as_path()].into_iter()
    }

    fn live(&self) -> Result<Option<PathBuf>, ToolError> {
        let result = match self.kind {
            ProtectionKind::Credential => {
                resolve_credential_reference(&self.original).map(normalize_canonical_path)
            }
            ProtectionKind::Reservation => match resolve_credential_reference(&self.original) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                result => result.map(normalize_canonical_path),
            },
            _ => canonicalize_normalized(&self.original),
        };
        result
            .map(Some)
            .map_err(|_| err("workspace_sandbox_protected_path_unavailable"))
    }
}

fn overlaps(a: &Path, b: &Path) -> bool {
    path_within_root(a, b) || path_within_root(b, a)
}

#[derive(Clone, Default)]
pub(crate) struct CredentialProtection(Arc<BTreeSet<ProtectedPath>>);

struct ProtectionSnapshot(Vec<PathBuf>);

impl ProtectionSnapshot {
    fn contains(&self, path: &Path) -> bool {
        self.0
            .iter()
            .any(|protected| path_within_root(path, protected))
    }
}

#[derive(Default)]
struct Protection {
    entries: BTreeSet<ProtectedPath>,
    live: CredentialProtection,
    uncertain: CredentialProtection,
    generations: Vec<Weak<BTreeSet<ProtectedPath>>>,
}

impl Protection {
    fn snapshot(&self) -> BTreeSet<ProtectedPath> {
        let mut entries = self.entries.clone();
        for generation in self.generations.iter().filter_map(Weak::upgrade) {
            entries.extend(generation.iter().cloned());
        }
        entries
    }

    fn contains(&self, path: &Path) -> bool {
        let contains = |entry: &ProtectedPath| entry.paths().any(|p| path_within_root(path, p));
        self.entries.iter().any(contains)
            || self
                .generations
                .iter()
                .filter_map(Weak::upgrade)
                .any(|generation| generation.iter().any(contains))
    }

    fn extend(&mut self, staged: BTreeSet<ProtectedPath>) -> Result<(), ToolError> {
        let additional = staged.difference(&self.entries).count();
        if additional == 0 {
            return Ok(());
        }
        if self.entries.len() + additional > MAX_PROTECTED_PATHS {
            return Err(err("credential_protection_limit"));
        }
        self.entries.extend(staged);
        Ok(())
    }

    fn escapes_private_directory(&self, path: &ProtectedPath) -> bool {
        self.entries.iter().any(|directory| {
            directory.kind == ProtectionKind::Directory
                && directory
                    .paths()
                    .any(|protected| path_within_root(&path.original, protected))
                && !path_within_root(&path.registered, &directory.registered)
        })
    }

    fn private_child(&self, path: &Path, root: &Path) -> bool {
        self.entries.iter().any(|entry| {
            entry.kind == ProtectionKind::Directory
                && entry.paths().any(|protected| {
                    !paths_equal(path, protected)
                        && path_within_root(path, protected)
                        && !path_within_root(root, protected)
                })
        })
    }
}

type LockMap = BTreeMap<String, Weak<AsyncMutex<()>>>;
static WRITERS: OnceLock<Mutex<LockMap>> = OnceLock::new();

fn target_lock(target: &Target) -> Result<Arc<AsyncMutex<()>>, ToolError> {
    let mut locks = WRITERS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .map_err(|_| err("coordination_unavailable"))?;
    locks.retain(|_, value| value.strong_count() != 0);
    let key = normalize_canonical_path(target.absolute.clone())
        .to_string_lossy()
        .to_lowercase();
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return Ok(lock);
    }
    let lock = Arc::new(AsyncMutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    Ok(lock)
}

fn io_error(error: io::Error) -> ToolError {
    err(match error.kind() {
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::PermissionDenied => "path_or_permission_denied",
        io::ErrorKind::AlreadyExists => "conflict",
        _ => "filesystem_error",
    })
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

fn display_slash(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    if raw.is_empty() { ".".to_owned() } else { raw }
}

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

fn reserved_device_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
            | "CONIN$"
            | "CONOUT$"
    )
}

fn validate_windows_component(text: &str) -> Result<(), ToolError> {
    if text.is_empty()
        || text.ends_with('.')
        || text.ends_with(' ')
        || text.contains(':')
        || text.chars().any(char::is_control)
        || reserved_device_name(text)
    {
        return Err(format_err("invalid_path_component"));
    }
    Ok(())
}

fn check_sensitive(path: &Path) -> Result<(), ToolError> {
    for component in path.components() {
        if let Component::Normal(value) = component {
            let text = value
                .to_str()
                .ok_or_else(|| err("unsupported_path_encoding"))?;
            validate_windows_component(text)?;
            if secret_component(text) {
                return Err(err("sensitive_path_denied"));
            }
        }
    }
    Ok(())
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

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(normalize_canonical_path)
}

fn expand_home_path_impl(raw: &str) -> PathBuf {
    if raw == "~"
        && let Some(home) = user_home_dir()
    {
        return home;
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = user_home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn is_safe_baseline_env_key(name: &str) -> bool {
    // Only inherited-only baseline keys rejected by `safe_environment_name` may
    // skip the cross-workspace absolute-path environment risk check.
    [
        "PATH",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "GOPATH",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "HOMEDRIVE",
        "HOMEPATH",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
        "SystemRoot",
        "WINDIR",
        "SystemDrive",
        "PATHEXT",
    ]
    .iter()
    .any(|allowed| name.eq_ignore_ascii_case(allowed))
}

fn is_non_sensitive_home_path(path: &Path, protection: &Protection) -> bool {
    let Some(home) = user_home_dir() else {
        return false;
    };
    let home_canon = canonicalize_normalized(&home).unwrap_or_else(|_| home.clone());
    if !path.is_absolute()
        || path.components().any(|c| matches!(c, Component::ParentDir))
        || (!path_within_root(path, &home) && !path_within_root(path, &home_canon))
    {
        return false;
    }
    if check_external_file_path(path).is_err() || protection.contains(path) {
        return false;
    }
    let resolved = match canonicalize_normalized(path) {
        Ok(canon) => canon,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut tail = Vec::new();
            let mut cur = path;
            let canon_ancestor = loop {
                if let Ok(canon) = canonicalize_normalized(cur) {
                    break Some(canon);
                }
                // Fail closed if any missing-target component is an existing
                // dangling symlink/reparse point or cannot be inspected cleanly.
                match fs::symlink_metadata(cur) {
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
    if (!path_within_root(&resolved, &home) && !path_within_root(&resolved, &home_canon))
        || check_external_file_path(&resolved).is_err()
        || protection.contains(&resolved)
    {
        return false;
    }
    true
}

fn check_external_file_path(path: &Path) -> Result<(), ToolError> {
    check_sensitive(path)?;
    let lower = normalize_canonical_path(path.to_path_buf())
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    let blocked_windows_prefixes = [
        r"\windows\system32\config",
        r"\windows\ntds",
        r"\windows\repair",
        r"\system volume information",
    ];
    if blocked_windows_prefixes
        .iter()
        .any(|suffix| lower.contains(suffix))
    {
        return Err(err("sensitive_path_denied"));
    }
    if let Some(home) = user_home_dir() {
        let prefix_of = |dir: &Path| {
            let s = normalize_canonical_path(dir.to_path_buf())
                .to_string_lossy()
                .replace('/', "\\")
                .to_ascii_lowercase();
            if s.ends_with('\\') {
                s
            } else {
                format!("{s}\\")
            }
        };
        let home_prefix = prefix_of(&home);
        let home_canon_prefix = canonicalize_normalized(&home).ok().map(|c| prefix_of(&c));
        let rel = lower.strip_prefix(&home_prefix).or_else(|| {
            home_canon_prefix
                .as_deref()
                .and_then(|p| lower.strip_prefix(p))
        });
        if let Some(rel) = rel {
            const SENSITIVE_HOME_REL: &[&str] = &[
                ".ssh",
                ".gnupg",
                ".aws",
                ".azure",
                ".kube",
                ".docker",
                ".gcloud",
                r".config\gcloud",
                r".config\gh",
                r".config\hub",
                ".password-store",
                ".mozilla",
                r".cargo\credentials",
                r".cargo\credentials.toml",
                r".gem\credentials",
                ".bash_history",
                ".zsh_history",
                ".python_history",
                r"appdata\local\google\chrome",
                r"appdata\local\chromium",
                r"appdata\local\microsoft\edge",
                r"appdata\roaming\mozilla\firefox",
                r"appdata\local\bravesoftware",
                r"appdata\roaming\github cli",
                r"appdata\roaming\gcloud",
                r"appdata\roaming\microsoft\credentials",
                r"appdata\local\microsoft\credentials",
                r"appdata\roaming\microsoft\protect",
                r"appdata\roaming\microsoft\vault",
                r"appdata\local\microsoft\vault",
                r"appdata\local\progressive-agent",
                r"appdata\roaming\app.progressiveagent.desktop",
                r"appdata\local\app.progressiveagent.desktop",
                ".progressive-agent",
                ".progressive-agent-server",
                ".progressive_agent",
            ];
            if SENSITIVE_HOME_REL.iter().any(|entry| {
                rel == *entry
                    || rel
                        .strip_prefix(entry)
                        .is_some_and(|rest| rest.starts_with('\\'))
            }) {
                return Err(err("sensitive_path_denied"));
            }
        }
    }
    for ancestor in path.ancestors() {
        if matches!(
            ancestor
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some(
                ".progressive-agent"
                    | ".progressive-agent-server"
                    | ".progressive_agent"
                    | "provider-keys"
            )
        ) || (ancestor.join("instance.lock").is_file()
            && ancestor.join("storage.sqlite3").is_file())
            || (ancestor.join("registry.lock").is_file()
                && ancestor.join("registry.json").is_file())
        {
            return Err(err("harness_path_protected"));
        }
    }
    Ok(())
}

fn hard_link_count(path: &Path) -> Result<u32, ToolError> {
    crate::platform::hard_link_count(path).map_err(io_error)
}

fn check_regular(meta: &Metadata, path: &Path, max: usize) -> Result<(), ToolError> {
    if is_reparse_point(meta) || !meta.is_file() {
        return Err(err("not_regular_file"));
    }
    // Hard-link aliases can hide sensitive names and defeat per-entry CAS.
    if hard_link_count(path)? != 1 {
        return Err(err("hard_link_unsupported"));
    }
    if meta.len() > max as u64 {
        return Err(err("file_too_large"));
    }
    Ok(())
}

fn read_bounded_file(
    file: &mut File,
    max: usize,
    cancel: &CancellationToken,
    not_after: Option<std::time::Instant>,
) -> Result<Vec<u8>, ToolError> {
    let mut bytes = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        check_start(cancel, not_after)?;
        let count = file.read(&mut buf).map_err(io_error)?;
        if count == 0 {
            break;
        }
        if bytes.len().saturating_add(count) > max {
            return Err(err("file_too_large"));
        }
        bytes.extend_from_slice(&buf[..count]);
    }
    Ok(bytes)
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
    for index in 0..pattern.len() {
        for position in 0..=text.len() {
            if !dp[index][position] {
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
        }
    }
    dp[pattern.len()][text.len()]
}

impl GlobPattern {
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
        let normalized = path.to_string_lossy().replace('\\', "/");
        let parts: Vec<&str> = normalized
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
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

enum SearchMatcher {
    Literal(String),
    Regex(Regex),
}

impl SearchMatcher {
    fn new(query: &str, case_mode: CaseMode, mode: SearchMode) -> Result<Self, ToolError> {
        if mode == SearchMode::Literal && case_mode == CaseMode::Sensitive {
            return Ok(Self::Literal(query.to_owned()));
        }
        let pattern = if mode == SearchMode::Literal {
            regex::escape(query)
        } else {
            query.to_owned()
        };
        let regex = RegexBuilder::new(&pattern)
            .case_insensitive(case_mode == CaseMode::Insensitive)
            .size_limit(SEARCH_REGEX_SIZE_LIMIT)
            .dfa_size_limit(SEARCH_REGEX_DFA_SIZE_LIMIT)
            .build()
            .map_err(|error| match error {
                regex::Error::CompiledTooBig(_) => format_err("regex_too_complex"),
                _ => format_err("invalid_regex"),
            })?;
        Ok(Self::Regex(regex))
    }

    fn find(&self, line: &str) -> Option<(usize, usize)> {
        match self {
            Self::Literal(query) => line.find(query).map(|start| (start, query.len())),
            Self::Regex(regex) => regex.find(line).map(|m| (m.start(), m.end() - m.start())),
        }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WalkKind {
    File,
    Directory,
}

#[derive(Clone, Debug)]
struct WalkedEntry {
    relative: PathBuf,
    display: PathBuf,
    absolute: PathBuf,
    kind: WalkKind,
    size: u64,
    stamp: FileStamp,
}

#[derive(Clone)]
struct ContextLine {
    line: usize,
    text: String,
    truncated: bool,
}

#[derive(Clone, Copy)]
struct SearchRule<'a> {
    matcher: &'a SearchMatcher,
    context: usize,
}

struct PendingMatch {
    value: Value,
    remaining_after: usize,
}

struct SearchAccumulator {
    offset: usize,
    limit: usize,
    seen_matches: usize,
    page: Vec<PendingMatch>,
    has_more: bool,
    truncated: bool,
    stop: bool,
}

impl SearchAccumulator {
    fn new(offset: usize, limit: usize) -> Self {
        Self {
            offset,
            limit,
            seen_matches: 0,
            page: Vec::new(),
            has_more: false,
            truncated: false,
            stop: false,
        }
    }

    fn flush_after(&mut self, line: usize, text: &str, truncated: bool) {
        for pending in &mut self.page {
            if pending.remaining_after == 0 {
                continue;
            }
            if let Some(after) = pending.value["after"].as_array_mut() {
                after.push(json!({"line": line, "text": text, "text_truncated": truncated}));
            }
            pending.remaining_after -= 1;
        }
    }

    fn process_line(
        &mut self,
        line_number: usize,
        line: &str,
        line_start: usize,
        rule: SearchRule<'_>,
        before: &VecDeque<ContextLine>,
        path: &Path,
    ) {
        let (line_text, line_truncated) = clipped(line, MAX_SEARCH_LINE_BYTES);
        self.flush_after(line_number, &line_text, line_truncated);
        if let Some((position, length)) = rule.matcher.find(line) {
            self.seen_matches += 1;
            if self.seen_matches > self.offset
                && self.seen_matches <= self.offset.saturating_add(self.limit)
            {
                let before_values: Vec<Value> = before
                    .iter()
                    .map(|context| {
                        json!({"line": context.line, "text": context.text,
                            "text_truncated": context.truncated})
                    })
                    .collect();
                let value = json!({
                    "path": display_slash(path),
                    "line": line_number,
                    "byte_offset": line_start + position,
                    "byte_length": length,
                    "text": line_text,
                    "text_truncated": line_truncated,
                    "before": before_values,
                    "after": [],
                });
                self.page.push(PendingMatch {
                    value,
                    remaining_after: rule.context,
                });
            } else if self.seen_matches > self.offset.saturating_add(self.limit) {
                self.has_more = true;
                self.stop = true;
            }
        }
        if self.seen_matches >= MAX_SEARCH_MATCHES {
            self.truncated = true;
            self.stop = true;
        }
    }

    fn page_complete(&self) -> bool {
        self.stop && self.page.iter().all(|pending| pending.remaining_after == 0)
    }

    fn finish_file(&mut self) {
        for pending in &mut self.page {
            pending.remaining_after = 0;
        }
    }
}

fn count_search_matches(
    text: &str,
    matcher: &SearchMatcher,
    limit: usize,
    cancel: &CancellationToken,
    not_after: Option<std::time::Instant>,
) -> Result<(usize, bool), ToolError> {
    let mut count = 0usize;
    let mut line_start = 0usize;
    let mut checked = 0usize;
    while line_start < text.len() {
        if checked.is_multiple_of(256) {
            check_start(cancel, not_after)?;
        }
        checked += 1;
        let line_end = text[line_start..]
            .find('\n')
            .map(|relative| line_start + relative)
            .unwrap_or(text.len());
        let raw = &text[line_start..line_end];
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if matcher.find(line).is_some() {
            count += 1;
            if count >= limit {
                return Ok((count, true));
            }
        }
        line_start = line_end.saturating_add(1);
    }
    Ok((count, false))
}

fn search_text(
    text: &str,
    display: &Path,
    matcher: &SearchMatcher,
    context: usize,
    accumulator: &mut SearchAccumulator,
    cancel: &CancellationToken,
    not_after: Option<std::time::Instant>,
) -> Result<(), ToolError> {
    let mut before: VecDeque<ContextLine> = VecDeque::new();
    let mut line_number = 1usize;
    let mut line_start = 0usize;
    let mut checked = 0usize;
    while line_start < text.len() {
        if checked.is_multiple_of(256) {
            check_start(cancel, not_after)?;
        }
        checked += 1;
        let line_end = text[line_start..]
            .find('\n')
            .map(|relative| line_start + relative)
            .unwrap_or(text.len());
        let raw = &text[line_start..line_end];
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        accumulator.process_line(
            line_number,
            line,
            line_start,
            SearchRule { matcher, context },
            &before,
            display,
        );
        if accumulator.page_complete() {
            return Ok(());
        }
        if context > 0 {
            let (context_text, context_truncated) = clipped(line, MAX_SEARCH_LINE_BYTES);
            before.push_back(ContextLine {
                line: line_number,
                text: context_text,
                truncated: context_truncated,
            });
            while before.len() > context {
                before.pop_front();
            }
        }
        if line_end == text.len() {
            break;
        }
        line_start = line_end + 1;
        line_number += 1;
    }
    Ok(())
}

fn combined_path(base: &Path, relative: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in base.components().chain(relative.components()) {
        if let Component::Normal(part) = component {
            result.push(part);
        }
    }
    if result.as_os_str().is_empty() {
        result.push(".");
    }
    result
}

fn skip_walk_name(name: &str) -> bool {
    name.starts_with('.') || name.encode_utf16().count() > 255 || secret_component(name)
}

fn skip_walk_metadata(meta: &Metadata) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM};
    (meta.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM)) != 0
}

fn read_dir_optional(path: &Path) -> Result<Option<fs::ReadDir>, ToolError> {
    match fs::read_dir(path) {
        Ok(read) => Ok(Some(read)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(io_error(error)),
    }
}

#[derive(Clone)]
struct Target {
    requested: PathBuf,
    resolved: PathBuf,
    absolute: PathBuf,
    parent: PathBuf,
    parent_abs: PathBuf,
    entry: Option<FileStamp>,
}

#[derive(Clone)]
struct DirectoryTarget {
    requested: String,
    resolved: PathBuf,
    absolute: PathBuf,
}

struct Script {
    scratch: Option<Arc<Scratch>>,
    continue_on_error: bool,
    spec: ExecutorSpec,
    args: Vec<String>,
    program_path: PathBuf,
    program_stamp: FileStamp,
    cwd: DirectoryTarget,
    timeout_ms: u64,
    env: BTreeMap<String, String>,
    risk_reasons: Vec<String>,
}

impl Script {
    fn execution_boundary(&self) -> &'static str {
        "host_no_os_sandbox"
    }
}

enum SearchTarget {
    Directory(DirectoryTarget),
    File(Target),
}

enum Plan {
    GetSystemTime,
    GitDiff(git_diff::DiffQuery),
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
    },
    Help {
        names: Option<Vec<String>>,
    },
}

struct Inner {
    selected_read_file: Option<PathBuf>,
    read_only_external_dir: bool,
    excluded_external_roots: Vec<PathBuf>,
    note_file: Option<NoteFile>,
    root_path: PathBuf,
    root_alias: PathBuf,
    protection: Arc<RwLock<Protection>>,
    settings: ToolSettings,
    executor_sources: BTreeMap<String, &'static str>,
    host_id: Uuid,
}

pub struct ToolHost {
    inner: Arc<Inner>,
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
    _credential_protection: CredentialProtection,
}

impl fmt::Debug for PreparedTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedTool")
            .field("call_id", &self.call_id)
            .field("risk", &self.risk)
            .finish_non_exhaustive()
    }
}

impl PreparedTool {
    pub(crate) fn bind_scratch(&mut self, scratch: Arc<Scratch>) {
        if let Plan::Command {
            scripts,
            mode: Some(PermissionMode::WorkspaceWrite | PermissionMode::DangerFullAccess),
            ..
        } = &mut self.plan
        {
            for script in scripts {
                script.scratch = Some(scratch.clone());
            }
        }
    }

    pub(crate) fn allows_full_access_host_command(&self) -> bool {
        let Plan::Command {
            scripts,
            mode: Some(PermissionMode::DangerFullAccess),
            ..
        } = &self.plan
        else {
            return false;
        };
        if scripts.is_empty() {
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
        self.allows_full_access_host_command()
            .then_some(CommandAuthority::FullAccess)
    }

    pub(crate) fn confined_builtin_mutation_reason(&self) -> Option<&'static str> {
        match self.plan {
            Plan::Write { .. } | Plan::Edit { .. } => Some("confined_workspace_text_mutation"),
            _ => None,
        }
    }
}

fn plan_policy(plan: &Plan) -> (Risk, Vec<String>) {
    match plan {
        Plan::GetSystemTime => (Risk::Allow, vec!["host_clock_read_only".into()]),
        Plan::Command { scripts, mode, .. } => {
            let mut reasons: Vec<String> = scripts
                .iter()
                .flat_map(|script| script.risk_reasons.iter().cloned())
                .collect();
            reasons.push("command_without_os_sandbox".into());
            if *mode == Some(PermissionMode::ReadOnly) {
                reasons.push("read_only_workspace_write_requires_approval".into());
            }
            reasons.sort();
            reasons.dedup();
            (Risk::Manual, reasons)
        }
        Plan::Write { .. } | Plan::Edit { .. } => (Risk::Ask, vec!["workspace_mutation".into()]),
        _ => (Risk::Allow, vec!["workspace_read_only".into()]),
    }
}

fn directory_binding(target: &DirectoryTarget) -> Value {
    json!({
        "requested": target.requested,
        "resolved": display_slash(&target.resolved),
        "absolute": target.absolute,
    })
}

fn target_binding(target: &Target) -> Value {
    json!({
        "requested": display_slash(&target.requested),
        "resolved": display_slash(&target.resolved),
        "absolute": target.absolute,
        "entry": target.entry.as_ref().map(|stamp| json!({
            "size": stamp.size,
            "readonly": stamp.readonly,
        })),
    })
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
        } => json!({
            "timeout_ms": timeout_ms,
            "permission_mode": mode,
            "scripts": scripts.iter().map(|script| {
                let mut binding = json!({
                    "spec": script.spec,
                    "program_path": script.program_path,
                    "args": script.args,
                    "cwd": directory_binding(&script.cwd),
                    "timeout_ms": script.timeout_ms,
                    "env": script.env,
                    "risk_reasons": script.risk_reasons,
                    "workspace_sandbox": false,
                    "execution_boundary": script.execution_boundary(),
                });
                if script.continue_on_error { binding["continue_on_error"] = json!(true); }
                binding
            }).collect::<Vec<_>>(),
        }),
        Plan::GetSystemTime | Plan::GitDiff(_) | Plan::Help { .. } => json!({}),
    }
}

fn instruction_scopes(plan: &Plan) -> Vec<InstructionScope> {
    let mut scopes = BTreeSet::new();
    let directory = |kind, path: &Path| InstructionScope {
        kind,
        dir: display_slash(path),
    };
    match plan {
        Plan::GitDiff(query) => return git_diff::scopes(query),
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

fn seal(prepared: &PreparedTool) -> String {
    hash(
        &serde_json::to_vec(&json!({
            "host": prepared.host_id,
            "id": prepared.call_id,
            "name": prepared.name,
            "arguments": prepared.arguments,
            "instruction_scopes": &prepared.instruction_scopes,
            "risk": prepared.risk,
            "risk_reasons": prepared.risk_reasons,
            "derived_policy": plan_policy(&prepared.plan),
            "plan": plan_binding(&prepared.plan),
            "summary": prepared.summary,
        }))
        .expect("JSON Value is serializable"),
    )
}

fn windows_quoted_arg_utf16_len(units: &[u16], force_quote: bool) -> usize {
    let quote = force_quote
        || units.is_empty()
        || units.iter().any(|&u| u == b' ' as u16 || u == b'\t' as u16);
    let mut len: usize = if quote { 2 } else { 0 };
    let mut backslashes = 0usize;
    for &unit in units {
        if unit == b'\\' as u16 {
            backslashes = backslashes.saturating_add(1);
            len = len.saturating_add(1);
        } else if unit == b'"' as u16 {
            // Each preceding backslash is doubled, plus 1 backslash before `"`.
            len = len.saturating_add(backslashes).saturating_add(2);
            backslashes = 0;
        } else {
            backslashes = 0;
            len = len.saturating_add(1);
        }
    }
    if quote {
        len = len.saturating_add(backslashes);
    }
    len
}

fn windows_command_line_utf16_len(program: &Path, args: &[String]) -> usize {
    let program_units: Vec<u16> = program.as_os_str().encode_wide().collect();
    let mut total = windows_quoted_arg_utf16_len(&program_units, true);
    for arg in args {
        let units: Vec<u16> = arg.encode_utf16().collect();
        total = total
            .saturating_add(1)
            .saturating_add(windows_quoted_arg_utf16_len(&units, false));
    }
    total.saturating_add(1)
}

fn windows_environment_entry_utf16(name: &str, value_units: usize) -> usize {
    name.encode_utf16()
        .count()
        .saturating_add(1)
        .saturating_add(value_units)
        .saturating_add(1)
}

fn windows_environment_block_utf16_len(
    frozen: &BTreeMap<String, String>,
    lookup: &impl Fn(&str) -> Result<Option<String>, ToolError>,
) -> Result<usize, ToolError> {
    let explicit = frozen
        .iter()
        .map(|(name, value)| windows_environment_entry_utf16(name, value.encode_utf16().count()))
        .fold(0usize, usize::saturating_add);
    let mut baseline = 0usize;
    for key in WINDOWS_BASELINE_ENV_KEYS {
        if frozen
            .keys()
            .any(|existing| existing.eq_ignore_ascii_case(key))
        {
            continue;
        }
        if let Some(value) = lookup(key)? {
            baseline = baseline.saturating_add(windows_environment_entry_utf16(
                key,
                value.encode_utf16().count(),
            ));
        }
    }
    Ok(explicit.saturating_add(baseline).saturating_add(1))
}

fn freeze_environment(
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
        || windows_environment_block_utf16_len(&frozen, &lookup)? > MAX_WINDOWS_ENVIRONMENT_UTF16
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
        .filter(|spec| paths_equal(&spec.program, Path::new(name)));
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
    if path_within_root(program, root) {
        reasons.push("command_workspace_program".into());
    }
    if env.iter().any(|(name, value)| {
        value.contains("://")
            || value.contains("$(")
            || value.contains('`')
            || (!name.eq_ignore_ascii_case("PATH")
                && Path::new(value)
                    .components()
                    .any(|c| matches!(c, Component::ParentDir)))
            || (!is_safe_baseline_env_key(name) && is_cross_workspace_windows_token(value, root))
    }) {
        reasons.push("command_environment_risk".into());
    }
    reasons
}

fn is_cross_workspace_windows_token(raw: &str, root: &Path) -> bool {
    let p = Path::new(raw);
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return true;
    }
    if raw.starts_with('\\') {
        return !path_within_root(p, root);
    }
    if p.is_absolute() || p.components().any(|c| matches!(c, Component::Prefix(_))) {
        return !path_within_root(p, root);
    }
    false
}

fn normalize_windows_cmd_name(token: &str) -> String {
    let base = token
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(token)
        .to_ascii_lowercase();
    for suffix in [".exe", ".cmd", ".bat", ".com", ".ps1"] {
        if let Some(stem) = base.strip_suffix(suffix) {
            return stem.to_owned();
        }
    }
    base
}

fn is_powershell_encoded_flag(word: &str) -> bool {
    let Some(flag) = word.strip_prefix('-').or_else(|| word.strip_prefix('/')) else {
        return false;
    };
    flag == "e" || flag == "ec" || (flag.len() >= 2 && "encodedcommand".starts_with(flag))
}

fn is_powershell_body_switch(word: &str) -> bool {
    let Some(flag) = word.strip_prefix('-').or_else(|| word.strip_prefix('/')) else {
        return false;
    };
    flag == "c"
        || flag == "f"
        || (flag.len() >= 2 && ("command".starts_with(flag) || "file".starts_with(flag)))
}

fn is_powershell_value_option(word: &str) -> bool {
    let Some(flag) = word.strip_prefix('-').or_else(|| word.strip_prefix('/')) else {
        return false;
    };
    matches!(
        flag,
        "ep" | "w" | "if" | "of" | "wd" | "v" | "psconsolefile" | "settingsfile"
    ) || (flag.len() >= 2
        && [
            "executionpolicy",
            "windowstyle",
            "inputformat",
            "outputformat",
            "workingdirectory",
            "configurationname",
            "version",
        ]
        .iter()
        .any(|opt| opt.starts_with(flag)))
}

fn has_powershell_encoded_command(base: &str, args: &[String], words: &[&str]) -> bool {
    if matches!(base, "powershell" | "pwsh") {
        let mut skip_value = false;
        for arg in args {
            if skip_value {
                skip_value = false;
                continue;
            }
            let lower = arg.to_ascii_lowercase();
            if is_powershell_encoded_flag(&lower) {
                return true;
            }
            if is_powershell_body_switch(&lower) {
                break;
            }
            if is_powershell_value_option(&lower) {
                skip_value = true;
                continue;
            }
            if !lower.starts_with('-') && !lower.starts_with('/') {
                break;
            }
        }
        return false;
    }
    let mut idx = 0;
    while idx < words.len() {
        if matches!(
            normalize_windows_cmd_name(words[idx]).as_str(),
            "powershell" | "pwsh"
        ) {
            let mut j = idx + 1;
            let mut skip_value = false;
            while j < words.len() {
                let w = words[j];
                if skip_value {
                    skip_value = false;
                    j += 1;
                    continue;
                }
                if is_powershell_encoded_flag(w) {
                    return true;
                }
                if is_powershell_body_switch(w) {
                    break;
                }
                if is_powershell_value_option(w) {
                    skip_value = true;
                    j += 1;
                    continue;
                }
                if !w.starts_with('-') && !w.starts_with('/') {
                    break;
                }
                j += 1;
            }
        }
        idx += 1;
    }
    false
}

fn is_windows_format_disk_command(base: &str, words: &[&str]) -> bool {
    if base == "format" {
        return true;
    }
    for (i, w) in words.iter().enumerate() {
        let leaf = w.rsplit(['\\', '/']).next().unwrap_or(w);
        if leaf == "format.com" {
            return true;
        }
        if leaf == "format"
            && words.get(i + 1).is_some_and(|next| {
                let b = next.as_bytes();
                b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
            })
        {
            return true;
        }
    }
    false
}

// Heuristic only: never execute/read scripts or rewrite argv to classify them.
// Mirrors Linux `command_risks` so `danger-full-access` waives only ordinary
// local host commands and keeps human approval for destructive, credential,
// protected, cross-workspace, privilege, network, or obfuscated commands.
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
    let base_raw = program.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let base = normalize_windows_cmd_name(base_raw);
    let raw = args.join(" ");
    let path_words: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .chain(raw.split(|c: char| c.is_whitespace() || "\"'();|&=,<>[]{}".contains(c)))
        .filter(|s| !s.is_empty())
        .collect();
    let text = raw.to_ascii_lowercase();
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || "\"'();|&=,<>[]{}".contains(c))
        .filter(|s| !s.is_empty())
        .collect();
    let named = |names: &[&str]| {
        names.contains(&base.as_str())
            || words
                .iter()
                .any(|w| names.contains(&normalize_windows_cmd_name(w).as_str()))
    };

    if matches!(
        base.as_str(),
        "cmd"
            | "powershell"
            | "pwsh"
            | "bash"
            | "sh"
            | "python"
            | "python3"
            | "node"
            | "nodejs"
            | "ruby"
            | "perl"
            | "lua"
            | "php"
    ) {
        add("command_opaque_interpreter");
    }

    if named(&[
        "del",
        "erase",
        "rd",
        "rmdir",
        "rm",
        "unlink",
        "shred",
        "remove-item",
        "ri",
        "clear-content",
        "clc",
        "diskpart",
        "cipher",
    ]) || is_windows_format_disk_command(&base, &words)
        || [
            ".unlink",
            ".rmtree",
            ".remove(",
            ".rmdir",
            ".rm(",
            ".rmsync",
            "remove_dir",
            "--delete",
            "git clean",
            "git reset",
            "git restore",
            "git checkout --",
            "git prune",
        ]
        .iter()
        .any(|v| text.contains(v))
    {
        add("command_deletion");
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
        "icacls",
        "cacls",
        "takeown",
        "reg",
        "regedit",
        "runas",
        "net",
        "net1",
        "sc",
        "schtasks",
        "bcdedit",
        "netsh",
        "set-executionpolicy",
        "set-acl",
        "sudo",
        "chmod",
        "chown",
    ]) || text.contains(".chmod")
        || text.contains(".chown")
    {
        add("command_privilege_or_permissions");
    }

    if named(&[
        "curl",
        "wget",
        "ssh",
        "scp",
        "sftp",
        "rsync",
        "nc",
        "ncat",
        "netcat",
        "telnet",
        "ftp",
        "ping",
        "invoke-webrequest",
        "iwr",
        "invoke-restmethod",
        "irm",
        "start-bitstransfer",
        "bitsadmin",
        "certutil",
    ]) || text.contains("://")
        || text.contains("www.")
        || ["http:", "https:", "ftp:", "file:", "data:", "mailto:"]
            .iter()
            .any(|v| text.contains(v))
        || [
            "git push",
            "git pull",
            "git fetch",
            "git clone",
            "npm publish",
            "cargo publish",
            "downloadstring",
            "downloadfile",
            "net.webclient",
            "requests.",
            "urllib",
            "fetch(",
        ]
        .iter()
        .any(|v| text.contains(v))
        || path_words.iter().any(|w| {
            (w.starts_with(r"\\") && !w.starts_with(r"\\?\"))
                || w.strip_prefix("//").is_some_and(|rest| {
                    !rest.is_empty() && !rest.starts_with('/') && rest.contains('/')
                })
        })
    {
        add("command_network_or_url");
    }

    if path_words.iter().any(|w| {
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
        "cmdkey",
        "vaultcmd",
        "convertfrom-securestring",
    ]
    .iter()
    .any(|v| text.contains(v))
    {
        add("command_credentials");
    }

    // Protected paths can contain shell delimiters, e.g. braces in AppContainer
    // directories. Keep path candidates within their original arguments.
    let intact = args.iter().flat_map(|arg| {
        arg.split_whitespace()
            .chain(arg.split('"').skip(1).step_by(2))
            .chain(arg.split('\'').skip(1).step_by(2))
    });
    if path_words.iter().copied().chain(intact).any(|word| {
        let p = Path::new(word);
        let candidate = if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(&cwd.resolved).join(p)
        };
        protection.contains(&candidate)
            || p.components().any(|c| {
                matches!(
                    c,
                    Component::Normal(v)
                        if v.to_str().is_some_and(|name| {
                            name.eq_ignore_ascii_case(".progressive-agent")
                                || name.eq_ignore_ascii_case(".progressive-agent-server")
                                || name.eq_ignore_ascii_case(".progressive_agent")
                                || name.eq_ignore_ascii_case("provider-keys")
                        })
                )
            })
    }) {
        add("command_protected_target");
    }

    if path_words.iter().any(|w| {
        is_cross_workspace_windows_token(w, root)
            && !is_non_sensitive_home_path(Path::new(w), protection)
    }) {
        add("command_cross_workspace");
    }

    if named(&[
        "iex",
        "invoke-expression",
        "start-process",
        "saps",
        "mshta",
        "rundll32",
        "regsvr32",
        "wscript",
        "cscript",
        "eval",
        "exec",
        "xargs",
    ]) || has_powershell_encoded_command(&base, args, &words)
        || [
            "frombase64string",
            "base64",
            "eval(",
            "exec(",
            "os.system",
            "subprocess",
            "child_process",
        ]
        .iter()
        .any(|v| text.contains(v))
    {
        add("command_indirect_execution");
    }

    reasons.sort();
    reasons.dedup();
    reasons
}

fn command_summary(name: &str, scripts: &[Script], mode: Option<PermissionMode>) -> String {
    let action = if name == "job.start" {
        "Start background job with"
    } else {
        "Execute"
    };
    let boundaries = scripts
        .iter()
        .map(Script::execution_boundary)
        .collect::<Vec<_>>()
        .join(", ");
    let mut summary = format!(
        "{action} {} registered command(s); 0 OS-isolated; execution boundary in script order: {boundaries}. Host commands run with the Windows user account's permissions inside a Job Object (no OS sandbox)",
        scripts.len()
    );
    if mode == Some(PermissionMode::DangerFullAccess) {
        summary.push_str(" under danger-full-access");
    } else {
        summary.push_str(" and require human approval");
    }
    if scripts.len() > 1 && scripts.iter().any(|s| s.continue_on_error) {
        summary.push_str(". Marked scripts can continue after nonzero exit");
    }
    summary
}

fn strip_workspace_prefix(path: &Path, root: &Path) -> Option<PathBuf> {
    if !path_within_root(path, root) {
        return None;
    }
    let p_norm = normalize_canonical_path(path.to_path_buf());
    let r_norm = normalize_canonical_path(root.to_path_buf());
    let r_len = r_norm.components().count();
    let mut rel = PathBuf::new();
    for component in p_norm.components().skip(r_len) {
        match component {
            Component::Normal(part) => rel.push(part),
            Component::ParentDir => rel.push(".."),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(rel)
}

impl Inner {
    fn protection(&self) -> Result<std::sync::RwLockReadGuard<'_, Protection>, ToolError> {
        self.protection
            .read()
            .map_err(|_| err("coordination_unavailable"))
    }

    fn snapshot_live_protection(&self) -> Result<ProtectionSnapshot, ToolError> {
        let registered = self.protection()?.snapshot();
        let mut paths = Vec::new();
        let mut references = BTreeMap::new();
        for entry in &registered {
            paths.extend(entry.paths().map(Path::to_path_buf));
            match entry.kind {
                ProtectionKind::Credential => {
                    references.insert(&entry.original, entry);
                }
                ProtectionKind::Reservation => {
                    references.entry(&entry.original).or_insert(entry);
                }
                _ => {}
            }
        }
        for entry in references.into_values() {
            if let Some(live) = entry.live()? {
                paths.push(live);
            }
        }
        Ok(ProtectionSnapshot(paths))
    }

    fn is_excluded_external_path(&self, absolute: &Path) -> bool {
        self.read_only_external_dir
            && (check_external_file_path(absolute).is_err()
                || self
                    .excluded_external_roots
                    .iter()
                    .any(|root| path_within_root(absolute, root)))
    }

    fn check_confined_path(&self, absolute: &Path) -> Result<PathBuf, ToolError> {
        if self.selected_read_file.is_some() || self.read_only_external_dir {
            check_external_file_path(absolute)?;
            if self.read_only_external_dir
                && self
                    .excluded_external_roots
                    .iter()
                    .any(|root| path_within_root(absolute, root))
            {
                return Err(err("sensitive_path_denied"));
            }
        }
        if self.protection()?.contains(absolute) {
            return Err(err("harness_path_protected"));
        }
        let relative = strip_workspace_prefix(absolute, &self.root_path)
            .ok_or_else(|| err("outside_workspace"))?;
        if relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(err("outside_workspace"));
        }
        check_sensitive(&relative)?;
        Ok(relative)
    }

    fn verify_no_reparse_chain(
        &self,
        relative: &Path,
        check_leaf: bool,
    ) -> Result<PathBuf, ToolError> {
        let components: Vec<&std::ffi::OsStr> = relative
            .components()
            .filter_map(|component| match component {
                Component::Normal(part) => Some(part),
                _ => None,
            })
            .collect();
        let mut current = self.root_path.clone();
        let last_index = components.len().saturating_sub(1);
        for (index, part) in components.iter().enumerate() {
            current.push(part);
            if !check_leaf && index == last_index {
                continue;
            }
            let meta = fs::symlink_metadata(&current).map_err(io_error)?;
            if is_reparse_point(&meta) {
                return Err(err("outside_workspace"));
            }
        }
        Ok(current)
    }

    fn relative(&self, value: &str) -> Result<PathBuf, ToolError> {
        if value.is_empty() || value.len() > MAX_PATH || value.contains('\0') {
            return Err(format_err("invalid_path"));
        }
        let path = Path::new(value);
        let rel_owned: PathBuf = if path.is_absolute() {
            strip_workspace_prefix(path, &self.root_path)
                .or_else(|| strip_workspace_prefix(path, &self.root_alias))
                .ok_or_else(|| err("outside_workspace"))?
        } else {
            path.to_path_buf()
        };
        let mut normalized = PathBuf::new();
        for component in rel_owned.components() {
            match component {
                Component::Normal(part) => {
                    let text = part
                        .to_str()
                        .ok_or_else(|| err("unsupported_path_encoding"))?;
                    validate_windows_component(text)?;
                    normalized.push(part);
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    if !normalized.pop() {
                        return Err(err("outside_workspace"));
                    }
                }
                Component::RootDir | Component::Prefix(_) => return Err(err("outside_workspace")),
            }
        }
        if normalized.as_os_str().is_empty() || normalized.file_name().is_none() {
            return Err(format_err("invalid_path"));
        }
        check_sensitive(&normalized)?;
        Ok(normalized)
    }

    fn directory(&self, value: &str) -> Result<DirectoryTarget, ToolError> {
        if value.is_empty() || value.len() > MAX_PATH || value.contains('\0') {
            return Err(format_err("invalid_path"));
        }
        let requested = if value == "."
            || paths_equal(Path::new(value), &self.root_path)
            || paths_equal(Path::new(value), &self.root_alias)
        {
            PathBuf::new()
        } else {
            self.relative(value)?
        };
        let candidate = if requested.as_os_str().is_empty() {
            self.root_path.clone()
        } else {
            self.verify_no_reparse_chain(&requested, true)?
        };
        let canonical = canonicalize_normalized(&candidate).map_err(io_error)?;
        let meta = fs::symlink_metadata(&canonical).map_err(io_error)?;
        if is_reparse_point(&meta) || !meta.is_dir() {
            return Err(err("not_directory"));
        }
        let resolved = self.check_confined_path(&canonical)?;
        let resolved = if resolved.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            resolved
        };
        Ok(DirectoryTarget {
            requested: value.to_owned(),
            resolved,
            absolute: canonical,
        })
    }

    fn verify_directory(&self, target: &DirectoryTarget) -> Result<(), ToolError> {
        let now = self.directory(&target.requested)?;
        if !paths_equal(&now.absolute, &target.absolute) {
            return Err(err("conflict"));
        }
        Ok(())
    }

    fn resolve(&self, requested: PathBuf, create: bool) -> Result<Target, ToolError> {
        let leaf_candidate = self.verify_no_reparse_chain(&requested, !create)?;
        let (absolute, parent_abs, _name, entry) = if create {
            match fs::symlink_metadata(&leaf_candidate) {
                Ok(_) => return Err(err("conflict")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error(error)),
            }
            let parent_rel = requested
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(""));
            let parent_raw = if parent_rel.as_os_str().is_empty() {
                self.root_path.clone()
            } else {
                self.root_path.join(parent_rel)
            };
            let parent_abs = canonicalize_normalized(&parent_raw).map_err(io_error)?;
            let parent_meta = fs::symlink_metadata(&parent_abs).map_err(io_error)?;
            if is_reparse_point(&parent_meta) || !parent_meta.is_dir() {
                return Err(err("not_found"));
            }
            let name = requested
                .file_name()
                .ok_or_else(|| format_err("invalid_path"))?
                .to_os_string();
            let absolute = parent_abs.join(&name);
            (absolute, parent_abs, name, None)
        } else {
            let meta = fs::symlink_metadata(&leaf_candidate).map_err(io_error)?;
            check_regular(&meta, &leaf_candidate, self.settings.max_file_bytes)?;
            let absolute = canonicalize_normalized(&leaf_candidate).map_err(io_error)?;
            if !paths_equal(&absolute, &leaf_candidate) {
                return Err(err("outside_workspace"));
            }
            let parent_abs = absolute
                .parent()
                .ok_or_else(|| err("outside_workspace"))?
                .to_path_buf();
            let name = absolute
                .file_name()
                .ok_or_else(|| err("not_regular_file"))?
                .to_os_string();
            (absolute, parent_abs, name, Some(file_stamp(&meta)))
        };
        let resolved = self.check_confined_path(&absolute)?;
        if self.snapshot_live_protection()?.contains(&absolute) {
            return Err(err("harness_path_protected"));
        }
        let parent = resolved
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_path_buf();
        Ok(Target {
            requested,
            resolved,
            absolute,
            parent,
            parent_abs,
            entry,
        })
    }

    fn verify(&self, target: &Target, create: bool) -> Result<(), ToolError> {
        let now = self.resolve(target.requested.clone(), create)?;
        if !paths_equal(&now.absolute, &target.absolute)
            || !paths_equal(&now.parent_abs, &target.parent_abs)
            || now.entry != target.entry
        {
            return Err(err("conflict"));
        }
        Ok(())
    }

    fn begin_directory_scan(
        &self,
        target: &DirectoryTarget,
        cancel: &CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
    ) -> Result<ProtectionSnapshot, ToolError> {
        check_start(cancel, not_after)?;
        self.verify_directory(target)?;
        check_start(cancel, not_after)?;
        start()?;
        check_start(cancel, not_after)?;
        let protection = self.snapshot_live_protection()?;
        check_start(cancel, not_after)?;
        self.verify_directory(target)?;
        if protection.contains(&target.absolute) {
            return Err(err("harness_path_protected"));
        }
        Ok(protection)
    }

    fn walk_entries_with_excludes(
        &self,
        target: &DirectoryTarget,
        protection: &ProtectionSnapshot,
        exclude_globs: &[GlobPattern],
        cancel: &CancellationToken,
        not_after: Option<std::time::Instant>,
    ) -> Result<(Vec<WalkedEntry>, bool), ToolError> {
        let mut stack = vec![(PathBuf::new(), target.absolute.clone(), 0usize)];
        let mut entries = Vec::new();
        let mut scanned = 0usize;
        let mut truncated = false;
        'walk: while let Some((directory_relative, directory_abs, depth)) = stack.pop() {
            check_start(cancel, not_after)?;
            let mut names = Vec::new();
            let dir_entries = if depth == 0 {
                Some(fs::read_dir(&directory_abs).map_err(io_error)?)
            } else {
                read_dir_optional(&directory_abs)?
            };
            for entry in dir_entries.into_iter().flatten() {
                check_start(cancel, not_after)?;
                if scanned >= MAX_SEARCH_ENTRIES {
                    truncated = true;
                    break;
                }
                scanned += 1;
                let entry = entry.map_err(io_error)?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if skip_walk_name(name) {
                    continue;
                }
                names.push(name.to_owned());
            }
            names.sort();
            for name in names {
                check_start(cancel, not_after)?;
                let relative = directory_relative.join(&name);
                let display = combined_path(&target.resolved, &relative);
                if display.as_os_str().len() > MAX_PATH {
                    truncated = true;
                    continue;
                }
                let absolute = directory_abs.join(&name);
                if protection.contains(&absolute) || self.is_excluded_external_path(&absolute) {
                    continue;
                }
                let metadata = match fs::symlink_metadata(&absolute) {
                    Ok(metadata) => metadata,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(io_error(error)),
                };
                if is_reparse_point(&metadata) || skip_walk_metadata(&metadata) {
                    continue;
                }
                if metadata.is_dir() {
                    if exclude_globs
                        .iter()
                        .any(|pattern| pattern.prunes_dir(&relative))
                    {
                        continue;
                    }
                    if depth >= MAX_SEARCH_DEPTH {
                        truncated = true;
                        continue;
                    }
                    entries.push(WalkedEntry {
                        relative: relative.clone(),
                        display,
                        absolute: absolute.clone(),
                        kind: WalkKind::Directory,
                        size: metadata.len(),
                        stamp: file_stamp(&metadata),
                    });
                    stack.push((relative, absolute, depth + 1));
                } else if metadata.is_file() {
                    if hard_link_count(&absolute).ok() != Some(1) {
                        continue;
                    }
                    entries.push(WalkedEntry {
                        relative,
                        display,
                        absolute,
                        kind: WalkKind::File,
                        size: metadata.len(),
                        stamp: file_stamp(&metadata),
                    });
                }
            }
            if truncated {
                break 'walk;
            }
        }
        self.verify_directory(target)?;
        Ok((entries, truncated))
    }

    fn list_directory(
        &self,
        args: ListArgs,
        target: DirectoryTarget,
        cancel: &CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
    ) -> ToolOutcome {
        let result = (|| {
            let protection = self.begin_directory_scan(&target, cancel, start, not_after)?;
            let mut entries = Vec::new();
            for (index, entry) in fs::read_dir(&target.absolute)
                .map_err(io_error)?
                .enumerate()
            {
                check_start(cancel, not_after)?;
                if args.missing.is_some()
                    && index >= pa_plugin_protocol::workspace::SUGGESTION_SCAN_LIMIT
                {
                    return Err(err("not_found"));
                }
                if index >= MAX_LIST_SCAN {
                    return Err(err("directory_too_large"));
                }
                let entry = entry.map_err(io_error)?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if skip_walk_name(name) {
                    continue;
                }
                let absolute = target.absolute.join(name);
                if protection.contains(&absolute) || self.is_excluded_external_path(&absolute) {
                    continue;
                }
                let metadata = match fs::symlink_metadata(&absolute) {
                    Ok(meta) => meta,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(io_error(error)),
                };
                if is_reparse_point(&metadata) || skip_walk_metadata(&metadata) {
                    continue;
                }
                let kind = if metadata.is_dir() {
                    "directory"
                } else if metadata.is_file() {
                    if hard_link_count(&absolute).ok() != Some(1) {
                        continue;
                    }
                    "file"
                } else {
                    continue;
                };
                entries.push((name.to_owned(), kind, metadata.len()));
            }
            self.verify_directory(&target)?;
            if let Some(name) = &args.missing {
                return Ok(missing_file_result(name, entries));
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let offset = args.offset.unwrap_or(0);
            let limit = args.limit.unwrap_or(100);
            let mut page: Vec<Value> = entries
                .iter()
                .skip(offset)
                .take(limit)
                .map(|(name, kind, size)| json!({"name": name, "type": kind, "size": size}))
                .collect();
            loop {
                let end = offset.saturating_add(page.len());
                let more = end < entries.len();
                let value = json!({
                    "path": display_slash(&target.resolved),
                    "offset": offset,
                    "entries": page,
                    "next_offset": if more { Some(end) } else { None },
                    "has_more": more,
                    "ordering": "name",
                    "hidden_entries": "omitted",
                    "snapshot": false,
                });
                if serde_json::to_vec(&value).expect("JSON").len() <= self.settings.max_output_bytes
                {
                    return Ok(ToolOutcome {
                        status: "completed".into(),
                        effect: "none".into(),
                        result: value,
                        artifacts: vec![],
                    });
                }
                if page.pop().is_none() || page.is_empty() {
                    return Err(err("output_limit"));
                }
            }
        })();
        match result {
            Ok(outcome) => outcome,
            Err(error) => before_start_failure(error),
        }
    }

    fn glob_files(
        &self,
        args: GlobArgs,
        pattern: GlobPattern,
        target: DirectoryTarget,
        cancel: &CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
    ) -> ToolOutcome {
        let result = (|| {
            let protection = self.begin_directory_scan(&target, cancel, start, not_after)?;
            let (walked, mut truncated) =
                self.walk_entries_with_excludes(&target, &protection, &[], cancel, not_after)?;
            let kind = args.kind.unwrap_or(GlobKind::File);
            let mut hits = Vec::new();
            for entry in walked {
                if kind == GlobKind::File && entry.kind != WalkKind::File {
                    continue;
                }
                if kind == GlobKind::Directory && entry.kind != WalkKind::Directory {
                    continue;
                }
                if !pattern.matches(&entry.relative) {
                    continue;
                }
                if hits.len() >= MAX_GLOB_MATCHES {
                    truncated = true;
                    break;
                }
                hits.push(entry);
            }
            hits.sort_by_key(|entry| display_slash(&entry.relative));
            let offset = args.offset.unwrap_or(0);
            let limit = args.limit.unwrap_or(GLOB_DEFAULT_LIMIT);
            let mut page: Vec<Value> = hits
                .iter()
                .skip(offset)
                .take(limit)
                .map(|entry| {
                    json!({
                        "path": display_slash(&entry.display),
                        "kind": match entry.kind {
                            WalkKind::File => "file",
                            WalkKind::Directory => "directory",
                        }
                    })
                })
                .collect();
            loop {
                let end = offset.saturating_add(page.len());
                let has_more = end < hits.len();
                let value = json!({
                    "path": display_slash(&target.resolved),
                    "pattern": args.pattern,
                    "kind": match kind {
                        GlobKind::File => "file",
                        GlobKind::Directory => "directory",
                    },
                    "offset": offset,
                    "limit": limit,
                    "entries": page,
                    "next_offset": if has_more { Some(end) } else { None },
                    "has_more": has_more,
                    "truncated": truncated,
                    "ordering": "path",
                    "snapshot": false,
                });
                if serde_json::to_vec(&value).expect("JSON").len() <= self.settings.max_output_bytes
                {
                    return Ok(ToolOutcome {
                        status: "completed".into(),
                        result: value,
                        effect: "none".into(),
                        artifacts: vec![],
                    });
                }
                if page.pop().is_none() || page.is_empty() {
                    return Err(err("output_limit"));
                }
                truncated = true;
            }
        })();
        match result {
            Ok(outcome) => outcome,
            Err(error) => before_start_failure(error),
        }
    }

    fn read_search_text(
        &self,
        entry: &WalkedEntry,
        cancel: &CancellationToken,
        not_after: Option<std::time::Instant>,
    ) -> Result<Option<String>, ToolError> {
        check_start(cancel, not_after)?;
        let metadata = fs::symlink_metadata(&entry.absolute).map_err(|_| err("conflict"))?;
        if file_stamp(&metadata) != entry.stamp {
            return Err(err("conflict"));
        }
        check_regular(&metadata, &entry.absolute, self.settings.max_file_bytes)?;
        let mut file =
            crate::platform::open_no_follow_read(&entry.absolute).map_err(|_| err("conflict"))?;
        let open_meta = file.metadata().map_err(|_| err("conflict"))?;
        if is_reparse_point(&open_meta)
            || !open_meta.is_file()
            || crate::platform::file_hard_link_count(&file).ok() != Some(1)
        {
            return Err(err("conflict"));
        }
        let bytes = read_bounded_file(&mut file, self.settings.max_file_bytes, cancel, not_after)?;
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            Err(_) => return Ok(None),
        };
        if text.contains('\0') {
            return Ok(None);
        }
        Ok(Some(text.to_owned()))
    }

    #[allow(clippy::too_many_arguments)]
    fn search_files(
        &self,
        args: SearchArgs,
        matcher: SearchMatcher,
        glob: Option<GlobPattern>,
        exclude_globs: Vec<GlobPattern>,
        target: SearchTarget,
        cancel: &CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
    ) -> ToolOutcome {
        let result = (|| {
            let (root, walked, mut truncated) = match target {
                SearchTarget::Directory(dir) => {
                    let protection = self.begin_directory_scan(&dir, cancel, start, not_after)?;
                    let (entries, truncated) = self.walk_entries_with_excludes(
                        &dir,
                        &protection,
                        &exclude_globs,
                        cancel,
                        not_after,
                    )?;
                    (dir.resolved, entries, truncated)
                }
                SearchTarget::File(file) => {
                    check_start(cancel, not_after)?;
                    self.verify(&file, false)?;
                    start()?;
                    check_start(cancel, not_after)?;
                    self.verify(&file, false)?;
                    let stamp = file.entry.ok_or_else(|| err("conflict"))?;
                    let entry = WalkedEntry {
                        relative: PathBuf::from(
                            file.resolved
                                .file_name()
                                .ok_or_else(|| err("invalid_path"))?,
                        ),
                        display: file.resolved.clone(),
                        absolute: file.absolute,
                        kind: WalkKind::File,
                        size: stamp.size,
                        stamp,
                    };
                    (file.resolved, vec![entry], false)
                }
            };
            let mut files = Vec::new();
            for entry in walked {
                if entry.kind != WalkKind::File {
                    continue;
                }
                if let Some(pattern) = &glob
                    && !pattern.matches(&entry.relative)
                {
                    continue;
                }
                if exclude_globs
                    .iter()
                    .any(|pattern| pattern.matches(&entry.relative))
                {
                    continue;
                }
                if files.len() >= MAX_SEARCH_FILES {
                    truncated = true;
                    break;
                }
                if entry.size > self.settings.max_file_bytes as u64 {
                    continue;
                }
                files.push(entry);
            }
            files.sort_by_key(|entry| display_slash(&entry.relative));
            let offset = args.offset.unwrap_or(0);
            let limit = args.limit.unwrap_or(SEARCH_DEFAULT_LIMIT);
            let context = args.context_lines.unwrap_or(SEARCH_DEFAULT_CONTEXT);
            let output = args.output.unwrap_or(SearchOutput::Matches);
            if output != SearchOutput::Matches {
                let mut matched = Vec::new();
                let mut total_matches = 0usize;
                let mut total_bytes = 0usize;
                for entry in files {
                    check_start(cancel, not_after)?;
                    let size = entry.size as usize;
                    if total_bytes.saturating_add(size) > MAX_SEARCH_BYTES {
                        truncated = true;
                        break;
                    }
                    total_bytes = total_bytes.saturating_add(size);
                    let Some(text) = self.read_search_text(&entry, cancel, not_after)? else {
                        continue;
                    };
                    if output == SearchOutput::Files {
                        let (count, _) =
                            count_search_matches(&text, &matcher, 1, cancel, not_after)?;
                        if count > 0 {
                            matched.push((display_slash(&entry.display), 1));
                        }
                        continue;
                    }
                    let remaining = MAX_SEARCH_MATCHES.saturating_sub(total_matches);
                    if remaining == 0 {
                        truncated = true;
                        break;
                    }
                    let (count, capped) =
                        count_search_matches(&text, &matcher, remaining, cancel, not_after)?;
                    if count == 0 {
                        continue;
                    }
                    total_matches += count;
                    matched.push((display_slash(&entry.display), count));
                    if capped {
                        truncated = true;
                        break;
                    }
                }
                let start_idx = offset.min(matched.len());
                let end_idx = start_idx.saturating_add(limit).min(matched.len());
                let mut page: Vec<Value> = matched[start_idx..end_idx]
                    .iter()
                    .map(|(path, count)| {
                        if output == SearchOutput::Files {
                            json!(path)
                        } else {
                            json!({"path": path, "count": count})
                        }
                    })
                    .collect();
                let mut has_more = end_idx < matched.len();
                loop {
                    let mut value = json!({
                        "path": display_slash(&root),
                        "query": args.query,
                        "glob": args.glob,
                        "output": if output == SearchOutput::Files { "files" } else { "count" },
                        "offset": offset,
                        "limit": limit,
                        "files": page,
                        "next_offset": if has_more { Some(offset.saturating_add(page.len())) } else { None },
                        "has_more": has_more,
                        "truncated": truncated,
                        "ordering": "path",
                        "snapshot": false,
                    });
                    if output == SearchOutput::Count {
                        value["total_matches"] = json!(total_matches);
                    }
                    if serde_json::to_vec(&value).expect("JSON").len()
                        <= self.settings.max_output_bytes
                    {
                        return Ok(ToolOutcome {
                            status: "completed".into(),
                            result: value,
                            effect: "none".into(),
                            artifacts: vec![],
                        });
                    }
                    if page.pop().is_none() || page.is_empty() {
                        return Err(err("output_limit"));
                    }
                    truncated = true;
                    has_more = true;
                }
            }
            let mut accumulator = SearchAccumulator::new(offset, limit);
            let mut total_bytes = 0usize;
            for entry in files {
                if accumulator.stop {
                    break;
                }
                check_start(cancel, not_after)?;
                let size = entry.size as usize;
                if total_bytes.saturating_add(size) > MAX_SEARCH_BYTES {
                    truncated = true;
                    break;
                }
                total_bytes = total_bytes.saturating_add(size);
                let Some(text) = self.read_search_text(&entry, cancel, not_after)? else {
                    continue;
                };
                search_text(
                    &text,
                    &entry.display,
                    &matcher,
                    context,
                    &mut accumulator,
                    cancel,
                    not_after,
                )?;
                accumulator.finish_file();
                if accumulator.stop {
                    break;
                }
            }
            truncated |= accumulator.truncated;
            let mut has_more = accumulator.has_more;
            let mut page: Vec<Value> = accumulator
                .page
                .into_iter()
                .map(|pending| pending.value)
                .collect();
            loop {
                let end = offset.saturating_add(page.len());
                let value = json!({
                    "path": display_slash(&root),
                    "query": args.query,
                    "glob": args.glob,
                    "context_lines": context,
                    "offset": offset,
                    "limit": limit,
                    "matches": page,
                    "next_offset": if has_more { Some(end) } else { None },
                    "has_more": has_more,
                    "truncated": truncated,
                    "ordering": "path,line",
                    "snapshot": false,
                });
                if serde_json::to_vec(&value).expect("JSON").len() <= self.settings.max_output_bytes
                {
                    return Ok(ToolOutcome {
                        status: "completed".into(),
                        result: value,
                        effect: "none".into(),
                        artifacts: vec![],
                    });
                }
                if page.pop().is_none() || page.is_empty() {
                    return Err(err("output_limit"));
                }
                truncated = true;
                has_more = true;
            }
        })();
        match result {
            Ok(outcome) => outcome,
            Err(error) => before_start_failure(error),
        }
    }

    fn read_file(
        &self,
        args: ReadArgs,
        target: Target,
        cancel: &CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
    ) -> ToolOutcome {
        let result = (|| {
            self.verify(&target, false)?;
            check_start(cancel, not_after)?;
            start()?;
            self.verify(&target, false)?;
            let mut file =
                crate::platform::open_no_follow_read(&target.absolute).map_err(io_error)?;
            let open_meta = file.metadata().map_err(io_error)?;
            if is_reparse_point(&open_meta) {
                return Err(err("symlink_unsupported"));
            }
            if !open_meta.is_file() {
                return Err(err("not_regular_file"));
            }
            if crate::platform::file_hard_link_count(&file).map_err(io_error)? != 1 {
                return Err(err("hard_link_unsupported"));
            }
            let bytes =
                read_bounded_file(&mut file, self.settings.max_file_bytes, cancel, not_after)?;
            self.verify(&target, false)?;
            args.text_result(&bytes, self.settings.preview_bytes)
        })();
        match result {
            Ok(outcome) => outcome,
            Err(error) if error.code == "cancelled" => cancelled("none"),
            Err(error) => failure(error, "none"),
        }
    }

    fn write_file(
        &self,
        mut args: WriteArgs,
        edits: Option<Vec<Edit>>,
        target: Target,
        cancel: &CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
    ) -> ToolOutcome {
        let mut publication_may_have_effect = false;
        let mut locations = Vec::new();
        let mut edit_preview = String::new();
        let mut failed_edit_number = None;
        let result = (|| {
            self.verify(&target, args.create_new)?;
            check_start(cancel, not_after)?;
            start()?;
            self.verify(&target, args.create_new)?;
            if !args.create_new {
                let mut existing =
                    crate::platform::open_no_follow_read(&target.absolute).map_err(io_error)?;
                let open_meta = existing.metadata().map_err(io_error)?;
                if is_reparse_point(&open_meta) {
                    return Err(err("symlink_unsupported"));
                }
                if !open_meta.is_file() {
                    return Err(err("not_regular_file"));
                }
                if crate::platform::file_hard_link_count(&existing).map_err(io_error)? != 1 {
                    return Err(err("hard_link_unsupported"));
                }
                let old = read_bounded_file(
                    &mut existing,
                    self.settings.max_file_bytes,
                    cancel,
                    not_after,
                )?;
                drop(existing);
                if args.expected_sha256.as_deref() != Some(hash(&old).as_str()) {
                    return Err(err("conflict"));
                }
                if let Some(edits) = &edits {
                    let mut text = String::from_utf8(old).map_err(|_| err("not_utf8"))?;
                    for (ordinal, edit) in edits.iter().enumerate() {
                        check_start(cancel, not_after)?;
                        let offset =
                            crate::tools::local_edit_offset(&text, &edit.old).map_err(|code| {
                                failed_edit_number = Some(ordinal + 1);
                                err(code)
                            })?;
                        let size = text.len() - edit.old.len();
                        if size
                            .checked_add(edit.new.len())
                            .is_none_or(|n| n > self.settings.max_file_bytes)
                        {
                            return Err(err("file_too_large"));
                        }
                        let line = text[..offset].bytes().filter(|b| *b == b'\n').count() + 1;
                        locations.push(json!({
                            "ordinal": ordinal,
                            "offset": offset,
                            "line": line,
                            "removed_bytes": edit.old.len(),
                            "inserted_bytes": edit.new.len(),
                            "coordinate_space": "sequential_intermediate_text",
                        }));
                        let remaining = self
                            .settings
                            .preview_bytes
                            .saturating_sub(edit_preview.len());
                        edit_preview.push_str(preview_text(&edit.new, remaining));
                        text.replace_range(offset..offset + edit.old.len(), &edit.new);
                    }
                    args.content = text;
                }
            }
            let bytes = args.content.as_bytes();
            if bytes.len() > self.settings.max_file_bytes {
                return Err(err("file_too_large"));
            }
            let tmp_name = format!(".progressive-agent-tmp-{}", Uuid::new_v4());
            let tmp_path = target.parent_abs.join(&tmp_name);
            let mut tmp_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
                .map_err(io_error)?;
            let write_stage = (|| -> Result<(), ToolError> {
                tmp_file.write_all(bytes).map_err(io_error)?;
                tmp_file.sync_all().map_err(io_error)?;
                drop(tmp_file);
                check_start(cancel, not_after)?;
                self.verify(&target, args.create_new)?;
                Ok(())
            })();
            if let Err(error) = write_stage {
                let _ = fs::remove_file(&tmp_path);
                return Err(error);
            }
            publication_may_have_effect = true;
            if args.create_new {
                if let Err(error) = fs::hard_link(&tmp_path, &target.absolute) {
                    let _ = fs::remove_file(&tmp_path);
                    if error.kind() == io::ErrorKind::AlreadyExists {
                        publication_may_have_effect = false;
                        return Err(err("conflict"));
                    }
                    // On non-NTFS volumes (FAT32/exFAT/network shares) that lack hard links,
                    // fall back to atomic O_EXCL creation directly on the target path.
                    const ERROR_INVALID_FUNCTION: i32 = 1;
                    if error.kind() == io::ErrorKind::Unsupported
                        || error.raw_os_error() == Some(ERROR_INVALID_FUNCTION)
                    {
                        let mut direct = match OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&target.absolute)
                        {
                            Ok(file) => file,
                            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                                publication_may_have_effect = false;
                                return Err(err("conflict"));
                            }
                            Err(e) => return Err(io_error(e)),
                        };
                        direct.write_all(bytes).map_err(io_error)?;
                        direct.sync_all().map_err(io_error)?;
                    } else {
                        return Err(io_error(error));
                    }
                } else {
                    // Propagate cleanup failure so a lingering nNumberOfLinks == 2 file
                    // does not silently succeed and poison later reads/edits.
                    fs::remove_file(&tmp_path).map_err(io_error)?;
                }
            } else if let Err(error) = replace_file(&tmp_path, &target.absolute) {
                let _ = fs::remove_file(&tmp_path);
                return Err(io_error(error));
            }
            let preview_truncated = edits.as_ref().is_some_and(|edits| {
                edits.iter().map(|edit| edit.new.len()).sum::<usize>() > edit_preview.len()
            });
            let published = json!({
                "sha256": hash(bytes),
                "size": bytes.len(),
                "created": args.create_new,
                "condition_scope": "coordinated_harness_writers",
                "permission_policy": "inherited_ntfs_acl",
                "durability": "file_synced",
                "changes": locations,
                "change_count": edits.as_ref().map_or(0, Vec::len),
                "preview": edit_preview,
                "preview_kind": "replacement_text_only",
                "preview_truncated": preview_truncated,
            });
            Ok(ToolOutcome {
                status: "completed".into(),
                effect: "confirmed".into(),
                artifacts: vec![],
                result: published,
            })
        })();
        match result {
            Ok(outcome) => outcome,
            Err(error) if publication_may_have_effect => failure(error, "unknown"),
            Err(error) if error.code == "cancelled" => cancelled("none"),
            Err(error) => {
                let conflict = error.code == "conflict";
                let mut outcome = failure(error, "none");
                if let Some(number) = failed_edit_number {
                    outcome.result["edit_number"] = json!(number);
                    outcome.result["published"] = json!(false);
                    outcome.result["hint"] = json!(crate::tools::EDIT_MATCH_HINT);
                } else if conflict {
                    outcome.result["hint"] = json!(crate::tools::FILE_CONFLICT_HINT);
                }
                outcome
            }
        }
    }

    fn verify_script(&self, script: &Script) -> Result<(), ToolError> {
        let meta = fs::metadata(&script.spec.program).map_err(|_| err("executor_unavailable"))?;
        let canonical = canonicalize_normalized(&script.spec.program)
            .map_err(|_| err("executor_unavailable"))?;
        if !meta.is_file()
            || !paths_equal(&canonical, &script.program_path)
            || file_stamp(&meta) != script.program_stamp
        {
            return Err(err("executor_changed"));
        }
        self.verify_directory(&script.cwd)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn commands(
        self: Arc<Self>,
        scripts: Vec<Script>,
        timeout_ms: u64,
        cancel: CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
        revoked: Option<Arc<AtomicBool>>,
        background: Option<(OutputFn, Arc<ProcessTracker>)>,
    ) -> ToolOutcome {
        let (mut output, observer) = background.unzip();
        let tool_deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let deadline = not_after
            .map(Instant::from_std)
            .map_or(tool_deadline, |turn_deadline| {
                tool_deadline.min(turn_deadline)
            });
        let mut start = Some(start);
        let mut results = Vec::new();
        let mut artifacts = Vec::new();
        let mut remaining = self.settings.max_output_bytes;
        let total = scripts.len();
        for (ordinal, script) in scripts.into_iter().enumerate() {
            if let Err(error) = check_command_start(&cancel, deadline, revoked.as_deref()) {
                return command_not_started(error, results, artifacts, ordinal, total);
            }
            let item_deadline =
                deadline.min(Instant::now() + Duration::from_millis(script.timeout_ms));
            let outcome = run_windows_process(
                &self,
                &script,
                &cancel,
                item_deadline,
                &mut remaining,
                revoked.as_deref(),
                start.take(),
                &mut output,
                observer
                    .as_ref()
                    .and_then(|tracker| tracker.script(ordinal)),
            )
            .await;
            let process = match outcome {
                Ok(process) => process,
                Err(ProcessFailure::BeforeSpawn(error)) => {
                    return command_not_started(error, results, artifacts, ordinal, total);
                }
                Err(ProcessFailure::AfterSpawn(error)) => {
                    results.push(json!({"ordinal": ordinal, "code": error.code, "reaped": null}));
                    return ToolOutcome {
                        status: "unknown".into(),
                        effect: "unknown".into(),
                        artifacts,
                        result: json!({
                            "code": error.code,
                            "format_error": false,
                            "business_success": false,
                            "scripts": results,
                            "not_started": not_started_rows(ordinal + 1, total, error.code),
                            "output_complete": false,
                        }),
                    };
                }
            };
            let complete = process.code.is_none();
            let (stdout, stdout_truncated) = command_stream_result(
                process.stdout,
                self.settings.preview_bytes,
                complete,
                &mut artifacts,
            );
            let (stderr, stderr_truncated) = command_stream_result(
                process.stderr,
                self.settings.preview_bytes,
                complete,
                &mut artifacts,
            );
            results.push(json!({
                "ordinal": ordinal,
                "exit_code": process.exit_code,
                "business_success": process.business_success && complete,
                "execution_boundary": script.execution_boundary(),
                "batch_timeout_ms": timeout_ms,
                "timeout_ms": script.timeout_ms.min(timeout_ms),
                "timed_out": process.code == Some("timeout"),
                "cancelled": process.code == Some("cancelled"),
                "stdout_truncated": stdout_truncated,
                "stderr_truncated": stderr_truncated,
                "stdout": stdout,
                "stderr": stderr,
                "reaped": process.reaped,
                "code": process.code,
            }));
            if let Some(code) = process.code {
                return ToolOutcome {
                    status: if code == "cancelled" && process.reaped {
                        "cancelled"
                    } else {
                        "unknown"
                    }
                    .into(),
                    effect: "unknown".into(),
                    artifacts,
                    result: json!({
                        "code": code,
                        "format_error": false,
                        "business_success": false,
                        "scripts": results,
                        "not_started": not_started_rows(ordinal + 1, total, code),
                        "output_complete": false,
                    }),
                };
            }
            if !process.business_success {
                if ordinal + 1 < total
                    && continue_after_exit(script.continue_on_error, process.exit_code)
                {
                    continue;
                }
                return ToolOutcome {
                    status: "completed".into(),
                    effect: "confirmed".into(),
                    artifacts,
                    result: json!({
                        "business_success": false,
                        "exit_code": process.exit_code,
                        "scripts": results,
                        "network": {"execution":"local","isolated":false},
                        "not_started": not_started_rows(ordinal + 1, total, "previous_business_failure"),
                        "output_complete": scripts_output_complete(&results),
                    }),
                };
            }
        }
        let mut result = completed_batch(results);
        if result["business_success"] == false {
            result["network"] = json!({"execution":"local","isolated":false});
        }
        ToolOutcome {
            status: "completed".into(),
            effect: "confirmed".into(),
            artifacts,
            result,
        }
    }
}

struct OwnedWindowsProcess {
    child: Child,
    job: Option<WindowsJob>,
    reaped: bool,
    observation: Option<ObservationLease>,
}

impl OwnedWindowsProcess {
    fn new(child: Child, observation: Option<Arc<ScriptObservation>>) -> Self {
        let job = WindowsJob::attach_tokio_child(&child, "command");
        let observation = observation.map(|slot| slot.bind(&child));
        Self {
            child,
            job,
            reaped: false,
            observation,
        }
    }

    fn exited(&mut self) -> Result<bool, ToolError> {
        match self.child.try_wait() {
            Ok(Some(_)) => Ok(true),
            Ok(None) => Ok(false),
            Err(_) => {
                if let Some(slot) = self.observation.take() {
                    slot.ownership_lost();
                }
                Err(err("process_ownership_lost"))
            }
        }
    }

    async fn finish(&mut self, interrupted: bool) -> Result<ExitStatus, ToolError> {
        if interrupted {
            if let Some(job) = &self.job {
                job.terminate(1);
            } else {
                let _ = self.child.start_kill();
            }
        }
        let status = match tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await {
            Ok(Ok(status)) => status,
            Ok(Err(_)) => {
                if let Some(slot) = self.observation.take() {
                    slot.ownership_lost();
                }
                return Err(err("process_reap_failed"));
            }
            Err(_) => {
                if let Some(job) = &self.job {
                    job.terminate(1);
                } else {
                    let _ = self.child.start_kill();
                }
                match tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await {
                    Ok(Ok(status)) => status,
                    Ok(Err(_)) => {
                        if let Some(slot) = self.observation.take() {
                            slot.ownership_lost();
                        }
                        return Err(err("process_reap_failed"));
                    }
                    Err(_) => return Err(err("process_reap_timeout")),
                }
            }
        };
        // Ensure any lingering grandchildren in the job are terminated once the
        // leader exits (matching Linux killpg behavior after leader exit).
        if let Some(job) = &self.job {
            job.terminate(0);
        }
        self.reaped = true;
        if let Some(slot) = self.observation.take() {
            slot.reaped();
        }
        Ok(status)
    }
}

impl Drop for OwnedWindowsProcess {
    fn drop(&mut self) {
        if !self.reaped {
            if let Some(job) = &self.job {
                job.terminate(1);
            } else {
                let _ = self.child.start_kill();
            }
            if let Some(slot) = self.observation.take() {
                slot.released();
            }
        }
    }
}

struct ProcessResult {
    stdout: BoundedOutput,
    stderr: BoundedOutput,
    exit_code: Option<i32>,
    business_success: bool,
    code: Option<&'static str>,
    reaped: bool,
}

enum ProcessFailure {
    BeforeSpawn(ToolError),
    AfterSpawn(ToolError),
}

impl From<ToolError> for ProcessFailure {
    fn from(error: ToolError) -> Self {
        Self::AfterSpawn(error)
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_windows_process(
    inner: &Inner,
    script: &Script,
    cancel: &CancellationToken,
    deadline: Instant,
    remaining: &mut usize,
    revoked: Option<&AtomicBool>,
    start: Option<StartFn>,
    output: &mut Option<OutputFn>,
    observation: Option<Arc<ScriptObservation>>,
) -> Result<ProcessResult, ProcessFailure> {
    check_command_start(cancel, deadline, revoked).map_err(ProcessFailure::BeforeSpawn)?;
    inner
        .verify_script(script)
        .map_err(ProcessFailure::BeforeSpawn)?;
    if let Some(admit) = start {
        admit().map_err(ProcessFailure::BeforeSpawn)?;
    }
    check_command_start(cancel, deadline, revoked).map_err(ProcessFailure::BeforeSpawn)?;
    inner
        .verify_script(script)
        .map_err(ProcessFailure::BeforeSpawn)?;

    let mut command = Command::new(&script.spec.program);
    command
        .args(&script.args)
        .current_dir(&script.cwd.absolute)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    inherit_windows_baseline_env_tokio(&mut command);
    command.envs(&script.env);
    if let Some(scratch) = &script.scratch {
        command.env(
            "PA_SCRATCH",
            scratch.path().map_err(ProcessFailure::BeforeSpawn)?,
        );
    }
    configure_no_window_tokio(&mut command);

    let child = command
        .spawn()
        .map_err(|error| ProcessFailure::BeforeSpawn(crate::tools::spawn_error(error)))?;
    let mut owned = OwnedWindowsProcess::new(child, observation);
    let mut stdout = owned
        .child
        .stdout
        .take()
        .ok_or_else(|| err("pipe_unavailable"))?;
    let mut stderr = owned
        .child
        .stderr
        .take()
        .ok_or_else(|| err("pipe_unavailable"))?;
    let mut out = BoundedOutput::default();
    let mut error_bytes = BoundedOutput::default();
    let (mut out_done, mut err_done) = (false, false);
    let mut out_buf = [0u8; 8192];
    let mut err_buf = [0u8; 8192];
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut code = None;
    let mut leader_exit_cleaned = false;
    loop {
        if cancel.is_cancelled() {
            code = Some("cancelled");
            break;
        }
        let exited = match owned.exited() {
            Ok(v) => v,
            Err(e) => {
                code = Some(e.code);
                break;
            }
        };
        if exited && !leader_exit_cleaned {
            // The leader exited; terminate lingering descendants in the Job
            // immediately so inherited stdout/stderr pipes close instead of
            // turning a completed command into a timeout.
            if let Some(job) = &owned.job {
                job.terminate(0);
            }
            leader_exit_cleaned = true;
        }
        if exited && out_done && err_done {
            break;
        }
        if Instant::now() >= deadline {
            code = Some("timeout");
            break;
        }
        let read = tokio::select! {
            _ = cancel.cancelled() => { code = Some("cancelled"); break; },
            _ = tokio::time::sleep_until(deadline) => continue,
            n = stdout.read(&mut out_buf), if !out_done => Some((true, n)),
            n = stderr.read(&mut err_buf), if !err_done => Some((false, n)),
            _ = tick.tick() => None,
        };
        if let Some((is_stdout, read)) = read {
            match read {
                Ok(0) => {
                    if is_stdout {
                        out_done = true;
                    } else {
                        err_done = true;
                    }
                }
                Ok(n) => {
                    let (stream, bytes) = if is_stdout {
                        (&mut out, &out_buf[..n])
                    } else {
                        (&mut error_bytes, &err_buf[..n])
                    };
                    let keep = stream.push(bytes, remaining);
                    // The live job log is append-only. Once its quota is full,
                    // keep draining and roll just the bounded result's tail.
                    if keep != 0
                        && let Some(sink) = output.as_mut()
                        && let Err(error) = sink(is_stdout, &bytes[..keep])
                    {
                        code = Some(error.code);
                        break;
                    }
                }
                Err(_) => {
                    code = Some("pipe_read_failed");
                    break;
                }
            }
        }
    }
    let status = owned.finish(code.is_some()).await;
    let reaped = status.is_ok();
    let (exit_code, business_success) = match status {
        Ok(status) => (status.code(), status.success()),
        Err(error) => {
            code = Some(error.code);
            (None, false)
        }
    };
    Ok(ProcessResult {
        stdout: out,
        stderr: error_bytes,
        exit_code,
        business_success,
        code,
        reaped,
    })
}

impl ToolHost {
    pub fn new(workspace: &Path, mut settings: ToolSettings) -> Result<Self, ToolError> {
        settings.validate().map_err(|error| err(error.code()))?;
        let detected = if crate::tools::EXECUTOR_DISCOVERY_SUPPORTED {
            crate::tools::discovery::discover_env()
        } else {
            Vec::new()
        };
        let executor_sources = crate::tools::discovery::merge_discovered(&mut settings, detected);
        Self::with_root(workspace, settings, executor_sources)
    }

    fn with_root(
        workspace: &Path,
        settings: ToolSettings,
        executor_sources: BTreeMap<String, &'static str>,
    ) -> Result<Self, ToolError> {
        let root_path = canonicalize_normalized(workspace).map_err(io_error)?;
        let meta = fs::metadata(&root_path).map_err(io_error)?;
        if !meta.is_dir() {
            return Err(err("not_found"));
        }
        let root_alias = if workspace.is_absolute() {
            normalize_canonical_path(workspace.to_path_buf())
        } else {
            normalize_canonical_path(std::env::current_dir().map_err(io_error)?.join(workspace))
        };
        let inner = Arc::new(Inner {
            selected_read_file: None,
            read_only_external_dir: false,
            excluded_external_roots: Vec::new(),
            note_file: None,
            root_path,
            root_alias,
            protection: Arc::default(),
            settings,
            executor_sources,
            host_id: Uuid::new_v4(),
        });
        Ok(Self { inner })
    }

    pub fn protect(&mut self, path: &Path) -> Result<(), ToolError> {
        let entry = ProtectedPath::existing(path)?;
        let inner = Arc::get_mut(&mut self.inner).ok_or_else(|| err("host_already_shared"))?;
        inner
            .protection
            .write()
            .map_err(|_| err("coordination_unavailable"))?
            .extend(BTreeSet::from([entry]))
    }

    pub fn protect_credentials<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> Result<(), ToolError> {
        let staged = self.stage_credential_protection(paths)?;
        self.inner
            .protection
            .write()
            .map_err(|_| err("coordination_unavailable"))?
            .extend(staged.0.iter().cloned().collect())
    }

    #[doc(hidden)]
    pub fn reserve_workbench_credentials(
        &self,
        paths: &[(PathBuf, PathBuf)],
    ) -> Result<(), ToolError> {
        let entries = paths.iter().map(|(original, registered)| ProtectedPath {
            original: normalize_canonical_path(original.clone()),
            registered: normalize_canonical_path(registered.clone()),
            kind: ProtectionKind::Reservation,
        });
        self.inner
            .protection
            .write()
            .map_err(|_| err("coordination_unavailable"))?
            .extend(entries.collect())
    }

    pub(crate) fn stage_credential_protection<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> Result<CredentialProtection, ToolError> {
        let staged = paths
            .into_iter()
            .map(ProtectedPath::credential)
            .collect::<Result<BTreeSet<_>, _>>()?;
        if staged.is_empty() {
            return Ok(CredentialProtection::default());
        }
        let mut protection = self
            .inner
            .protection
            .write()
            .map_err(|_| err("coordination_unavailable"))?;
        let roots = || [&self.inner.root_path, &self.inner.root_alias].into_iter();
        if staged.iter().any(|entry| {
            protection.escapes_private_directory(entry)
                || entry.paths().any(|path| {
                    roots()
                        .any(|root| overlaps(root, path) && !protection.private_child(path, root))
                })
        }) {
            return Err(err("credential_reference_overlaps_exposed_path"));
        }
        protection
            .generations
            .retain(|generation| generation.strong_count() > 0);
        if protection.generations.len() >= MAX_PROTECTED_PATHS
            || protection.snapshot().union(&staged).count() > MAX_PROTECTED_PATHS
        {
            return Err(err("credential_protection_limit"));
        }
        let staged = Arc::new(staged);
        protection.generations.push(Arc::downgrade(&staged));
        Ok(CredentialProtection(staged))
    }

    pub(crate) fn publish_credential_protection(&self, staged: CredentialProtection) {
        self.inner
            .protection
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .live = staged;
    }

    pub(crate) fn retain_uncertain_credential_protection(&self, staged: CredentialProtection) {
        self.inner
            .protection
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .uncertain = staged;
    }

    pub(crate) fn snapshot_protected_paths(
        &self,
    ) -> Result<impl Fn(&Path) -> bool + use<>, ToolError> {
        let snapshot = self.inner.snapshot_live_protection()?;
        Ok(move |path: &Path| snapshot.contains(path))
    }

    pub fn workspace_root(&self) -> &Path {
        &self.inner.root_path
    }

    pub fn location(&self) -> crate::workspace_backend::WorkspaceLocation {
        crate::workspace_backend::WorkspaceLocation::local(self.inner.root_path.clone())
    }

    pub(crate) fn local_os_sandbox_available(&self) -> bool {
        false
    }

    pub(crate) fn expand_home_path(raw: &str) -> PathBuf {
        expand_home_path_impl(raw)
    }

    pub(crate) fn outside_workspace(&self, path: &Path) -> bool {
        path.is_absolute()
            && !path_within_root(path, &self.inner.root_path)
            && !path_within_root(path, &self.inner.root_alias)
    }

    /// Bind one non-sensitive directory inside `%USERPROFILE%` / `$HOME` for
    /// read-only inspection (`file.list`, `file.glob`, `file.search`, `file.read`).
    pub(crate) fn selected_home_dir_reader(
        &self,
        dir: &Path,
        extra_excluded_roots: &[PathBuf],
    ) -> Result<Self, ToolError> {
        if self.inner.selected_read_file.is_some()
            || self.inner.read_only_external_dir
            || !self.outside_workspace(dir)
            || dir.as_os_str().len() > MAX_PATH
            || dir
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(err("outside_workspace"));
        }
        let Some(home) = user_home_dir() else {
            return Err(err("outside_workspace"));
        };
        let home_canon = canonicalize_normalized(&home).unwrap_or_else(|_| home.clone());
        if !path_within_root(dir, &home) && !path_within_root(dir, &home_canon) {
            return Err(err("outside_workspace"));
        }
        check_external_file_path(dir)?;
        let canonical = canonicalize_normalized(dir).map_err(io_error)?;
        if !fs::metadata(&canonical).map_err(io_error)?.is_dir() {
            return Err(err("not_directory"));
        }
        if !path_within_root(&canonical, &home) && !path_within_root(&canonical, &home_canon) {
            return Err(err("outside_workspace"));
        }
        check_external_file_path(&canonical)?;
        let mut excluded_roots = Vec::new();
        for root in extra_excluded_roots {
            excluded_roots.push(root.clone());
            if let Ok(canon_root) = canonicalize_normalized(root)
                && !excluded_roots.iter().any(|r| paths_equal(r, &canon_root))
            {
                excluded_roots.push(canon_root);
            }
        }
        if excluded_roots
            .iter()
            .any(|root| path_within_root(dir, root) || path_within_root(&canonical, root))
        {
            return Err(err("sensitive_path_denied"));
        }
        let protection = self.inner.snapshot_live_protection()?;
        if protection.contains(dir) || protection.contains(&canonical) {
            return Err(err("harness_path_protected"));
        }
        let mut reader = Self::with_root(&canonical, self.inner.settings.clone(), BTreeMap::new())?;
        {
            let inner = Arc::get_mut(&mut reader.inner).expect("new host is not shared");
            inner.protection = self.inner.protection.clone();
            inner.read_only_external_dir = true;
            inner.excluded_external_roots = excluded_roots;
        }
        let opened_root = &reader.inner.root_path;
        if !path_within_root(opened_root, &home) && !path_within_root(opened_root, &home_canon) {
            return Err(err("outside_workspace"));
        }
        reader.inner.check_confined_path(opened_root)?;
        Ok(reader)
    }

    pub(crate) fn selected_file_reader(&self, path: &Path) -> Result<Self, ToolError> {
        if self.inner.selected_read_file.is_some()
            || !self.outside_workspace(path)
            || path.as_os_str().len() > MAX_PATH
            || path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(err("outside_workspace"));
        }
        check_external_file_path(path)?;
        let canonical = canonicalize_normalized(path).map_err(io_error)?;
        check_external_file_path(&canonical)?;
        let protection = self.inner.snapshot_live_protection()?;
        if protection.contains(path) || protection.contains(&canonical) {
            return Err(err("harness_path_protected"));
        }
        let parent = path.parent().ok_or_else(|| format_err("invalid_path"))?;
        let mut reader = Self::with_root(
            parent,
            self.inner.settings.clone(),
            self.inner.executor_sources.clone(),
        )?;
        let inner = Arc::get_mut(&mut reader.inner).expect("new host is not shared");
        inner.protection = self.inner.protection.clone();
        inner.selected_read_file = Some(path.to_path_buf());
        Ok(reader)
    }

    pub(crate) fn note_host(dir: &Path, note: NoteFile) -> Result<Self, ToolError> {
        let settings = ToolSettings {
            max_file_bytes: note.max_bytes(),
            ..ToolSettings::default()
        };
        let mut host = Self::with_root(dir, settings, BTreeMap::new())?;
        let inner = Arc::get_mut(&mut host.inner).ok_or_else(|| err("coordination_unavailable"))?;
        inner.note_file = Some(note);
        Ok(host)
    }

    pub(crate) fn read_image_source(
        &self,
        source: &crate::images::ImageSource,
    ) -> Result<Vec<u8>, ToolError> {
        source.validate().map_err(format_err)?;
        let path = Path::new(&source.path);
        if self.outside_workspace(path) {
            return self.selected_file_reader(path)?.read_image_source(source);
        }
        if self
            .inner
            .selected_read_file
            .as_deref()
            .is_some_and(|selected| !paths_equal(selected, path))
        {
            return Err(err("outside_workspace"));
        }
        let bound = self
            .inner
            .settings
            .max_file_bytes
            .min(crate::images::MAX_IMAGE_BYTES);
        let target = self
            .inner
            .resolve(self.inner.relative(&source.path)?, false)?;
        self.inner.verify(&target, false)?;
        let mut file = crate::platform::open_no_follow_read(&target.absolute).map_err(io_error)?;
        let open_meta = file.metadata().map_err(io_error)?;
        if is_reparse_point(&open_meta) {
            return Err(err("symlink_unsupported"));
        }
        if !open_meta.is_file() {
            return Err(err("not_regular_file"));
        }
        if crate::platform::file_hard_link_count(&file).map_err(io_error)? != 1 {
            return Err(err("hard_link_unsupported"));
        }
        let bytes = read_bounded_file(&mut file, bound, &CancellationToken::new(), None)?;
        self.inner.verify(&target, false)?;
        Ok(bytes)
    }

    pub fn context_info(&self) -> Value {
        json!({
            "workspace_root": self.inner.root_path,
            "display": self.inner.root_alias,
            "location": self.location().wire_location(),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "backend": "windows_native",
            "supported": true,
            "os_sandbox": false,
            "local_command_os_sandbox_available": false,
            "local_command_os_sandbox_protection_issue": Value::Null,
            "limits": {
                "timeout_ms": self.inner.settings.timeout_ms,
                "max_file_bytes": self.inner.settings.max_file_bytes,
                "max_output_bytes": self.inner.settings.max_output_bytes,
                "max_list_entries": MAX_LIST_ENTRIES,
            },
            "executors": self.inner.settings.executors.iter().map(|(name, spec)| json!({
                "name": name,
                "program": spec.program,
                "env_allowlist": spec.env_allowlist,
            })).collect::<Vec<_>>(),
            "environment": "unlisted environment cleared except minimal Windows runtime keys; explicitly allowlisted host values frozen",
            "limitations": [
                "local Windows commands run under a Win32 Job Object without an OS filesystem/network sandbox and require approval unless danger-full-access is active",
                "conditional publication coordinates in-process writers, not external editors",
            ],
        })
    }

    pub fn definitions(&self) -> Vec<Value> {
        definitions_with_sources(&self.inner.settings, &self.inner.executor_sources)
    }

    pub fn executor_info(&self) -> Vec<Value> {
        crate::tools::discovery::executor_view(&self.inner.settings, &self.inner.executor_sources)
    }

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
        Some(
            scripts
                .iter()
                .map(|script| script.cwd.absolute.clone())
                .collect(),
        )
    }

    pub(crate) fn approval_command_escalation(
        &self,
        _: &PreparedTool,
    ) -> Option<CommandEscalationPlan> {
        None
    }

    pub(crate) fn approval_command_network_access(&self, _: &PreparedTool) -> Option<Vec<bool>> {
        None
    }

    pub fn prepare(
        &self,
        call_id: Uuid,
        name: &str,
        arguments: Value,
    ) -> Result<PreparedTool, ToolError> {
        self.prepare_with_limits(
            call_id,
            name,
            arguments,
            &CancellationToken::new(),
            std::time::Instant::now() + Duration::from_millis(self.inner.settings.timeout_ms),
        )
    }

    pub(crate) fn prepare_with_limits(
        &self,
        call_id: Uuid,
        name: &str,
        arguments: Value,
        cancel: &CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<PreparedTool, ToolError> {
        self.prepare_inner(call_id, name, arguments, None, cancel, deadline)
    }

    pub(crate) fn prepare_with_mode(
        &self,
        call_id: Uuid,
        name: &str,
        arguments: Value,
        mode: PermissionMode,
        cancel: &CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<PreparedTool, ToolError> {
        check_start(cancel, Some(deadline))?;
        self.prepare_inner(call_id, name, arguments, Some(mode), cancel, deadline)
    }

    fn prepare_inner(
        &self,
        call_id: Uuid,
        name: &str,
        mut arguments: Value,
        mode: Option<PermissionMode>,
        cancel: &CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<PreparedTool, ToolError> {
        crate::tools::cap_read_args(name, &mut arguments);
        if let Some(path) = &self.inner.selected_read_file
            && (name != "file.read"
                || arguments["path"]
                    .as_str()
                    .is_none_or(|p| !paths_equal(Path::new(p), path)))
        {
            return Err(err("outside_workspace"));
        }
        if self.inner.read_only_external_dir
            && !matches!(
                name,
                "file.list" | "file.glob" | "file.search" | "file.read"
            )
        {
            return Err(err("outside_workspace"));
        }
        if let Some(note) = self.inner.note_file
            && !note.allows(name, &arguments)
        {
            return Err(err("outside_workspace"));
        }
        // Name suggestions run through the same read admission and filtering
        // as file.list. Never broaden a selected file, note or external scope.
        let missing_read = |error: ToolError, arguments: Value| {
            if error.code != "not_found"
                || self.inner.selected_read_file.is_some()
                || self.inner.read_only_external_dir
                || self.inner.note_file.is_some()
            {
                return Err(error);
            }
            let Some(args) = ListArgs::for_missing_file(&arguments) else {
                return Err(error);
            };
            let target = self
                .inner
                .directory(args.path.as_deref().unwrap_or("."))
                .map_err(|_| error)?;
            Ok(self.seal_prepared(
                call_id,
                name,
                arguments,
                Plan::List { args, target },
                "Suggest similar filenames in the same directory".into(),
            ))
        };
        let s = &self.inner.settings;
        let (plan, summary) = match name {
            SYSTEM_TIME_TOOL => {
                if !arguments.as_object().is_some_and(serde_json::Map::is_empty) {
                    return Err(format_err("invalid_arguments"));
                }
                (Plan::GetSystemTime, "Read host system time".to_owned())
            }
            GIT_DIFF_TOOL => (
                Plan::GitDiff(git_diff::parse(&arguments)?),
                "Read Git changes".into(),
            ),
            "file.read" => {
                let a: ReadArgs = decode(&arguments)?;
                a.validate_range(s.max_file_bytes)?;
                let target = match self.inner.resolve(self.inner.relative(&a.path)?, false) {
                    Ok(target) => target,
                    Err(error) => return missing_read(error, arguments),
                };
                (
                    Plan::Read { args: a, target },
                    "Read a workspace UTF-8 file".to_owned(),
                )
            }
            "file.list" => {
                let a: ListArgs = decode(&arguments)?;
                if a.offset.unwrap_or(0) > MAX_LIST_SCAN
                    || a.limit.is_some_and(|n| n == 0 || n > MAX_LIST_ENTRIES)
                {
                    return Err(format_err("invalid_range"));
                }
                let target = self.inner.directory(a.path.as_deref().unwrap_or("."))?;
                (
                    Plan::List { args: a, target },
                    "List a workspace directory".to_owned(),
                )
            }
            "file.glob" => {
                let a: GlobArgs = decode(&arguments)?;
                let offset = a.offset.unwrap_or(0);
                let limit = a.limit.unwrap_or(GLOB_DEFAULT_LIMIT);
                if offset > MAX_SEARCH_OFFSET || limit == 0 || limit > MAX_GLOB_ENTRIES {
                    return Err(format_err("invalid_range"));
                }
                let pattern = compile_glob(&a.pattern)?;
                let target = self.inner.directory(a.path.as_deref().unwrap_or("."))?;
                check_search_start_path(&target.resolved)?;
                (
                    Plan::Glob {
                        args: a,
                        pattern,
                        target,
                    },
                    "Glob workspace paths recursively".to_owned(),
                )
            }
            "file.search" => {
                let a: SearchArgs = decode(&arguments)?;
                let offset = a.offset.unwrap_or(0);
                let limit = a.limit.unwrap_or(SEARCH_DEFAULT_LIMIT);
                let context = a.context_lines.unwrap_or(SEARCH_DEFAULT_CONTEXT);
                if offset > MAX_SEARCH_OFFSET
                    || limit == 0
                    || limit > SEARCH_LIMIT
                    || context > MAX_SEARCH_CONTEXT
                {
                    return Err(format_err("invalid_range"));
                }
                validate_search_query(&a.query)?;
                let matcher = SearchMatcher::new(
                    &a.query,
                    a.case_mode.unwrap_or(CaseMode::Sensitive),
                    a.mode.unwrap_or(SearchMode::Literal),
                )?;
                let glob = a.glob.as_deref().map(compile_glob).transpose()?;
                let exclude_patterns = a.exclude_globs.as_deref().unwrap_or_default();
                if exclude_patterns.len() > MAX_SEARCH_EXCLUDES {
                    return Err(format_err("invalid_exclude_glob"));
                }
                let exclude_globs = exclude_patterns
                    .iter()
                    .map(|pattern| {
                        compile_glob(pattern).map_err(|_| format_err("invalid_exclude_glob"))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let path = a.path.as_deref().unwrap_or(".");
                let target = match self.inner.directory(path) {
                    Ok(dir) => {
                        check_search_start_path(&dir.resolved)?;
                        SearchTarget::Directory(dir)
                    }
                    Err(e) if e.code == "not_directory" => {
                        let file = self.inner.resolve(self.inner.relative(path)?, false)?;
                        check_search_start_path(&file.resolved)?;
                        SearchTarget::File(file)
                    }
                    Err(error) => return missing_read(error, arguments),
                };
                (
                    Plan::Search {
                        args: a,
                        matcher,
                        glob,
                        exclude_globs,
                        target,
                    },
                    "Search workspace UTF-8 file contents literally".to_owned(),
                )
            }
            "file.edit" => {
                let a = EditArgs::parse(&arguments, s.max_file_bytes)?;
                if self.inner.note_file.is_some() && a.edits.iter().any(|e| e.new.contains('\0')) {
                    return Err(format_err("invalid_edits"));
                }
                let target = self.inner.resolve(self.inner.relative(&a.path)?, false)?;
                if target.entry.as_ref().is_some_and(|m| m.readonly) {
                    return Err(err("read_only_target"));
                }
                (
                    Plan::Edit { args: a, target },
                    "Conditionally edit a workspace UTF-8 file".to_owned(),
                )
            }
            "file.write" => {
                let a: WriteArgs = decode(&arguments)?;
                if a.content.len() > s.max_file_bytes {
                    return Err(format_err("content_too_large"));
                }
                if self.inner.note_file.is_some() && a.content.contains('\0') {
                    return Err(format_err("invalid_content"));
                }
                if a.create_new {
                    if a.expected_sha256.is_some() {
                        return Err(format_err("create_with_version"));
                    }
                } else if !a.expected_sha256.as_ref().is_some_and(|v| {
                    v.len() == 64
                        && v.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                }) {
                    return Err(format_err("expected_sha256_required"));
                }
                let target = self
                    .inner
                    .resolve(self.inner.relative(&a.path)?, a.create_new)?;
                if target.entry.as_ref().is_some_and(|m| m.readonly) {
                    return Err(err("read_only_target"));
                }
                let summary = format!(
                    "Write {} UTF-8 bytes ({})",
                    a.content.len(),
                    if a.create_new {
                        "new file"
                    } else {
                        "conditional update"
                    }
                );
                (Plan::Write { args: a, target }, summary)
            }
            "command.execute" | "job.start" => {
                let a = CommandArgs::parse(&mut arguments)?;
                if a.description.as_ref().is_some_and(|title| {
                    title.trim().is_empty()
                        || title.chars().count() > 80
                        || title.chars().any(char::is_control)
                }) {
                    return Err(format_err("invalid_command_description"));
                }
                if a.escalate.is_some() || a.justification.is_some() {
                    return Err(format_err("command_escalation_unsupported"));
                }
                let timeout_ms = a.batch_timeout_ms(name == "command.execute", s.timeout_ms)?;
                let mut total = 0usize;
                let mut scripts = Vec::with_capacity(a.scripts.len());
                for script in a.scripts {
                    check_start(cancel, Some(deadline))?;
                    let spec = registered_executor(s, &script.executor)?;
                    if script.args.len() > MAX_ARGS {
                        return Err(format_err("argv_too_large"));
                    }
                    total += script.executor.len();
                    for arg in &script.args {
                        if arg.len() > MAX_ARG || arg.contains('\0') {
                            return Err(format_err("invalid_argv"));
                        }
                        total += arg.len();
                    }
                    if total > MAX_ARG_BYTES {
                        return Err(format_err("argv_too_large"));
                    }
                    let item_timeout = script.timeout_ms.unwrap_or(timeout_ms);
                    let cwd = self.inner.directory(script.cwd.as_deref().unwrap_or("."))?;
                    let env = freeze_environment(spec, script.env.unwrap_or_default(), |name| {
                        std::env::var_os(name)
                            .map(|value| {
                                value
                                    .into_string()
                                    .map_err(|_| format_err("invalid_environment"))
                            })
                            .transpose()
                    })?;
                    let program_path = canonicalize_normalized(&spec.program)
                        .map_err(|_| err("executor_unavailable"))?;
                    let meta =
                        fs::metadata(&spec.program).map_err(|_| err("executor_unavailable"))?;
                    if !meta.is_file() {
                        return Err(err("executor_unavailable"));
                    }
                    if windows_command_line_utf16_len(&spec.program, &script.args)
                        > MAX_WINDOWS_COMMAND_LINE_UTF16
                    {
                        return Err(format_err("argv_too_large"));
                    }
                    let mut risk_reasons = {
                        let protection = self.inner.protection()?;
                        command_risks(
                            &program_path,
                            &script.args,
                            &env,
                            &cwd,
                            &self.inner.root_path,
                            &protection,
                        )
                    };
                    if mode == Some(PermissionMode::DangerFullAccess) {
                        risk_reasons.push("danger_full_access_host_execution".into());
                    }
                    risk_reasons.sort();
                    risk_reasons.dedup();
                    scripts.push(Script {
                        scratch: None,
                        continue_on_error: script.continue_on_error,
                        spec: spec.clone(),
                        args: script.args,
                        program_path,
                        program_stamp: file_stamp(&meta),
                        cwd,
                        timeout_ms: item_timeout,
                        env,
                        risk_reasons,
                    });
                }
                let summary = command_summary(name, &scripts, mode);
                (
                    Plan::Command {
                        scripts,
                        timeout_ms,
                        mode,
                    },
                    summary,
                )
            }
            "help" => {
                let a: HelpArgs = decode(&arguments)?;
                if a.names.as_ref().is_some_and(|v| {
                    v.len() > NAMES.len() || v.iter().any(|name| !NAMES.contains(&name.as_str()))
                }) {
                    return Err(format_err("unknown_tool"));
                }
                (
                    Plan::Help { names: a.names },
                    "List registered tool definitions".to_owned(),
                )
            }
            _ => return Err(format_err("unknown_tool")),
        };
        Ok(self.seal_prepared(call_id, name, arguments, plan, summary))
    }

    fn seal_prepared(
        &self,
        call_id: Uuid,
        name: &str,
        arguments: Value,
        plan: Plan,
        summary: String,
    ) -> PreparedTool {
        let (risk, risk_reasons) = if self.inner.note_file == Some(NoteFile::Blackboard) {
            (Risk::Allow, vec!["session-local blackboard".into()])
        } else {
            plan_policy(&plan)
        };
        let instruction_scopes = if self.inner.selected_read_file.is_some()
            || self.inner.read_only_external_dir
            || self.inner.note_file.is_some()
        {
            Vec::new()
        } else {
            instruction_scopes(&plan)
        };
        let mut prepared = PreparedTool {
            call_id,
            name: name.to_owned(),
            arguments,
            instruction_scopes,
            risk,
            risk_reasons,
            summary,
            digest: String::new(),
            plan,
            host_id: self.inner.host_id,
            seal: String::new(),
            _credential_protection: self
                .inner
                .protection
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .live
                .clone(),
        };
        prepared.seal = seal(&prepared);
        prepared.digest = prepared.seal.clone();
        prepared
    }

    fn matches_prepared(&self, prepared: &PreparedTool) -> bool {
        prepared.host_id == self.inner.host_id
            && prepared.digest == prepared.seal
            && seal(prepared) == prepared.seal
    }

    pub async fn execute(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        start: StartFn,
    ) -> ToolOutcome {
        self.execute_inner(prepared, cancel, start, None, None, None)
            .await
    }

    pub async fn execute_with_deadline(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        start: StartFn,
        not_after: std::time::Instant,
    ) -> ToolOutcome {
        self.execute_inner(prepared, cancel, start, Some(not_after), None, None)
            .await
    }

    pub async fn execute_with_deadline_and_revocation(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        start: StartFn,
        not_after: std::time::Instant,
        revoked: Arc<AtomicBool>,
    ) -> ToolOutcome {
        let root_revoked = revoked.clone();
        let start: StartFn = Box::new(move || {
            if root_revoked.load(Ordering::Acquire) {
                return Err(err("admission_revoked"));
            }
            start()
        });
        self.execute_inner(
            prepared,
            cancel,
            start,
            Some(not_after),
            Some(revoked),
            None,
        )
        .await
    }

    pub async fn execute_background(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        start: StartFn,
        revoked: Arc<AtomicBool>,
        output: OutputFn,
    ) -> ToolOutcome {
        self.execute_background_observed(
            prepared,
            cancel,
            start,
            revoked,
            output,
            Arc::new(ProcessTracker::new()),
        )
        .await
    }

    pub(crate) async fn execute_background_observed(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        start: StartFn,
        revoked: Arc<AtomicBool>,
        output: OutputFn,
        observer: Arc<ProcessTracker>,
    ) -> ToolOutcome {
        self.execute_observed(prepared, cancel, start, None, revoked, (output, observer))
            .await
    }

    pub(crate) async fn execute_observed(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
        revoked: Arc<AtomicBool>,
        observation: (OutputFn, Arc<ProcessTracker>),
    ) -> ToolOutcome {
        if let Plan::Command { scripts, .. } = &prepared.plan {
            observation.1.prepare_scripts(scripts.len());
        }
        self.execute_inner(
            prepared,
            cancel,
            start,
            not_after,
            Some(revoked),
            Some(observation),
        )
        .await
    }

    async fn execute_inner(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
        revoked: Option<Arc<AtomicBool>>,
        background: Option<(OutputFn, Arc<ProcessTracker>)>,
    ) -> ToolOutcome {
        if let Err(error) = check_start(&cancel, not_after) {
            if let Plan::Command { scripts, .. } = &prepared.plan {
                return command_not_started(error, vec![], vec![], 0, scripts.len())
                    .with_script_ids(&prepared.arguments);
            }
            return before_start_failure(error);
        }
        if !self.matches_prepared(&prepared) {
            return failure(err("prepared_plan_changed"), "none");
        }
        match prepared.plan {
            Plan::GitDiff(query) => {
                let host = Self {
                    inner: self.inner.clone(),
                };
                git_diff::execute(host, query, move || {
                    check_start(&cancel, not_after)?;
                    start()
                })
                .await
            }
            Plan::GetSystemTime => {
                if let Err(error) = start() {
                    return failure(error, "none");
                }
                let utc = chrono::Utc::now();
                let local = utc.with_timezone(&chrono::Local);
                ToolOutcome {
                    status: "completed".into(),
                    result: json!({
                        "utc": utc.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
                        "local": local.to_rfc3339(),
                        "utc_offset_seconds": local.offset().local_minus_utc(),
                    }),
                    effect: "none".into(),
                    artifacts: vec![],
                }
            }
            Plan::Help { names } => {
                if let Err(error) = check_start(&cancel, not_after) {
                    return before_start_failure(error);
                }
                if let Err(error) = start() {
                    return failure(error, "none");
                }
                let tools: Vec<Value> = self
                    .definitions()
                    .into_iter()
                    .filter(|definition| {
                        names.as_ref().is_none_or(|ns| {
                            ns.iter()
                                .any(|n| definition["function"]["name"] == n.as_str())
                        })
                    })
                    .collect();
                let result = if names.is_none() {
                    crate::tools::help_index(&tools)
                } else {
                    json!({"tools": tools})
                };
                ToolOutcome {
                    status: "completed".into(),
                    result,
                    effect: "none".into(),
                    artifacts: vec![],
                }
            }
            Plan::Command {
                scripts,
                timeout_ms,
                ..
            } => self
                .inner
                .clone()
                .commands(
                    scripts, timeout_ms, cancel, start, not_after, revoked, background,
                )
                .await
                .with_script_ids(&prepared.arguments),
            Plan::List { args, target } => {
                let inner = self.inner.clone();
                match tokio::task::spawn_blocking(move || {
                    inner.list_directory(args, target, &cancel, start, not_after)
                })
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => failure(err("worker_lost"), "unknown"),
                }
            }
            Plan::Glob {
                args,
                pattern,
                target,
            } => {
                let inner = self.inner.clone();
                match tokio::task::spawn_blocking(move || {
                    inner.glob_files(args, pattern, target, &cancel, start, not_after)
                })
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => failure(err("worker_lost"), "unknown"),
                }
            }
            Plan::Search {
                args,
                matcher,
                glob,
                exclude_globs,
                target,
            } => {
                let inner = self.inner.clone();
                match tokio::task::spawn_blocking(move || {
                    inner.search_files(
                        args,
                        matcher,
                        glob,
                        exclude_globs,
                        target,
                        &cancel,
                        start,
                        not_after,
                    )
                })
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => failure(err("worker_lost"), "unknown"),
                }
            }
            plan @ (Plan::Read { .. } | Plan::Write { .. } | Plan::Edit { .. }) => {
                let target = match &plan {
                    Plan::Read { target, .. }
                    | Plan::Write { target, .. }
                    | Plan::Edit { target, .. } => target,
                    _ => unreachable!(),
                };
                let lock = match target_lock(target) {
                    Ok(v) => v,
                    Err(error) => return failure(error, "none"),
                };
                let guard = tokio::select! { biased;
                    _ = cancel.cancelled() => return cancelled("none"),
                    _ = wait_deadline(not_after) => return failure(err("timeout"), "none"),
                    guard = lock.lock_owned() => guard,
                };
                let inner = self.inner.clone();
                match tokio::task::spawn_blocking(move || {
                    let _guard = guard;
                    if let Err(error) = check_start(&cancel, not_after) {
                        return before_start_failure(error);
                    }
                    match plan {
                        Plan::Read { args, target } => {
                            inner.read_file(args, target, &cancel, start, not_after)
                        }
                        Plan::Write { args, target } => {
                            inner.write_file(args, None, target, &cancel, start, not_after)
                        }
                        Plan::Edit { args, target } => {
                            let write = WriteArgs {
                                path: args.path,
                                content: String::new(),
                                expected_sha256: Some(args.expected_sha256),
                                create_new: false,
                            };
                            inner.write_file(
                                write,
                                Some(args.edits),
                                target,
                                &cancel,
                                start,
                                not_after,
                            )
                        }
                        _ => unreachable!(),
                    }
                })
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => failure(err("worker_lost"), "unknown"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ExecutorSpec;

    fn allow_start() -> StartFn {
        Box::new(|| Ok(()))
    }

    #[tokio::test]
    async fn windows_file_tools_roundtrip_and_confinement() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut host = ToolHost::new(dir.path(), ToolSettings::default()).expect("ToolHost::new");
        let protected = dir.path().join("protected.txt");
        fs::write(&protected, "secret").expect("write protected");
        host.protect(&protected).expect("protect");

        // Create file
        let created = host
            .prepare(
                Uuid::new_v4(),
                "file.write",
                json!({"path": "notes.txt", "content": "alpha\nbeta\ngamma\n", "create_new": true}),
            )
            .expect("prepare write");
        assert_eq!(created.risk, Risk::Ask);
        assert_eq!(
            created.confined_builtin_mutation_reason(),
            Some("confined_workspace_text_mutation")
        );
        let write_out = host
            .execute(created, CancellationToken::new(), allow_start())
            .await;
        assert_eq!(write_out.status, "completed");
        let sha = write_out.result["sha256"]
            .as_str()
            .expect("sha256")
            .to_owned();

        // Read lines
        let read_plan = host
            .prepare(
                Uuid::new_v4(),
                "file.read",
                json!({"path": "notes.txt", "start_line": 2, "end_line": 3}),
            )
            .expect("prepare read");
        let read_out = host
            .execute(read_plan, CancellationToken::new(), allow_start())
            .await;
        assert_eq!(read_out.status, "completed");
        assert_eq!(read_out.result["preview"], "beta\ngamma\n");

        // Edit file
        let edit_plan = host
            .prepare(
                Uuid::new_v4(),
                "file.edit",
                json!({
                    "path": "notes.txt",
                    "expected_sha256": sha,
                    "edits": [{"old": "beta", "new": "BETA"}]
                }),
            )
            .expect("prepare edit");
        let edit_out = host
            .execute(edit_plan, CancellationToken::new(), allow_start())
            .await;
        assert_eq!(edit_out.status, "completed");
        assert_eq!(
            fs::read_to_string(dir.path().join("notes.txt")).expect("read edited"),
            "alpha\nBETA\ngamma\n"
        );

        // A second call from the same snapshot must not overwrite the first.
        let stale = host
            .prepare(
                Uuid::new_v4(),
                "file.edit",
                json!({
                    "path":"notes.txt","expected_sha256":sha,"edits":[{"old":"alpha","new":"A"}]
                }),
            )
            .unwrap();
        let conflict = host
            .execute(stale, CancellationToken::new(), allow_start())
            .await;
        assert_eq!(conflict.result["code"], "conflict");
        assert_eq!(conflict.effect, "none");
        assert_eq!(conflict.result["hint"], crate::tools::FILE_CONFLICT_HINT);
        let combined = host
            .prepare(
                Uuid::new_v4(),
                "file.edit",
                json!({
                    "path":"notes.txt","expected_sha256":edit_out.result["sha256"],
                    "edits":[{"old":"alpha","new":"A"},{"old":"A\nBETA","new":"alpha\nBETA"}]
                }),
            )
            .unwrap();
        let outcome = host
            .execute(combined, CancellationToken::new(), allow_start())
            .await;
        assert_eq!(outcome.status, "completed");
        assert_eq!(outcome.result["change_count"], 2);

        // List, glob, search
        let list_plan = host
            .prepare(Uuid::new_v4(), "file.list", json!({}))
            .expect("list");
        let list_out = host
            .execute(list_plan, CancellationToken::new(), allow_start())
            .await;
        assert_eq!(list_out.status, "completed");
        let names: Vec<&str> = list_out.result["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter_map(|e| e["name"].as_str())
            .collect();
        assert_eq!(names, vec!["notes.txt"]);

        let search_plan = host
            .prepare(
                Uuid::new_v4(),
                "file.search",
                json!({"query": "BETA", "glob": "*.txt"}),
            )
            .expect("search");
        let search_out = host
            .execute(search_plan, CancellationToken::new(), allow_start())
            .await;
        assert_eq!(search_out.status, "completed");
        assert_eq!(
            search_out.result["matches"]
                .as_array()
                .expect("matches")
                .len(),
            1
        );
        assert_eq!(search_out.result["matches"][0]["path"], "notes.txt");

        // Confinement checks
        assert_eq!(
            host.prepare(
                Uuid::new_v4(),
                "file.read",
                json!({"path": "../outside.txt"})
            )
            .unwrap_err()
            .code,
            "outside_workspace"
        );
        assert_eq!(
            host.prepare(Uuid::new_v4(), "file.read", json!({"path": ".env"}))
                .unwrap_err()
                .code,
            "sensitive_path_denied"
        );
        assert_eq!(
            host.prepare(
                Uuid::new_v4(),
                "file.read",
                json!({"path": "protected.txt"})
            )
            .unwrap_err()
            .code,
            "harness_path_protected"
        );
    }

    #[tokio::test]
    async fn windows_output_limit_keeps_the_tail_and_actual_exit_status() {
        let root = tempfile::tempdir().unwrap();
        let mut settings = ToolSettings {
            preview_bytes: 512,
            max_output_bytes: 512,
            ..Default::default()
        };
        settings.executors.insert(
            "cmd".into(),
            ExecutorSpec {
                program: std::env::var_os("COMSPEC")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe")),
                env_allowlist: vec![],
            },
        );
        let host = ToolHost::new(root.path(), settings).unwrap();
        for exit in [0, 7] {
            let command = format!(
                "echo start & (for %i in (1,2,3) do @echo {}) & echo finish & exit /b {exit}",
                "a".repeat(450)
            );
            let plan = host
                .prepare(
                    Uuid::new_v4(),
                    "command.execute",
                    json!({"scripts":[{"executor":"cmd","args":["/D","/C",command]}]}),
                )
                .unwrap();
            let out = host
                .execute(plan, CancellationToken::new(), allow_start())
                .await;
            assert_eq!(out.status, "completed", "{}", out.result);
            assert_eq!(out.effect, "confirmed");
            assert_eq!(out.result["business_success"], exit == 0);
            assert_eq!(out.result["output_complete"], false);
            let row = &out.result["scripts"][0];
            assert_eq!(row["exit_code"], exit, "{row}");
            assert_eq!(row["reaped"], true);
            assert_eq!(row["stdout_truncated"], true);
            assert_eq!(row["stdout"]["complete"], false);
            assert_eq!(row["stderr"]["complete"], true);
            let preview = row["stdout"]["preview"].as_str().unwrap();
            assert!(
                preview.len() <= 512
                    && preview.starts_with("start")
                    && preview.trim_end().ends_with("finish"),
                "{preview}"
            );
        }
    }

    #[test]
    fn windows_examples_match_registered_foreground_and_job_arguments() {
        let mut settings = ToolSettings::default();
        for name in ["bash", "pwsh"] {
            settings.executors.insert(
                name.into(),
                ExecutorSpec {
                    program: PathBuf::from(format!(r"C:\Tools\{name}.exe")),
                    env_allowlist: Vec::new(),
                },
            );
        }
        let defs = definitions_for(&settings);
        for name in ["command.execute", "job.start"] {
            let tool = defs.iter().find(|d| d["function"]["name"] == name).unwrap();
            let params = &tool["function"]["parameters"];
            let example = crate::prompts::command_example(params).unwrap();
            let mut args: Value = serde_json::from_str(&example).unwrap();
            crate::tools::normalize_command_args(&mut args);
            let decoded: CommandArgs = decode(&args).unwrap();
            assert_eq!(decoded.scripts[0].executor, "pwsh");
            assert_eq!(
                decoded.scripts[0].args,
                ["-NoProfile", "-Command", "Get-Location"]
            );
            assert!(decoded.escalate.is_none());
        }
    }

    #[tokio::test]
    async fn windows_command_execution_runs_cmd_and_enforces_timeout_via_job_object() {
        let dir = tempfile::tempdir().expect("tempdir");
        let comspec = std::env::var_os("COMSPEC")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        let mut settings = ToolSettings::default();
        settings.executors.insert(
            "cmd".to_owned(),
            ExecutorSpec {
                program: comspec,
                env_allowlist: vec!["PATH".to_owned()],
            },
        );
        let host = ToolHost::new(dir.path(), settings).expect("ToolHost::new");

        let plan = host
            .prepare_with_mode(
                Uuid::new_v4(),
                "command.execute",
                json!({"executor": "cmd", "args": ["/C", "echo hello-win"]}),
                PermissionMode::DangerFullAccess,
                &CancellationToken::new(),
                std::time::Instant::now() + Duration::from_secs(10),
            )
            .expect("prepare command");
        assert!(plan.allows_full_access_host_command());
        assert_eq!(
            plan.arguments,
            json!({"scripts":[{"executor":"cmd","args":["/C","echo hello-win"]}]})
        );
        let outcome = host
            .execute(plan, CancellationToken::new(), allow_start())
            .await;
        assert_eq!(outcome.status, "completed");
        assert_eq!(outcome.result["business_success"], true);
        let stdout = outcome.result["scripts"][0]["stdout"]["preview"]
            .as_str()
            .expect("stdout");
        assert!(
            stdout.contains("hello-win"),
            "unexpected stdout: {stdout:?}"
        );

        let nested =
            json!({"scripts":[{"executor":"cmd","args":["/C","echo ok"],"timeout_ms":240000}]});
        let prepared = host
            .prepare(Uuid::new_v4(), "command.execute", nested.clone())
            .unwrap();
        assert_eq!(prepared.arguments, nested);
        assert_eq!(plan_binding(&prepared.plan)["timeout_ms"], 240_000);
        let done = host
            .execute(prepared, CancellationToken::new(), allow_start())
            .await;
        assert_eq!(done.result["scripts"][0]["batch_timeout_ms"], 240_000);
        assert_eq!(done.result["scripts"][0]["timeout_ms"], 240_000);

        // Timeout terminates process tree cleanly via WindowsJob
        let timeout_plan = host
            .prepare(
                Uuid::new_v4(),
                "command.execute",
                json!({
                    "timeout_ms": 250,
                    "scripts": [{"executor": "cmd", "args": ["/C", "ping -n 10 127.0.0.1 >nul"]}]
                }),
            )
            .expect("prepare timeout");
        let timeout_out = host
            .execute(timeout_plan, CancellationToken::new(), allow_start())
            .await;
        assert_eq!(timeout_out.result["code"], "timeout");
        assert_eq!(timeout_out.result["scripts"][0]["reaped"], true);
    }

    #[test]
    fn windows_instructions_and_skills_load_natively() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path().join("AGENTS.md"),
            "# Project Rules\nBe concise.\n",
        )
        .expect("agents");
        fs::create_dir_all(dir.path().join("sub")).expect("sub");
        fs::write(dir.path().join("sub").join("AGENTS.md"), "# Sub Rules\n").expect("sub agents");
        let scopes = BTreeSet::from([PathBuf::from("sub")]);
        let loaded = crate::instructions::load(dir.path(), &scopes, None);
        assert!(
            loaded.snapshot().valid,
            "{:?}",
            loaded.snapshot().diagnostics
        );
        assert_eq!(loaded.snapshot().sources.len(), 2);
        assert_eq!(loaded.snapshot().sources[0].path, "AGENTS.md");
        assert_eq!(loaded.snapshot().sources[1].path, "sub/AGENTS.md");

        let skill_dir = dir.path().join(".agents").join("skills").join("demo");
        fs::create_dir_all(skill_dir.join("refs")).expect("skill dir");
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo Windows skill\n---\nHello skill body.\n",
        )
        .expect("SKILL.md");
        fs::write(skill_dir.join("refs").join("note.txt"), "reference note").expect("ref");
        let catalog =
            crate::skills::load(dir.path(), None, &crate::skills::SkillSettings::default());
        let body = catalog.body("project:demo").expect("project skill");
        assert!(body.content.contains("Hello skill body."));
        let res = catalog
            .resource("project:demo", "refs/note.txt")
            .expect("project resource");
        assert_eq!(res.content, "reference note");
        let office = catalog
            .resource("builtin:office", "scripts/inspect_office.py")
            .expect("builtin office resource");
        assert!(office.bytes > 0);
    }

    #[tokio::test]
    async fn windows_hard_links_are_rejected_and_omitted_from_listings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let host = ToolHost::new(dir.path(), ToolSettings::default()).expect("ToolHost::new");
        fs::write(dir.path().join("linked.txt"), "linked").expect("write linked");
        fs::hard_link(dir.path().join("linked.txt"), dir.path().join("alias.txt"))
            .expect("hard link");
        fs::write(dir.path().join("plain.txt"), "plain").expect("write plain");

        for path in ["alias.txt", "linked.txt"] {
            let error = host
                .prepare(Uuid::new_v4(), "file.read", json!({"path": path}))
                .unwrap_err();
            assert_eq!(error.code, "hard_link_unsupported", "path {path}");
        }

        let list = host
            .prepare(Uuid::new_v4(), "file.list", json!({}))
            .expect("prepare list");
        let list_out = host
            .execute(list, CancellationToken::new(), allow_start())
            .await;
        assert_eq!(list_out.status, "completed");
        let names: Vec<&str> = list_out.result["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter_map(|entry| entry["name"].as_str())
            .collect();
        assert_eq!(names, vec!["plain.txt"]);

        let glob = host
            .prepare(Uuid::new_v4(), "file.glob", json!({"pattern": "*"}))
            .expect("prepare glob");
        let glob_out = host
            .execute(glob, CancellationToken::new(), allow_start())
            .await;
        assert_eq!(glob_out.status, "completed");
        let paths: Vec<&str> = glob_out.result["entries"]
            .as_array()
            .expect("glob entries")
            .iter()
            .filter_map(|entry| entry["path"].as_str())
            .collect();
        assert_eq!(paths, vec!["plain.txt"]);
    }

    #[tokio::test]
    async fn windows_path_normalization_bypass_and_reserved_names_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let host = ToolHost::new(dir.path(), ToolSettings::default()).expect("ToolHost::new");
        fs::write(dir.path().join("normal.txt"), "normal").expect("write normal");
        for path in [
            ".env ",
            "foo.key.",
            ".env::$DATA",
            "NUL.txt",
            "nul",
            "COM1.log",
            "aux",
            "dir./file.txt",
            "bad\u{1}name.txt",
        ] {
            let error = host
                .prepare(Uuid::new_v4(), "file.read", json!({"path": path}))
                .unwrap_err();
            assert_eq!(error.code, "invalid_path_component", "path {path:?}");
        }
        let error = host
            .prepare(
                Uuid::new_v4(),
                "file.write",
                json!({"path": ".env ", "content": "fake", "create_new": true}),
            )
            .unwrap_err();
        assert_eq!(error.code, "invalid_path_component");
        assert!(!dir.path().join(".env").exists());
        assert_eq!(
            host.prepare(Uuid::new_v4(), "file.read", json!({"path": ".env"}))
                .unwrap_err()
                .code,
            "sensitive_path_denied"
        );
        let plan = host
            .prepare(Uuid::new_v4(), "file.read", json!({"path": "normal.txt"}))
            .expect("normal path");
        let outcome = host
            .execute(plan, CancellationToken::new(), allow_start())
            .await;
        assert_eq!(outcome.status, "completed");
        assert_eq!(outcome.result["preview"], "normal");
    }

    #[test]
    fn windows_rejects_utf16_command_line_and_environment_overflow() {
        let dir = tempfile::tempdir().expect("tempdir");
        let comspec = std::env::var_os("COMSPEC")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        let mut settings = ToolSettings::default();
        settings.executors.insert(
            "cmd".to_owned(),
            ExecutorSpec {
                program: comspec,
                env_allowlist: vec!["TEST_VALUE".to_owned(), "TEST_VALUE2".to_owned()],
            },
        );
        let host = ToolHost::new(dir.path(), settings).expect("ToolHost::new");

        // A single plain MAX_ARG (16,384) argument fits well within Win32's
        // 32,767 UTF-16 command-line limit and must be accepted.
        host.prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts": [{
                "executor": "cmd",
                "args": ["a".repeat(MAX_ARG)]
            }]}),
        )
        .expect("single plain MAX_ARG arg must fit within 32,767 UTF-16 units");

        // Two MAX_ARG arguments exceed Win32's 32,767 UTF-16 command-line limit.
        let argv_error = host
            .prepare(
                Uuid::new_v4(),
                "command.execute",
                json!({"scripts": [{
                    "executor": "cmd",
                    "args": ["a".repeat(MAX_ARG), "b".repeat(MAX_ARG)]
                }]}),
            )
            .unwrap_err();
        assert_eq!(argv_error.code, "argv_too_large");

        let env_error = host
            .prepare(
                Uuid::new_v4(),
                "command.execute",
                json!({"scripts": [{
                    "executor": "cmd",
                    "args": ["/C", "exit", "0"],
                    "env": {
                        "TEST_VALUE": "b".repeat(16_374),
                        "TEST_VALUE2": "c".repeat(16_373)
                    }
                }]}),
            )
            .unwrap_err();
        assert_eq!(env_error.code, "environment_too_large");
    }

    #[test]
    fn windows_definitions_describe_host_job_object_semantics() {
        let dir = tempfile::tempdir().expect("tempdir");
        let host = ToolHost::new(dir.path(), ToolSettings::default()).expect("ToolHost::new");
        let definitions = host.definitions();
        let function = |name: &str| {
            definitions
                .iter()
                .find(|definition| definition["function"]["name"] == name)
                .expect("definition")["function"]
                .clone()
        };
        for name in ["command.execute", "job.start"] {
            let description = function(name)["description"]
                .as_str()
                .expect("description")
                .to_owned();
            for required in [
                "Windows host",
                "no OS sandbox",
                "Job Object",
                "workspace-relative",
            ] {
                assert!(description.contains(required), "{name} missing {required}");
            }
            assert!(!description.contains("/workspace"), "{name}: {description}");
            let lower = description.to_ascii_lowercase();
            assert!(!lower.contains("bwrap"), "{name}: {description}");
            assert!(!lower.contains("bubblewrap"), "{name}: {description}");
            assert!(!lower.contains("read-only view"), "{name}: {description}");
            assert!(!lower.contains("mount"), "{name}: {description}");
        }
    }

    #[test]
    fn walk_name_limits_count_utf16_code_units() {
        let multibyte = "中".repeat(200);
        assert_eq!(multibyte.len(), 600);
        assert!(!skip_walk_name(&multibyte));
        assert!(skip_walk_name(&"a".repeat(256)));
        assert!(skip_walk_name(".hidden"));
        assert!(skip_walk_name(".env"));
        assert!(!skip_walk_name("normal.txt"));
    }

    #[test]
    fn read_dir_optional_skips_missing_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            read_dir_optional(&dir.path().join("missing"))
                .expect("missing")
                .is_none()
        );
        assert!(read_dir_optional(dir.path()).expect("present").is_some());
    }

    #[test]
    fn command_path_checks_never_join_a_workspace_argument_to_the_next_flag() {
        let root = Path::new(r"C:\repo");
        let cwd = DirectoryTarget {
            requested: ".".into(),
            resolved: PathBuf::new(),
            absolute: root.to_owned(),
        };
        let risks = command_risks(
            Path::new(r"C:\Windows\System32\tree.exe"),
            &[r"C:\repo".into(), "/F".into()],
            &BTreeMap::new(),
            &cwd,
            root,
            &Protection::default(),
        );
        assert!(
            !risks.iter().any(|r| r == "command_cross_workspace"),
            "{risks:?}"
        );
    }

    #[test]
    fn windows_full_access_waives_ordinary_commands_but_gates_high_risk_commands() {
        let dir = tempfile::tempdir().expect("tempdir");
        let protected = tempfile::Builder::new()
            .prefix("temp.{id}")
            .tempdir()
            .expect("protected");
        let protected_space = tempfile::Builder::new()
            .prefix("files [project]")
            .tempdir()
            .expect("protected with spaces");
        let comspec = std::env::var_os("COMSPEC")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        let mut settings = ToolSettings::default();
        settings.executors.insert(
            "cmd".to_owned(),
            ExecutorSpec {
                program: comspec.clone(),
                env_allowlist: Vec::new(),
            },
        );
        let ps = PathBuf::from(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe");
        let ps_program = if ps.is_file() { ps } else { comspec.clone() };
        settings.executors.insert(
            "powershell".to_owned(),
            ExecutorSpec {
                program: ps_program,
                env_allowlist: Vec::new(),
            },
        );
        let mut host = ToolHost::new(dir.path(), settings).expect("ToolHost::new");
        host.protect(protected.path()).expect("protect");
        host.protect(protected_space.path()).expect("protect");

        let prepare_full = |executor: &str, args: &[&str]| {
            host.prepare_with_mode(
                Uuid::new_v4(),
                "command.execute",
                json!({"scripts": [{"executor": executor, "args": args}]}),
                PermissionMode::DangerFullAccess,
                &CancellationToken::new(),
                std::time::Instant::now() + std::time::Duration::from_secs(10),
            )
            .expect("prepare_with_mode")
        };

        // Ordinary local dev commands are waived under danger-full-access.
        for (exec, args) in [
            ("cmd", vec!["/C", "echo ok"]),
            ("cmd", vec!["/C", "dir"]),
            ("powershell", vec!["-NoProfile", "-Command", "cargo test"]),
        ] {
            let prepared = prepare_full(exec, &args);
            assert!(
                prepared.allows_full_access_host_command(),
                "ordinary command should waive approval under danger-full-access: {args:?}, reasons={:?}",
                prepared.risk_reasons
            );
        }

        // High-risk commands must still require manual approval under danger-full-access.
        let protected_target = protected.path().join("key.txt").display().to_string();
        let gated_cases: Vec<(&str, Vec<String>, &str)> = vec![
            (
                "cmd",
                vec!["/C".into(), "rmdir /s /q build".into()],
                "command_deletion",
            ),
            (
                "cmd",
                vec!["/C".into(), "del /f /s /q temp.txt".into()],
                "command_deletion",
            ),
            (
                "powershell",
                vec!["-Command".into(), "Remove-Item -Recurse -Force dist".into()],
                "command_deletion",
            ),
            (
                "cmd",
                vec!["/C".into(), "git reset --hard HEAD~1".into()],
                "command_deletion",
            ),
            (
                "cmd",
                vec!["/C".into(), "reg delete HKCU\\Software\\Test /f".into()],
                "command_privilege_or_permissions",
            ),
            (
                "cmd",
                vec!["/C".into(), "icacls . /grant Everyone:F".into()],
                "command_privilege_or_permissions",
            ),
            (
                "powershell",
                vec!["-Command".into(), "iwr https://example.com".into()],
                "command_network_or_url",
            ),
            (
                "cmd",
                vec!["/C".into(), "git push origin main".into()],
                "command_network_or_url",
            ),
            (
                "powershell",
                vec![
                    "-Command".into(),
                    r"Get-Content C:\Users\me\.ssh\id_rsa".into(),
                ],
                "command_credentials",
            ),
            (
                "cmd",
                vec!["/C".into(), format!("type {protected_target}")],
                "command_protected_target",
            ),
            (
                "cmd",
                vec![
                    "/C".into(),
                    format!(
                        r#"type "{}""#,
                        protected_space.path().join("key.txt").display()
                    ),
                ],
                "command_protected_target",
            ),
            (
                "cmd",
                vec!["/C".into(), r"type ..\outside.txt".into()],
                "command_cross_workspace",
            ),
            (
                "powershell",
                vec!["-EncodedCommand".into(), "SQBFAFgA".into()],
                "command_indirect_execution",
            ),
            (
                "powershell",
                vec!["-NoProfile".into(), "-e".into(), "SQBFAFgA".into()],
                "command_indirect_execution",
            ),
            (
                "cmd",
                vec![
                    "/C".into(),
                    "powershell -ExecutionPolicy Bypass -e SQBFAFgA".into(),
                ],
                "command_indirect_execution",
            ),
            (
                "cmd",
                vec!["/C".into(), r"type \Windows\win.ini".into()],
                "command_cross_workspace",
            ),
            (
                "cmd",
                vec!["/C".into(), "type D:secret.txt".into()],
                "command_cross_workspace",
            ),
            (
                "cmd",
                vec!["/C".into(), "format D: /q".into()],
                "command_deletion",
            ),
            (
                "powershell",
                vec!["-Command".into(), "iex $payload".into()],
                "command_indirect_execution",
            ),
        ];
        for (exec, args, expected_reason) in gated_cases {
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let prepared = prepare_full(exec, &arg_refs);
            assert!(
                !prepared.allows_full_access_host_command(),
                "high-risk command MUST NOT auto-approve under danger-full-access: {args:?}, reasons={:?}",
                prepared.risk_reasons
            );
            assert!(
                prepared.risk_reasons.iter().any(|r| r == expected_reason),
                "expected reason '{expected_reason}' for {args:?}, got {:?}",
                prepared.risk_reasons
            );
        }

        // Benign commands must not false-positive on `format`, `//`, or `-en` inside scripts.
        for (exec, args) in [
            ("cmd", vec!["/C", "ruff format ."]),
            ("cmd", vec!["/C", r#"rg "// TODO" src"#]),
            (
                "powershell",
                vec!["-NoProfile", "-Command", "Get-Content foo.txt -en utf8"],
            ),
        ] {
            let prepared = prepare_full(exec, &args);
            assert!(
                prepared.allows_full_access_host_command(),
                "benign command should auto-approve under danger-full-access: {args:?}, reasons={:?}",
                prepared.risk_reasons
            );
        }
    }

    #[test]
    fn absolute_parent_traversal_is_rejected_and_in_workspace_dotdot_resolves_correctly() {
        let dir = tempfile::tempdir().unwrap();
        let root = canonicalize_normalized(dir.path()).unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("README.md"), b"root-readme").unwrap();
        fs::write(root.join("sub").join("README.md"), b"sub-readme").unwrap();

        let host = ToolHost::new(&root, ToolSettings::default()).unwrap();
        let escape = format!(r"{}\..\outside.txt", root.display());
        let err = host
            .prepare(Uuid::new_v4(), "file.read", json!({"path": escape}))
            .unwrap_err();
        assert_eq!(err.code, "outside_workspace");

        let in_ws = format!(r"{}\sub\..\README.md", root.display());
        let prepared = host
            .prepare(Uuid::new_v4(), "file.read", json!({"path": in_ws}))
            .unwrap();
        let outcome = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(host.execute(prepared, CancellationToken::new(), Box::new(|| Ok(()))));
        assert_eq!(outcome.status, "completed");
        assert_eq!(outcome.result["preview"], "root-readme");
    }

    #[test]
    fn baseline_env_keys_cannot_be_model_overridden_and_nonexistent_home_escape_fails_closed() {
        assert!(!crate::tools::safe_environment_name("CARGO_HOME"));
        assert!(!crate::tools::safe_environment_name("USERPROFILE"));
        assert!(crate::tools::safe_inherited_environment_name("CARGO_HOME"));
        assert!(crate::tools::safe_inherited_environment_name("USERPROFILE"));
        assert!(crate::tools::safe_inherited_environment_name(
            "ProgramFiles(x86)"
        ));

        let protection = Protection::default();
        assert!(!is_non_sensitive_home_path(
            Path::new(r"C:\Windows\System32\nonexistent.txt"),
            &protection
        ));
        if let Some(home) = user_home_dir() {
            assert!(!is_non_sensitive_home_path(
                &home.join(".ssh").join("future_key"),
                &protection
            ));
            assert!(!is_non_sensitive_home_path(
                &home.join(r"AppData\Roaming\GitHub CLI\hosts.yml"),
                &protection
            ));
            assert!(is_non_sensitive_home_path(
                &home.join("nonexistent-safe-notes-pa-test.txt"),
                &protection
            ));
        }
    }

    #[test]
    fn selected_home_dir_reader_hides_extra_excluded_roots_and_sensitive_children() {
        let Some(home) = user_home_dir() else {
            return;
        };
        let ws = tempfile::tempdir().unwrap();
        let probe_parent = tempfile::tempdir_in(&home).unwrap();
        let safe_dir = probe_parent.path().join("safe");
        let extra_skill_root = probe_parent.path().join("skills-secret");
        fs::create_dir_all(&safe_dir).unwrap();
        fs::create_dir_all(&extra_skill_root).unwrap();
        fs::write(safe_dir.join("ok.txt"), b"hello").unwrap();
        fs::write(extra_skill_root.join("secret.md"), b"SKILL_SECRET").unwrap();

        let host = ToolHost::new(ws.path(), ToolSettings::default()).unwrap();
        let reader = host
            .selected_home_dir_reader(probe_parent.path(), std::slice::from_ref(&extra_skill_root))
            .unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        assert_eq!(
            reader
                .prepare(Uuid::new_v4(), "file.read", json!({"path":"safe/ok1.txt"}))
                .err()
                .unwrap()
                .code,
            "not_found"
        );
        let list_plan = reader
            .prepare(Uuid::new_v4(), "file.list", json!({"path": "."}))
            .unwrap();
        let list_out =
            rt.block_on(reader.execute(list_plan, CancellationToken::new(), Box::new(|| Ok(()))));
        assert_eq!(list_out.status, "completed");
        let names: Vec<&str> = list_out.result["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["name"].as_str())
            .collect();
        assert!(names.contains(&"safe"), "{names:?}");
        assert!(!names.contains(&"skills-secret"), "{names:?}");

        let search_plan = reader
            .prepare(
                Uuid::new_v4(),
                "file.search",
                json!({"path": ".", "query": "SKILL_SECRET"}),
            )
            .unwrap();
        let search_out =
            rt.block_on(reader.execute(search_plan, CancellationToken::new(), Box::new(|| Ok(()))));
        assert_eq!(search_out.status, "completed");
        assert_eq!(search_out.result["matches"].as_array().unwrap().len(), 0);
    }
}
