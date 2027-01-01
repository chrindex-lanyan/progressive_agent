//! A single socket owner pumps CDP events between user actions as well as
//! while waiting for command replies. In particular Fetch and screencast
//! acknowledgements must not wait for the next RPC.
mod actions;
mod connection;
#[cfg(windows)]
pub(super) static DESKTOP: std::sync::OnceLock<String> = std::sync::OnceLock::new();

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use pa_plugin_protocol::workspace::BrowserProxy;
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::tungstenite::Message;
use url::Origin;

use crate::{CLOSED, DENIED, INVALID, Result, address, launch};

const TIMEOUT: &str = "browser_timeout";
const COMMAND: &str = "browser_command_failed";
const PREVIEW_LIMIT: usize = pa_plugin_protocol::MAX_FRAME_BYTES - 8192;
const PREVIEW_QUALITY: u8 = 90;
const WIDTH: u32 = 1280;
const HEIGHT: u32 = 800;

struct Job {
    args: Value,
    human: bool,
    reply: oneshot::Sender<(Result<Value>, Origin)>,
}

pub(super) struct Page {
    pub origin: Origin,
    pub bridge: Option<pa_plugin_protocol::workspace::BrowserBridge>,
    pub proxy: BrowserProxy,
    pub takeover: bool,
    sender: mpsc::Sender<Job>,
    task: JoinHandle<()>,
}

impl Page {
    pub async fn open(
        dir: &Path,
        headless: bool,
        origin: Origin,
        bridge: Option<pa_plugin_protocol::workspace::BrowserBridge>,
        webui_port: Option<u16>,
        proxy: BrowserProxy,
    ) -> Result<Self> {
        let forward = match bridge {
            Some(route) => Some(crate::forward::Forward::open(route, &origin).await?),
            None => None,
        };
        // No destination request has been sent during CDP setup. Keep
        // initialization failures distinct from an interrupted navigation.
        let mut tab = match timeout(
            Duration::from_secs(12),
            Tab::launch(dir, headless, origin.clone(), forward, webui_port, &proxy),
        )
        .await
        {
            Ok(Ok(tab)) => tab,
            Ok(Err("browser_unavailable")) => return Err("browser_unavailable"),
            _ => return Err("browser_launch_failed"),
        };
        let (sender, mut jobs) = mpsc::channel::<Job>(1);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    next = jobs.recv() => {
                        let Some(mut job) = next else { break };
                        let result = tokio::select! {
                            _ = job.reply.closed() => break,
                            res = timeout(Duration::from_secs(12), tab.action(job.args, job.human))
                                => res.unwrap_or(Err(TIMEOUT)),
                        };
                        let stop = matches!(result, Err(CLOSED | TIMEOUT));
                        let _ = job.reply.send((result, tab.origin.clone()));
                        if stop { break }
                    }
                    data = tab.socket.next() => {
                        if tab.message(data).await.is_err() { break }
                    }
                }
            }
            if tab.socket.native_id().is_none() {
                let _ = tab.send("Browser.close", json!({})).await;
            }
            tab.socket.close().await;
        });
        Ok(Self {
            origin,
            bridge,
            proxy,
            takeover: false,
            sender,
            task,
        })
    }

    pub fn stopped(&self) -> bool {
        self.sender.is_closed() || self.task.is_finished()
    }

    pub async fn command(&mut self, args: Value, human: bool) -> Result<Value> {
        let (reply, rx) = oneshot::channel();
        self.sender
            .send(Job { args, human, reply })
            .await
            .map_err(|_| CLOSED)?;
        let (result, origin) = rx.await.map_err(|_| CLOSED)?;
        // Session checks subsequent model calls against the committed origin.
        self.origin = origin;
        result
    }

    pub async fn close(self) {
        drop(self.sender);
        let _ = self.task.await;
    }
}

