//! Per-page private transport between the bundled browser daemon and the
//! native window. Only layout messages come from the shell's WebUI. All CDP
//! commands and control changes originate in the browser daemon.
use super::SecretToken;
use crate::browser_view::View;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::HashMap,
    io,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
    sync::mpsc,
    time::timeout,
};

#[cfg(test)]
mod tests;

static TOKEN: OnceLock<SecretToken> = OnceLock::new();
type Dispatch = Arc<dyn Fn(Box<dyn FnOnce() + Send>) -> bool + Send + Sync>;

struct Page {
    view: View,
    _profile: tempfile::TempDir,
    rect: Option<[i32; 4]>,
    interactive: bool,
}
thread_local! {
    static PAGES: RefCell<HashMap<String,Page>> = RefCell::default();
}

pub fn token() -> Option<&'static str> {
    TOKEN.get().map(SecretToken::expose)
}

pub fn start(window: &tauri::WebviewWindow) {
    let Ok(hwnd) = window.hwnd() else { return };
    let window = window.clone();
    let dispatch: Dispatch = Arc::new(move |job| window.run_on_main_thread(job).is_ok());
    match tauri::async_runtime::block_on(listen(hwnd.0 as isize, dispatch)) {
        Ok(secret) => {
            let _ = TOKEN.set(secret);
        }
        Err(e) => eprintln!("desktop: browser host unavailable ({e})"),
    }
}

pub fn hide_all() {
    PAGES.with_borrow_mut(|pages| {
        for page in pages.values_mut() {
            page.rect = None;
            page.view.layout(None, false);
        }
    });
}

pub fn layout(text: &str) {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return;
    };
    let Some(id) = value["view"].as_str() else {
        return;
    };
    let rect = serde_json::from_value::<[i32; 4]>(value["rect"].clone()).ok();
    PAGES.with_borrow_mut(|pages| {
        if let Some(page) = pages.get_mut(id) {
            page.rect = rect;
            page.view.layout(rect, page.interactive);
        }
    });
}

async fn listen(parent: isize, dispatch: Dispatch) -> io::Result<SecretToken> {
    let secret = SecretToken::generate().map_err(io::Error::other)?;
    let name = format!(r"\\.\pipe\pa-browser-{}", &secret.expose()[..16]);
    let mut options = ServerOptions::new();
    options.reject_remote_clients(true);
    let mut pipe = options.first_pipe_instance(true).create(&name)?;
    options.first_pipe_instance(false);
    let token = Arc::<str>::from(secret.expose());
    tokio::spawn(async move {
        while pipe.connect().await.is_ok() {
            let Ok(next) = options.create(&name) else {
                break;
            };
            tokio::spawn(serve(pipe, parent, dispatch.clone(), token.clone()));
            pipe = next;
        }
    });
    Ok(secret)
}

fn browser_args(hello: &Value) -> Option<String> {
    if !hello["ports"].is_null() {
        let [remote, local] = serde_json::from_value::<[u16; 2]>(hello["ports"].clone()).ok()?;
        return Some(format!(
            r#"--no-proxy-server --host-resolver-rules="MAP *:{remote} 127.0.0.1:{local}, MAP * ~NOTFOUND""#
        ));
    }
    let proxy = &hello["proxy"];
    if proxy.is_null() || proxy["server"] == "" {
        return Some("--no-proxy-server".into());
    }
    let server = proxy["server"].as_str()?;
    let bypass = proxy["bypass"].as_str()?;
    // WebView2 takes a single command line, not an argv array.
    if [server, bypass].iter().any(|s| {
        s.chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\\'))
    }) {
        return None;
    }
    Some(format!(
        "--proxy-server={server} --proxy-bypass-list={bypass}"
    ))
}

fn command(key: &str, msg: Value, reply: mpsc::UnboundedSender<Value>) {
    let (Some(seq), Some(method)) = (msg["id"].as_u64(), msg["method"].as_str()) else {
        return;
    };
    PAGES.with_borrow_mut(|pages| {
        let Some(page) = pages.get_mut(key) else {
            return;
        };
        if method == "PA.control" {
            page.interactive = msg["params"]["interactive"] == true;
            page.view.layout(page.rect, page.interactive);
            let _ = reply.send(json!({"id":seq,"result":{}}));
        } else {
            page.view.send(seq, method, &msg["params"]);
        }
    });
}

async fn serve(
    pipe: NamedPipeServer,
    parent: isize,
    dispatch: Dispatch,
    token: Arc<str>,
) -> io::Result<()> {
    let (read, mut writer) = tokio::io::split(pipe);
    let mut lines = BufReader::new(read).lines();
    let Some(line) = timeout(Duration::from_secs(5), lines.next_line()).await?? else {
        return Ok(());
    };
    let hello: Value = serde_json::from_str(&line)?;
    if hello["token"].as_str() != Some(&token) {
        return Ok(());
    }
    let Some(args) = browser_args(&hello) else {
        return Ok(());
    };
    let id = SecretToken::generate()
        .map_err(io::Error::other)?
        .expose()
        .to_owned();
    let profile = tempfile::Builder::new().prefix("pa-webview-").tempdir()?;
    let (send, mut events) = mpsc::unbounded_channel::<Value>();
    let emit = send.clone();
    let ready = send.clone();
    let key = id.clone();
    if !dispatch(Box::new(move || {
        View::create(
            parent,
            profile.path().to_owned(),
            args,
            move |event| {
                let _ = emit.send(event);
            },
            move |result| {
                if ready.is_closed() {
                    return;
                }
                match result {
                    Ok(view) => {
                        PAGES.with_borrow_mut(|pages| {
                            pages.insert(
                                key.clone(),
                                Page {
                                    view,
                                    _profile: profile,
                                    rect: None,
                                    interactive: false,
                                },
                            );
                        });
                        let _ = ready.send(json!({"view":key}));
                    }
                    Err(_) => {
                        let _ = ready.send(json!({"error":"browser_desktop_unavailable"}));
                    }
                }
            },
        );
    })) {
        return Ok(());
    }
    // One pipe owns exactly one page. EOF also covers a killed plugin.
    let result = async {
        loop {
            tokio::select! {
                event = events.recv() => {
                    let Some(event) = event else {break};
                    writer.write_all(format!("{event}\n").as_bytes()).await?;
                }
                line = lines.next_line() => {
                    let Some(line) = line? else { break };
                    let msg:Value = serde_json::from_str(&line)?;
                    let key = id.clone();
                    let reply = send.clone();
                    if !dispatch(Box::new(move || command(&key,msg,reply))) { break; }
                }
            }
        }
        Ok(())
    }
    .await;
    events.close();
    dispatch(Box::new(move || {
        PAGES.with_borrow_mut(|pages| pages.remove(&id));
    }));
    result
}
