//! Process-level smoke against a controlled same-user Core socket; no Core dependency.
#![cfg(target_os = "linux")]
use pa_plugin_protocol as wire;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpStream, UnixListener, UnixStream},
    process::{Child, Command},
    sync::mpsc,
    task::JoinHandle,
};

const TOKEN: &str = "test-only-workbench-token-0123456789abcdef";
const TOKEN_ENV: &str = "WORKBENCH_TEST_TOKEN";
const A: &str = "10000000-0000-4000-8000-000000000001";
const B: &str = "10000000-0000-4000-8000-000000000002";
const UNKNOWN: &str = "10000000-0000-4000-8000-000000000099";
const DEADLINE: Duration = Duration::from_secs(5);

fn bind(dir: &Path) -> UnixListener {
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.join("workspaces.sock");
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    listener
}

async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), value: Value) {
    writer
        .write_all(format!("{value}\n").as_bytes())
        .await
        .unwrap();
}

#[derive(Debug, Eq, PartialEq)]
enum Notice {
    Connected(usize),
    Held,
    Closed(usize),
}

fn fake_core(listener: UnixListener) -> (mpsc::UnboundedReceiver<Notice>, JoinHandle<()>) {
    fake_core_with_backlog(listener, 0)
}

fn fake_core_with_backlog(
    listener: UnixListener,
    backlog: usize,
) -> (mpsc::UnboundedReceiver<Notice>, JoinHandle<()>) {
    let (events, notices) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let mut serial = 0;
        let mut clients = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                connected = listener.accept() => {
                    let (stream, _) = connected.unwrap();
                    serial += 1;
                    events.send(Notice::Connected(serial)).unwrap();
                    clients.spawn(fake_client(stream, serial, events.clone(), backlog));
                }
                result = clients.join_next(), if !clients.is_empty() => { result.unwrap().unwrap(); }
            }
        }
    });
    (notices, task)
}

async fn fake_client(
    stream: UnixStream,
    serial: usize,
    events: mpsc::UnboundedSender<Notice>,
    backlog: usize,
) {
    let (reader, mut writer) = stream.into_split();
    let mut frames = BufReader::new(reader).lines();
    let mut held = Vec::new();
    while let Some(frame) = frames.next_line().await.unwrap() {
        let outer: Value = serde_json::from_str(&frame).unwrap();
        assert!(wire::validate_request(&outer).is_ok());
        let params = &outer["params"];
        let workspace = params.get("workspace_id");
        let response = match outer["method"].as_str().unwrap() {
            "workbench.subscribe" => {
                assert_eq!(params.as_object().unwrap().len(), 1);
                assert!(workspace.is_some_and(|id| id == A || id == B));
                // The receiver exists, but the browser upgrade still awaits this reply.
                for seq in 0..backlog {
                    write_frame(
                        &mut writer,
                        wire::notification(
                            "workbench.event",
                            json!({
                                "workspace_id":params["workspace_id"],
                                "event":wire::notification("fixture.backlog", json!({"seq":seq})),
                            }),
                        ),
                    )
                    .await;
                }
                wire::success(outer["id"].clone(), json!({}))
            }
            "workbench.request" => {
                let request = &params["request"];
                assert_eq!(
                    params.as_object().unwrap().len(),
                    1 + usize::from(workspace.is_some())
                );
                if workspace == Some(&json!(UNKNOWN)) {
                    // Exercise translating an outer RPC error using the browser's ID.
                    wire::failure(
                        outer["id"].clone(),
                        wire::RpcError::new(-32004, "fixture workspace not found"),
                    )
                } else if request["method"] == "fixture.bridge_busy"
                    || request.as_array().is_some_and(|items| {
                        items
                            .iter()
                            .any(|item| item["method"] == "fixture.bridge_busy")
                    })
                {
                    wire::failure(
                        outer["id"].clone(),
                        wire::RpcError::new(wire::BUSY, "private fixture diagnostic")
                            .with_data(json!({"detail":"not a browser field"})),
                    )
                } else {
                    if request["method"] == "fixture.emit" {
                        // Send B before A to catch a WebSocket forwarding all scopes.
                        for id in [B, A] {
                            write_frame(&mut writer, wire::notification("workbench.event", json!({
                                "workspace_id":id,
                                "event":wire::notification("fixture.notice", json!({"id":id,"client":serial})),
                            }))).await;
                        }
                    }
                    let inner = if request.is_array() {
                        Value::Array(
                            request
                                .as_array()
                                .unwrap()
                                .iter()
                                .filter_map(|r| {
                                    r.get("id").map(|id| {
                                        wire::success(
                                            id.clone(),
                                            json!({"client":serial,"scope":workspace}),
                                        )
                                    })
                                })
                                .collect(),
                        )
                    } else if let Some(id) = request.get("id") {
                        if request["method"] == "workbench.list" && workspace.is_none() {
                            wire::success(
                                id.clone(),
                                json!({"workspaces":[{"id":A},{"id":B}],"client":serial}),
                            )
                        } else if request["method"]
                            .as_str()
                            .is_some_and(|m| m.starts_with("workbench."))
                            && workspace.is_none()
                        {
                            wire::success(
                                id.clone(),
                                json!({"method":request["method"],"client":serial}),
                            )
                        } else if request["method"]
                            .as_str()
                            .is_some_and(|m| m.starts_with("workbench."))
                            || workspace.is_none()
                        {
                            wire::failure(
                                id.clone(),
                                wire::RpcError::new(-32600, "fixture scope denied"),
                            )
                        } else {
                            wire::success(id.clone(), json!({"client":serial,"scope":workspace}))
                        }
                    } else {
                        Value::Null
                    };
                    let response = wire::success(outer["id"].clone(), inner);
                    match request["method"].as_str() {
                        Some("fixture.hold") => {
                            held.push(response);
                            events.send(Notice::Held).unwrap();
                            continue;
                        }
                        Some("fixture.release") => {
                            for response in held.drain(..) {
                                write_frame(&mut writer, response).await;
                            }
                        }
                        _ => {}
                    }
                    response
                }
            }
            method => panic!("unexpected Core method: {method}"),
        };
        write_frame(&mut writer, response).await;
    }
    events.send(Notice::Closed(serial)).unwrap();
}