struct Tab {
    socket: connection::Connection,
    dir: PathBuf,
    origin: Origin,
    webui_port: Option<u16>,
    proxy: Option<BrowserProxy>,
    target: String,
    session: String,
    next_id: u64,
    viewport_size: [u32; 2],
    ready: bool,
    loaded: bool,
    redirected: bool,
    opening_frame: Option<String>,
    takeover: bool,
    console: VecDeque<Value>,
    network: VecDeque<Value>,
    frame: Option<Preview>,
    // While a native menu is open, streamed frames omit the menu. Only
    // accept composite snapshots until the next input or timed recheck.
    popup_refresh: Option<Instant>,
    model_pointer: Option<Value>,
    last_preview: Option<Instant>,
}

struct Preview {
    id: String,
    jpeg: String,
}

impl Preview {
    fn new(jpeg: String) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            jpeg,
        }
    }
}

impl Tab {
    async fn launch(
        dir: &Path,
        headless: bool,
        origin: Origin,
        forward: Option<crate::forward::Forward>,
        webui_port: Option<u16>,
        proxy: &BrowserProxy,
    ) -> Result<Self> {
        let routes = forward.is_none().then(|| proxy.clone());
        let socket = connection::Connection::open(dir, headless, forward, proxy).await?;
        let mut tab = Tab {
            dir: dir.to_owned(),
            origin,
            webui_port: if socket.forward().is_some() {
                None
            } else {
                webui_port
            },
            proxy: routes,
            socket,
            target: String::new(),
            session: String::new(),
            next_id: 0,
            viewport_size: [WIDTH, HEIGHT],
            ready: false,
            loaded: false,
            redirected: false,
            opening_frame: None,
            takeover: false,
            console: VecDeque::new(),
            network: VecDeque::new(),
            frame: None,
            popup_refresh: None,
            model_pointer: None,
            last_preview: None,
        };
        if tab.socket.native_id().is_none() {
            let pages = tab.call("Target.getTargets", json!({})).await?;
            let id = pages["targetInfos"]
                .as_array()
                .and_then(|rows| {
                    rows.iter()
                        .find(|row| row["type"] == "page" && row["url"] == "about:blank")
                })
                .and_then(|item| item["targetId"].as_str());
            tab.target = match id {
                Some(id) => id.to_owned(),
                None => tab
                    .call("Target.createTarget", json!({"url":"about:blank"}))
                    .await?["targetId"]
                    .as_str()
                    .ok_or(COMMAND)?
                    .to_owned(),
            };
            tab.session = tab
                .call(
                    "Target.attachToTarget",
                    json!({"targetId":tab.target,"flatten":true}),
                )
                .await?["sessionId"]
                .as_str()
                .ok_or(COMMAND)?
                .to_owned();
            tab.call("Target.setDiscoverTargets", json!({"discover":true}))
                .await?;
            tab.call("Browser.setDownloadBehavior", json!({"behavior":"deny"}))
                .await?;
        }
        tab.call("Page.enable", json!({})).await?;
        tab.call(
            "Page.setInterceptFileChooserDialog",
            json!({"enabled":true}),
        )
        .await?;
        if tab.socket.native_id().is_none() {
            tab.call(
                "Emulation.setDeviceMetricsOverride",
                json!({"width":WIDTH,"height":HEIGHT,"deviceScaleFactor":1,"mobile":false}),
            )
            .await?;
        }
        tab.call("Network.enable", json!({})).await?;
        tab.call("Network.setBypassServiceWorker", json!({"bypass":true}))
            .await?;
        tab.call("Fetch.enable", json!({"patterns":[{"urlPattern":"*"}]}))
            .await?;
        tab.call("Runtime.enable", json!({})).await?;
        tab.call("Accessibility.enable", json!({})).await?;
        if tab.socket.native_id().is_some() {
            // The native surface is above the WebUI canvas. Use Chromium's
            // own highlight layer without touching the page or its DOM.
            tab.send("DOM.enable", json!({})).await?;
            tab.send("Overlay.enable", json!({})).await?;
        }
        Ok(tab)
    }

