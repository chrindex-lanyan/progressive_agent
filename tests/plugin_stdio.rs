//! Managed stdio integration tests for the `webui` ingress plugin.
//!
//! These tests launch the real `webui` binary as a child process, play the
//! core side of the newline-delimited JSON-RPC protocol, and verify lifecycle,
//! redaction, framing and shutdown behavior. No HTTP surface, real credential or
//! external client is involved: the only environment variable injected into the
//! child is the per-test token.

mod support;

use std::{
    io::ErrorKind,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use progressive_agent::wire::{self, Initialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, ChildStdout, Command},
    task::JoinHandle,
};
use tokio_util::codec::{FramedRead, FramedWrite, LinesCodec};
use uuid::Uuid;

/// Configuration key used by every test; the child never inherits a real value.
const TOKEN_ENV: &str = "PA_DEBUG_UI_TOKEN";
/// Not a real credential: only used to prove initialization can read its token env.
const TEST_TOKEN: &str = "unit-test-token-not-a-real-credential";
const INIT_ID: &str = "test-init-request";
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const EXIT_TIMEOUT: Duration = Duration::from_secs(3);

/// The single `Initialize` params shape shared by every initialization test.
/// `config` intentionally matches the documented webui configuration exactly.
fn initialize_params() -> Value {
    serde_json::to_value(Initialize {
        plugin_instance: Uuid::new_v4(),
        max_clients: 4,
        core_version: "test".to_owned(),
        config: json!({
            "bind": "127.0.0.1",
            "port": 0,
            "token_env": TOKEN_ENV,
            "idle_timeout_seconds": 2,
        }),
    })
    .expect("initialize params must serialize")
}

/// A live managed plugin process plus its protocol pipes and stderr drain.
struct Plugin {
    child: Child,
    stdin: Option<FramedWrite<ChildStdin, LinesCodec>>,
    stdout: FramedRead<ChildStdout, LinesCodec>,
    stderr: Option<JoinHandle<Vec<u8>>>,
    stderr_text: Option<String>,
}

