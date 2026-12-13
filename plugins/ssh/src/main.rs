#![forbid(unsafe_code)]
//! Preset SSH workspace backend daemon (`pa-workspace-ssh`).
//!
//! Runs bounded newline-delimited JSON-RPC 2.0 on stdin/stdout. Never reads SSH
//! credentials or opens network connections on startup; connects only on explicit
//! `ssh.probe`, `ssh.install_helper`, or `ssh.open` RPC calls and cleanly closes
//! all active helper channels on stdin EOF.

use std::io;

use pa_plugin_protocol::{MAX_FRAME_BYTES, RpcError, failure};
use pa_workspace_ssh::PluginRuntime;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};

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

#[tokio::main]
async fn main() {
    let runtime = PluginRuntime::default();
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut writer = tokio::io::stdout();
    let mut raw = Vec::with_capacity(4096);

    while let Ok(Some(oversized)) = read_bounded_line(&mut reader, &mut raw).await {
        let response = if oversized {
            Some(failure(
                Value::Null,
                RpcError::new(-32600, "request frame exceeds maximum size"),
            ))
        } else {
            let line = String::from_utf8_lossy(&raw);
            runtime.handle_frame(&line).await
        };
        if let Some(frame) = response {
            let mut out = match serde_json::to_vec(&frame) {
                Ok(bytes) => bytes,
                Err(_) => continue,
            };
            out.push(b'\n');
            if writer.write_all(&out).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    }

    runtime.shutdown().await;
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
