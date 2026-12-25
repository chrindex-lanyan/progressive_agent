//! Managed stdio transport for the preset Rust DeepSeek plugin (`pa-provider-deepseek`).
//! Core retains protocol validation, credentials, deadlines and all tool policy.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::Instant;
use tokio_util::codec::{FramedRead, LinesCodec};
use tokio_util::sync::CancellationToken;

use super::chat::{ProviderError, fail, http_error};

const MAX_FRAME: usize = 24 * 1024 * 1024;
const MAX_OUTPUT: usize = 32 * 1024 * 1024;
#[cfg(windows)]
const DEEPSEEK_BIN: &str = "pa-provider-deepseek.exe";
#[cfg(not(windows))]
const DEEPSEEK_BIN: &str = "pa-provider-deepseek";

fn locate(directory: &Path) -> Result<PathBuf, String> {
    let packaged = directory.join("plugins/deepseek").join(DEEPSEEK_BIN);
    if packaged.is_file() {
        return Ok(packaged);
    }
    let sibling = directory.join(DEEPSEEK_BIN);
    if sibling.is_file() {
        return Ok(sibling);
    }
    // Unit/integration test binaries under target/<target>/<profile>/deps sit
    // beneath the Cargo binary output directory containing workspace binaries.
    if let Some(found) = directory.ancestors().skip(1).take(4).find_map(|ancestor| {
        let candidate = ancestor.join(DEEPSEEK_BIN);
        candidate.is_file().then_some(candidate)
    }) {
        return Ok(found);
    }
    Err(format!(
        "preset plugin binary '{DEEPSEEK_BIN}' was not found (searched near '{}'); build it first with `cargo build -p pa-provider-deepseek` or run tests with `cargo test --workspace`",
        directory.display()
    ))
}

pub(super) async fn call<F>(
    method: &str,
    params: Value,
    idle: Duration,
    deadline: Instant,
    cancel: CancellationToken,
    admission: super::chat::Admission<'_>,
    mut on_chunk: F,
) -> Result<Value, ProviderError>
where
    F: FnMut(&[u8]) -> Result<bool, ProviderError>,
{
    if cancel.is_cancelled() {
        return Err(fail("cancelled", "cancelled"));
    }
    let executable =
        std::env::current_exe().map_err(|_| fail("configuration", "plugin_location"))?;
    let directory = executable
        .parent()
        .ok_or_else(|| fail("configuration", "plugin_location"))?;
    let program = locate(directory).map_err(|detail| {
        log::warn!("{detail}");
        fail("configuration", "preset_plugin_missing")
    })?;
    let request =
        serde_json::to_vec(&json!({"jsonrpc":"2.0","id":2,"method":method,"params":params}))
            .map_err(|_| fail("configuration", "plugin_request_encoding"))?;
    if request.len() >= MAX_FRAME {
        return Err(fail("configuration", "plugin_request_too_large"));
    }
    let mut command = Command::new(&program);
    // Clean environment: only minimal Windows runtime vars (SystemRoot/WINDIR/TEMP/TMP)
    // reach the plugin. No API keys, proxy variables, or workspace environment leak in.
    command
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    crate::platform::configure_no_window_tokio(&mut command);
    crate::platform::inherit_windows_baseline_env_tokio(&mut command);
    let mut child = command
        .spawn()
        .map_err(|_| fail("configuration", "preset_plugin_unavailable"))?;
    #[cfg(windows)]
    let _job = crate::platform::WindowsJob::attach_tokio_child(&child, "preset plugin");
    let operation = async {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| fail("transport", "plugin_stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| fail("transport", "plugin_stdout"))?;
        let mut lines = FramedRead::new(stdout, LinesCodec::new_with_max_length(MAX_FRAME));
        stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocol_version\":1}}\n").await
            .map_err(|_| fail("transport", "plugin_write"))?;
        let hello = next_frame(&mut lines, idle).await?;
        if hello["jsonrpc"] != "2.0"
            || hello["id"] != 1
            || hello["result"]["protocol_version"] != 1
            || hello["result"]["name"] != "deepseek"
            || !hello["result"]["capabilities"]
                .as_array()
                .is_some_and(|v| v.iter().any(|v| v == method))
        {
            return Err(fail("protocol", "plugin_handshake"));
        }
        // No request body or credential has crossed the pipe before this gate.
        super::chat::admit(admission)?;
        stdin
            .write_all(&request)
            .await
            .map_err(|_| fail("transport", "plugin_write"))?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|_| fail("transport", "plugin_write"))?;
        drop(stdin);
        let mut total = 0usize;
        loop {
            let frame = next_frame(&mut lines, idle).await?;
            total = total.saturating_add(frame.to_string().len());
            if total > MAX_OUTPUT {
                return Err(fail("protocol", "plugin_output_too_large"));
            }
            if frame["jsonrpc"] != "2.0" {
                return Err(fail("protocol", "plugin_frame"));
            }
            if frame["method"] == "provider.stream"
                && method == "provider.complete"
                && frame["params"]["request_id"] == 2
                && frame.get("id").is_none()
            {
                let data = frame["params"]["data"]
                    .as_str()
                    .ok_or_else(|| fail("protocol", "plugin_stream"))?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|_| fail("protocol", "plugin_stream"))?;
                if on_chunk(&bytes)? {
                    return Ok(json!({"stream_end":true}));
                }
            } else if frame["id"] == 2 && frame.get("method").is_none() {
                if let Some(error) = frame.get("error") {
                    return Err(plugin_error(error));
                }
                return frame
                    .get("result")
                    .cloned()
                    .ok_or_else(|| fail("protocol", "plugin_result"));
            } else {
                return Err(fail("protocol", "plugin_frame"));
            }
        }
    };
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(fail("cancelled", "cancelled")),
        _ = tokio::time::sleep_until(deadline) => Err(fail("timeout", "total_deadline")),
        result = operation => result,
    };
    // The complete stream is authoritative. The one-operation process is then
    // reaped on success, error and cancellation, including a keep-alive HTTP peer.
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    result
}

