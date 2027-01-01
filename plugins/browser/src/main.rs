#![forbid(unsafe_code)]
//! The daemon accepts tool calls and a separate UI-only control channel.
//! Only explicit navigation or a user-requested blank page check may start a browser.

mod cdp;
mod check;
mod executable;
mod forward;
mod launch;

use futures_util::StreamExt;
use pa_plugin_protocol::{MAX_FRAME_BYTES, RpcError, failure, success};
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, sync::Arc};
use tokio::{
    io::{AsyncWriteExt, Stdout},
    sync::{Mutex, mpsc, watch},
    task::JoinSet,
};
use tokio_util::codec::{FramedRead, LinesCodec};
use url::Url;
use uuid::Uuid;

type Result<T> = std::result::Result<T, &'static str>;
const INVALID: &str = "browser_invalid_input";
const DENIED: &str = "browser_origin_denied";
const CLOSED: &str = "browser_disconnected";

/// Exact HTTP origin, including the effective port. A trusted host port is
/// excluded even via an alternate hostname. Only the SSH bridge requires loopback.
fn address(raw: &str, local_only: bool, webui_port: Option<u16>) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| DENIED)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || raw.split_once("://").is_none_or(|(_, rest)| {
            rest.split(['/', '?', '#'])
                .next()
                .is_some_and(|authority| authority.contains('@'))
        })
        || webui_port == url.port_or_known_default()
        || (local_only && !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
    {
        return Err(DENIED);
    }
    Ok(url)
}

fn action(args: &Value, human: bool) -> Result<&str> {
    let op = args["action"].as_str().ok_or(INVALID)?;
    match (human, op) {
        (_, "close" | "navigate" | "click" | "type")
        | (true, "takeover" | "release" | "show" | "frame" | "key" | "scroll")
        | (false, "snapshot" | "screenshot" | "console" | "network") => Ok(op),
        _ => Err(INVALID),
    }
}

struct Session {
    dir: PathBuf,
    headless: bool,
    page: Option<cdp::Page>,
}

impl Session {
    async fn execute(&mut self, job: Job) -> Result<Value> {
        let Some(mut cancel) = job.cancel else {
            return self.invoke(&job.request).await;
        };
        if cancel.has_changed().unwrap_or(true) {
            return Err("browser_tool_cancelled");
        }
        tokio::select! {
            biased;
            _ = cancel.changed() => {
                if self.page.as_ref().is_some_and(|page| !page.takeover) {
                    self.close().await;
                }
                Err("browser_tool_cancelled")
            }
            result = self.invoke(&job.request) => result,
        }
    }

    async fn invoke(&mut self, request: &Value) -> Result<Value> {
        let p = &request["params"];
        let (args, human) = match request["method"].as_str() {
            Some("tool.invoke") if p["tool"] == "browser" => (&p["arguments"], false),
            Some("browser.control") => (p, true),
            _ => return Err(INVALID),
        };
        let webui_port = p["webui_port"].as_u64().and_then(|n| u16::try_from(n).ok());
        // A distinct internal action makes old browser plugins reject the
        // request instead of silently opening the same port on the PA host.
        let mut local_args;
        let (args, bridge) = if args["action"] == "navigate_ssh" {
            let route = serde_json::from_value::<pa_plugin_protocol::workspace::BrowserBridge>(
                p["ssh_bridge"].clone(),
            )
            .map_err(|_| INVALID)?;
            local_args = args.clone();
            local_args["action"] = json!("navigate");
            (&local_args, Some(route))
        } else {
            (args, None)
        };
        let op = action(args, human)?;
        // Follow-up actions use the page's existing route. Its remote port
        // can also happen to be the PA WebUI port on this machine.
        let forwarded = bridge.is_some()
            || (op != "navigate" && self.page.as_ref().is_some_and(|page| page.bridge.is_some()));
        let target = if !human || op == "navigate" {
            Some(address(
                args["url"].as_str().ok_or(INVALID)?,
                forwarded,
                if forwarded { None } else { webui_port },
            )?)
        } else {
            None
        };
        if self.page.as_ref().is_some_and(cdp::Page::stopped) {
            self.page = None;
        }
        if let Some(page) = &self.page {
            if !human && page.takeover {
                return Err("browser_human_control");
            }
            if !human
                && op != "navigate"
                && target
                    .as_ref()
                    .is_none_or(|url| url.origin() != page.origin)
            {
                return Err(DENIED);
            }
        }
        if op == "close" {
            self.close().await;
            return Ok(json!({"ok":true}));
        }
        if op == "navigate" {
            let url = target.as_ref().ok_or(INVALID)?;
            let proxy = if forwarded || p["browser_proxy"].is_null() {
                Default::default()
            } else {
                serde_json::from_value::<pa_plugin_protocol::workspace::BrowserProxy>(
                    p["browser_proxy"].clone(),
                )
                .map_err(|_| INVALID)?
            };
            if self.page.as_ref().is_none_or(|page| {
                page.origin != url.origin() || page.bridge != bridge || page.proxy != proxy
            }) {
                self.close().await;
                self.page = Some(
                    cdp::Page::open(
                        &self.dir,
                        self.headless,
                        url.origin(),
                        bridge,
                        webui_port,
                        proxy,
                    )
                    .await?,
                );
            }
        }
        let Some(page) = &mut self.page else {
            if op == "frame" {
                return Ok(json!({"active":false,"takeover":false}));
            }
            return Err("browser_not_active");
        };
        if human && matches!(op, "type" | "click" | "key" | "scroll") && !page.takeover {
            return Err("browser_takeover_required");
        }
        let result = page.command(args.clone(), human).await;
        if result.is_err() && op == "navigate" {
            self.close().await;
            return result;
        }
        if result.is_ok() && human {
            match op {
                "navigate" | "takeover" | "show" => page.takeover = true,
                "release" => page.takeover = false,
                _ => {}
            }
        }
        result
    }

