//! Deterministic, shell-free executor discovery.
//!
//! The caller supplies the candidate names and PATH. Discovery only joins
//! fixed file names to absolute PATH entries, resolves symlinks, and accepts
//! regular files that are executable on this platform. It never invokes a
//! shell, parses a command line, writes settings, or looks at environment
//! values other than the supplied PATH.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::PathBuf;

use super::{ExecutorSpec, ToolSettings};

/// Fixed discovery order. Callers that display results must preserve it.
pub const CANDIDATES: [&str; 7] = ["python3", "bash", "sh", "zsh", "cmd", "powershell", "pwsh"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiscoveredExecutor {
    pub name: String,
    pub program: PathBuf,
}

/// Discovers the fixed candidates from the process PATH.
pub(crate) fn discover_env() -> Vec<DiscoveredExecutor> {
    discover_candidates(
        std::env::var_os("PATH").as_deref(),
        &CANDIDATES,
        cfg!(windows),
    )
}

/// Pure scanning core used by tests with a fake PATH and candidate list.
pub(crate) fn discover_candidates(
    path: Option<&OsStr>,
    candidates: &[&str],
    windows: bool,
) -> Vec<DiscoveredExecutor> {
    let Some(path) = path else {
        return Vec::new();
    };
    let directories: Vec<PathBuf> = std::env::split_paths(path)
        .filter(|directory| !directory.as_os_str().is_empty() && directory.is_absolute())
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    let mut found = Vec::new();
    for name in candidates {
        if name.is_empty() || !seen.insert((*name).to_owned()) {
            continue;
        }
        let file_names: Vec<String> = if windows {
            if *name == "python3" {
                vec!["python3.exe".to_owned(), "python.exe".to_owned()]
            } else {
                vec![format!("{name}.exe")]
            }
        } else {
            vec![(*name).to_owned()]
        };
        'dirs: for directory in &directories {
            for file_name in &file_names {
                let candidate = directory.join(file_name);
                let Ok(resolved) = crate::platform::canonicalize_normalized(&candidate) else {
                    continue;
                };
                if !resolved.is_absolute() {
                    continue;
                }
                let Ok(metadata) = std::fs::metadata(&resolved) else {
                    continue;
                };
                if !metadata.is_file() || !is_executable(&metadata, windows) {
                    continue;
                }
                found.push(DiscoveredExecutor {
                    name: (*name).to_owned(),
                    program: resolved,
                });
                break 'dirs;
            }
        }
    }
    found
}

fn is_executable(metadata: &std::fs::Metadata, windows: bool) -> bool {
    if windows {
        // Skip 0-byte WindowsApps Store execution alias stubs.
        return metadata.len() != 0;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = (metadata, windows);
        false
    }
}

/// Check the registered interpreter in the startup snapshot, without invoking
/// it or registering a launcher as an additional executor.
#[cfg(any(windows, test))]
pub(super) fn windows_python_status(
    executors: &[serde_json::Value],
    path: Option<&OsStr>,
) -> &'static str {
    let python = ["python3", "python"]
        .iter()
        .find_map(|name| executors.iter().find(|item| item["name"] == *name));
    if let Some(item) = python {
        let present = item["program"]
            .as_str()
            .and_then(|program| std::fs::metadata(program).ok())
            .is_some_and(|meta| meta.is_file() && is_executable(&meta, true));
        return match (item["source"] == "explicit", present) {
            (true, true) => "configured",
            (false, true) => "detected",
            (_, false) => "path_missing",
        };
    }
    if discover_candidates(path, &["py"], true).is_empty() {
        "missing"
    } else {
        "launcher_only"
    }
}

/// Adds only missing names and reports every effective executor's source.
/// Explicit entries always win and their program/env policy is untouched.
pub(crate) fn merge_discovered(
    settings: &mut ToolSettings,
    detected: Vec<DiscoveredExecutor>,
) -> BTreeMap<String, &'static str> {
    let mut sources = BTreeMap::new();
    for name in settings.executors.keys() {
        sources.insert(name.clone(), "explicit");
    }
    for executor in detected {
        if settings.executors.len() >= 64 {
            break;
        }
        if settings.executors.contains_key(&executor.name) {
            continue;
        }
        settings.executors.insert(
            executor.name.clone(),
            ExecutorSpec {
                program: executor.program,
                env_allowlist: vec!["PATH".to_owned()],
            },
        );
        sources.insert(executor.name, "detected");
    }
    sources
}

/// Ordered name/program/source view for the read-only discovery RPC. Candidate
/// names come first in fixed order; other explicit names follow alphabetically.
pub(crate) fn executor_view(
    settings: &ToolSettings,
    sources: &BTreeMap<String, &'static str>,
) -> Vec<serde_json::Value> {
    let mut names = Vec::with_capacity(settings.executors.len());
    for name in CANDIDATES {
        if settings.executors.contains_key(name) {
            names.push(name.to_owned());
        }
    }
    for name in settings.executors.keys() {
        if !names.iter().any(|seen| seen == name) {
            names.push(name.clone());
        }
    }
    names
        .into_iter()
        .filter_map(|name| {
            let spec = settings.executors.get(&name)?;
            let source = sources.get(&name).copied().unwrap_or("explicit");
            Some(serde_json::json!({
                "name": name,
                "program": spec.program,
                "source": source,
            }))
        })
        .collect()
}

#[cfg(test)]
#[path = "../../tests/unit/tools/discovery.rs"]
mod tests;
