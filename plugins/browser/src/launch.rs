//! Launch one isolated, disposable browser for an approved origin. Never
//! discover remote debugging endpoints on the host or reuse a user profile.
use std::path::Path;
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
use crate::executable::executable;

pub(super) type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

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
    proxy: &pa_plugin_protocol::workspace::BrowserProxy,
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
    } else if proxy.server.is_empty() {
        command.arg("--no-proxy-server");
    } else {
        command
            .arg(format!("--proxy-server={}", proxy.server))
            .arg(format!("--proxy-bypass-list={}", proxy.bypass));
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