    async fn send(&mut self, method: &str, params: Value) -> Result<u64> {
        self.next_id += 1;
        let mut frame = json!({"id":self.next_id,"method":method,"params":params});
        if !self.session.is_empty()
            && !method.starts_with("Browser.")
            && !method.starts_with("Target.")
        {
            frame["sessionId"] = json!(self.session);
        }
        self.socket.send(frame).await?;
        Ok(self.next_id)
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.send(method, params).await?;
        loop {
            let data = self.socket.next().await;
            if let Some(mut frame) = self.message(data).await?
                && frame["id"] == id
            {
                if frame.get("error").is_some() {
                    return Err(COMMAND);
                }
                return Ok(frame["result"].take());
            }
        }
    }

    fn allowed(&self, url: &Value) -> bool {
        url.as_str()
            .and_then(|s| address(s, false, None).ok())
            .is_some_and(|u| u.origin() == self.origin)
    }

    async fn message(&mut self, packet: Result<Message>) -> Result<Option<Value>> {
        let packet = packet?;
        let Message::Text(text) = packet else {
            if packet.is_close() {
                return Err(CLOSED);
            }
            return Ok(None);
        };
        let mut frame = serde_json::from_str::<Value>(&text).map_err(|_| CLOSED)?;
        if frame.get("id").is_some() {
            return Ok(Some(frame));
        }
        let p = &frame["params"];
        match frame["method"].as_str().unwrap_or_default() {
            "Target.targetCreated"
                if p["targetInfo"]["type"] == "page"
                    && p["targetInfo"]["targetId"] != self.target =>
            {
                self.send(
                    "Target.closeTarget",
                    json!({"targetId":p["targetInfo"]["targetId"]}),
                )
                .await?;
            }
            "Target.targetDestroyed" if p["targetId"] == self.target => return Err(CLOSED),
            "Network.requestWillBeSent" if p.get("redirectResponse").is_some() => {
                self.redirected = true;
            }
            "Fetch.requestPaused" => {
                let command = if request_allowed(
                    &mut self.origin,
                    p,
                    self.proxy.as_ref(),
                    self.webui_port,
                    self.opening_frame.as_deref(),
                ) {
                    ("Fetch.continueRequest", json!({"requestId":p["requestId"]}))
                } else {
                    (
                        "Fetch.failRequest",
                        json!({"requestId":p["requestId"],"errorReason":"BlockedByClient"}),
                    )
                };
                self.send(command.0, command.1).await?;
            }
            "Page.frameNavigated" if p["frame"].get("parentId").is_none() => {
                self.ready = self.allowed(&p["frame"]["url"]);
                if self.socket.native_id().is_some() && self.model_pointer.is_some() {
                    self.send("Overlay.hideHighlight", json!({})).await?;
                }
                self.model_pointer = None;
                self.frame = None;
                self.popup_refresh = None;
            }
            "Page.domContentEventFired" => self.loaded = true,
            "Page.javascriptDialogOpening" => {
                self.send("Page.handleJavaScriptDialog", json!({"accept":false}))
                    .await?;
            }
            "Page.screencastFrame" => {
                self.send(
                    "Page.screencastFrameAck",
                    json!({"sessionId":p["sessionId"]}),
                )
                .await?;
                if self
                    .last_preview
                    .is_some_and(|at| at.elapsed() >= Duration::from_secs(3))
                {
                    self.last_preview = None;
                    self.frame = None;
                    self.send("Page.stopScreencast", json!({})).await?;
                } else if self.ready
                    && self.last_preview.is_some()
                    && self.popup_refresh.is_none()
                    && let Value::String(data) = frame["params"]["data"].take()
                {
                    // Never keep showing an older frame when a detailed image exceeds the RPC limit.
                    if data.len() > PREVIEW_LIMIT {
                        self.frame = None;
                    } else if self.frame.as_ref().is_none_or(|old| old.jpeg != data) {
                        self.frame = Some(Preview::new(data));
                    }
                }
            }
            "Runtime.consoleAPICalled" if self.ready && !self.takeover => {
                if let Some(row) = console_entry(p) {
                    push(&mut self.console, row);
                }
            }
            "Network.responseReceived" if !self.takeover && self.allowed(&p["response"]["url"]) => {
                if let Some(row) = network_entry(p) {
                    push(&mut self.network, row);
                }
            }
            _ => {}
        }
        Ok(None)
    }
}