    async fn close(&mut self) {
        if let Some(page) = self.page.take() {
            page.close().await;
        }
    }
}

type Output = Arc<Mutex<Stdout>>;

async fn write(output: &Output, response: Value) -> std::io::Result<()> {
    let mut line = response.to_string();
    if line.len() >= MAX_FRAME_BYTES {
        line = pa_plugin_protocol::response_too_large_line(response["id"].clone());
    }
    line.push('\n');
    let mut writer = output.lock().await;
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await
}

struct Job {
    request: Value,
    cancel: Option<watch::Receiver<()>>,
}

// Keep order within a session. A slow navigation must not block other
// sessions or prevent the host from cancelling that tool on the same pipe.
struct Queue {
    sender: mpsc::Sender<Job>,
    cancel: watch::Sender<()>,
}

fn cancel_tool(request: &Value) -> bool {
    request["method"] == "browser.control"
        && request["params"]["action"] == "close"
        && request["params"]["cancel_tool"] == true
}

impl Queue {
    fn start(
        mut session: Session,
        output: Output,
        tasks: &mut JoinSet<std::io::Result<()>>,
    ) -> Self {
        let (sender, mut jobs) = mpsc::channel::<Job>(16);
        let (cancel, _) = watch::channel(());
        tasks.spawn(async move {
            while let Some(job) = jobs.recv().await {
                if jobs.is_closed() {
                    break;
                }
                let id = job.request["id"].clone();
                let response = match session.execute(job).await {
                    Ok(value) => success(id, value),
                    Err(code) => failure(
                        id,
                        RpcError::new(if code == INVALID { -32602 } else { -32000 }, code),
                    ),
                };
                write(&output, response).await?;
                if session.page.is_none() && jobs.is_empty() {
                    break;
                }
            }
            session.close().await;
            Ok(())
        });
        Self { sender, cancel }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    let mut input = FramedRead::new(
        tokio::io::stdin(),
        LinesCodec::new_with_max_length(MAX_FRAME_BYTES),
    );
    let mut output = tokio::io::stdout();
    let Some(Ok(line)) = input.next().await else {
        return Ok(());
    };
    let Ok(bootstrap) = serde_json::from_str::<Value>(&line) else {
        return Ok(());
    };
    if bootstrap["type"] != "plugin.bootstrap" || bootstrap["id"] != "browser" {
        return Ok(());
    }
    #[cfg(windows)]
    if let Some(token) = bootstrap["desktop_browser"]
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        let _ = cdp::DESKTOP.set(token.to_owned());
    }
    let Some(dir) = bootstrap["data_dir"].as_str() else {
        return Ok(());
    };
    output.write_all(b"{\"type\":\"plugin.ready\"}\n").await?;
    output.flush().await?;
    let output = Arc::new(Mutex::new(output));
    let mut queues = HashMap::<Uuid, Queue>::new();
    let mut tasks = JoinSet::new();
    // Unix supervisors send SIGTERM to the entire plugin group at stdin
    // shutdown. Allow the ordinary close path to remove disposable profiles.
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(unix)]
    let input = input.take_until(async move { terminate.recv().await });
    tokio::pin!(input);
    while let Some(Ok(line)) = input.next().await {
        while let Some(result) = tasks.try_join_next() {
            result??;
        }
        queues.retain(|_, q| !q.sender.is_closed());
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let id = request["id"].clone();
        if let Err(error) = pa_plugin_protocol::validate_request(&request) {
            write(&output, failure(id, error)).await?;
            continue;
        }
        if request["method"] == "browser.check" {
            let output = output.clone();
            let dir = PathBuf::from(dir);
            tasks.spawn(
                async move { write(&output, success(id, check::dependency(&dir).await)).await },
            );
            continue;
        }
        let Some(session) = request["params"]["session_id"]
            .as_str()
            .and_then(|s| s.parse::<Uuid>().ok())
        else {
            write(&output, failure(id, RpcError::new(-32602, INVALID))).await?;
            continue;
        };
        if cancel_tool(&request) {
            // Acknowledge the signal directly. A human navigation at the
            // front of this queue must not delay a tool cancellation.
            if let Some(queue) = queues.get(&session) {
                let _ = queue.cancel.send(());
            }
            write(&output, success(id, json!({"ok":true}))).await?;
            continue;
        }
        let queue = queues.entry(session).or_insert_with(|| {
            Queue::start(
                Session {
                    dir: PathBuf::from(dir),
                    headless: bootstrap["config"]["headless"] != false,
                    page: None,
                },
                output.clone(),
                &mut tasks,
            )
        });
        let cancel = (request["method"] == "tool.invoke").then(|| queue.cancel.subscribe());
        if queue.sender.try_send(Job { request, cancel }).is_err() {
            write(&output, failure(id, RpcError::new(-32000, "browser_busy"))).await?;
        }
    }
    drop(queues);
    while let Some(result) = tasks.join_next().await {
        result??;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_is_canonical_and_not_sourced_from_the_page() {
        assert_eq!(
            address("https://example.org:443/a?b", false, Some(18080))
                .unwrap()
                .origin(),
            address("https://EXAMPLE.org/path", false, Some(18080))
                .unwrap()
                .origin()
        );
        for bad in [
            "javascript:alert(1)",
            "file:///tmp/file",
            "data:text/plain,ok",
            "chrome://settings",
            "https://user:pass@example.org",
            "https://@example.org",
            "http://localhost:18080",
            "http://127.1:18080",
            "http://[::1]:18080",
        ] {
            assert_eq!(address(bad, false, Some(18080)), Err(DENIED));
        }
        for bad in [
            "https://example.org",
            "https://localhost.example.org/",
            "https://127.0.0.2/",
        ] {
            assert_eq!(address(bad, true, None), Err(DENIED));
        }
        for url in [
            "http://localhost:8123",
            "http://127.0.0.1:8123",
            "http://[::1]:8123",
        ] {
            assert!(address(url, true, None).is_ok());
        }
    }

    #[tokio::test]
    async fn ui_and_model_authority_are_separate_and_preview_polling_is_passive() {
        let mut daemon = Session {
            dir: PathBuf::new(),
            headless: true,
            page: None,
        };
        let session = Uuid::new_v4();
        for op in ["takeover", "release", "show", "frame", "upload", "evaluate"] {
            let request = json!({"method":"tool.invoke","params":{"session_id":session,"tool":"browser","arguments":{"action":op,"url":"http://localhost"}}});
            assert_eq!(daemon.invoke(&request).await, Err(INVALID));
        }
        let mut request =
            json!({"method":"browser.control","params":{"session_id":session,"action":"frame"}});
        assert_eq!(daemon.invoke(&request).await.unwrap()["active"], false);
        request["params"]["action"] = json!("navigate");
        request["params"]["url"] = json!("https://example.org:18080");
        request["params"]["webui_port"] = json!(18080);
        assert_eq!(daemon.invoke(&request).await, Err(DENIED));
        assert!(daemon.page.is_none());
    }

    #[tokio::test]
    async fn queued_calls_cancel_without_starting_the_browser_or_poisoning_later_jobs() {
        let mut session = Session {
            dir: PathBuf::new(),
            headless: true,
            page: None,
        };
        let (tx, _) = watch::channel(());
        let request = json!({"method":"tool.invoke","params":{"tool":"browser","arguments":{"action":"snapshot","url":"http://localhost"}}});
        let job = || Job {
            request: request.clone(),
            cancel: Some(tx.subscribe()),
        };
        let pending = job();
        tx.send(()).unwrap();
        assert_eq!(
            session.execute(pending).await,
            Err("browser_tool_cancelled")
        );
        assert_eq!(session.execute(job()).await, Err("browser_not_active"));
        assert!(!cancel_tool(
            &json!({"method":"tool.invoke","params":{"action":"close","cancel_tool":true}})
        ));
    }
}
