//! Same read-only, host-side lookup for the registry and the actual launcher.
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub(super) fn executable() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(windows)]
    {
        let mut roots: Vec<_> = ["ProgramFiles", "LOCALAPPDATA"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from)
            .collect();
        if let Some(programs) = std::env::var_os("ProgramFiles")
            && let Some(parent) = Path::new(&programs).parent()
        {
            roots.push(parent.join("Program Files (x86)"));
        }
        // Prefer the browser across all installation roots, including x86 Edge.
        for path in [
            "Microsoft/Edge/Application/msedge.exe",
            "Chromium/Application/chrome.exe",
            "Google/Chrome/Application/chrome.exe",
        ] {
            candidates.extend(roots.iter().map(|root| root.join(path)));
        }
    }
    #[cfg(target_os = "macos")]
    for path in [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    ] {
        candidates.push(PathBuf::from(path));
    }
    #[cfg(unix)]
    {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let dirs: Vec<_> = std::env::split_paths(&path)
            .filter(|dir| dir.is_absolute())
            .collect();
        for name in [
            "chromium",
            "chromium-browser",
            "google-chrome",
            "google-chrome-stable",
            "microsoft-edge",
            "microsoft-edge-stable",
        ] {
            candidates.extend(dirs.iter().map(|dir| dir.join(name)));
        }
    }
    candidates.into_iter().find(|path| runnable(path))
}

fn runnable(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    meta.is_file()
}

pub(super) fn dependency() -> Value {
    // Expose no filesystem paths or shell output to clients.
    let browser = executable().map(|path| match path.file_stem().and_then(|s| s.to_str()) {
        Some("msedge" | "microsoft-edge" | "microsoft-edge-stable" | "Microsoft Edge") => "Edge",
        Some("chrome") if path.ends_with("Chromium/Application/chrome.exe") => "Chromium",
        Some("chromium" | "chromium-browser" | "Chromium") => "Chromium",
        _ => "Chrome",
    });
    let mut result = json!({"platform":std::env::consts::OS,"browser":browser});
    if cfg!(target_os = "linux")
        && browser.is_none()
        && let Ok(release) = std::fs::read_to_string("/etc/os-release")
    {
        result["distribution"] = json!(distribution(&release));
    }
    result
}

fn distribution(release: &str) -> &'static str {
    let ids: Vec<_> = release
        .lines()
        .filter_map(|line| {
            line.strip_prefix("ID=")
                .or_else(|| line.strip_prefix("ID_LIKE="))
        })
        .flat_map(|id| id.trim_matches(['"', '\'']).split_whitespace())
        .collect();
    if ids.contains(&"ubuntu") {
        "ubuntu"
    } else if ids.contains(&"debian") {
        "debian"
    } else if ids
        .iter()
        .any(|id| matches!(*id, "rhel" | "centos" | "fedora"))
    {
        "rpm"
    } else {
        "other"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_hints_follow_distribution() {
        assert_eq!(distribution("ID=ubuntu\nID_LIKE=debian"), "ubuntu");
        assert_eq!(distribution("ID=debian"), "debian");
        assert_eq!(distribution("ID_LIKE=\"rhel fedora\""), "rpm");
        assert_eq!(distribution("ID=arch"), "other");
    }

    #[cfg(unix)]
    #[test]
    fn skip_non_executable_files_and_directories() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("chromium");
        std::fs::write(&file, "").unwrap();
        assert!(!runnable(dir.path()));
        assert!(!runnable(&file));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(runnable(&file));
    }
}
