//! Ordered inference blocks. The plugin owns its wire codec and login state.
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::inference_error::StreamError;

pub const VERSION: u16 = 2;

/// Non-secret routing facts retained with the frozen model configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub plugin: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_ref: Option<String>,
    /// Fingerprint of configured key references, never the credential value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_ref_sha256: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct InferenceRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<Tool>,
    pub max_output_tokens: u32,
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parameters: serde_json::Map<String, Value>,
}

#[derive(Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub blocks: Vec<Block>,
}

/// Tool call IDs pair replies within a turn. A continuation is opaque replay
/// data for the same route, never a credential or an executable tool request.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    /// Provider-supplied reasoning summary intended for display.
    Reasoning {
        text: String,
    },
    Image {
        media_type: String,
        data_base64: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    ToolResult {
        id: String,
        content: String,
    },
    Continuation {
        data: Value,
    },
}

/// Plugins emit complete tool calls. Text may stream incrementally.
/// Only the final RPC result terminates the stream (usage may follow finish).
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Block { block: Block },
    Usage { usage: Value },
    Finish { reason: String },
    Error { kind: StreamError },
    SessionExpired,
    Progress,
}
