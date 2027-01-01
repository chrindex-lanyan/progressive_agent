//! Live acceptance test. Only a disposable headless profile and a loopback
//! fixture are used. No saved sessions, real accounts or external pages.
use base64::{Engine, engine::general_purpose::STANDARD};
use image::GenericImageView;
use serde_json::{Value, json};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::Command,
    time::timeout,
};
use uuid::Uuid;

// The native popup covers the lime strip directly below the select.
// Checking the preview pixels avoids depending on platform menu colors,
// font rendering, or the DOM's open state (which also works with a stale image).
fn menu_visible(frame: &Value) -> bool {
    let bytes = STANDARD
        .decode(frame["image_base64"].as_str().unwrap())
        .unwrap();
    let image = image::load_from_memory(&bytes).unwrap();
    let strip = image.view(470, 195, 180, 20);
    let green = strip
        .pixels()
        .filter(|(_, _, p)| p[0] < 80 && p[1] > 190 && p[2] < 80)
        .count();
    green < 180 * 20 / 2
}

fn serve(listener: TcpListener, content_type: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let response = response.clone();
            tokio::spawn(async move {
                let mut buf = [0; 8192];
                let _ = stream.read(&mut buf).await;
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
}

async fn assert_no_http(listener: TcpListener) {
    // Chrome can speculative-connect before CDP pauses the request. No HTTP
    // data may have been sent to the blocked origin on those sockets.
    while let Ok(Ok((mut stream, _))) = timeout(Duration::from_millis(100), listener.accept()).await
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
}

#[tokio::test]
#[ignore = "requires Chrome, Chromium or Edge installed on the host"]
async fn isolated_loopback_browser() {
    let fixture = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", fixture.local_addr().unwrap());
    let forbidden = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = format!("http://{}", forbidden.local_addr().unwrap());
    let assets = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let asset_origin = format!("http://{}", assets.local_addr().unwrap());
    let protected = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let protected_port = protected.local_addr().unwrap().port();
    serve(
        assets,
        "application/javascript",
        "document.title = 'loaded external script';",
    );
    let html = format!(
        r#"<!doctype html><title>Fixture</title>
        <label>Message<input id='field'></label>
        <button onclick="document.getElementById('result').textContent=document.getElementById('field').value">Send</button>
        <p id="result"></p><script>console.log('local fixture');</script>
        <script src="{asset_origin}/external.js"></script>
        <img src="http://127.0.0.1:{protected_port}/protected.png">
        <button style="position:absolute;left:10px;top:80px;width:150px;height:40px"
                onclick="location.href='{other}/blocked'">Cross origin</button>
        <style>
            select {{position:absolute;left:450px;top:150px;width:240px;height:40px;font-size:20px}}
            select:focus + div {{animation:slide 4s infinite linear}}
            @keyframes slide {{from {{width:10px}} to {{width:300px}}}}
        </style>
        <select onchange="document.getElementById('result').textContent='selected '+this.value">
            <option>Apple</option><option>Banana</option><option>Cherry</option>
        </select>
        <div style="position:absolute;top:400px;height:10px;background:coral"></div>
        <div style="position:absolute;left:450px;top:190px;width:240px;height:30px;background:lime"></div>"#
    );
    serve(fixture, "text/html; charset=utf-8", &html);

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
    let ready =
        rpc!(json!({"type":"plugin.bootstrap","id":"browser","data_dir":dir.path(),"config":{}}));
    assert_eq!(ready["type"], "plugin.ready");
    let checked = ok!(json!({"jsonrpc":"2.0","id":9,"method":"browser.check","params":{}}));
    assert_eq!(checked["verified"], true, "{checked}");
    assert_eq!(ok!(ui("frame"))["active"], false);
    let mut open = tool(json!({"action":"navigate","url":origin}));
    open["params"]["webui_port"] = json!(protected_port);
    ok!(open);
    let snapshot = ok!(tool(json!({"action":"snapshot","url":origin})));
    assert!(
        snapshot.to_string().contains("loaded external script"),
        "{snapshot}"
    );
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
    assert_eq!(ok!(ui("frame"))["pointer"]["action"], "type");
    ok!(tool(
        json!({"action":"click","url":origin,"node_id":node("button")})
    ));
    let view = ok!(ui("frame"));
    assert_eq!(view["desktop"], false);
    assert_eq!(view["pointer"]["action"], "click");
    assert!(view["pointer"]["x"].is_number());
    assert!(view["pointer"]["y"].is_number());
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
    assert!(view["pointer"].is_null());
    assert!(view["image_base64"].as_str().unwrap().starts_with("/9j/"));
    assert_eq!(view["origin"], origin);
    // Static frames still carry up-to-date ownership without resending bytes.
    let mut conditional = ui("frame");
    conditional["params"]["if_frame_id"] = view["frame_id"].clone();
    for _ in 0..10 {
        let unchanged = ok!(conditional);
        if unchanged.get("image_base64").is_none() {
            assert_eq!(unchanged["takeover"], true);
            break;
        }
        conditional["params"]["if_frame_id"] = unchanged["frame_id"].clone();
    }
    let unchanged = ok!(conditional);
    assert!(unchanged.get("image_base64").is_none());
    conditional["params"]["lossless"] = json!(true);
    let sharp = ok!(conditional);
    assert_eq!(sharp["frame_id"], unchanged["frame_id"]);
    assert_eq!(sharp["image_format"], "png");
    assert!(
        sharp["image_base64"]
            .as_str()
            .unwrap()
            .starts_with("iVBORw0KGgo")
    );
    // A live animation keeps screencast frames coming while the native popup
    // is open. Check the same conditional frames used by the sidebar.
    assert!(!menu_visible(&sharp));
    conditional["params"]["lossless"] = json!(false);
    macro_rules! check_menu {
        ($visible:expr) => {{
            // A frozen first screenshot would also show the menu. Require
            // a new frame after the recheck interval while the bar animates.
            let mut updates = 0;
            for delay in [60, 100, 300] {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                let preview = ok!(conditional);
                if preview.get("image_base64").is_some() {
                    assert_ne!(preview["frame_id"], conditional["params"]["if_frame_id"]);
                    assert_eq!(menu_visible(&preview), $visible);
                    updates += 1;
                }
                conditional["params"]["if_frame_id"] = preview["frame_id"].clone();
            }
            assert!(updates >= 2, "animation stalled after select interaction");
        }};
    }
    ok!(ui("release"));
    ok!(tool(
        json!({"action":"click","url":origin,"node_id":node("combobox")})
    ));
    check_menu!(true);
    ok!(ui("takeover"));
    let mut key = ui("key");
    key["params"]["key"] = json!("Escape");
    ok!(key);
    check_menu!(false);
    let mut select = ui("click");
    select["params"]["x"] = json!(500);
    select["params"]["y"] = json!(170);
    ok!(select);
    check_menu!(true);
    for code in ["ArrowDown", "Enter"] {
        key["params"]["key"] = json!(code);
        ok!(key);
    }
    check_menu!(false);
    ok!(ui("release"));
    let selected = ok!(tool(json!({"action":"snapshot","url":origin})));
    assert!(
        selected.to_string().contains("selected Banana"),
        "{selected}"
    );
    ok!(ui("takeover"));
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
    // Chromium may close a speculative connection without sending a request.
    // Hold the actual navigation open until cancellation.
    let _pending = timeout(Duration::from_secs(15), async {
        loop {
            let (mut stream, _) = stalled.accept().await.unwrap();
            match stream.read(&mut [0; 8192]).await {
                Ok(0) => continue,
                Ok(_) => break stream,
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(err) => panic!("navigation request failed: {err}"),
            }
        }
    })
    .await
    .unwrap();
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
    // A reserved domain can only load through our proxy fixture. Reopening
    // the same site after a proxy change must not reuse the old process.
    let site = "http://pa-browser.invalid";
    for label in ["First proxy", "Second proxy"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http=http://{}", listener.local_addr().unwrap());
        serve(listener, "text/html", &format!("<button>{label}</button>"));
        let mut page = ui("navigate");
        page["params"]["url"] = json!(site);
        page["params"]["browser_proxy"] =
            json!({"server":server,"bypass":"<local>;*.corp.test","unsupported_schemes":["https"]});
        ok!(page);
        ok!(ui("release"));
        let snapshot = ok!(tool(json!({"action":"snapshot","url":site})));
        assert!(snapshot.to_string().contains(label), "{snapshot}");
    }
    ok!(ui("close"));
    // Manual navigation is not limited to the three SSH loopback names.
    let manual_site = TcpListener::bind("127.0.0.2:0").await.unwrap();
    let manual_origin = format!("http://{}", manual_site.local_addr().unwrap());
    let mut manual_open = ui("navigate");
    manual_open["params"]["url"] = json!(manual_origin);
    manual_open["params"]["viewport"] = json!({"width":500,"height":800});
    // The main page bypasses the proxy. Its external script still needs it.
    let assets = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http=http://{}", assets.local_addr().unwrap());
    manual_open["params"]["browser_proxy"] =
        json!({"server":server,"bypass":"<local>;*.corp.test","unsupported_schemes":["https"]});
    serve(
        assets,
        "text/javascript",
        "document.title='proxied script';",
    );
    serve(
        manual_site,
        "text/html",
        r#"<script src="http://pa-browser.invalid/script.js"></script>hello"#,
    );
    ok!(manual_open);
    let fit = ok!(ui("frame"));
    assert_eq!(fit["origin"], manual_origin);
    assert_eq!(fit["takeover"], true);
    assert_eq!(fit["width"], 800.0);
    assert_eq!(fit["height"], 1280.0);
    let png = STANDARD
        .decode(fit["image_base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        image::load_from_memory(&png).unwrap().dimensions(),
        (800, 1280)
    );
    ok!(ui("release"));
    let snapshot = ok!(tool(json!({"action":"snapshot","url":manual_origin})));
    assert!(
        snapshot.to_string().contains("proxied script"),
        "{snapshot}"
    );
    ok!(ui("close"));
    // A direct refusal is known to precede the HTTP request.
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unavailable = format!("http://{}/", closed.local_addr().unwrap());
    drop(closed);
    assert_eq!(
        rpc!(tool(json!({"action":"navigate","url":unavailable})))["error"]["message"],
        "browser_connection_refused"
    );

    let mut via_proxy = tool(json!({"action":"navigate","url":site}));
    via_proxy["params"]["browser_proxy"] = json!({
        "server":format!("http={}", unavailable.trim_end_matches('/')), "bypass":"<local>"
    });
    assert_eq!(rpc!(via_proxy)["error"]["message"], "browser_proxy_failed");

    // Simulate the SSH daemon. The requested port is already occupied on
    // the PA host. Only the bridged endpoint may receive HTTP traffic.
    let bridge = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = bridge.local_addr().unwrap().port();
    let ticket = Uuid::new_v4();
    let service = tokio::spawn(async move {
        let (mut socket, _) = bridge.accept().await.unwrap();
        let mut key = [0; 16];
        socket.read_exact(&mut key).await.unwrap();
        assert_eq!(&key, ticket.as_bytes());
        assert_eq!(socket.read_u8().await.unwrap(), 4);
        let destination = socket.read_u16().await.unwrap();
        socket.write_u8(0).await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(socket.read_u8().await.unwrap());
        }
        let headers = String::from_utf8(request).unwrap().to_ascii_lowercase();
        assert!(headers.contains(&format!("host: 127.0.0.1:{destination}\r\n")));
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\nContent-Length: 14\r\n\r\nremote fixture").await.unwrap();
    });
    let mut remote = tool(json!({"action":"navigate_ssh","url":other}));
    let webui_port = forbidden.local_addr().unwrap().port();
    remote["params"]["webui_port"] = json!(webui_port);
    remote["params"]["ssh_bridge"] = json!({"port":port,"ticket":ticket});
    assert_eq!(ok!(remote)["origin"], other);
    service.await.unwrap();
    let mut read_remote = tool(json!({"action":"snapshot","url":other}));
    read_remote["params"]["webui_port"] = json!(webui_port);
    let remote_text = ok!(read_remote);
    assert!(remote_text.to_string().contains("remote fixture"));
    // The bridge has stopped, but this origin still has a live Chromium tab.
    assert_eq!(
        rpc!(remote)["error"]["message"],
        "browser_forward_unavailable"
    );
    ok!(ui("close"));
    let mut manual = ui("navigate_ssh");
    manual["params"]["url"] = json!(other);
    manual["params"]["ssh_bridge"] = json!({"port":port,"ticket":ticket});
    assert_eq!(
        rpc!(manual)["error"]["message"],
        "browser_forward_unavailable"
    );
    assert_eq!(ok!(ui("frame"))["active"], false);
    drop(stdin);
    assert!(child.wait().await.unwrap().success());
    assert_no_http(forbidden).await;
    assert_no_http(protected).await;
    assert!(
        !std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .any(|row| row.file_name().to_string_lossy().starts_with("profile-"))
    );
}

#[cfg(windows)]
#[tokio::test]
async fn missing_desktop_host_fails_before_navigation() {
    let temp = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pa-browser"))
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let token = Uuid::new_v4().simple().to_string().repeat(2);
    let bootstrap = json!({"type":"plugin.bootstrap","id":"browser","desktop_browser":token,
        "data_dir":temp.path(),"config":{}});
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tool.invoke","params":{
        "tool":"browser","session_id":Uuid::new_v4(),"arguments":{"action":"navigate","url":"http://127.0.0.1:8080"}}});
    input
        .write_all(format!("{bootstrap}\n{request}\n").as_bytes())
        .await
        .unwrap();
    lines.next_line().await.unwrap().unwrap();
    let line = timeout(Duration::from_secs(4), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["error"]["message"], "browser_launch_failed");
    drop(input);
    assert!(child.wait().await.unwrap().success());
}
