use std::path::{Path, PathBuf};
use std::process::Command;

fn valid_version(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix('v').unwrap_or(trimmed);
    if !stripped.is_empty()
        && stripped.len() <= 64
        && stripped
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
    {
        Some(stripped.to_string())
    } else {
        None
    }
}

fn git_output(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn emit_git_rerun(manifest_dir: &Path) {
    let mut dirs = Vec::new();
    for flag in ["--git-dir", "--git-common-dir"] {
        if let Some(raw) = git_output(manifest_dir, &["rev-parse", flag]) {
            let p = PathBuf::from(&raw);
            let abs = if p.is_absolute() {
                p
            } else {
                manifest_dir.join(p)
            };
            if !dirs.contains(&abs) {
                dirs.push(abs);
            }
        }
    }
    for git_dir in dirs {
        for rel in ["HEAD", "packed-refs", "refs/tags"] {
            let candidate = git_dir.join(rel);
            if candidate.exists() {
                println!("cargo:rerun-if-changed={}", candidate.display());
            }
        }
    }
}

fn resolve_version(manifest_dir: &Path) -> String {
    if let Some(ver) = std::env::var("PA_BUILD_VERSION")
        .ok()
        .and_then(|v| valid_version(&v))
    {
        return ver;
    }
    if let Some(ver) = git_output(manifest_dir, &["describe", "--tags", "--abbrev=0"])
        .and_then(|t| valid_version(&t))
    {
        return ver;
    }
    std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string())
}

fn main() {
    println!("cargo:rerun-if-env-changed=PA_BUILD_VERSION");
    // Tauri compiles the Windows icon into the executable's resource table.
    println!("cargo:rerun-if-changed=icons");
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    emit_git_rerun(&manifest_dir);
    let version = resolve_version(&manifest_dir);
    println!("cargo:rustc-env=PA_APP_VERSION={version}");
    tauri_build::build();
}
