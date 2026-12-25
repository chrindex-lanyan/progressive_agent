//! Launch one isolated, disposable browser for an approved origin. Never
//! discover remote debugging endpoints on the host or reuse a user profile.
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tempfile::TempDir;
use tokio::{
    fs,
    process::{Child, Command},
    time::sleep,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use uuid::Uuid;

use crate::Result;

pub(super) type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

fn executable() -> Option<PathBuf> {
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
    candidates.into_iter().find(|p| p.is_file())
}

pub(super) struct Instance {
    pub child: Child,
    pub headed: bool,
    _profile: TempDir,
    pub forward: Option<crate::forward::Forward>,
}

fn endpoint(port_file: &str) -> Option<String> {
    let mut lines = port_file.lines();
    let port = lines.next()?.parse::<u16>().ok()?;
    let id = lines
        .next()?
        .strip_prefix("/devtools/browser/")?
        .parse::<Uuid>()
        .ok()?;
    Some(format!("ws://127.0.0.1:{port}/devtools/browser/{id}"))
}

pub(super) async fn launch(
    dir: &Path,
    headless: bool,
    forward: Option<crate::forward::Forward>,
) -> Result<(Instance, Socket)> {
    let browser = executable().ok_or("browser_unavailable")?;
    let profile = tempfile::Builder::new()
        .prefix("profile-")
        .tempdir_in(dir)
        .map_err(|_| "browser_launch_failed")?;
    let port_file = profile.path().join("DevToolsActivePort");
    let desktop = cfg!(windows)
        || cfg!(target_os = "macos")
        || std::env::var_os("DISPLAY").is_some()
        || std::env::var_os("WAYLAND_DISPLAY").is_some();
    let headed = desktop && !headless;
    let mut command = Command::new(browser);
    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .arg(format!("--user-data-dir={}", profile.path().display()))
        .args([
            "--remote-debugging-address=127.0.0.1",
            "--remote-debugging-port=0",
            "--no-first-run",
            "--no-default-browser-check",
            "--incognito",
            "--disable-sync",
            "--disable-extensions",
            "--disable-background-networking",
            "--disable-default-apps",
            "--disable-component-update",
            "--disable-notifications",
            "--disable-save-password-bubble",
            "--disable-session-crashed-bubble",
            "--window-size=1280,800",
        ]);
    if let Some(route) = &forward {
        command.arg("--no-proxy-server").arg(route.resolver_rule());
    }
    if headed {
        command.arg("--start-minimized");
    } else {
        command.arg("--headless=new");
    }
    let mut child = command
        .arg("about:blank")
        .spawn()
        .map_err(|_| "browser_launch_failed")?;
    loop {
        if child
            .try_wait()
            .map_err(|_| "browser_launch_failed")?
            .is_some()
        {
            return Err("browser_launch_failed");
        }
        if let Ok(data) = fs::read_to_string(&port_file).await
            && let Some(url) = endpoint(&data)
        {
            let (socket, _) = connect_async(url)
                .await
                .map_err(|_| "browser_launch_failed")?;
            return Ok((
                Instance {
                    child,
                    headed,
                    _profile: profile,
                    forward,
                },
                socket,
            ));
        }
        sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_profile_port_file_cannot_supply_another_host() {
        assert!(endpoint("80\nwss://example.org/").is_none());
        assert!(endpoint("80\n/devtools/browser/uuid?url").is_none());
        let id = Uuid::new_v4();
        assert_eq!(
            endpoint(&format!("31722\r\n/devtools/browser/{id}")),
            Some(format!("ws://127.0.0.1:31722/devtools/browser/{id}"))
        );
    }
}