async fn next_frame<R: tokio::io::AsyncRead + Unpin>(
    lines: &mut FramedRead<R, LinesCodec>,
    idle: Duration,
) -> Result<Value, ProviderError> {
    let line = tokio::time::timeout(idle, lines.next())
        .await
        .map_err(|_| fail("timeout", "plugin_idle"))?
        .ok_or_else(|| fail("incomplete", "plugin_exited"))?
        .map_err(|_| fail("protocol", "plugin_frame"))?;
    serde_json::from_str(&line).map_err(|_| fail("protocol", "plugin_frame"))
}

fn plugin_error(error: &Value) -> ProviderError {
    use pa_plugin_protocol::inference_error::InferenceCode;

    if let Some(status) = error["data"]["http_status"]
        .as_u64()
        .filter(|v| (100..=599).contains(v))
    {
        let status = status as u16;
        let mut failure = http_error(status);
        if failure.is_retryable()
            && let Some(ms) = error["data"]["retry_after_ms"].as_u64()
        {
            failure = failure.with_retry_after(Duration::from_millis(ms));
        }
        let code = error["data"]["inference_code"]
            .as_str()
            .and_then(|id| InferenceCode::for_status(status, id));
        return super::chat::refine_inference_error(failure, code);
    }
    match error["data"]["code"].as_str() {
        Some("unsupported_proxy_scheme") => fail("unsupported", "preset_proxy_scheme"),
        Some("timeout") => fail("timeout", "plugin_timeout"),
        Some("transport") => fail("transport", "plugin_transport"),
        Some("response_too_large") => fail("protocol", "response_too_large"),
        Some("invalid_search_response") => fail("protocol", "invalid_search_response"),
        _ => fail("protocol", "preset_plugin_failed"),
    }
}

#[cfg(test)]
mod locate_tests {
    use super::*;

    #[test]
    fn locate_finds_packaged_sibling_and_cargo_deps_parent_without_scanning_repo_target() {
        let root = tempfile::tempdir().unwrap();
        let packaged_dir = root.path().join("release");
        let packaged_bin = packaged_dir.join("plugins/deepseek").join(DEEPSEEK_BIN);
        std::fs::create_dir_all(packaged_bin.parent().unwrap()).unwrap();
        std::fs::write(&packaged_bin, b"packaged").unwrap();
        assert_eq!(locate(&packaged_dir).unwrap(), packaged_bin);

        let cargo_debug = root.path().join("target/x86_64-test/debug");
        let cargo_deps = cargo_debug.join("deps");
        std::fs::create_dir_all(&cargo_deps).unwrap();
        let built_bin = cargo_debug.join(DEEPSEEK_BIN);
        std::fs::write(&built_bin, b"built").unwrap();
        assert_eq!(locate(&cargo_debug).unwrap(), built_bin);
        assert_eq!(locate(&cargo_deps).unwrap(), built_bin);

        // A staged directory inside a Cargo repo must fail closed when its own
        // plugins/deepseek binary is missing rather than falling back to target/.
        std::fs::write(root.path().join("Cargo.toml"), b"[workspace]\n").unwrap();
        let broken_stage = root.path().join("dist/stage");
        std::fs::create_dir_all(&broken_stage).unwrap();
        assert!(locate(&broken_stage).is_err());
    }
}