impl Plugin {
    /// Spawn the binary with a cleared environment (only `PATH` survives) and an
    /// optional test token. `kill_on_drop` guarantees cleanup when a test panics.
    fn spawn(token: Option<&str>) -> Self {
        let mut command = Command::new(support::ingress::executable());
        command.env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        #[cfg(windows)]
        for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        // Only the test token is injected; real credentials are never inherited.
        if let Some(token) = token {
            command.env(TOKEN_ENV, token);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().expect("webui binary must spawn");
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        // Stderr is drained on its own task so a chatty child can never stall on a
        // full pipe while a test is waiting for a stdout frame.
        let stderr = tokio::spawn(async move {
            let mut stderr = stderr;
            let mut buffer = Vec::new();
            let _ = stderr.read_to_end(&mut buffer).await;
            buffer
        });
        Self {
            child,
            stdin: Some(FramedWrite::new(
                stdin,
                LinesCodec::new_with_max_length(wire::MAX_FRAME_BYTES),
            )),
            stdout: FramedRead::new(
                stdout,
                LinesCodec::new_with_max_length(wire::MAX_FRAME_BYTES),
            ),
            stderr: Some(stderr),
            stderr_text: None,
        }
    }

    /// Send one managed frame as a newline-terminated line.
    async fn send(&mut self, frame: Value) {
        let line = serde_json::to_string(&frame).expect("managed frame must serialize");
        let stdin = self
            .stdin
            .as_mut()
            .expect("stdin writer must still be open");
        tokio::time::timeout(IO_TIMEOUT, stdin.send(line))
            .await
            .expect("timed out writing a managed frame")
            .expect("failed writing a managed frame");
    }

    /// Read exactly one managed output line, bounded by `IO_TIMEOUT`.
    async fn read(&mut self) -> Value {
        let next = tokio::time::timeout(IO_TIMEOUT, self.stdout.next())
            .await
            .expect("timed out waiting for a managed output frame");
        let line = next
            .expect("managed stdout closed before a frame arrived")
            .expect("managed output was not line-codec data");
        serde_json::from_str(&line).expect("managed output frame was not JSON")
    }

    /// Assert that no managed output frame arrives within `duration`.
    async fn expect_quiet(&mut self, duration: Duration) {
        match tokio::time::timeout(duration, self.stdout.next()).await {
            Err(_) => {}
            Ok(Some(Ok(line))) => panic!("unexpected managed output frame: {line}"),
            Ok(Some(Err(error))) => panic!("stdout failed while expecting quiet: {error}"),
            Ok(None) => panic!("stdout closed while expecting quiet"),
        }
    }

    /// Take the raw stdin handle for byte-exact framing tests.
    fn take_raw_stdin(&mut self) -> ChildStdin {
        self.stdin
            .take()
            .expect("stdin writer must still be open")
            .into_inner()
    }

    /// Drop the stdin writer, which delivers EOF to the child.
    fn close_stdin(&mut self) {
        drop(self.stdin.take());
    }

    /// Wait for termination within `within`, then collect the drained stderr.
    async fn wait_exit(&mut self, within: Duration) -> ExitStatus {
        let status = tokio::time::timeout(within, self.child.wait())
            .await
            .expect("managed process did not exit within its deadline")
            .expect("failed waiting for the managed process");
        self.collect_stderr().await;
        status
    }

    async fn collect_stderr(&mut self) {
        if let Some(task) = self.stderr.take() {
            let bytes = tokio::time::timeout(IO_TIMEOUT, task)
                .await
                .expect("stderr drain did not finish after process exit")
                .expect("stderr drain task panicked");
            self.stderr_text = Some(String::from_utf8_lossy(&bytes).into_owned());
        }
    }

    fn stderr(&self) -> &str {
        self.stderr_text.as_deref().unwrap_or("")
    }
}

impl Drop for Plugin {
    fn drop(&mut self) {
        // Guard for panic paths: never leave a managed process behind.
        let _ = self.child.start_kill();
        let _ = self.child.try_wait();
    }
}

fn assert_envelope_id(frame: &Value, expected_id: &str) {
    assert_eq!(
        frame["jsonrpc"].as_str(),
        Some("2.0"),
        "managed frame is not JSON-RPC 2.0: {frame}"
    );
    assert_eq!(
        frame["id"].as_str(),
        Some(expected_id),
        "response does not echo the request id: {frame}"
    );
}

/// Assert a successful `plugin.initialize` reply exposes a real listener and the
/// fixed access-plugin metadata, without echoing the configured token.
fn assert_ready(frame: &Value, expected_id: &str) {
    assert_envelope_id(frame, expected_id);
    assert!(
        frame.get("error").is_none(),
        "unexpected initialization error: {frame}"
    );
    let result = frame
        .get("result")
        .unwrap_or_else(|| panic!("missing initialize result: {frame}"));
    assert!(result.get("protocol").is_none());
    assert_eq!(result["plugin_type"].as_str(), Some("access"));
    let authentication = result["authentication"]
        .as_str()
        .expect("ready authentication must be a string");
    assert!(
        !authentication.is_empty(),
        "ready authentication scheme must be named"
    );
    assert!(
        !authentication.contains(TEST_TOKEN) && authentication != TEST_TOKEN,
        "ready response leaked the configured token"
    );
    let endpoint = result["endpoint"]
        .as_str()
        .expect("ready endpoint must be a string");
    let address = endpoint
        .strip_prefix("http://")
        .unwrap_or_else(|| panic!("ready endpoint is not an http URL: {endpoint}"))
        .parse::<std::net::SocketAddr>()
        .unwrap_or_else(|_| panic!("ready endpoint is not a socket address: {endpoint}"));
    assert!(
        address.ip().is_loopback(),
        "test configuration binds loopback, got {address}"
    );
    assert_ne!(
        address.port(),
        0,
        "ready endpoint must report the actually bound port"
    );
    assert!(
        !result.to_string().contains(TEST_TOKEN),
        "ready response leaked the configured token"
    );
}

fn assert_initialization_error(frame: &Value, expected_id: &str) -> Value {
    assert_envelope_id(frame, expected_id);
    assert!(
        frame.get("result").is_none(),
        "failed initialization must not publish a ready result: {frame}"
    );
    frame
        .get("error")
        .cloned()
        .unwrap_or_else(|| panic!("missing initialization error: {frame}"))
}

#[tokio::test]
async fn valid_initialize_is_ready_without_clients_and_shutdown_exits() {
    let init_id = INIT_ID;
    let mut plugin = Plugin::spawn(Some(TEST_TOKEN));

    plugin
        .send(wire::request(
            init_id,
            "plugin.initialize",
            initialize_params(),
        ))
        .await;
    let ready = plugin.read().await;
    assert_ready(&ready, init_id);

    // The writer deliberately stays open: `plugin.shutdown` must complete and the
    // process must exit even though the stdin reader thread still owns the pipe.
    plugin
        .send(wire::request(
            "shutdown-request",
            "plugin.shutdown",
            json!({}),
        ))
        .await;
    let shutdown = plugin.read().await;
    assert_envelope_id(&shutdown, "shutdown-request");
    assert!(
        shutdown.get("error").is_none(),
        "plugin.shutdown must succeed: {shutdown}"
    );
    assert!(
        shutdown.get("result").is_some_and(Value::is_object),
        "plugin.shutdown must return a result object: {shutdown}"
    );
    assert!(
        plugin.stdin.is_some(),
        "the stdin writer must remain open across plugin.shutdown"
    );

    let status = plugin.wait_exit(EXIT_TIMEOUT).await;
    assert!(
        status.success(),
        "clean plugin.shutdown must exit successfully, got {status:?}; stderr={}",
        plugin.stderr()
    );
    assert!(
        !plugin.stderr().contains(TEST_TOKEN),
        "stderr leaked the configured token: {}",
        plugin.stderr()
    );
}

#[tokio::test]
async fn missing_token_is_redacted_and_opens_no_endpoint() {
    let init_id = "missing-token-init";
    // Env is cleared, so the configured token variable is genuinely absent.
    let mut plugin = Plugin::spawn(None);

    plugin
        .send(wire::request(
            init_id,
            "plugin.initialize",
            initialize_params(),
        ))
        .await;
    let frame = plugin.read().await;
    let error = assert_initialization_error(&frame, init_id);
    assert!(
        error["code"].is_number(),
        "error code must be numeric: {error}"
    );
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "error message must be present but redacted: {error}"
    );