fn command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_webui"));
    command.env_clear().env(TOKEN_ENV, TOKEN).kill_on_drop(true);
    command
}
async fn attach(socket: &Path) -> (Child, String) {
    attach_with_args(socket, &[]).await
}
async fn attach_with_args(socket: &Path, args: &[&str]) -> (Child, String) {
    let mut child = command()
        .arg("--workbench-connect")
        .arg(socket)
        .args(["--port", "0", "--token-env", TOKEN_ENV])
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let line = tokio::time::timeout(DEADLINE, lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    (
        child,
        line.strip_prefix("endpoint=").expect(&line).to_owned(),
    )
}
async fn stop(child: &mut Child) {
    let pid = child.id().unwrap();
    // SAFETY: Our own test child, spawned above and not yet reaped.
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGTERM) }, 0);
    assert!(
        tokio::time::timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}
fn browser() -> Client {
    Client::builder()
        .no_proxy()
        .timeout(DEADLINE)
        .build()
        .unwrap()
}

async fn login(client: &Client, url: &str) -> String {
    let response = client
        .post(format!("{url}/api/login"))
        .header("Origin", url)
        .json(&json!({"token":TOKEN}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let cookie = response.headers()["set-cookie"].to_str().unwrap();
    assert!(cookie.starts_with("pa_workbench_session="));
    assert!(cookie.contains("HttpOnly; SameSite=Strict"));
    cookie.split(';').next().unwrap().to_owned()
}
async fn send(
    client: &Client,
    url: &str,
    cookie: &str,
    scope: Option<&str>,
    body: Value,
) -> reqwest::Response {
    let mut request = client
        .post(format!("{url}/rpc"))
        .header("Origin", url)
        .header("Cookie", cookie)
        .json(&body);
    if let Some(scope) = scope {
        request = request.header("X-PA-Workspace", scope);
    }
    request.send().await.unwrap()
}
async fn rpc(
    client: &Client,
    url: &str,
    cookie: &str,
    scope: Option<&str>,
    method: &str,
) -> (StatusCode, Value) {
    let response = send(
        client,
        url,
        cookie,
        scope,
        wire::request("browser", method, json!({})),
    )
    .await;
    (response.status(), response.json().await.unwrap())
}

async fn ws(url: &str, cookie: &str, route: &str) -> BufReader<TcpStream> {
    let addr = url.strip_prefix("http://").unwrap();
    let mut socket = BufReader::new(TcpStream::connect(addr).await.unwrap());
    socket.write_all(format!("GET /ws?workspace_id={route} HTTP/1.1\r\nHost: {addr}\r\nOrigin: {url}\r\nCookie: {cookie}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n").as_bytes()).await.unwrap();
    let mut lines = (&mut socket).lines();
    let status = lines.next_line().await.unwrap().unwrap();
    assert!(status.contains("101"), "{status}");
    loop {
        if lines.next_line().await.unwrap().unwrap().is_empty() {
            break;
        }
    }
    socket
}
async fn ws_send(socket: &mut BufReader<TcpStream>, opcode: u8, value: Value) {
    let payload = serde_json::to_vec(&value).unwrap();
    let mask = [1, 2, 3, 4]; // Deterministic mask for this local test fixture.
    let mut frame = vec![0x80 | opcode];
    if payload.len() <= 125 {
        frame.push(0x80 | payload.len() as u8);
    } else {
        frame.push(0x80 | 126);
        frame.extend(u16::try_from(payload.len()).unwrap().to_be_bytes());
    }
    frame.extend(mask);
    frame.extend(
        payload
            .into_iter()
            .enumerate()
            .map(|(i, byte)| byte ^ mask[i % 4]),
    );
    socket.write_all(&frame).await.unwrap();
}
async fn ws_notice(socket: &mut BufReader<TcpStream>) -> Value {
    loop {
        let opcode = socket.read_u8().await.unwrap() & 15;
        let len = socket.read_u8().await.unwrap();
        let len = if len == 126 {
            socket.read_u16().await.unwrap() as usize
        } else {
            usize::from(len)
        };
        assert!(len < 4096);
        let mut bytes = vec![0; len];
        socket.read_exact(&mut bytes).await.unwrap();
        match opcode {
            1 => return serde_json::from_slice(&bytes).unwrap(),
            9 => {}
            _ => panic!("unexpected opcode {opcode}"),
        }
    }
}
async fn notice(receiver: &mut mpsc::UnboundedReceiver<Notice>, expected: Notice) {
    let actual = tokio::time::timeout(DEADLINE, receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn attach_forwards_http_and_ws_on_one_private_stream_per_login() {
    let temp = tempfile::tempdir().unwrap();
    let listener = bind(temp.path());
    let (mut events, core) = fake_core(listener);
    let socket = temp.path().join("workspaces.sock");
    let (mut gui, url) = attach(&socket).await;
    let browser = browser();
    let page = browser.get(format!("{url}/")).send().await.unwrap();
    assert_eq!(page.status(), 200);
    assert_eq!(page.headers()["cross-origin-opener-policy"], "same-origin");
    let version: Value = browser
        .get(format!("{url}/version"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(version["workbench"], true);
    assert_eq!(
        rpc(
            &browser,
            &url,
            "pa_session=26439ee4-b69e-4c01-8059-76ea2ec3160d",
            None,
            "workbench.list"
        )
        .await
        .0,
        401
    );
    assert_eq!(
        browser
            .post(format!("{url}/api/login"))
            .header("Origin", "http://different.invalid")
            .json(&json!({"token":TOKEN}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let login1 = login(&browser, &url).await;
    notice(&mut events, Notice::Connected(1)).await;
    let login2 = login(&browser, &url).await;
    notice(&mut events, Notice::Connected(2)).await;
    assert_ne!(login1, login2);
    assert_eq!(
        rpc(&browser, &url, &login1, None, "workbench.list").await.1["result"]["client"],
        1
    );
    assert_eq!(
        rpc(&browser, &url, &login1, None, "fixture.read").await.0,
        400
    );
    assert_eq!(
        rpc(&browser, &url, &login1, Some("bad-id"), "fixture.read")
            .await
            .0,
        400
    );
    let bad_route = rpc(&browser, &url, &login1, Some(UNKNOWN), "fixture.read")
        .await
        .1;
    assert_eq!(bad_route["id"], "browser");
    assert_eq!(bad_route["error"]["code"], -32004);
    assert_eq!(
        rpc(&browser, &url, &login1, Some(A), "workbench.list")
            .await
            .1["error"]["code"],
        -32600
    );
    assert_eq!(
        rpc(&browser, &url, &login1, Some(B), "fixture.read")
            .await
            .1["result"],
        json!({"client":1,"scope":B})
    );
    assert_eq!(
        rpc(&browser, &url, &login2, Some(A), "fixture.read")
            .await
            .1["result"],
        json!({"client":2,"scope":A})
    );
    let batch = send(
        &browser,
        &url,
        &login1,
        Some(A),
        json!([
            wire::request(4, "fixture.read", json!({})),
            wire::notification("fixture.notify", json!({})),
            wire::request(5, "fixture.read", json!({})),
        ]),
    )
    .await
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(batch[0]["id"], 4);
    assert_eq!(batch[1]["id"], 5);
    assert_eq!(batch[1]["result"]["scope"], A);
    assert_eq!(
        send(
            &browser,
            &url,
            &login1,
            Some(A),
            wire::notification("fixture.notify", json!({}))
        )
        .await
        .status(),
        204
    );

    let mut a = tokio::time::timeout(DEADLINE, ws(&url, &login1, A))
        .await
        .unwrap();
    let mut b = tokio::time::timeout(DEADLINE, ws(&url, &login1, B))
        .await
        .unwrap();
    let mut other = tokio::time::timeout(DEADLINE, ws(&url, &login2, A))
        .await
        .unwrap();
    let mut sibling = tokio::time::timeout(DEADLINE, ws(&url, &login1, A))
        .await
        .unwrap();
    sibling.shutdown().await.unwrap();
    tokio::time::timeout(DEADLINE, sibling.read_to_end(&mut Vec::new()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rpc(&browser, &url, &login1, Some(A), "fixture.emit")
            .await
            .0,
        200
    );
    for (socket, id) in [(&mut a, A), (&mut b, B)] {
        let message = tokio::time::timeout(DEADLINE, ws_notice(socket))
            .await
            .unwrap();
        assert_eq!(
            message,
            wire::notification("fixture.notice", json!({"id":id,"client":1}))
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(100), ws_notice(&mut other))
            .await
            .is_err()
    );
    drop(a);
    drop(b);
    assert_eq!(
        rpc(&browser, &url, &login1, Some(A), "fixture.read")
            .await
            .1["result"]["client"],
        1
    );
    assert_eq!(
        browser
            .post(format!("{url}/api/logout"))
            .header("Origin", &url)
            .header("Cookie", &login1)
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    notice(&mut events, Notice::Closed(1)).await;
    assert_eq!(
        rpc(&browser, &url, &login1, None, "workbench.list").await.0,
        401
    );
    assert_eq!(
        rpc(&browser, &url, &login2, Some(A), "fixture.read")
            .await
            .1["result"]["client"],
        2
    );
    stop(&mut gui).await;
    notice(&mut events, Notice::Closed(2)).await;

    // The adapter shuts down, not its Core or registry. A new adapter sees the same route IDs.
    let (mut replacement, url) = attach(&socket).await;
    let reconnected = login(&browser, &url).await;
    notice(&mut events, Notice::Connected(3)).await;
    assert_eq!(
        rpc(&browser, &url, &reconnected, None, "workbench.list")
            .await
            .1["result"]["workspaces"],
        json!([{"id":A},{"id":B}])
    );
    stop(&mut replacement).await;
    notice(&mut events, Notice::Closed(3)).await;
    core.abort();
    let _ = core.await;
}

#[tokio::test]
async fn websocket_bridge_failure_leaves_other_replies_and_events_on_the_same_socket() {
    let temp = tempfile::tempdir().unwrap();
    let (mut events, core) = fake_core(bind(temp.path()));
    let (mut gui, url) = attach(&temp.path().join("workspaces.sock")).await;
    let browser = browser();
    let cookie = login(&browser, &url).await;
    let mut socket = tokio::time::timeout(DEADLINE, ws(&url, &cookie, A))
        .await
        .unwrap();
    notice(&mut events, Notice::Connected(1)).await;

    let busy = |id| wire::failure(id, wire::RpcError::new(wire::BUSY, "core bridge busy"));
    ws_send(
        &mut socket,
        1,
        wire::request("rejected", "fixture.bridge_busy", json!({})),
    )
    .await;
    ws_send(&mut socket, 1, wire::request(7, "fixture.read", json!({}))).await;
    let expected = [
        busy(json!("rejected")),
        wire::success(json!(7), json!({"client":1,"scope":A})),
    ];
    let mut replies = Vec::new();
    for _ in 0..expected.len() {
        replies.push(
            tokio::time::timeout(DEADLINE, ws_notice(&mut socket))
                .await
                .unwrap(),
        );
    }
    assert!(
        expected.iter().all(|reply| replies.contains(reply)),
        "{replies:?}"
    );

    ws_send(
        &mut socket,
        2,
        json!([
            wire::request(8, "fixture.bridge_busy", json!({})),
            wire::notification("fixture.notify", json!({})),
            wire::request(Value::Null, "fixture.read", json!({})),
        ]),
    )
    .await;
    assert_eq!(
        tokio::time::timeout(DEADLINE, ws_notice(&mut socket))
            .await
            .unwrap(),
        json!([busy(json!(8)), busy(Value::Null)])
    );
    assert_eq!(
        rpc(&browser, &url, &cookie, Some(A), "fixture.emit")
            .await
            .0,
        200
    );
    assert_eq!(
        tokio::time::timeout(DEADLINE, ws_notice(&mut socket))
            .await
            .unwrap(),
        wire::notification("fixture.notice", json!({"id":A,"client":1}))
    );
    stop(&mut gui).await;
    notice(&mut events, Notice::Closed(1)).await;
    core.abort();
    let _ = core.await;
}

#[tokio::test]
async fn websocket_concurrency_rejects_only_excess_requests() {
    let temp = tempfile::tempdir().unwrap();
    let (mut events, core) = fake_core(bind(temp.path()));
    let (mut gui, url) = attach(&temp.path().join("workspaces.sock")).await;
    let browser = browser();
    let cookie = login(&browser, &url).await;
    let mut socket = tokio::time::timeout(DEADLINE, ws(&url, &cookie, A))
        .await
        .unwrap();
    notice(&mut events, Notice::Connected(1)).await;

    for id in 1..=16 {
        ws_send(&mut socket, 1, wire::request(id, "fixture.hold", json!({}))).await;
        notice(&mut events, Notice::Held).await;
    }
    ws_send(
        &mut socket,
        1,
        wire::notification("fixture.hold", json!({})),
    )
    .await;
    ws_send(
        &mut socket,
        1,
        wire::request("overflow", "fixture.hold", json!({})),
    )
    .await;
    assert_eq!(
        tokio::time::timeout(DEADLINE, ws_notice(&mut socket))
            .await
            .unwrap(),
        wire::failure(
            json!("overflow"),
            wire::RpcError::new(wire::BUSY, "core bridge busy")
        )
    );
    assert_eq!(
        rpc(&browser, &url, &cookie, Some(A), "fixture.release")
            .await
            .0,
        200
    );
    let mut completed = Vec::new();
    for _ in 1..=16 {
        let reply = tokio::time::timeout(DEADLINE, ws_notice(&mut socket))
            .await
            .unwrap();
        let id = reply["id"].as_i64().unwrap();
        assert_eq!(
            reply,
            wire::success(json!(id), json!({"client":1,"scope":A}))
        );
        completed.push(id);
    }
    completed.sort_unstable();
    assert_eq!(completed, (1..=16).collect::<Vec<_>>());
    ws_send(
        &mut socket,
        1,
        wire::request("after", "fixture.read", json!({})),
    )
    .await;
    assert_eq!(
        tokio::time::timeout(DEADLINE, ws_notice(&mut socket))
            .await
            .unwrap(),
        wire::success(json!("after"), json!({"client":1,"scope":A}))
    );
    stop(&mut gui).await;
    // Neither excess frame was forwarded: the next fixture notice is closure.
    notice(&mut events, Notice::Closed(1)).await;
    core.abort();
    let _ = core.await;
}

#[tokio::test]
async fn websocket_lag_notifies_then_delivers_the_retained_window() {
    let temp = tempfile::tempdir().unwrap();
    let (mut events, core) = fake_core_with_backlog(bind(temp.path()), 257);
    let (mut gui, url) = attach(&temp.path().join("workspaces.sock")).await;
    let browser = browser();
    let cookie = login(&browser, &url).await;
    let mut socket = tokio::time::timeout(DEADLINE, ws(&url, &cookie, A))
        .await
        .unwrap();
    notice(&mut events, Notice::Connected(1)).await;

    tokio::time::timeout(DEADLINE, async {
        assert_eq!(
            ws_notice(&mut socket).await,
            wire::notification("events.lagged", json!({"skipped":1}))
        );
        for seq in 1..=256 {
            assert_eq!(
                ws_notice(&mut socket).await,
                wire::notification("fixture.backlog", json!({"seq":seq}))
            );
        }
        ws_send(&mut socket, 1, wire::request(1, "fixture.read", json!({}))).await;
        assert_eq!(
            ws_notice(&mut socket).await,
            wire::success(json!(1), json!({"client":1,"scope":A}))
        );
    })
    .await
    .unwrap();
    stop(&mut gui).await;
    notice(&mut events, Notice::Closed(1)).await;
    core.abort();
    let _ = core.await;
}

#[tokio::test]
async fn managed_ingress_keeps_login_across_idle_socket_release_and_lifecycle_on_stdio() {
    let temp = tempfile::tempdir().unwrap();
    let listener = bind(temp.path());
    let (mut events, core) = fake_core(listener);
    let mut gui = command()
        .env(
            "PA_CORE_WORKSPACE_SOCKET",
            temp.path().join("workspaces.sock"),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = gui.stdin.take().unwrap();
    let mut output = BufReader::new(gui.stdout.take().unwrap()).lines();
    write_frame(
        &mut input,
        wire::request(
            1,
            "plugin.initialize",
            json!({
                "plugin_instance": B, "max_clients":2,
                "core_version":"managed-core-fixture",
                "config":{"port":0,"token_env":TOKEN_ENV,"idle_timeout_seconds":1}
            }),
        ),
    )
    .await;
    let response = tokio::time::timeout(DEADLINE, output.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let response: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["id"], 1);
    let url = response["result"]["endpoint"].as_str().unwrap();
    let browser = browser();
    let version: Value = browser
        .get(format!("{url}/version"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(version["version"], "managed-core-fixture");
    assert_eq!(version["workbench"], true);
    let cookie = login(&browser, url).await;
    notice(&mut events, Notice::Connected(1)).await;
    assert_eq!(
        rpc(&browser, url, &cookie, Some(B), "fixture.read").await.1["result"]["scope"],
        B
    );
    // Wait for actual socket reclamation, then resume from two concurrent requests.
    notice(&mut events, Notice::Closed(1)).await;
    let (list, read) = tokio::join!(
        rpc(&browser, url, &cookie, None, "workbench.list"),
        rpc(&browser, url, &cookie, Some(B), "fixture.read")
    );
    notice(&mut events, Notice::Connected(2)).await;
    assert_eq!(list.1["result"]["client"], 2);
    assert_eq!(read.1["result"]["client"], 2);
    assert_eq!(read.1["result"]["scope"], B);

    // Explicit logout must also revoke a login with no active socket.
    notice(&mut events, Notice::Closed(2)).await;
    assert_eq!(
        browser
            .post(format!("{url}/api/logout"))
            .header("Origin", url)
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    assert_eq!(
        rpc(&browser, url, &cookie, None, "workbench.list").await.0,
        401
    );
    let _new_login = login(&browser, url).await;
    notice(&mut events, Notice::Connected(3)).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), output.next_line())
            .await
            .is_err()
    );
    write_frame(&mut input, wire::request(2, "plugin.shutdown", json!({}))).await;
    let response = tokio::time::timeout(DEADLINE, output.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&response).unwrap()["id"], 2);
    assert!(
        tokio::time::timeout(DEADLINE, gui.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    notice(&mut events, Notice::Closed(3)).await;
    core.abort();
    let _ = core.await;
}

#[tokio::test]
async fn attach_rejects_insecure_directory_or_socket_symlink() {
    let temp = tempfile::tempdir().unwrap();
    let _listener = bind(temp.path());
    let socket = temp.path().join("workspaces.sock");
    async fn rejected(socket: &Path) {
        let child = command()
            .arg("--workbench-connect")
            .arg(socket)
            .args(["--port", "0", "--token-env", TOKEN_ENV])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = tokio::time::timeout(DEADLINE, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("not private"), "{stderr}");
        assert!(!stderr.contains(TOKEN) && !stderr.contains("endpoint="));
    }
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755)).unwrap();
    rejected(&socket).await;
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::rename(&socket, temp.path().join("real.sock")).unwrap();
    std::os::unix::fs::symlink(temp.path().join("real.sock"), &socket).unwrap();
    rejected(&socket).await;
}

#[tokio::test]
async fn unscoped_host_settings_rpcs_forward_without_workspace_header_while_scoped_rpcs_require_it()
{
    let temp = tempfile::tempdir().unwrap();
    let listener = bind(temp.path());
    let (mut events, core) = fake_core(listener);
    let socket = temp.path().join("workspaces.sock");
    let (mut gui, url) = attach(&socket).await;
    let browser = browser();
    let cookie = login(&browser, &url).await;
    notice(&mut events, Notice::Connected(1)).await;

    for method in [
        "workbench.info",
        "workbench.settings.get",
        "workbench.settings.save",
        "workbench.provider.settings.get",
        "workbench.provider.settings.save",
        "workbench.provider.settings.reset",
        "workbench.provider.models.discover",
        "workbench.harness.settings.get",
        "workbench.harness.settings.save",
        "workbench.harness.settings.reset",
        "workbench.tool.executors.discover",
        "workbench.ingress.settings.get",
        "workbench.ingress.settings.save",
        "workbench.ingress.settings.reset",
    ] {
        let (status, body) = rpc(&browser, &url, &cookie, None, method).await;
        assert_eq!(status, StatusCode::OK, "{method}: {body}");
        assert_eq!(body["result"]["method"], method, "{method}: {body}");
    }

    for non_workbench in [
        "provider.settings.get",
        "harness.settings.get",
        "ingress.settings.get",
        "tool.executors.discover",
        "fixture.read",
    ] {
        let (status, _) = rpc(&browser, &url, &cookie, None, non_workbench).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{non_workbench}");
    }

    stop(&mut gui).await;
    notice(&mut events, Notice::Closed(1)).await;
    core.abort();
    let _ = core.await;
}

#[tokio::test]
async fn workbench_login_separates_forwarded_sources_only_when_proxy_is_trusted() {
    for trusted in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let (mut events, core) = fake_core(bind(temp.path()));
        let args: &[&str] = if trusted {
            &[
                "--trusted-proxy",
                "127.0.0.1",
                "--trusted-proxy",
                "192.0.2.10",
            ]
        } else {
            &[]
        };
        let (mut gui, url) = attach_with_args(&temp.path().join("workspaces.sock"), args).await;
        let client = browser();
        let attempt = |source: &str, token: &str| {
            client
                .post(format!("{url}/api/login"))
                .header("Origin", &url)
                .header("X-Forwarded-For", format!("{source}, 192.0.2.10"))
                .json(&json!({"token":token}))
        };
        let first = "192.0.2.20";
        let second = "192.0.2.21";
        for _ in 0..5 {
            let response = attempt(first, "wrong").send().await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        let response = attempt(second, TOKEN).send().await.unwrap();
        if trusted {
            assert_eq!(response.status(), StatusCode::OK);
            let cookie = response.headers()["set-cookie"].to_str().unwrap();
            assert!(cookie.starts_with("pa_workbench_session="));
            notice(&mut events, Notice::Connected(1)).await;
        } else {
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            assert!(response.headers().contains_key("retry-after"));
        }
        let response = attempt(first, TOKEN).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        stop(&mut gui).await;
        if trusted {
            notice(&mut events, Notice::Closed(1)).await;
        }
        core.abort();
        let _ = core.await;
    }
}