// A page can load resources without acquiring control of another document.
// The SSH resolver is bound to a single forwarded origin, including its port.
fn request_allowed(
    origin: &mut Origin,
    event: &Value,
    proxy: Option<&BrowserProxy>,
    webui_port: Option<u16>,
    opening_frame: Option<&str>,
) -> bool {
    let Some(url) = event["request"]["url"]
        .as_str()
        .and_then(|raw| address(raw, false, webui_port).ok())
    else {
        return false;
    };
    if url.origin() == *origin {
        return true;
    }
    let Some(proxy) = proxy else {
        return false;
    };
    // Chromium handles normal per-resource routing. Only unsupported schemes
    // need a decision here so that they don't silently fall back to direct.
    if proxy
        .unsupported_schemes
        .iter()
        .any(|scheme| scheme == url.scheme())
        && !pa_plugin_protocol::proxy::local_target(&url)
        && !proxy
            .bypass
            .split(';')
            .any(|rule| pa_plugin_protocol::proxy::matches_exception(rule, &url))
    {
        return false;
    }
    if event["resourceType"] == "Document" {
        if opening_frame.is_some_and(|id| event["frameId"] == id)
            && event["redirectedRequestId"].is_string()
            && canonical_redirect(origin, &url)
        {
            *origin = url.origin();
            return true;
        }
        return false;
    }
    matches!(
        event["resourceType"].as_str(),
        Some(
            "Stylesheet"
                | "Script"
                | "Image"
                | "Media"
                | "Font"
                | "TextTrack"
                | "XHR"
                | "Fetch"
                | "Preflight"
                | "Manifest"
                | "EventSource"
        )
    )
}

// Only the address bar can follow a server's canonical site redirect.
// Do not equate arbitrary sibling domains or change a custom service port.
fn canonical_redirect(origin: &Origin, target: &url::Url) -> bool {
    let Origin::Tuple(scheme, url::Host::Domain(host), port) = origin else {
        return false;
    };
    let Some(next) = target.domain() else {
        return false;
    };
    let same_service = (scheme == target.scheme() && Some(*port) == target.port_or_known_default())
        || (scheme == "http"
            && *port == 80
            && target.scheme() == "https"
            && target.port().is_none());
    same_service
        && (host == next
            || next.strip_prefix("www.") == Some(host.as_str())
            || host.strip_prefix("www.") == Some(next))
}

fn push(log: &mut VecDeque<Value>, entry: Value) {
    if log.len() == 40 {
        log.pop_front();
    }
    log.push_back(entry);
}

fn network_entry(params: &Value) -> Option<Value> {
    let response = &params["response"];
    let url = address(response["url"].as_str()?, false, None).ok()?;
    Some(
        json!({"path":url.path().chars().take(240).collect::<String>(),"status":response["status"],"type":params["type"]}),
    )
}

