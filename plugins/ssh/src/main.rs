#![forbid(unsafe_code)]
//! Preset SSH workspace backend plugin (Phase 2 handshake & capabilities daemon).
//!
//! Per ADR-094 and Section 6.3 of the SSH remote workspace plan, this daemon
//! never reads SSH credentials or opens network connections on startup. It
//! completes `plugin.bootstrap` -> `plugin.ready` and serves bounded stdio
//! JSON-RPC 2.0 `workspace.handshake` / `workspace.capabilities` requests;
//! real SSH transport (`russh`) and `pa-helper` bootstrap land in Phase 3.

use std::io::{self, BufRead, BufReader, Write};

use pa_plugin_protocol::{
    MAX_FRAME_BYTES, NOT_READY, RpcError, failure, success, validate_request,
    workspace::{
        CapabilitiesResult, HandshakeParams, HandshakeResult, METHOD_CAPABILITIES,
        METHOD_HANDSHAKE, VALID_WORKSPACE_CAPABILITIES, WORKSPACE_PROTOCOL_MAJOR, protocol_version,
    },
};
use serde_json::{Value, json};

const BACKEND_ID: &str = "ssh";

fn declared_capabilities() -> Vec<String> {
    VALID_WORKSPACE_CAPABILITIES
        .iter()
        .map(|cap| (*cap).to_string())
        .collect()
}

fn handle_frame(line: &str) -> Option<Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value: Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(_) => {
            return Some(failure(
                Value::Null,
                RpcError::new(-32700, "invalid JSON frame"),
            ));
        }
    };

    // Private supervisor bootstrap envelope (non-JSON-RPC).
    if value.get("type").and_then(Value::as_str) == Some("plugin.bootstrap") {
        let proto = protocol_version();
        return Some(json!({
            "type": "plugin.ready",
            "id": BACKEND_ID,
            "protocol": { "major": proto.major, "minor": proto.minor },
        }));
    }

    let id = value.get("id").cloned().unwrap_or(Value::Null);
    if let Err(err) = validate_request(&value) {
        return Some(failure(id, err));
    }

    // Notifications without an `id` produce no response.
    value.get("id")?;

    let method = value
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = value.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        METHOD_HANDSHAKE => {
            let parsed: HandshakeParams = match serde_json::from_value(params) {
                Ok(parsed) => parsed,
                Err(_) => {
                    return Some(failure(
                        id,
                        RpcError::invalid_params("invalid workspace.handshake params"),
                    ));
                }
            };
            if parsed.protocol.major != WORKSPACE_PROTOCOL_MAJOR {
                return Some(failure(
                    id,
                    RpcError::new(
                        NOT_READY,
                        format!(
                            "unsupported workspace protocol major {}; expected {}",
                            parsed.protocol.major, WORKSPACE_PROTOCOL_MAJOR
                        ),
                    )
                    .with_data(json!({"code": "unsupported_workspace_protocol"})),
                ));
            }
            let result = HandshakeResult {
                protocol: protocol_version(),
                backend_id: BACKEND_ID.to_string(),
                plugin_version: env!("CARGO_PKG_VERSION").to_string(),
                capabilities: declared_capabilities(),
            };
            Some(success(id, json!(result)))
        }
        METHOD_CAPABILITIES => {
            let result = CapabilitiesResult {
                backend_id: BACKEND_ID.to_string(),
                capabilities: declared_capabilities(),
                ready: false,
                detail: Some("ssh transport not yet enabled (phase 2 handshake ready)".into()),
            };
            Some(success(id, json!(result)))
        }
        _ => Some(failure(
            id,
            RpcError::new(-32601, format!("method not found: {method}")),
        )),
    }
}

fn read_bounded_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>) -> io::Result<Option<bool>> {
    buf.clear();
    let mut oversized = false;
    loop {
        let available = reader.fill_buf()?;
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

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    let mut raw = Vec::with_capacity(4096);

    while let Ok(Some(oversized)) = read_bounded_line(&mut reader, &mut raw) {
        let response = if oversized {
            Some(failure(
                Value::Null,
                RpcError::new(-32600, "request frame exceeds maximum size"),
            ))
        } else {
            let line = String::from_utf8_lossy(&raw);
            handle_frame(&line)
        };
        if let Some(frame) = response {
            let mut out = match serde_json::to_vec(&frame) {
                Ok(bytes) => bytes,
                Err(_) => continue,
            };
            out.push(b'\n');
            if writer.write_all(&out).is_err() || writer.flush().is_err() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_plugin_protocol::ProtocolVersion;

    #[test]
    fn bootstrap_emits_plugin_ready_without_network_or_credentials() {
        let reply = handle_frame(r#"{"v":1,"type":"plugin.bootstrap","id":"ssh","config":{}}"#)
            .expect("bootstrap must emit ready frame");
        assert_eq!(reply["type"], "plugin.ready");
        assert_eq!(reply["id"], "ssh");
        assert_eq!(reply["protocol"]["major"], WORKSPACE_PROTOCOL_MAJOR);
    }

    #[test]
    fn handshake_succeeds_for_compatible_major_and_rejects_mismatch() {
        let ok_req = pa_plugin_protocol::request(
            1,
            METHOD_HANDSHAKE,
            json!(HandshakeParams {
                protocol: protocol_version(),
                core_version: "0.1.0".into(),
            }),
        );
        let ok_reply = handle_frame(&ok_req.to_string()).unwrap();
        assert_eq!(ok_reply["id"], 1);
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
        let bad_reply = handle_frame(&bad_req.to_string()).unwrap();
        assert_eq!(bad_reply["id"], 2);
        assert_eq!(bad_reply["error"]["code"], NOT_READY);
    }

    #[test]
    fn capabilities_and_unknown_methods_return_structured_jsonrpc() {
        let caps_req = pa_plugin_protocol::request(3, METHOD_CAPABILITIES, json!({}));
        let caps_reply = handle_frame(&caps_req.to_string()).unwrap();
        let parsed: CapabilitiesResult =
            serde_json::from_value(caps_reply["result"].clone()).unwrap();
        assert_eq!(parsed.backend_id, "ssh");
        assert!(!parsed.ready);
        assert!(parsed.capabilities.contains(&"sandbox".to_string()));

        let unknown_req = pa_plugin_protocol::request(4, "workspace.unknown", json!({}));
        let unknown_reply = handle_frame(&unknown_req.to_string()).unwrap();
        assert_eq!(unknown_reply["error"]["code"], -32601);
    }
}
