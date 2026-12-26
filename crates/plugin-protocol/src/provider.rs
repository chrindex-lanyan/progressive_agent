//! Provider semantics are negotiated independently of the stdio envelope.
//! Connection settings live on the operation, never in replayable messages.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::inference_error::StreamError;

pub mod v2;

pub const VERSION: u16 = 1;
pub const MAX_EVENT_BYTES: usize = 1024 * 1024;
/// Responses terminal events can repeat complete output items, including encrypted reasoning.
pub const MAX_RESPONSES_EVENT_BYTES: usize = 8 * 1024 * 1024;

/// Core's projected message and function schemas, without vendor HTTP options.
/// Unspecified thinking must remain distinct from explicitly disabling it.
#[derive(Serialize, Deserialize)]
pub struct InferenceRequest {
    pub model: String,
    pub messages: Vec<Value>,
    #[serde(default)]
    pub tools: Vec<Value>,
    pub max_output_tokens: u32,
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<String>,
}

/// One provider.event notification. Finish closes the assistant message, but
/// billing events may follow. Only the final RPC result closes the stream.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// Assistant fields use the same schema as Core previews. Indexed tool
    /// calls may be fragmented. reasoning_content is also the v1 continuation.
    Delta {
        delta: Map<String, Value>,
        #[serde(default, skip_serializing_if = "Map::is_empty")]
        choice_metadata: Map<String, Value>,
    },
    Metadata {
        response: Map<String, Value>,
    },
    Usage {
        usage: Value,
    },
    Finish {
        reason: String,
    },
    Error {
        kind: StreamError,
    },
    Progress,
}
