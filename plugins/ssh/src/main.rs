#![forbid(unsafe_code)]
//! Preset SSH workspace backend daemon (`pa-workspace-ssh`).
//!
//! Runs bounded newline-delimited JSON-RPC 2.0 on stdin/stdout. Never reads SSH
//! credentials or opens network connections on startup; connects only on explicit
//! `ssh.probe`, `ssh.install_helper`, or `ssh.open` RPC calls and cleanly closes
//! all active helper channels on stdin EOF.

use std::{io, sync::Arc};

use pa_plugin_protocol::{MAX_FRAME_BYTES, RESPONSE_TOO_LARGE, RpcError, failure};
use pa_workspace_ssh::PluginRuntime;
use serde_json::Value;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{Semaphore, mpsc},
};

const MAX_INFLIGHT_RPCS: usize = 64;

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> io::Result<Option<bool>> {
    buf.clear();
    let mut oversized = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if buf.is_empty() && !oversized {
                Ok(None)
            } else {
                Ok(Some(oversized))
            };
        }
        let mut consumed = 0usize;
        let mut found_nl = false;
        for &byte in available {
            consumed += 1;
            if byte == b'\n' {
                found_nl = true;
                break;
            }
            if byte == b'\r' {
                continue;
            }
            if buf.len() < MAX_FRAME_BYTES {
                buf.push(byte);
            } else {
                oversized = true;
            }
        }
        reader.consume(consumed);
        if found_nl {
            return Ok(Some(oversized));
        }
    }
}

fn encode_bounded_frame(frame: &Value) -> Option<Vec<u8>> {
    let mut out = serde_json::to_vec(frame).ok()?;
    out.push(b'\n');
    if out.len() <= MAX_FRAME_BYTES {
        return Some(out);
    }
    let id = frame.get("id").cloned().unwrap_or(Value::Null);
    let err = failure(
        id,
        RpcError::new(RESPONSE_TOO_LARGE, "plugin response exceeds frame limit"),
    );
    let mut fallback = serde_json::to_vec(&err).ok()?;
    fallback.push(b'\n');
    Some(fallback)
}

fn is_bootstrap_frame(line: &str) -> bool {
    serde_json::from_str::<Value>(line.trim())
        .ok()
        .and_then(|v| {
            v.get("type")
                .and_then(Value::as_str)
                .map(|t| t == "plugin.bootstrap")
        })
        .unwrap_or(false)
}

#[tokio::main]
async fn main() {
    let runtime = Arc::new(PluginRuntime::default());
    let mut reader = BufReader::new(tokio::io::stdin());
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(128);
    let writer_task = tokio::spawn(async move {
        let mut writer = tokio::io::stdout();
        while let Some(out) = rx.recv().await {
            if writer.write_all(&out).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    });
    let inflight = Arc::new(Semaphore::new(MAX_INFLIGHT_RPCS));
    let mut raw = Vec::with_capacity(4096);

    while let Ok(Some(oversized)) = read_bounded_line(&mut reader, &mut raw).await {
        if oversized {
            let frame = failure(
                Value::Null,
                RpcError::new(-32600, "request frame exceeds maximum size"),
            );
            if let Some(out) = encode_bounded_frame(&frame)
                && tx.send(out).await.is_err()
            {
                break;
            }
            continue;
        }
        let line = String::from_utf8_lossy(&raw).into_owned();
        if line.trim().is_empty() {
            continue;
        }
        // Keep plugin.bootstrap synchronous so data_dir and plugin.ready precede any RPCs.
        if is_bootstrap_frame(&line) {
            if let Some(frame) = runtime.handle_frame(&line).await
                && let Some(out) = encode_bounded_frame(&frame)
                && tx.send(out).await.is_err()
            {
                break;
            }
            continue;
        }
        let Ok(permit) = Arc::clone(&inflight).acquire_owned().await else {
            break;
        };
        let rt = Arc::clone(&runtime);
        let tx_clone = tx.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Some(frame) = rt.handle_frame(&line).await
                && let Some(out) = encode_bounded_frame(&frame)
            {
                let _ = tx_clone.send(out).await;
            }
        });
    }

    runtime.shutdown().await;
    drop(tx);
    let _ = writer_task.await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_plugin_protocol::{
        NOT_READY, ProtocolVersion,
        workspace::{
            CapabilitiesResult, HandshakeParams, HandshakeResult, METHOD_CAPABILITIES,
            METHOD_HANDSHAKE, WORKSPACE_PROTOCOL_MAJOR, protocol_version,
        },
    };
    use serde_json::json;

    #[tokio::test]
    async fn bootstrap_emits_plugin_ready_without_network_or_credentials() {
        let rt = PluginRuntime::default();
        let reply = rt
            .handle_frame(r#"{"v":1,"type":"plugin.bootstrap","id":"ssh","config":{}}"#)
            .await
            .expect("bootstrap must emit ready frame");
        assert_eq!(reply["type"], "plugin.ready");
        assert_eq!(reply["id"], "ssh");
        assert_eq!(reply["protocol"]["major"], WORKSPACE_PROTOCOL_MAJOR);
    }

    #[tokio::test]
    async fn handshake_and_capabilities_work_and_reject_bad_major() {
        let rt = PluginRuntime::default();
        let ok_req = pa_plugin_protocol::request(
            1,
            METHOD_HANDSHAKE,
            json!(HandshakeParams {
                protocol: protocol_version(),
                core_version: "0.1.0".into(),
            }),
        );
        let ok_reply = rt.handle_frame(&ok_req.to_string()).await.unwrap();
        let parsed: HandshakeResult = serde_json::from_value(ok_reply["result"].clone()).unwrap();
        assert!(parsed.validate("ssh").is_ok());

        let bad_req = pa_plugin_protocol::request(
            2,
            METHOD_HANDSHAKE,
            json!(HandshakeParams {
                protocol: ProtocolVersion {
                    major: WORKSPACE_PROTOCOL_MAJOR + 1,
                    minor: 0,
                },
                core_version: "0.1.0".into(),
            }),
        );
        let bad_reply = rt.handle_frame(&bad_req.to_string()).await.unwrap();
        assert_eq!(bad_reply["error"]["code"], NOT_READY);

        let caps_req = pa_plugin_protocol::request(3, METHOD_CAPABILITIES, json!({}));
        let caps_reply = rt.handle_frame(&caps_req.to_string()).await.unwrap();
        let caps: CapabilitiesResult =
            serde_json::from_value(caps_reply["result"].clone()).unwrap();
        assert_eq!(caps.backend_id, "ssh");
        assert!(caps.ready);
    }
}