fn console_entry(params: &Value) -> Option<Value> {
    let mut parts = params["args"]
        .as_array()?
        .iter()
        .filter_map(|a| a["value"].as_str());
    let mut text = parts.next()?.chars().take(240).collect::<String>();
    for part in parts.take(5) {
        if text.len() >= 240 {
            break;
        }
        text.push(' ');
        text.extend(part.chars().take(240usize.saturating_sub(text.len())));
    }
    Some(json!({"level":params["type"],"text":text}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cross_origin_resources_do_not_grant_document_access_or_change_ssh_routes() {
        let origin = url::Url::parse("https://app.test").unwrap().origin();
        let allowed = |resource: &str, url: &str| {
            request_allowed(
                &mut origin.clone(),
                &json!({"resourceType":resource,"request":{"url":url}}),
                Some(&BrowserProxy::default()),
                Some(8787),
                None,
            )
        };
        for resource in [
            "Image",
            "Script",
            "Stylesheet",
            "Font",
            "XHR",
            "Fetch",
            "Preflight",
        ] {
            assert!(allowed(resource, "https://cdn.test/assets"));
            assert!(!allowed(resource, "http://other.test:8787/"));
            assert!(!allowed(resource, "https://user@cdn.test/"));
            assert!(!allowed(resource, "file:///index.html"));
        }
        assert!(allowed("Document", "https://app.test/path"));
        for url in [
            "http://app.test",
            "https://app.test:8443",
            "https://other.test",
        ] {
            assert!(!allowed("Document", url));
        }
        let remote = url::Url::parse("http://localhost:8787").unwrap().origin();
        for (url, expected) in [
            ("http://localhost:8787/script.js", true),
            ("https://cdn.test/", false),
        ] {
            let event = json!({"resourceType":"Script","request":{"url":url}});
            assert_eq!(
                request_allowed(&mut remote.clone(), &event, None, None, None),
                expected
            );
        }
    }

    #[test]
    fn canonical_redirects_are_limited_to_manual_top_level_navigation() {
        let http = url::Url::parse("http://example.test").unwrap().origin();
        let https = url::Url::parse("https://www.example.test")
            .unwrap()
            .origin();
        let proxy = BrowserProxy::default();
        let redirect = |target: &str| json!({"resourceType":"Document","frameId":"root","redirectedRequestId":"old","request":{"url":target}});
        let mut origin = http.clone();
        let event = redirect("https://www.example.test/welcome");
        assert!(!request_allowed(
            &mut origin,
            &event,
            Some(&proxy),
            None,
            None
        ));
        assert!(!request_allowed(
            &mut origin,
            &event,
            Some(&proxy),
            None,
            Some("child")
        ));
        assert!(!request_allowed(
            &mut origin,
            &event,
            None,
            None,
            Some("root")
        ));
        assert!(!request_allowed(
            &mut origin,
            &event,
            Some(&proxy),
            Some(443),
            Some("root")
        ));
        assert_eq!(origin, http);
        assert!(request_allowed(
            &mut origin,
            &event,
            Some(&proxy),
            None,
            Some("root")
        ));
        assert_eq!(origin, https);
        for url in [
            "http://www.example.test",
            "https://www.example.test:9443",
            "https://other.example.test",
            "https://www.example.test.invalid",
        ] {
            assert!(!request_allowed(
                &mut origin,
                &redirect(url),
                Some(&proxy),
                None,
                Some("root")
            ));
        }
        assert_eq!(origin, https);
        let proxy = BrowserProxy {
            unsupported_schemes: vec!["https".into()],
            ..Default::default()
        };
        assert!(!request_allowed(
            &mut http.clone(),
            &event,
            Some(&proxy),
            None,
            Some("root")
        ));
    }

    #[test]
    fn unsupported_proxy_only_blocks_resources_that_need_it() {
        let origin = url::Url::parse("http://app.test").unwrap().origin();
        let proxy = BrowserProxy {
            server: "http=http://proxy.test".into(),
            bypass: "corp.test;100.64.0.0/10".into(),
            unsupported_schemes: vec!["https".into()],
        };
        let allowed = |url: &str| {
            let event = json!({"resourceType":"Script","request":{"url":url}});
            request_allowed(&mut origin.clone(), &event, Some(&proxy), Some(8787), None)
        };
        assert!(allowed("http://cdn.test/app.js"));
        assert!(!allowed("https://cdn.test/app.js"));
        assert!(allowed("https://cdn.corp.test/app.js"));
        assert!(allowed("https://192.168.1.1/app.js"));
        assert!(allowed("https://100.64.1.1/app.js"));
        assert!(!allowed("https://cdn.corp.test:8787/app.js"));
    }

    #[test]
    fn network_history_omits_payloads_headers_and_query_strings() {
        let event = json!({"type":"Document","response":{"url":"https://example.org/path?private=secret","status":200,"headers":{"X-Test":"hidden"}}});
        let result = network_entry(&event).unwrap();
        assert_eq!(
            result,
            json!({"type":"Document","status":200,"path":"/path"})
        );
    }
}
