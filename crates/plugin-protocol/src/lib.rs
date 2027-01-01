//! JSON-RPC envelopes shared by the core and trusted plugins.
//! Authentication secrets are deliberately absent from core message types.
pub mod git_read;
pub mod git_write;
pub mod inference_error;
#[cfg(feature = "loopback")]
pub mod loopback;
pub mod provider;
#[cfg(feature = "proxy")]
pub mod proxy;
pub mod sse;
pub mod workspace;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// Product & bundled-component version derived from the active Git tag
/// (`git describe --tags --abbrev=0`, or `PA_BUILD_VERSION` during release packaging),
/// falling back to `CARGO_PKG_VERSION` when built outside Git.
pub const APP_VERSION: &str = env!("PA_APP_VERSION");

pub const PROTOCOL_MAJOR: u16 = 1;
pub const PROTOCOL_MINOR: u16 = 0;
pub const MAX_FRAME_BYTES: usize = 1_048_576;
pub const MAX_BATCH_ITEMS: usize = 64;
pub const CAPACITY_FULL: i64 = -32010;
pub const CLIENT_CLOSED: i64 = -32011;
pub const NOT_READY: i64 = -32012;
pub const CONFLICT: i64 = -32020;
pub const NOT_FOUND: i64 = -32021;
pub const STORAGE_ERROR: i64 = -32030;
pub const BUSY: i64 = -32040;
pub const RESPONSE_TOO_LARGE: i64 = -32041;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}
impl Default for ProtocolVersion {
    fn default() -> Self {
        Self {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Initialize {
    pub plugin_instance: Uuid,
    pub max_clients: usize,
    pub core_version: String,
    pub config: Value,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginReady {
    pub plugin_type: String,
    pub endpoint: String,
    pub authentication: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenClient {
    pub key: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientReference {
    pub client_ref: Uuid,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardRequest {
    pub client_ref: Uuid,
    pub request: Value,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoreEvent {
    pub client_ref: Uuid,
    pub event: Value,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}
impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(-32602, message)
    }
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}
impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}
impl std::error::Error for RpcError {}

pub fn request(id: impl Into<Value>, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id.into(), "method":method, "params":params})
}
pub fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0", "method":method, "params":params})
}
pub fn success(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "result":result})
}
pub fn failure(id: Value, error: RpcError) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "error":error})
}
/// Encode an oversized response error without a trailing newline. Preserve the
/// request ID unless the error frame itself would exceed the same limit.
pub fn response_too_large_line(id: Value) -> String {
    let mut frame = failure(
        id,
        RpcError::new(
            RESPONSE_TOO_LARGE,
            "response exceeds frame limit; query a smaller page",
        ),
    );
    let line = frame.to_string();
    if line.len() <= MAX_FRAME_BYTES {
        line
    } else {
        frame["id"] = Value::Null;
        frame.to_string()
    }
}
pub fn valid_id(id: &Value) -> bool {
    id.is_string() || id.is_number() || id.is_null()
}
pub fn validate_request(value: &Value) -> Result<(), RpcError> {
    let object = value
        .as_object()
        .ok_or_else(|| RpcError::new(-32600, "request must be an object"))?;
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || object.get("method").and_then(Value::as_str).is_none()
    {
        return Err(RpcError::new(-32600, "expected JSON-RPC 2.0 request"));
    }
    if object.get("id").is_some_and(|id| !valid_id(id)) {
        return Err(RpcError::new(-32600, "invalid request id"));
    }
    if object
        .get("params")
        .is_some_and(|p| !p.is_object() && !p.is_array())
    {
        return Err(RpcError::invalid_params(
            "params must be an object or array",
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/mod.rs"]
mod tests;