    // The raw configuration values must never be echoed back to the core.
    let rendered = frame.to_string();
    for forbidden in [TOKEN_ENV, "127.0.0.1", "configured_token", "idle_timeout"] {
        assert!(
            !rendered.contains(forbidden),
            "response echoed sensitive configuration {forbidden:?}: {rendered}"
        );
    }

    let status = plugin.wait_exit(EXIT_TIMEOUT).await;
    assert!(
        !status.success(),
        "failed initialization must exit non-zero, got {status:?}; stderr={}",
        plugin.stderr()
    );
    for forbidden in [TOKEN_ENV, "127.0.0.1", "configured_token", "idle_timeout"] {
        assert!(
            !plugin.stderr().contains(forbidden),
            "stderr echoed sensitive configuration {forbidden:?}: {}",
            plugin.stderr()
        );
    }
}

#[tokio::test]
async fn obsolete_handshake_field_and_positional_params_are_not_accepted() {
    let named = initialize_params();
    let mut old = named.clone();
    old["protocol"] = json!({"major":1,"minor":0});
    let positional = json!([
        named["plugin_instance"],
        named["max_clients"],
        named["core_version"],
        named["config"]
    ]);
    for params in [old, positional] {
        let init_id = "invalid-init-shape";
        let mut plugin = Plugin::spawn(Some(TEST_TOKEN));
        plugin
            .send(wire::request(init_id, "plugin.initialize", params))
            .await;
        let frame = plugin.read().await;
        let error = assert_initialization_error(&frame, init_id);
        assert_eq!(error["message"], "invalid initialize parameters");
        let status = plugin.wait_exit(EXIT_TIMEOUT).await;
        assert!(
            !status.success(),
            "rejected initialize parameters must exit non-zero"
        );
    }
}

#[tokio::test]
async fn stdin_eof_after_ready_terminates_the_process() {
    let init_id = "eof-init";
    let mut plugin = Plugin::spawn(Some(TEST_TOKEN));

    plugin
        .send(wire::request(
            init_id,
            "plugin.initialize",
            initialize_params(),
        ))
        .await;
    let ready = plugin.read().await;
    assert_ready(&ready, init_id);

    plugin.close_stdin();
    let status = plugin.wait_exit(IO_TIMEOUT).await;
    assert!(
        status.success(),
        "a clean stdin EOF must terminate the managed process, got {status:?}; stderr={}",
        plugin.stderr()
    );
}

