//! Real pa-browser over the desktop transport, using only a loopback page.
use crate::browser_view::tests::{pump, with_window};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, mpsc},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::sleep,
};

#[test]
#[ignore = "requires Windows WebView2 and cargo build -p pa-browser"]
fn native_browser_round_trip() {
    with_window(|parent| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(run(parent));
    });
}

async fn run(parent: isize) {
    let (tx, rx) = mpsc::channel();
    let dispatch: super::Dispatch = Arc::new(move |task| tx.send(task).is_ok());
    let token = super::listen(parent, dispatch.clone()).await.unwrap();
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = server.accept().await {
            tokio::spawn(async move {
                let mut buf = [0; 4096];
                if let Ok(n) = socket.read(&mut buf).await {
                    let response: &[u8] = if buf[..n]
                        .starts_with(b"GET http://pa-browser.invalid/ ")
                    {
                        b"HTTP/1.1 301 Moved Permanently\r\nLocation: http://www.pa-browser.invalid/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/html\r\n\r\n<button>Fixture</button>"
                    };
                    let _ = socket.write_all(response).await;
                }
            });
        }
    });
    // The same URL must show different content after the plugin starts
    // forwarding it. The original local server stays up throughout.
    let bridge = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = bridge.local_addr().unwrap().port();
    let remote = tokio::spawn(async move {
        let (mut socket, _) = bridge.accept().await.unwrap();
        socket.read_exact(&mut [0; 16]).await.unwrap();
        assert_eq!(socket.read_u8().await.unwrap(), 4);
        let destination = socket.read_u16().await.unwrap();
        socket.write_u8(0).await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
        let headers = String::from_utf8(request).unwrap().to_ascii_lowercase();
        assert!(headers.contains(&format!("host: 127.0.0.1:{destination}\r\n")));
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<button>Remote</button>").await.unwrap();
    });
    let plugin =
        tokio::task::spawn_blocking(move || exercise(token.expose(), &url, port, dispatch));
    while !plugin.is_finished() {
        for task in rx.try_iter() {
            task();
        }
        pump();
        sleep(Duration::from_millis(3)).await;
    }
    plugin.await.unwrap();
    remote.await.unwrap();
    // Closing a tab also drops the native controller on the UI thread.
    tokio::time::timeout(Duration::from_secs(2), async {
        while !super::PAGES.with_borrow(|pages| pages.is_empty()) {
            for task in rx.try_iter() {
                task();
            }
            pump();
            sleep(Duration::from_millis(3)).await;
        }
    })
    .await
    .unwrap();
}

fn exercise(token: &str, url: &str, port: u16, dispatch: super::Dispatch) {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/pa-browser.exe"),
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .spawn()
    .unwrap();
    let mut input = child.stdin.take().unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in output.lines() {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let mut rpc = |request: Value| {
        writeln!(input, "{request}").unwrap();
        let response = rx.recv_timeout(Duration::from_secs(30)).unwrap();
        serde_json::from_str::<Value>(&response).unwrap()
    };
    let ready = rpc(
        json!({"type":"plugin.bootstrap","id":"browser","data_dir":dir.path(),"desktop_browser":token,"config":{}}),
    );
    assert_eq!(ready["type"], "plugin.ready");
    let session = "789f3cff-fce7-4a02-82a7-7713c86db2aa";
    let tool = |op: &str| json!({"jsonrpc":"2.0","id":1,"method":"tool.invoke","params":{"tool":"browser","session_id":session,"arguments":{"action":op,"url":url}}});
    let ui = |op: &str| json!({"jsonrpc":"2.0","id":2,"method":"browser.control","params":{"session_id":session,"action":op,"native":true}});
    let ok = |mut msg: Value| {
        assert!(msg.get("result").is_some(), "{msg}");
        msg["result"].take()
    };
    // The fixture serves as the configured HTTP proxy for a reserved name.
    let mut proxied = tool("navigate");
    proxied["params"]["browser_proxy"] =
        json!({"server":format!("http={url}"),"bypass":"<local>;*.corp.test"});
    proxied["params"]["arguments"]["url"] = json!("http://pa-browser.invalid");
    assert_eq!(
        rpc(proxied.clone())["error"]["message"],
        "browser_redirect_blocked"
    );
    let mut manual = ui("navigate");
    manual["params"]["url"] = json!("http://pa-browser.invalid");
    manual["params"]["browser_proxy"] = proxied["params"]["browser_proxy"].take();
    let landed = "http://www.pa-browser.invalid";
    assert_eq!(ok(rpc(manual))["origin"], landed);
    assert_eq!(ok(rpc(ui("frame")))["origin"], landed);
    ok(rpc(ui("release")));
    let mut snapshot = tool("snapshot");
    snapshot["params"]["arguments"]["url"] = json!("http://pa-browser.invalid");
    assert_eq!(
        rpc(snapshot.clone())["error"]["message"],
        "browser_origin_denied"
    );
    snapshot["params"]["arguments"]["url"] = json!(landed);
    let result = ok(rpc(snapshot));
    assert!(result.to_string().contains("Fixture"), "{result}");
    ok(rpc(tool("navigate")));
    let frame = ok(rpc(ui("frame")));
    assert!(frame["native_view"].is_string(), "{frame}");
    assert!(frame.get("image_base64").is_none());
    let layout = json!({"view":frame["native_view"],"rect":[0,0,470,340]});
    assert!(dispatch(Box::new(move || super::layout(
        &layout.to_string()
    ))));
    let snapshot = ok(rpc(tool("snapshot")));
    assert!(snapshot.to_string().contains("Fixture"), "{snapshot}");
    let mut fallback = ui("frame");
    fallback["params"]["native"] = json!(false);
    let preview = ok(rpc(fallback));
    assert!(preview["image_base64"].is_string());
    assert!((1.0..800.0).contains(&preview["width"].as_f64().unwrap()));
    let mut takeover = ui("takeover");
    takeover["params"]["viewport"] = json!({"width":500,"height":800});
    ok(rpc(takeover));
    let taken = ok(rpc(ui("frame")));
    assert_eq!(taken["takeover"], true);
    assert_eq!(taken["native_view"], frame["native_view"]);
    assert_eq!(
        rpc(tool("snapshot"))["error"]["message"],
        "browser_human_control"
    );
    ok(rpc(ui("release")));
    let frame2 = ok(rpc(ui("frame")));
    assert_eq!(frame2["native_view"], frame["native_view"]);
    assert_eq!(frame2["takeover"], false);
    let capture = ok(rpc(tool("screenshot")));
    let png = dir
        .path()
        .join("artifacts")
        .join(capture["pa_image_artifacts"][0].as_str().unwrap());
    let bytes = std::fs::read(png).unwrap();
    assert!(bytes.starts_with(b"\x89PNG"));
    assert_eq!(
        capture["width"],
        u32::from_be_bytes(bytes[16..20].try_into().unwrap())
    );
    let mut remote = tool("navigate_ssh");
    remote["params"]["ssh_bridge"] =
        json!({"ticket":"429e87f1-c170-4f5e-8e68-7f9db8b5ec4c","port":port});
    assert_eq!(ok(rpc(remote))["origin"], url);
    let snapshot = ok(rpc(tool("snapshot")));
    assert!(snapshot.to_string().contains("Remote"), "{snapshot}");
    ok(rpc(ui("close")));
    assert_eq!(ok(rpc(ui("frame")))["active"], false);
    drop(input);
    assert!(child.wait().unwrap().success());
}
