//! Live acceptance test. Only a disposable headless profile and a loopback
//! fixture are used. No saved sessions, real accounts or external pages.
use serde_json::{Value, json};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
    time::timeout,
};
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires Chrome, Chromium or Edge installed on the host"]
async fn isolated_loopback_browser() {
    let fixture = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", fixture.local_addr().unwrap());
    let forbidden = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = format!("http://{}", forbidden.local_addr().unwrap());
    let html = format!(
        r#"<!doctype html><title>Fixture</title>
        <label>Message<input id='field'></label>
        <button onclick="document.getElementById('result').textContent=document.getElementById('field').value">Send</button>
        <p id="result"></p><script>console.log('local fixture');</script>
        <img src="{other}/cross-origin.png">
        <button style="position:absolute;left:10px;top:80px;width:150px;height:40px"
                onclick="location.href='{other}/blocked'">Cross origin</button>"#
    );
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = fixture.accept().await {
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                html.len(),
                html
            );
            tokio::spawn(async move {
                let mut buf = [0; 8192];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_pa-browser"));
    command.env_clear();
    for var in [
        "PATH",
        "HOME",
        "USERPROFILE",
        "LOCALAPPDATA",
        "ProgramFiles",
        "SystemDrive",
        "SystemRoot",
        "TMP",
        "TEMP",
        "LANG",
    ] {
        if let Some(value) = std::env::var_os(var) {
            command.env(var, value);
        }
    }
    let mut child = command
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let session = Uuid::new_v4();
    let tool = |args: Value| json!({"jsonrpc":"2.0","id":7,"method":"tool.invoke","params":{"tool":"browser","session_id":session,"arguments":args}});
    let ui = |action: &str| json!({"jsonrpc":"2.0","id":8,"method":"browser.control","params":{"session_id":session,"action":action}});
    macro_rules! send {
        ($request:expr) => {{
            let mut frame = $request.to_string();
            frame.push('\n');
            stdin.write_all(frame.as_bytes()).await.unwrap();
        }};
    }
    macro_rules! receive {
        () => {{
            let line = timeout(Duration::from_secs(28), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        }};
    }
    macro_rules! rpc {
        ($request:expr) => {{
            send!($request);
            receive!()
        }};
    }
    macro_rules! ok {
        ($request:expr) => {{
            let mut response = rpc!($request);
            assert!(response.get("result").is_some(), "{}", response);
            response["result"].take()
        }};
    }
    let ready = rpc!(
        json!({"type":"plugin.bootstrap","id":"browser","data_dir":dir.path(),"config":{"headless":true}})
    );
    assert_eq!(ready["type"], "plugin.ready");
    assert_eq!(ok!(ui("frame"))["active"], false);
    ok!(tool(json!({"action":"navigate","url":origin})));
    let snapshot = ok!(tool(json!({"action":"snapshot","url":origin})));
    let node = |role: &str| {
        snapshot["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["role"] == role)
            .unwrap_or_else(|| panic!("missing {role} in {snapshot}"))["node_id"]
            .clone()
    };
    ok!(tool(
        json!({"action":"type","url":origin,"node_id":node("textbox"),"text":"hello"})
    ));
    ok!(tool(
        json!({"action":"click","url":origin,"node_id":node("button")})
    ));
    let snapshot = ok!(tool(json!({"action":"snapshot","url":origin})));
    assert!(snapshot.to_string().contains("hello"), "{snapshot}");
    let console = ok!(tool(json!({"action":"console","url":origin})));
    assert!(console.to_string().contains("local fixture"));
    let network = ok!(tool(json!({"action":"network","url":origin})));
    assert!(network.to_string().contains("200"));
    let capture = ok!(tool(json!({"action":"screenshot","url":origin})));
    let png = dir
        .path()
        .join("artifacts")
        .join(capture["pa_image_artifacts"][0].as_str().unwrap());
    assert!(std::fs::read(png).unwrap().starts_with(b"\x89PNG"));
    assert_eq!(
        rpc!(tool(json!({"action":"snapshot","url":other})))["error"]["message"],
        "browser_origin_denied"
    );
    ok!(ui("takeover"));
    assert_eq!(
        rpc!(tool(json!({"action":"snapshot","url":origin})))["error"]["message"],
        "browser_human_control"
    );
    let view = ok!(ui("frame"));
    assert_eq!(view["takeover"], true);
    assert!(view["image_base64"].as_str().unwrap().starts_with("/9j/"));
    assert_eq!(view["origin"], origin);
    let mut click = ui("click");
    click["params"]["origin"] = json!(other);
    click["params"]["x"] = json!(12);
    click["params"]["y"] = json!(12);
    assert_eq!(rpc!(click)["error"]["message"], "browser_origin_denied");
    click["params"]["origin"] = json!(origin);
    ok!(click);
    let other_session = Uuid::new_v4();
    let mut different = ui("frame");
    different["params"]["session_id"] = json!(other_session);
    assert_eq!(ok!(different)["active"], false);
    // The other browser stalls waiting for a response. Frames and cancellation
    // must still progress, and an idle operator page must never be cancelled.
    let stalled = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut navigation =
        tool(json!({"action":"navigate","url":format!("http://{}",stalled.local_addr().unwrap())}));
    navigation["params"]["session_id"] = json!(other_session);
    send!(navigation);
    let (mut pending, _) = timeout(Duration::from_secs(15), stalled.accept())
        .await
        .unwrap()
        .unwrap();
    let mut buf = [0; 8192];
    assert!(
        timeout(Duration::from_secs(5), pending.read(&mut buf))
            .await
            .unwrap()
            .unwrap()
            > 0
    );
    let mut cancel = ui("close");
    cancel["params"]["cancel_tool"] = json!(true);
    ok!(cancel);
    assert_eq!(ok!(ui("frame"))["takeover"], true);
    cancel["params"]["session_id"] = json!(other_session);
    send!(cancel);
    let (mut stopped, mut ack) = (receive!(), receive!());
    if stopped["id"] == cancel["id"] {
        std::mem::swap(&mut stopped, &mut ack);
    }
    assert_eq!(stopped["id"], navigation["id"]);
    assert_eq!(stopped["error"]["message"], "browser_tool_cancelled");
    assert_eq!(ack["result"]["ok"], true);
    assert_eq!(ok!(different)["active"], false);
    assert_eq!(ok!(ui("frame"))["takeover"], true);
    ok!(ui("release"));
    assert_eq!(rpc!(click)["error"]["message"], "browser_takeover_required");
    ok!(tool(json!({"action":"snapshot","url":origin})));
    ok!(ui("takeover"));
    click["params"]["y"] = json!(100);
    ok!(click);
    let mut frame = ok!(ui("frame"));
    for _ in 0..10 {
        if frame["blocked"] == true {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        frame = ok!(ui("frame"));
    }
    assert_eq!(
        frame,
        json!({"active":true,"blocked":true,"takeover":true,"origin":origin})
    );
    ok!(ui("release"));
    assert_eq!(ok!(ui("frame"))["takeover"], false);
    assert_eq!(
        rpc!(tool(json!({"action":"snapshot","url":origin})))["error"]["message"],
        "browser_origin_denied"
    );
    ok!(ui("close"));
    assert_eq!(ok!(ui("frame"))["active"], false);
    drop(stdin);
    assert!(child.wait().await.unwrap().success());
    // Chrome can speculative-connect before CDP pauses the request. No HTTP
    // data may have been sent to the blocked origin on those sockets.
    while let Ok(Ok((mut stream, _))) =
        timeout(Duration::from_millis(100), forbidden.accept()).await
    {
        let mut buf = [0; 128];
        match timeout(Duration::from_secs(1), stream.read(&mut buf))
            .await
            .unwrap()
        {
            Ok(0) => {}
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {}
            received => panic!("blocked origin received a request: {received:?}"),
        }
    }
    assert!(
        !std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .any(|row| row.file_name().to_string_lossy().starts_with("profile-"))
    );
}
