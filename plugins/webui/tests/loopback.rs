//! Exercise the compiled WebUI against a synthetic loopback Host.
use pa_plugin_protocol::{self as wire, loopback as auth};
use serde_json::{Value, json};
use std::{ffi::OsStr, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    process::{Child, ChildStdin, Command},
    time::timeout,
};
use uuid::Uuid;
use zeroize::Zeroizing;

const WAIT: Duration = Duration::from_secs(8);
const TOKEN: &str = "webui-loopback-test-token-0123456789abcdef";

fn launch(mode: &OsStr) -> Child {
    Command::new(env!("CARGO_BIN_EXE_webui"))
        .env_remove("PA_CORE_WORKSPACE_SOCKET")
        .env(auth::ENV, mode)
        .env("PA_DEBUG_UI_TOKEN", TOKEN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

async fn begin() -> (Child, ChildStdin, auth::Bootstrap, TcpStream) {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let mut child = launch(OsStr::new(auth::MODE));
    // Hold stdin open even after the record; the plugin must use LF, not EOF.
    let mut stdin = child.stdin.take().unwrap();
    let bootstrap = auth::Bootstrap {
        port: listener.local_addr().unwrap().port(),
        instance: Uuid::new_v4(),
        nonce: auth::Secret::random().unwrap(),
    };
    stdin
        .write_all(&Zeroizing::new(auth::encode_line(&bootstrap).unwrap()))
        .await
        .unwrap();
    let (stream, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    (child, stdin, bootstrap, stream)
}

async fn handshake(
    stream: TcpStream,
    bootstrap: &auth::Bootstrap,
    host_key: &auth::Secret,
) -> (
    BufReader<OwnedReadHalf>,
    OwnedWriteHalf,
    auth::ClientHello,
    auth::Secret,
) {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let line = timeout(WAIT, auth::read_line(&mut reader))
        .await
        .unwrap()
        .unwrap();
    let hello: auth::ClientHello = auth::decode_line(&line).unwrap();
    assert_eq!(hello.instance, bootstrap.instance);
    let challenge = auth::Secret::random().unwrap();
    let proof = auth::host_proof(host_key, &hello, &challenge);
    let reply = auth::HostProof { challenge, proof };
    writer
        .write_all(&auth::encode_line(&reply).unwrap())
        .await
        .unwrap();
    (reader, writer, hello, reply.challenge)
}

async fn finish_handshake(
    stream: TcpStream,
    bootstrap: &auth::Bootstrap,
) -> (BufReader<OwnedReadHalf>, OwnedWriteHalf) {
    let (mut reader, writer, hello, challenge) =
        handshake(stream, bootstrap, &bootstrap.nonce).await;
    let line = timeout(WAIT, auth::read_line(&mut reader))
        .await
        .unwrap()
        .unwrap();
    let reply: auth::ClientProof = auth::decode_line(&line).unwrap();
    assert!(auth::verify_client(
        &bootstrap.nonce,
        &hello,
        &challenge,
        &reply.proof
    ));
    (reader, writer)
}

async fn send(writer: &mut OwnedWriteHalf, message: Value) {
    writer
        .write_all(format!("{message}\n").as_bytes())
        .await
        .unwrap();
}

async fn receive(reader: &mut BufReader<OwnedReadHalf>) -> Value {
    let mut line = String::new();
    assert_ne!(
        timeout(WAIT, reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    serde_json::from_str(&line).unwrap()
}

fn initialize(instance: Uuid) -> Value {
    wire::request(
        1,
        "plugin.initialize",
        json!({
            "plugin_instance":instance,
            "max_clients":2, "core_version":"loopback-fixture", "config":{"port":0}
        }),
    )
}

async fn expect_exit(mut child: Child, success: bool) {
    let status = timeout(WAIT, child.wait())
        .await
        .expect("WebUI must exit")
        .unwrap();
    assert_eq!(status.success(), success);
    let mut stdout = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .await
        .unwrap();
    assert!(
        stdout.is_empty(),
        "managed RPC must not use stdout in loopback mode"
    );
}

#[tokio::test]
async fn loopback_authenticates_and_shuts_down_without_stdin_eof() {
    let (child, _held_stdin, bootstrap, stream) = begin().await;
    let (mut reader, mut writer) = finish_handshake(stream, &bootstrap).await;
    send(&mut writer, initialize(bootstrap.instance)).await;
    let reply = receive(&mut reader).await;
    assert_eq!(reply["id"], 1);
    let endpoint = reply["result"]["endpoint"].as_str().unwrap();
    assert_ne!(endpoint, format!("http://127.0.0.1:{}", bootstrap.port));
    send(&mut writer, wire::request(2, "plugin.shutdown", json!({}))).await;
    assert_eq!(
        receive(&mut reader).await,
        wire::success(json!(2), json!({}))
    );
    expect_exit(child, true).await;
}

#[tokio::test]
async fn wrong_host_proof_produces_no_client_proof() {
    let (child, _held_stdin, bootstrap, stream) = begin().await;
    let wrong_key = auth::Secret::random().unwrap();
    let (mut reader, _writer, ..) = handshake(stream, &bootstrap, &wrong_key).await;
    let mut byte = [0u8];
    assert_eq!(
        timeout(WAIT, reader.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    expect_exit(child, false).await;
}

#[tokio::test]
async fn authenticated_initialize_must_match_bootstrap_instance() {
    let (child, _held_stdin, bootstrap, stream) = begin().await;
    let (mut reader, mut writer) = finish_handshake(stream, &bootstrap).await;
    send(&mut writer, initialize(Uuid::new_v4())).await;
    let reply = receive(&mut reader).await;
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["error"]["code"], -32602);
    expect_exit(child, false).await;
}

#[tokio::test]
async fn control_eof_interrupts_a_pending_browser_login() {
    let (child, _held_stdin, bootstrap, stream) = begin().await;
    let (mut reader, mut writer) = finish_handshake(stream, &bootstrap).await;
    send(&mut writer, initialize(bootstrap.instance)).await;
    let reply = receive(&mut reader).await;
    let endpoint = reply["result"]["endpoint"].as_str().unwrap().to_owned();
    let login = tokio::spawn(async move {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(WAIT)
            .build()
            .unwrap()
            .post(format!("{endpoint}/api/login"))
            .json(&json!({"token":TOKEN}))
            .send()
            .await
            .unwrap()
            .status()
    });
    assert_eq!(receive(&mut reader).await["method"], "client.open");
    // Half-close host output while leaving its read half and the bootstrap pipe open.
    writer.shutdown().await.unwrap();
    assert_eq!(login.await.unwrap(), 503);
    expect_exit(child, true).await;
}

#[tokio::test]
async fn held_incomplete_bootstrap_cannot_strand_process() {
    let mut child = launch(OsStr::new(auth::MODE));
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"{").await.unwrap();
    expect_exit(child, false).await;
    drop(stdin);
}

#[tokio::test]
async fn unknown_or_empty_explicit_mode_does_not_fall_back_to_stdio() {
    for invalid in ["", "stdio", "unknown"] {
        let mut child = launch(OsStr::new(invalid));
        let _held_stdin = child.stdin.take().unwrap();
        expect_exit(child, false).await;
    }
}
