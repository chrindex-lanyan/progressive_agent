//! Safe HTTP inference hints shared by built-in and plugin transports.
//! Core owns retry policy. Provider messages and raw bodies stay local.

use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
const MAX_ERROR_BYTES: usize = 4096;

/// Leave enough of the idle window to return the known HTTP failure even
/// when the optional diagnostic body stalls after the response headers.
pub fn error_body_timeout(idle: Duration) -> Duration {
    (idle / 2).min(Duration::from_secs(1))
}

/// Both transports report the same millisecond precision as the plugin wire.
pub fn retry_after(value: &str) -> Option<Duration> {
    uncapped_retry_after(value).map(|delay| delay.min(MAX_RETRY_AFTER))
}

/// A read-only refresh can wait for the full server interval without holding a turn open.
pub fn uncapped_retry_after(value: &str) -> Option<Duration> {
    let raw = value.trim();
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let delay = httpdate::parse_http_date(raw)
        .ok()?
        .duration_since(SystemTime::now())
        .unwrap_or_default();
    Some(Duration::from_millis(delay.as_millis() as u64))
}

/// Only structured identifiers can affect classification.
pub fn provider_error_code(error: &Value) -> Option<&str> {
    error
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| error.get("type").and_then(Value::as_str))
}

/// Only this classification crosses the plugin boundary for an SSE error.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamError {
    Context,
    Quota,
    RateLimit,
    Server,
    Unknown,
}

impl StreamError {
    pub fn from_code(code: Option<&str>) -> Self {
        match code {
            Some("context_length_exceeded" | "model_context_window_exceeded") => Self::Context,
            Some("insufficient_quota" | "quota_exceeded") => Self::Quota,
            Some(
                "rate_limit_exceeded"
                | "rate_limit_error"
                | "rate_limit"
                | "rate_limited"
                | "upstream_rate_limit"
                | "too_many_requests"
                | "throttled"
                | "throttling"
                | "concurrency_limit_exceeded"
                | "too_many_concurrent_requests"
                | "requests_limit_exceeded"
                | "429",
            ) => Self::RateLimit,
            Some(
                "server_error"
                | "internal_error"
                | "internal_server_error"
                | "service_unavailable"
                | "service_unavailable_error"
                | "overloaded"
                | "overloaded_error"
                | "server_overloaded"
                | "model_overloaded"
                | "engine_overloaded"
                | "server_busy"
                | "api_error"
                | "model_error"
                | "timeout"
                | "timeout_error"
                | "gateway_timeout"
                | "upstream_error"
                | "upstream_server_error"
                | "upstream_timeout"
                | "bad_gateway"
                | "gateway_error"
                | "connection_error"
                | "capacity_exceeded"
                | "insufficient_capacity"
                | "temporarily_unavailable"
                | "500"
                | "502"
                | "503"
                | "504",
            ) => Self::Server,
            _ => Self::Unknown,
        }
    }
}

pub fn stream_error(root: &Value) -> StreamError {
    let code = root
        .get("error")
        .and_then(provider_error_code)
        .or_else(|| provider_error_code(root));
    StreamError::from_code(code)
}

/// Stable identifiers used by existing HTTP error frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InferenceCode {
    InsufficientQuota,
    ContextLengthExceeded,
}

impl InferenceCode {
    pub fn for_status(status: u16, code: &str) -> Option<Self> {
        match (status, StreamError::from_code(Some(code))) {
            (429, StreamError::Quota) => Some(Self::InsufficientQuota),
            (400 | 413, StreamError::Context) => Some(Self::ContextLengthExceeded),
            _ => None,
        }
    }
}

/// Probe only small error bodies on statuses with a known refinement.
/// Callers keep their own deadlines and only finish after a clean EOF.
pub struct InferenceErrorBody {
    status: u16,
    bytes: Vec<u8>,
}

impl InferenceErrorBody {
    pub fn new(status: u16, content_length: Option<u64>) -> Option<Self> {
        if !matches!(status, 400 | 413 | 429)
            || content_length.is_some_and(|n| n > MAX_ERROR_BYTES as u64)
        {
            return None;
        }
        Some(Self {
            status,
            bytes: Vec::new(),
        })
    }

    pub fn push(&mut self, chunk: &[u8]) -> bool {
        if chunk.len() > MAX_ERROR_BYTES - self.bytes.len() {
            return false;
        }
        self.bytes.extend_from_slice(chunk);
        true
    }

    pub fn finish(self) -> Option<InferenceCode> {
        let body = serde_json::from_slice::<Value>(&self.bytes).ok()?;
        let code = provider_error_code(body.get("error").unwrap_or(&body))?;
        InferenceCode::for_status(self.status, code)
    }
}