#[tokio::test]
async fn malformed_json_line_after_ready_terminates_the_process() {
    let init_id = "malformed-init";
    let mut plugin = Plugin::spawn(Some(TEST_TOKEN));

    plugin
        .send(wire::request(
            init_id,
            "plugin.initialize",
            initialize_params(),
        ))
        .await;
    let ready = plugin.read().await;
    assert_ready(&ready, init_id);

    let mut raw = plugin.take_raw_stdin();
    let written = tokio::time::timeout(
        IO_TIMEOUT,
        raw.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\n"),
    )
    .await
    .expect("timed out writing the malformed frame");
    if let Err(error) = written {
        // The reader may already have rejected the frame and closed its side.
        assert_eq!(
            error.kind(),
            ErrorKind::BrokenPipe,
            "unexpected write failure for malformed frame: {error}"
        );
    }
    let _ = raw.flush().await;
    drop(raw);

    let status = plugin.wait_exit(IO_TIMEOUT).await;
    assert!(
        status.success(),
        "malformed managed JSON must terminate cleanly, got {status:?}; stderr={}",
        plugin.stderr()
    );
    assert!(
        plugin.stderr().contains("malformed managed JSON"),
        "malformed frame must be diagnosed, stderr={}",
        plugin.stderr()
    );
}

#[tokio::test]
async fn oversized_frame_after_ready_terminates_the_process() {
    let init_id = "oversized-init";
    let mut plugin = Plugin::spawn(Some(TEST_TOKEN));

    plugin
        .send(wire::request(
            init_id,
            "plugin.initialize",
            initialize_params(),
        ))
        .await;
    let ready = plugin.read().await;
    assert_ready(&ready, init_id);

    let mut raw = plugin.take_raw_stdin();
    let mut payload = vec![b'x'; wire::MAX_FRAME_BYTES + 1];
    payload.push(b'\n');
    let written = tokio::time::timeout(IO_TIMEOUT, raw.write_all(&payload))
        .await
        .expect("timed out writing the oversized frame");
    if let Err(error) = written {
        // A rejected oversized frame makes the child close stdin while we still
        // write; BrokenPipe is expected, but it is never treated as a pass on its
        // own -- the process exit below is the actual assertion.
        assert_eq!(
            error.kind(),
            ErrorKind::BrokenPipe,
            "unexpected write failure for oversized frame: {error}"
        );
    }
    let _ = raw.flush().await;
    drop(raw);

    let status = plugin.wait_exit(IO_TIMEOUT).await;
    assert!(
        status.success(),
        "oversized managed frame must terminate cleanly, got {status:?}; stderr={}",
        plugin.stderr()
    );
    assert!(
        plugin.stderr().contains("exceeds limit"),
        "oversized frame must be diagnosed, stderr={}",
        plugin.stderr()
    );
}

#[tokio::test]
async fn core_response_with_unknown_id_is_diagnosed_but_never_executed() {
    let init_id = "response-classification-init";
    let mut plugin = Plugin::spawn(Some(TEST_TOKEN));

    plugin
        .send(wire::request(
            init_id,
            "plugin.initialize",
            initialize_params(),
        ))
        .await;
    let ready = plugin.read().await;
    assert_ready(&ready, init_id);

    // A core response for an id the plugin never issued is diagnostic-only. If it
    // were executed as a request (or rejected as a malformed request) the process
    // would stop answering, which the following assertions would detect.
    plugin
        .send(json!({"jsonrpc": "2.0", "id": "p:999999", "result": {}}))
        .await;
    plugin
        .send(json!({
            "jsonrpc": "2.0",
            "id": "p:999998",
            "error": {"code": -32000, "message": "test-only failure"},
        }))
        .await;
    plugin.expect_quiet(Duration::from_secs(3)).await;

    plugin
        .send(wire::request(
            "shutdown-after-response",
            "plugin.shutdown",
            json!({}),
        ))
        .await;
    let shutdown = plugin.read().await;
    assert_envelope_id(&shutdown, "shutdown-after-response");
    assert!(
        shutdown.get("error").is_none(),
        "unknown-id response must not disable the protocol reader: {shutdown}"
    );

    let status = plugin.wait_exit(EXIT_TIMEOUT).await;
    assert!(
        status.success(),
        "process should still exit cleanly after an unknown-id response, got {status:?}; stderr={}",
        plugin.stderr()
    );
    assert!(
        plugin.stderr().contains("unknown"),
        "unknown response id must be diagnosable on stderr, stderr={}",
        plugin.stderr()
    );
}
