//! M1 text-only, single-choice Chat Completions adapter.
//!
//! This layer owns one HTTP attempt, not retries, tool execution, or permissions.
//! Previews are lossy; only a successful Completion is authoritative. Error partials
//! are audit envelopes, NOT resumable histories or executable tool calls.

use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crate::network::{NetworkProxy, RoutedHttp};

use futures_util::StreamExt;
pub(super) use pa_plugin_protocol::inference_error::provider_error_code;
use pa_plugin_protocol::inference_error::{
    InferenceCode, InferenceErrorBody, MAX_RETRY_AFTER, StreamError, error_body_timeout,
    retry_after, stream_error,
};
use pa_plugin_protocol::provider::{Event, MAX_EVENT_BYTES};
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::Sender;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use pa_plugin_protocol::provider::v2;
#[path = "semantic_v2.rs"]
pub(crate) mod semantic_v2;

use super::sse::{Decoder, SseError, SseEvent};

const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 256 * 1024;
const MAX_TOOLS: usize = 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    OpenAi,
    DeepSeek,
    /// OpenAI Responses API. Requests and streams are projected by the
    /// independent responses adapter; Chat Completions is never reused.
    OpenAiResponses,
    /// Anthropic Messages API v1. Requests and streams are projected by the
    /// independent anthropic adapter; no other protocol is ever reused.
    AnthropicMessages,
}

/// Explicit per-model Messages mode; absent keeps the original text contract.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AnthropicThinking {
    Adaptive {},
    Enabled { budget_tokens: u32 },
}

impl AnthropicThinking {
    pub(crate) fn validate(&self, max_output_tokens: u32) -> Result<(), ProviderError> {
        if let Self::Enabled { budget_tokens } = self
            && (*budget_tokens < super::capabilities::ANTHROPIC_MIN_BUDGET_TOKENS
                || *budget_tokens >= max_output_tokens)
        {
            return Err(fail("configuration", "anthropic_thinking_budget"));
        }
        Ok(())
    }
}

#[derive(Clone, Serialize)]
pub struct ProviderConfig {
    pub profile: Profile,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_v2: Option<v2::Route>,
    pub base_url: String,
    pub model: String,
    /// Environment variable name carrying the credential. Empty is a valid
    /// absence of an environment reference; the catalog's `api_key_file` may
    /// supply the secret instead. This type never reads the variable.
    pub api_key_env: String,
    pub max_output_tokens: u32,
    /// Provenance only; never changes the legacy request/snapshot wire shape.
    #[serde(skip)]
    pub(crate) max_output_tokens_declared: bool,
    /// Explicit model activation; absent/false keeps old frozen text requests.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub vision_enabled: bool,
    /// DeepSeek toggle, or explicit off (`false`) for Responses without a protected effort.
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anthropic_thinking: Option<AnthropicThinking>,
    /// Explicit opt-in for Anthropic Messages endpoints that omit thinking signatures.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub anthropic_allow_empty_signature: bool,
    /// Explicit endpoint/model opt-in; never inferred from model names.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub responses_dynamic_tools: bool,
    /// Explicit support for effort updates while retaining the original prefix.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub responses_configuration_updates: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub responses_unencrypted_reasoning_replay: bool,
    pub connect_timeout_ms: u64,
    pub idle_timeout_ms: u64,
    pub total_timeout_ms: u64,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            profile: Profile::DeepSeek,
            provider_v2: None,
            base_url: "https://api.deepseek.com".into(),
            model: "deepseek-flash".into(),
            api_key_env: "PA_PROVIDER_API_KEY".into(),
            max_output_tokens: 128000,
            max_output_tokens_declared: false,
            vision_enabled: false,
            thinking: None,
            reasoning_effort: None,
            anthropic_thinking: None,
            anthropic_allow_empty_signature: false,
            responses_dynamic_tools: false,
            responses_configuration_updates: false,
            responses_unencrypted_reasoning_replay: false,
            connect_timeout_ms: 10_000,
            // Long reasoning/model turns and buffered SSE gateways can pause
            // well beyond 30s between chunks or need more than two minutes
            // overall; these defaults leave headroom while remaining bounded.
            idle_timeout_ms: 120_000,
            total_timeout_ms: 600_000,
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProviderConfigFields {
    provider_v2: Option<v2::Route>,
    profile: Profile,
    base_url: String,
    model: String,
    api_key_env: String,
    #[serde(default, deserialize_with = "deserialize_explicit_u32")]
    max_output_tokens: Option<u32>,
    vision_enabled: bool,
    thinking: Option<bool>,
    reasoning_effort: Option<String>,
    anthropic_thinking: Option<AnthropicThinking>,
    anthropic_allow_empty_signature: bool,
    responses_dynamic_tools: bool,
    responses_configuration_updates: bool,
    responses_unencrypted_reasoning_replay: bool,
    connect_timeout_ms: u64,
    idle_timeout_ms: u64,
    total_timeout_ms: u64,
}

impl Default for ProviderConfigFields {
    fn default() -> Self {
        let config = ProviderConfig::default();
        Self {
            profile: config.profile,
            provider_v2: None,
            base_url: config.base_url,
            model: config.model,
            api_key_env: config.api_key_env,
            max_output_tokens: None,
            vision_enabled: config.vision_enabled,
            thinking: config.thinking,
            reasoning_effort: config.reasoning_effort,
            anthropic_thinking: config.anthropic_thinking,
            responses_dynamic_tools: config.responses_dynamic_tools,
            responses_configuration_updates: config.responses_configuration_updates,
            responses_unencrypted_reasoning_replay: config.responses_unencrypted_reasoning_replay,
            anthropic_allow_empty_signature: config.anthropic_allow_empty_signature,
            connect_timeout_ms: config.connect_timeout_ms,
            idle_timeout_ms: config.idle_timeout_ms,
            total_timeout_ms: config.total_timeout_ms,
        }
    }
}

fn deserialize_explicit_u32<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    u32::deserialize(deserializer).map(Some)
}

impl<'de> Deserialize<'de> for ProviderConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let fields = ProviderConfigFields::deserialize(deserializer)?;
        let defaults = Self::default();
        Ok(Self {
            profile: fields.profile,
            provider_v2: fields.provider_v2,
            base_url: fields.base_url,
            model: fields.model,
            api_key_env: fields.api_key_env,
            max_output_tokens: fields
                .max_output_tokens
                .unwrap_or(defaults.max_output_tokens),
            max_output_tokens_declared: fields.max_output_tokens.is_some(),
            vision_enabled: fields.vision_enabled,
            thinking: fields.thinking,
            reasoning_effort: fields.reasoning_effort,
            anthropic_thinking: fields.anthropic_thinking,
            responses_dynamic_tools: fields.responses_dynamic_tools,
            responses_configuration_updates: fields.responses_configuration_updates,
            responses_unencrypted_reasoning_replay: fields.responses_unencrypted_reasoning_replay,
            anthropic_allow_empty_signature: fields.anthropic_allow_empty_signature,
            connect_timeout_ms: fields.connect_timeout_ms,
            idle_timeout_ms: fields.idle_timeout_ms,
            total_timeout_ms: fields.total_timeout_ms,
        })
    }
}

/// The single source of truth for the inference path derived from a base URL.
///
/// The wire client and the legacy model-identity matcher both call this pure
/// function, so one configured `base_url` can never normalize to two different
/// endpoints. A bare origin receives the profile's native path: Anthropic's
/// native SDK uses `/v1`, so `https://api.anthropic.com` maps to
/// `/v1/messages` (and `/v1/models` for discovery); the other profiles keep
/// their historical unprefixed `/chat/completions` and `/responses` paths.
/// Explicit gateway prefixes and complete protocol paths are preserved, and an
/// already-suffixed path is never doubled.
pub(super) fn endpoint_path(profile: Profile, path: &str) -> String {
    let path = path.trim_end_matches('/');
    match profile {
        Profile::OpenAiResponses => {
            if path.ends_with("/responses") {
                path.to_owned()
            } else {
                format!("{path}/responses")
            }
        }
        Profile::AnthropicMessages => {
            if path.is_empty() {
                // The native Anthropic SDK uses /v1 at a bare origin.
                // Preserve custom gateway prefixes and explicit endpoints.
                "/v1/messages".to_owned()
            } else if path.ends_with("/messages") {
                path.to_owned()
            } else {
                format!("{path}/messages")
            }
        }
        Profile::OpenAi | Profile::DeepSeek => {
            if path.ends_with("/chat/completions") {
                path.to_owned()
            } else {
                format!("{path}/chat/completions")
            }
        }
    }
}

impl ProviderConfig {
    /// Pure validation: never reads an environment variable or resolves a host.
    pub fn validate(&self) -> Result<(), ProviderError> {
        self.endpoint()?;
        if self.provider_v2.is_some() && self.profile != Profile::OpenAi {
            return Err(fail("configuration", "plugin_profile"));
        }
        if self.vision_enabled && self.profile == Profile::DeepSeek {
            return Err(fail("unsupported", "chat_vision_configuration"));
        }
        if self.anthropic_thinking.is_some() && self.profile != Profile::AnthropicMessages {
            return Err(fail(
                "unsupported",
                "anthropic_messages_reasoning_configuration",
            ));
        }
        if self.responses_dynamic_tools && self.profile != Profile::OpenAiResponses {
            return Err(fail("unsupported", "responses_dynamic_tools_configuration"));
        }
        if self.responses_configuration_updates && self.profile != Profile::OpenAiResponses {
            return Err(fail(
                "unsupported",
                "responses_configuration_updates_configuration",
            ));
        }
        if self.responses_unencrypted_reasoning_replay && self.profile != Profile::OpenAiResponses {
            return Err(fail(
                "unsupported",
                "responses_unencrypted_reasoning_replay_configuration",
            ));
        }
        if self.anthropic_allow_empty_signature && self.profile != Profile::AnthropicMessages {
            return Err(fail(
                "unsupported",
                "anthropic_allow_empty_signature_configuration",
            ));
        }
        if self.model.is_empty()
            || self.model.len() > 256
            || !self
                .model
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.:/".contains(&c))
            || !self.model.bytes().any(|c| c.is_ascii_alphanumeric())
        {
            return Err(fail("configuration", "invalid_model"));
        }
        // Empty means "no environment reference": a catalog provider may read a
        // 0600 key file instead. A non-empty name keeps the strict variable
        // syntax. Credential availability is a resolve-time NOT_READY, never a
        // configuration value or a reason to read the environment here.
        if !self.api_key_env.is_empty() {
            let mut name = self.api_key_env.bytes();
            if self.api_key_env.len() > 256
                || !name
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
                || !name.all(|c| c.is_ascii_alphanumeric() || c == b'_')
            {
                return Err(fail("configuration", "invalid_key_environment_name"));
            }
        }
        if self.max_output_tokens == 0 {
            return Err(fail("configuration", "invalid_output_limit"));
        }
        for milliseconds in [
            self.connect_timeout_ms,
            self.idle_timeout_ms,
            self.total_timeout_ms,
        ] {
            if milliseconds == 0
                || Instant::now()
                    .checked_add(Duration::from_millis(milliseconds))
                    .is_none()
            {
                return Err(fail("configuration", "invalid_timeout"));
            }
        }
        match self.profile {
            Profile::OpenAi
                if self.thinking.is_some()
                    || self.reasoning_effort.as_deref().is_some_and(|effort| {
                        !super::capabilities::OPENAI_CHAT_EFFORTS.contains(&effort)
                    }) =>
            {
                // Chat accepts the standard effort field, not the DeepSeek switch.
                return Err(fail("unsupported", "openai_reasoning_configuration"));
            }
            Profile::DeepSeek
                if self
                    .reasoning_effort
                    .as_deref()
                    .is_some_and(|v| !pa_deepseek_projection::EFFORTS.contains(&v)) =>
            {
                return Err(fail("configuration", "invalid_deepseek_reasoning_effort"));
            }
            Profile::DeepSeek => {}
            Profile::OpenAiResponses
                if self.thinking == Some(true)
                    || (self.thinking == Some(false) && self.reasoning_effort.is_some())
                    || self
                        .reasoning_effort
                        .as_deref()
                        .is_some_and(|v| !super::responses::continuation::valid_effort(v)) =>
            {
                // Continuation requires a supported effort, never a boolean on.
                return Err(fail(
                    "unsupported",
                    "openai_responses_reasoning_configuration",
                ));
            }
            Profile::AnthropicMessages
                if self.thinking.is_some()
                    || (self.anthropic_thinking.is_none() && self.reasoning_effort.is_some())
                    || self.reasoning_effort.as_deref().is_some_and(|effort| {
                        !super::capabilities::ANTHROPIC_EFFORTS.contains(&effort)
                    }) =>
            {
                return Err(fail(
                    "unsupported",
                    "anthropic_messages_reasoning_configuration",
                ));
            }
            Profile::AnthropicMessages => {
                if let Some(thinking) = &self.anthropic_thinking {
                    thinking.validate(self.max_output_tokens)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    // The same offline projection produces the frozen digest for either route.
    pub(crate) fn deepseek_projection(&self) -> Option<pa_deepseek_projection::Projection<'_>> {
        (self.profile == Profile::DeepSeek).then_some(pa_deepseek_projection::Projection {
            model: &self.model,
            max_output_tokens: self.max_output_tokens,
            thinking: self.thinking,
            reasoning_effort: self.reasoning_effort.as_deref(),
        })
    }

    pub(super) fn endpoint(&self) -> Result<reqwest::Url, ProviderError> {
        let bad = || fail("configuration", "invalid_base_url");
        if self.base_url.trim() != self.base_url || self.base_url.chars().any(char::is_control) {
            return Err(bad());
        }
        let mut url = reqwest::Url::parse(&self.base_url).map_err(|_| bad())?;
        // Also reject syntactically present but empty userinfo (http://@host).
        let authority = self
            .base_url
            .split_once("://")
            .map(|(_, rest)| rest.split('/').next().unwrap_or(""));
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || authority.is_some_and(|s| s.contains('@'))
        {
            return Err(bad());
        }
        // Shared with the migration matcher; never duplicate this rule here.
        if self.provider_v2.is_some() {
            return Ok(url);
        }
        let path = endpoint_path(self.profile, url.path());
        url.set_path(&path);
        Ok(url)
    }
}

/// How a failed model attempt may be retried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetryPolicy {
    Never,
    /// Transient transport/rate-limit/server/timeout failures governed by
    /// `model_retry_limit`.
    Bounded,
    /// No assistant turn was committed. Both attempt and empty reply limits apply.
    Empty,
    /// A protocol error before an assistant message or tool call was committed.
    /// It may be replayed at most once per step, within the configured attempt budget.
    Once,
}

/// Deliberately has no derived Debug: neither credentials nor audit data may leak.
/// Display/Debug contain ONLY static codes and an optional numeric HTTP status.
pub struct ProviderError {
    kind: &'static str,
    code: &'static str,
    status: Option<u16>,
    retry: RetryPolicy,
    retry_after: Option<Duration>,
    partial: Option<Value>,
}

impl ProviderError {
    pub(crate) fn admission_refused() -> Self {
        fail("policy", "model_admission_refused")
    }

    pub fn kind(&self) -> &'static str {
        self.kind
    }

    /// An audit-only envelope with message/usage/finish_reason/metadata. It may
    /// contain incomplete tool identities and must never be replayed or executed.
    pub fn partial(&self) -> Option<&Value> {
        self.partial.as_ref()
    }

    pub fn http_status(&self) -> Option<u16> {
        self.status
    }

    /// Optional bounded retry delay parsed from an upstream `Retry-After`
    /// header on a retryable HTTP status.
    pub fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }

    pub(super) fn with_retry_after(mut self, delay: Duration) -> Self {
        self.retry_after = Some(delay.min(MAX_RETRY_AFTER));
        self
    }

    /// Whether this failure may be attempted again. Transient transport
    /// failures, attempt timeouts, and provider throttling/overload are
    /// retryable both as an HTTP status and as an SSE `error` event carried
    /// inside a healthy HTTP 200 stream (where no status exists). Truncated
    /// incomplete streams and malformed response tool-call identities are
    /// recoverable at most once (`RetryPolicy::Once`) because no assistant
    /// message or tool dispatch was committed. Explicit quota exhaustion,
    /// other protocol, unsupported, configuration and policy failures are not
    /// retried.
    pub fn is_retryable(&self) -> bool {
        !matches!(self.retry, RetryPolicy::Never)
    }

    /// How this failure may be retried. `Once` is consumed by the runtime at
    /// most once per step and never bypasses the configured attempt budget.
    pub(crate) fn retry_policy(&self) -> RetryPolicy {
        self.retry
    }

    pub(super) fn retry_once(mut self) -> Self {
        self.retry = RetryPolicy::Once;
        self
    }

    pub(super) fn without_retry(mut self) -> Self {
        self.retry = RetryPolicy::Never;
        self
    }

    /// Stable, non-secret diagnostic code; never derived from provider text.
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// Attaches a bounded audit envelope without overwriting an existing one.
    /// Used by the Responses collector; the payload must never contain provider
    /// message text, request bodies or credentials.
    pub(super) fn with_attached_partial(mut self, partial: Value) -> Self {
        if self.partial.is_none() {
            self.partial = Some(partial);
        }
        self
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "chat provider {} ({})", self.kind, self.code)?;
        if let Some(status) = self.status {
            write!(f, "; HTTP {status}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}
impl Error for ProviderError {}

/// A standalone result is consumed as text and is never replayed as an
/// assistant turn. This is a per-call property, not a provider setting.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompletionMode {
    Conversation,
    StandaloneText,
}

pub(crate) type Admission<'a> = Option<&'a (dyn Fn() -> Result<(), ProviderError> + Send + Sync)>;
pub(super) fn admit(admission: Admission<'_>) -> Result<(), ProviderError> {
    match admission {
        Some(check) => check(),
        None => Ok(()),
    }
}

pub(super) fn fail(kind: &'static str, code: &'static str) -> ProviderError {
    ProviderError {
        kind,
        code,
        status: None,
        retry: match (kind, code) {
            ("transport" | "rate_limit" | "server" | "timeout", _) => RetryPolicy::Bounded,
            ("incomplete", "responses_empty_output" | "continuation_missing_visible_output") => {
                RetryPolicy::Empty
            }
            // Mid-stream SSE drops/aborts leave no committed assistant turn or
            // tool dispatch, so replaying the same frozen request is safe.
            // Semantic incomplete outcomes (output_length, restricted_output,
            // context_window_exceeded) remain non-retryable.
            (
                "incomplete",
                "missing_done"
                | "missing_finish"
                | "missing_terminal"
                | "missing_stop_reason"
                | "unterminated_sse_event"
                | "provider_aborted"
                | "plugin_exited",
            )
            | ("protocol", "missing_event_type") => RetryPolicy::Once,
            _ => RetryPolicy::Never,
        },
        retry_after: None,
        partial: None,
    }
}

/// A model response violated tool-call identity/name structure while being
/// assembled. No assistant message has been committed and no tool has been
/// dispatched, so the same frozen request may be replayed once.
pub(super) fn tool_call_protocol_error(code: &'static str) -> ProviderError {
    fail("protocol", code).retry_once()
}

pub(super) fn classify_provider_error(code: Option<&str>, fallback: &'static str) -> ProviderError {
    classify_stream_error(StreamError::from_code(code), fallback)
}

pub(super) fn classify_stream_error(kind: StreamError, fallback: &'static str) -> ProviderError {
    match kind {
        StreamError::Context => fail("context", "context_window_exceeded").without_retry(),
        StreamError::Quota => fail("rate_limit", "provider_rate_limit").without_retry(),
        StreamError::RateLimit => fail("rate_limit", "provider_rate_limit"),
        StreamError::Server => fail("server", "provider_server_error"),
        StreamError::Unknown => fail("protocol", fallback),
    }
}

/// Classify an untyped SSE JSON object that carries an explicit `"error"` field
/// or a top-level gateway `"code"` (e.g. `{"code":"overloaded"}` or `{"code":503}`
/// injected mid-stream on HTTP 200 by rate-limiting AI gateways). Returns `None`
/// for arbitrary non-error objects so callers can report `missing_event_type`.
pub(super) fn classify_untyped_gateway_error(root: &Map<String, Value>) -> Option<ProviderError> {
    if let Some(error) = root
        .get("error")
        .filter(|value| !value.is_null() && **value != Value::Bool(false))
    {
        if let Some(code) = provider_error_code(error)
            .or_else(|| root.get("code").and_then(Value::as_str))
            .or_else(|| root.get("type").and_then(Value::as_str))
        {
            return Some(classify_provider_error(Some(code), "provider_error"));
        }
        if let Some(status) = error
            .get("code")
            .and_then(Value::as_u64)
            .and_then(|status| u16::try_from(status).ok())
            .filter(|status| (400..=599).contains(status))
        {
            return Some(http_error(status));
        }
        return Some(classify_provider_error(None, "provider_error"));
    }
    match root.get("code") {
        Some(Value::String(code)) => {
            let classified = classify_provider_error(Some(code.as_str()), "provider_error");
            (classified.kind() != "protocol").then_some(classified)
        }
        Some(Value::Number(num)) => num
            .as_u64()
            .and_then(|status| u16::try_from(status).ok())
            .filter(|status| (400..=599).contains(status))
            .map(http_error),
        _ => None,
    }
}

pub(super) fn http_error(status: u16) -> ProviderError {
    ProviderError {
        status: Some(status),
        retry: if status == 408 || status == 429 || (500..=599).contains(&status) {
            RetryPolicy::Bounded
        } else {
            RetryPolicy::Never
        },
        ..fail("http", "http_status")
    }
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    retry_after(headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?)
}

/// Only complete, small 429/400/413 JSON bodies with structured error codes can
/// refine the status-based classification (`insufficient_quota`/`quota_exceeded`
/// on 429; `context_length_exceeded`/`model_context_window_exceeded` on 400/413).
/// Free-form messages are never inspected, and other HTTP errors (in particular
/// authentication 401/403 errors) are never read.
pub(super) async fn inference_http_error(
    mut response: reqwest::Response,
    cancel: &CancellationToken,
    deadline: Instant,
    idle: Duration,
) -> ProviderError {
    let status = response.status().as_u16();
    let mut fallback = http_error(status);
    if fallback.is_retryable()
        && let Some(delay) = parse_retry_after(response.headers())
    {
        fallback = fallback.with_retry_after(delay);
    }
    let Some(mut body) = InferenceErrorBody::new(status, response.content_length()) else {
        return fallback;
    };

    let deadline = deadline.min(Instant::now() + error_body_timeout(idle));
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return fail("cancelled", "cancelled"),
            // The status already arrived within the attempt. A timed-out probe
            // cannot override it, and must not extend that attempt's deadline.
            _ = tokio::time::sleep_until(deadline) => return fallback,
            result = response.chunk() => result,
        };
        match chunk {
            Ok(Some(chunk)) if body.push(&chunk) => {}
            Ok(None) => break,
            _ => return fallback,
        }
    }
    refine_inference_error(fallback, body.finish())
}

pub(super) fn refine_inference_error(
    fallback: ProviderError,
    code: Option<InferenceCode>,
) -> ProviderError {
    match code {
        Some(InferenceCode::InsufficientQuota) => fallback.without_retry(),
        Some(InferenceCode::ContextLengthExceeded) => ProviderError {
            status: fallback.status,
            retry: RetryPolicy::Never,
            ..fail("context", "context_window_exceeded")
        },
        None => fallback,
    }
}

pub(super) fn transport_error(error: reqwest::Error) -> ProviderError {
    // Do not retain reqwest's error: its Display/source can contain a URL.
    if error.is_timeout() {
        fail("timeout", "transport_timeout")
    } else {
        fail("transport", "http_transport")
    }
}

/// Maps a validated inference endpoint to its management GET /models URL.
/// This is a path-only projection on the same origin: it never joins a
/// server-supplied URL, so a credential can never move to another origin.
pub(super) fn models_endpoint(endpoint: &reqwest::Url) -> Result<reqwest::Url, ProviderError> {
    let mut endpoint = endpoint.clone();
    let endpoint_path = endpoint.path().trim_end_matches('/');
    let base = endpoint_path
        .strip_suffix("/chat/completions")
        .or_else(|| endpoint_path.strip_suffix("/responses"))
        .or_else(|| endpoint_path.strip_suffix("/messages"))
        .unwrap_or(endpoint_path);
    endpoint.set_path(&format!("{base}/models"));
    Ok(endpoint)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Completion {
    pub message: Value,
    /// None = missing; Some(Null) = explicit null; object counters retain zero.
    /// Custom deserialization preserves explicit null as Some(Value::Null).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_usage"
    )]
    pub usage: Option<Value>,
    pub finish_reason: String,
    pub metadata: Value,
}

fn present_usage<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

const MAX_TRANSPORT_HEADERS: usize = 32;
const MAX_HEADER_VALUE_BYTES: usize = 8192;
const MAX_HEADER_TOTAL_BYTES: usize = 32768;
const MAX_PROXY_BYTES: usize = 4096;
const MAX_PROBE_BYTES: usize = 1024 * 1024;
const MAX_PROBE_MODELS: usize = 1024;

/// Transport references only. Intentionally NOT Serialize: never snapshot headers
/// or proxy credentials alongside the pure ProviderConfig request projection.
#[derive(Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TransportConfig {
    pub headers: BTreeMap<String, HeaderValueSource>,
    pub proxy: Option<ProxyConfig>,
}

/// Custom headers accept an environment reference only, never a stored value.
#[derive(Clone, Default, Serialize)]
pub struct HeaderValueSource {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_env: Option<String>,
}

impl<'de> Deserialize<'de> for HeaderValueSource {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // A positional struct would reinterpret the retired static value slot as an ENV name.
        struct HeaderMapOnly;
        impl<'de> serde::de::Visitor<'de> for HeaderMapOnly {
            type Value = HeaderValueSource;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a header object with a single value_env field")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                use serde::de::Error;
                if map.next_key::<String>()?.as_deref() != Some("value_env") {
                    return Err(A::Error::custom(
                        "header requires an explicit value_env field",
                    ));
                }
                let name = map.next_value::<String>()?;
                if map.next_key::<serde::de::IgnoredAny>()?.is_some() {
                    return Err(A::Error::custom("header requires exactly one field"));
                }
                Ok(HeaderValueSource {
                    value_env: Some(name),
                })
            }
        }
        deserializer.deserialize_map(HeaderMapOnly)
    }
}

/// Exactly one source is required. Only env references can contain proxy userinfo.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProxyConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url_env: Option<String>,
}

fn validate_environment_name(name: &str) -> Result<(), ProviderError> {
    let mut bytes = name.bytes();
    if name.len() > 256
        || !bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(fail("configuration", "invalid_transport_environment_name"));
    }
    Ok(())
}

fn transport_header_value(value: &str) -> Result<HeaderValue, ProviderError> {
    if value.len() > MAX_HEADER_VALUE_BYTES || value.contains(['\r', '\n']) {
        return Err(fail("configuration", "invalid_transport_header_value"));
    }
    let mut header = HeaderValue::from_str(value)
        .map_err(|_| fail("configuration", "invalid_transport_header_value"))?;
    header.set_sensitive(true);
    Ok(header)
}

fn proxy_url(value: &str, allow_credentials: bool) -> Result<reqwest::Url, ProviderError> {
    let bad = || fail("configuration", "invalid_proxy_url");
    if value.len() > MAX_PROXY_BYTES || value.trim() != value || value.chars().any(char::is_control)
    {
        return Err(bad());
    }
    let url = reqwest::Url::parse(value).map_err(|_| bad())?;
    let authority = value
        .split_once("://")
        .map(|(_, rest)| rest.split('/').next().unwrap_or(""));
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
        || (!allow_credentials
            && (url.password().is_some()
                || !url.username().is_empty()
                || authority.is_some_and(|a| a.contains('@'))))
    {
        return Err(bad());
    }
    Ok(url)
}

impl TransportConfig {
    /// Pure syntax/bounds validation; no ENV access or client construction.
    pub fn validate(&self) -> Result<(), ProviderError> {
        if self.headers.len() > MAX_TRANSPORT_HEADERS {
            return Err(fail("configuration", "too_many_transport_headers"));
        }
        let mut seen = HashSet::new();
        for (name, source) in &self.headers {
            if name.len() > 256 {
                return Err(fail("configuration", "invalid_transport_header_name"));
            }
            let parsed = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| fail("configuration", "invalid_transport_header_name"))?;
            let lower = parsed.as_str();
            if !seen.insert(lower.to_owned()) {
                return Err(fail("configuration", "duplicate_transport_header"));
            }
            if matches!(
                lower,
                "authorization"
                    | "proxy-authorization"
                    | "cookie"
                    | "host"
                    | "content-length"
                    | "transfer-encoding"
                    | "connection"
                    | "content-type"
            ) {
                return Err(fail("configuration", "controlled_transport_header"));
            }
            let name = source
                .value_env
                .as_deref()
                .ok_or_else(|| fail("configuration", "header_requires_environment"))?;
            validate_environment_name(name)?;
        }
        if let Some(proxy) = &self.proxy {
            match (&proxy.url, &proxy.url_env) {
                (Some(url), None) => {
                    proxy_url(url, false)?;
                }
                (None, Some(name)) => {
                    validate_environment_name(name)?;
                }
                _ => return Err(fail("configuration", "ambiguous_proxy_source")),
            }
        }
        Ok(())
    }

    /// Canonical non-secret review scope. Never resolves environment values.
    pub(super) fn search_trust_scope(&self) -> Result<Value, ProviderError> {
        self.validate()?;
        let headers: BTreeMap<_, _> = self
            .headers
            .iter()
            .map(|(name, source)| {
                (
                    name.to_ascii_lowercase(),
                    source
                        .value_env
                        .as_deref()
                        .expect("validated header source"),
                )
            })
            .collect();
        let proxy = match &self.proxy {
            Some(source) => match (&source.url, &source.url_env) {
                (Some(url), None) => json!({"url": proxy_url(url, false)?.to_string()}),
                (None, Some(name)) => json!({"url_env": name}),
                _ => return Err(fail("configuration", "ambiguous_proxy_source")),
            },
            None => Value::Null,
        };
        Ok(json!({"headers": headers, "proxy": proxy}))
    }

    pub fn sanitized(&self) -> Value {
        // Hide even invalid values before validation; never parse/display raw URLs.
        let headers: BTreeMap<_, _> = self
            .headers
            .keys()
            .map(|name| {
                (
                    name,
                    json!({ "source": "environment", "value": "[redacted]" }),
                )
            })
            .collect();
        json!({ "headers": headers, "proxy": self.proxy.as_ref().map(|p| json!({
            "source": if p.url_env.is_some() { "environment" } else { "static" },
            "url": "[redacted]" })) })
    }

    fn materialize<F>(&self, lookup: &F) -> Result<(HeaderMap, Option<String>), ProviderError>
    where
        F: Fn(&str) -> Option<String>,
    {
        self.validate()?;
        let mut headers = HeaderMap::new();
        let mut total = 0usize;
        for (name, source) in &self.headers {
            let name_env = source
                .value_env
                .as_deref()
                .expect("validated header source");
            let value = lookup(name_env)
                .ok_or_else(|| fail("configuration", "missing_transport_environment"))?;
            total += name.len() + value.len();
            if total > MAX_HEADER_TOTAL_BYTES {
                return Err(fail("configuration", "transport_headers_too_large"));
            }
            let value = transport_header_value(&value)?;
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| fail("configuration", "invalid_transport_header_name"))?;
            headers.insert(name, value);
        }
        let proxy = match &self.proxy {
            None => None,
            Some(source) => {
                let (value, allow_credentials) = match (&source.url, &source.url_env) {
                    (Some(value), None) => (value.clone(), false),
                    (None, Some(name)) => (
                        lookup(name).ok_or_else(|| {
                            fail("configuration", "missing_transport_environment")
                        })?,
                        true,
                    ),
                    _ => return Err(fail("configuration", "ambiguous_proxy_source")),
                };
                let url = proxy_url(&value, allow_credentials)?;
                Some(url.to_string())
            }
        };
        Ok((headers, proxy))
    }
}

impl fmt::Debug for TransportConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.sanitized())
    }
}
impl fmt::Debug for HeaderValueSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HeaderValueSource { [redacted] }")
    }
}
impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProxyConfig { [redacted] }")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeAuthentication {
    /// A successful model-list request does not prove that authentication is required.
    AcceptedOrNotRequired,
    Failed,
    Forbidden,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelEndpointSupport {
    Supported,
    Unsupported,
    Unknown,
}

/// A connectivity diagnostic, never proof that inference is available. A 404
/// means only the optional /models endpoint is absent, not that Chat cannot work.
#[derive(Clone, Debug, Serialize)]
pub struct ProbeReport {
    pub reachable: bool,
    pub http_status: u16,
    pub authentication: ProbeAuthentication,
    pub model_endpoint: ModelEndpointSupport,
    pub model_ids: Vec<String>,
    pub inference_called: bool,
    pub diagnostic: Option<&'static str>,
}

/// A reusable client. It never reads api_key_env; the caller supplies the secret.
/// No Debug implementation, so headers cannot accidentally enter diagnostics.
#[derive(Clone)]
pub struct ChatClient {
    // Opaque identity for the materialized transport. Never derived from the secret.
    transport_instance_id: uuid::Uuid,
    pub(super) plugin: Option<super::plugin::Route>,
    pub(super) plugin_transport: Value,
    // Visible to the sibling protocol adapters only; never re-exported.
    pub(super) config: ProviderConfig,
    pub(super) endpoint: reqwest::Url,
    http: Arc<RoutedHttp>,
    pub(super) authorization: HeaderValue,
    /// Present only for the anthropic_messages profile. The Messages adapter
    /// sends this as x-api-key instead of the OpenAI authorization header.
    pub(super) x_api_key: Option<HeaderValue>,
}

pub fn build_request(
    config: &ProviderConfig,
    messages: &[Value],
    tools: &[Value],
) -> Result<Value, ProviderError> {
    build_request_with_fallback(config, messages, tools, false)
}

pub(crate) fn build_request_with_fallback(
    config: &ProviderConfig,
    messages: &[Value],
    tools: &[Value],
    allow_canonical_fallback: bool,
) -> Result<Value, ProviderError> {
    build_request_for_snapshot(
        config,
        messages,
        tools,
        allow_canonical_fallback,
        Default::default(),
    )
}

pub(crate) fn build_request_for_snapshot(
    config: &ProviderConfig,
    messages: &[Value],
    tools: &[Value],
    allow_canonical_fallback: bool,
    responses_options: super::responses::ProjectionOptions,
) -> Result<Value, ProviderError> {
    if config.profile == Profile::OpenAiResponses {
        return super::responses::build_request_with_options(
            config,
            messages,
            tools,
            allow_canonical_fallback,
            responses_options,
        );
    }
    if config.profile == Profile::AnthropicMessages {
        return super::anthropic::build_request_with_fallback(
            config,
            messages,
            tools,
            allow_canonical_fallback,
            responses_options.checkpoint_history,
        );
    }
    config.validate()?;
    let tools = project_tools(tools)?;
    let mut stripped;
    let effective_messages = if allow_canonical_fallback {
        stripped = messages.to_vec();
        // A checkpoint replaces only its old prefix. Likewise, after a route
        // change, only history through the last incompatible turn is stale.
        let reset = if config.provider_v2.is_some() {
            let changed = semantic_v2::stale_prefix(messages, config);
            // checkpoint_history counts projected history after the system prompt.
            let history = responses_options.checkpoint_history;
            let system = history > 0 && messages.first().is_some_and(|m| m["role"] == "system");
            history
                .saturating_add(usize::from(system))
                .max(changed)
                .min(messages.len())
        } else {
            messages.len()
        };
        super::continuation::strip_carriers(&mut stripped[..reset], config);
        stripped.as_slice()
    } else {
        messages
    };
    let mut projected = Vec::with_capacity(effective_messages.len());
    project_messages(
        effective_messages,
        config,
        !tools.is_empty(),
        responses_options.omit_repeated_rejections,
        Some(&mut projected),
    )?;
    if config.provider_v2.is_some() {
        return semantic_v2::request(config, projected, tools);
    }
    Ok(Value::Object(chat_envelope(
        config,
        Value::Array(projected),
        (!tools.is_empty()).then_some(Value::Array(tools)),
    )))
}

// Only the bounded settings and container keys are needed to check an existing
// body. The same envelope takes ownership of the real payload when building.
fn chat_envelope(
    config: &ProviderConfig,
    messages: Value,
    tools: Option<Value>,
) -> Map<String, Value> {
    if let Some(projection) = config.deepseek_projection() {
        return projection.envelope(messages, tools);
    }
    // The other adapters dispatch before the Chat projection.
    debug_assert_eq!(config.profile, Profile::OpenAi);
    let mut body = Map::from_iter([
        ("model".into(), config.model.clone().into()),
        ("messages".into(), messages),
        ("stream".into(), true.into()),
        ("n".into(), 1.into()),
        ("stream_options".into(), json!({"include_usage":true})),
        (
            "max_completion_tokens".into(),
            config.max_output_tokens.into(),
        ),
    ]);
    if let Some(effort) = &config.reasoning_effort {
        body.insert("reasoning_effort".into(), effort.clone().into());
    }
    if let Some(tools) = tools {
        body.insert("tools".into(), tools);
        body.insert("tool_choice".into(), "auto".into());
    }
    body
}

impl ChatClient {
    /// Constructs only; no DNS lookup, network request, or environment lookup.
    pub fn new(config: ProviderConfig, api_key: String) -> Result<Self, ProviderError> {
        Self::new_with_transport_lookup(config, api_key, TransportConfig::default(), &|_| None)
    }

    /// Reads only explicitly configured transport ENV references. api_key_env is
    /// still resolved by the caller. No DNS/network activity until complete/probe.
    pub fn new_with_transport(
        config: ProviderConfig,
        api_key: String,
        transport: TransportConfig,
    ) -> Result<Self, ProviderError> {
        Self::new_with_transport_lookup(config, api_key, transport, &|name| {
            std::env::var(name).ok()
        })
    }

    pub(super) fn new_with_transport_lookup<F>(
        config: ProviderConfig,
        api_key: String,
        transport: TransportConfig,
        lookup: &F,
    ) -> Result<Self, ProviderError>
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::with_network(config, api_key, transport, lookup, &NetworkProxy::default())
    }

    pub(super) fn with_network(
        config: ProviderConfig,
        api_key: String,
        transport: TransportConfig,
        lookup: &impl Fn(&str) -> Option<String>,
        network: &NetworkProxy,
    ) -> Result<Self, ProviderError> {
        config.validate()?;
        let (headers, proxy) = transport.materialize(lookup)?;
        let account = config
            .provider_v2
            .as_ref()
            .and_then(|v| v.account_ref.as_ref());
        if (api_key.is_empty() != account.is_some())
            || api_key.len() > MAX_HEADER_VALUE_BYTES - 7
            || api_key.chars().any(char::is_whitespace)
            || api_key.chars().any(char::is_control)
        {
            return Err(fail("configuration", "invalid_api_key_header"));
        }
        let mut authorization = HeaderValue::from_str(&format!("Bearer {api_key}"))
            .map_err(|_| fail("configuration", "invalid_api_key_header"))?;
        authorization.set_sensitive(true);
        // The Messages adapter authenticates with x-api-key, never the Bearer
        // header generated above. Keeping the Bearer value materialized but
        // unused for that profile preserves the Chat/Responses fields unchanged.
        let x_api_key = if config.profile == Profile::AnthropicMessages {
            let mut key = HeaderValue::from_str(&api_key)
                .map_err(|_| fail("configuration", "invalid_api_key_header"))?;
            key.set_sensitive(true);
            Some(key)
        } else {
            None
        };
        let endpoint = config.endpoint()?;
        let mut plugin_transport = json!({
            "headers":headers.iter().map(|(name,value)| (name.as_str().to_owned(),String::from_utf8_lossy(value.as_bytes()).into_owned())).collect::<BTreeMap<_,_>>(),
            "idle_timeout_ms":config.idle_timeout_ms,"connect_timeout_ms":config.connect_timeout_ms});
        if let Some(alias) = account {
            plugin_transport["account_ref"] = json!(alias);
        } else {
            plugin_transport["api_key"] = api_key.into();
        }
        let timeout = Duration::from_millis(config.connect_timeout_ms);
        let http = RoutedHttp::new(network.route(&endpoint, proxy), move || {
            reqwest::Client::builder()
                .use_rustls_tls()
                .default_headers(headers.clone())
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .tcp_keepalive(Duration::from_secs(30))
                .pool_idle_timeout(Duration::from_secs(30))
                .connect_timeout(timeout)
        })
        .map_err(|code| fail("configuration", code))?;
        Ok(Self {
            transport_instance_id: uuid::Uuid::new_v4(),
            plugin: None,
            plugin_transport,
            config,
            endpoint,
            http,
            authorization,
            x_api_key,
        })
    }

    pub(super) fn http(&self) -> Result<reqwest::Client, ProviderError> {
        self.http
            .client()
            .map_err(|code| fail("configuration", code))
    }

    pub(super) fn plugin_params(&self) -> Result<Value, ProviderError> {
        let mut params = self.plugin_transport.clone();
        if self
            .plugin
            .as_ref()
            .is_some_and(|route| route.id() == crate::plugin_registry::PRESET_OPENAI_OAUTH_ID)
        {
            super::plugin::oauth_routes(&mut params, &self.http.proxy.snapshot(), true)
                .map_err(|code| fail("configuration", code))?;
            return Ok(params);
        }
        params["proxy"] = json!(
            self.http
                .proxy
                .resolve()
                .map_err(|code| fail("configuration", code))?
        );
        Ok(params)
    }

    /// The Messages adapter credential header. Only the anthropic_messages
    /// profile carries one; other profiles keep the Authorization Bearer.
    pub(super) fn anthropic_key(&self) -> Option<&HeaderValue> {
        self.x_api_key.as_ref()
    }

    pub fn build_request(
        &self,
        messages: &[Value],
        tools: &[Value],
    ) -> Result<Value, ProviderError> {
        build_request(&self.config, messages, tools)
    }
    pub(crate) fn transport_instance_id(&self) -> uuid::Uuid {
        self.transport_instance_id
    }

    /// Retains the already-materialized credential, transport and endpoint
    /// while replacing the generation knobs that affect the canonical body.
    /// Used for bounded auxiliary requests that must not inherit main-model
    /// reasoning. Transport identity is checked so this cannot be repointed.
    pub(crate) fn with_generation_config(
        &self,
        config: ProviderConfig,
    ) -> Result<Self, ProviderError> {
        config.validate()?;
        if config.provider_v2 != self.config.provider_v2
            || config.profile != self.config.profile
            || config.endpoint()? != self.endpoint
            || config.model != self.config.model
            || config.connect_timeout_ms != self.config.connect_timeout_ms
            || config.idle_timeout_ms != self.config.idle_timeout_ms
            || config.total_timeout_ms != self.config.total_timeout_ms
        {
            return Err(fail(
                "configuration",
                "generation_config_transport_mismatch",
            ));
        }
        Ok(Self {
            transport_instance_id: self.transport_instance_id,
            plugin: self.plugin.clone(),
            plugin_transport: self.plugin_transport.clone(),
            config,
            endpoint: self.endpoint.clone(),
            http: self.http.clone(),
            authorization: self.authorization.clone(),
            x_api_key: self.x_api_key.clone(),
        })
    }

    #[cfg(test)]
    pub(crate) fn use_deepseek_plugin(self, enabled: bool) -> Result<Self, ProviderError> {
        self.use_plugin(enabled.then_some(super::plugin::Route::DeepSeek))
    }

    pub(super) fn use_plugin(
        mut self,
        route: Option<super::plugin::Route>,
    ) -> Result<Self, ProviderError> {
        let enabled = matches!(route, Some(super::plugin::Route::DeepSeek));
        if enabled && self.config.profile != Profile::DeepSeek {
            return Err(fail("configuration", "deepseek_plugin_profile"));
        }
        if route.is_some() {
            self.validate_plugin_transport()?;
        }
        self.plugin = route;
        Ok(self)
    }

    pub(super) fn validate_plugin_transport(&self) -> Result<(), ProviderError> {
        // A global route never carries credentials. Keep credential-bearing
        // HTTPS proxies unsupported for the preset plugin.
        if let Some(proxy) = self
            .http
            .proxy
            .resolve()
            .map_err(|code| fail("configuration", code))?
            && proxy.starts_with("https://")
            && proxy.contains('@')
        {
            return Err(fail("unsupported", "preset_proxy_scheme"));
        }
        Ok(())
    }

    /// Explicit, single-attempt GET /models. Never invokes inference or tools.
    /// All response/body/parser errors are static diagnostics, never echoed text.
    pub async fn probe(&self, cancel: CancellationToken) -> Result<ProbeReport, ProviderError> {
        if self.config.provider_v2.is_some() {
            return Err(fail("unsupported", "plugin_probe_unavailable"));
        }
        if cancel.is_cancelled() {
            return Err(fail("cancelled", "cancelled"));
        }
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(self.config.total_timeout_ms))
            .ok_or_else(|| fail("configuration", "invalid_timeout"))?;
        // The probe is always GET base + /models regardless of the inference
        // suffix; Chat keeps its original /chat/completions normalization.
        let endpoint = models_endpoint(&self.endpoint)?;
        // This is a path-only change; do not follow a Location or use url.join
        // with any server-supplied model id. Credentials stay on the same origin.
        if endpoint.origin() != self.endpoint.origin() {
            return Err(fail("configuration", "cross_origin_probe"));
        }
        let request = match self.config.profile {
            Profile::AnthropicMessages => {
                // The non-inference probe uses the same adapter-owned auth as
                // inference: x-api-key + anthropic-version, never the Bearer.
                let key = self
                    .x_api_key
                    .clone()
                    .ok_or_else(|| fail("configuration", "invalid_api_key_header"))?;
                self.http()?
                    .get(endpoint)
                    .header(super::anthropic::API_KEY_HEADER, key)
                    .header(super::anthropic::VERSION_HEADER, super::anthropic::VERSION)
                    .header(ACCEPT, "application/json")
            }
            _ => self
                .http()?
                .get(endpoint)
                .header(AUTHORIZATION, self.authorization.clone())
                .header(ACCEPT, "application/json"),
        };
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(fail("cancelled", "cancelled")),
            _ = tokio::time::sleep_until(deadline) => return Err(fail("timeout", "total_deadline")),
            result = tokio::time::timeout(Duration::from_millis(self.config.idle_timeout_ms), request.send()) => {
                result.map_err(|_| fail("timeout", "response_headers_idle"))?.map_err(transport_error)?
            }
        };
        let status = response.status();
        let mut report = ProbeReport {
            reachable: true,
            http_status: status.as_u16(),
            authentication: match status.as_u16() {
                401 => ProbeAuthentication::Failed,
                403 => ProbeAuthentication::Forbidden,
                _ if status.is_success() => ProbeAuthentication::AcceptedOrNotRequired,
                _ => ProbeAuthentication::Unknown,
            },
            model_endpoint: ModelEndpointSupport::Unknown,
            model_ids: Vec::new(),
            inference_called: false,
            diagnostic: None,
        };
        if !status.is_success() {
            report.diagnostic = Some(match status.as_u16() {
                401 => "authentication_failed",
                403 => "access_forbidden",
                404 | 405 => {
                    report.model_endpoint = ModelEndpointSupport::Unsupported;
                    match self.config.profile {
                        Profile::OpenAiResponses | Profile::AnthropicMessages => {
                            "models_endpoint_unsupported_inference_not_tested"
                        }
                        _ => "models_endpoint_unsupported_chat_not_tested",
                    }
                }
                _ if status.is_redirection() => "redirect_not_followed",
                _ => "models_http_error",
            });
            return Ok(report); // Never consume HTTP error bodies.
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_PROBE_BYTES as u64)
        {
            return Err(fail("protocol", "probe_response_too_large"));
        }
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        loop {
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(fail("cancelled", "cancelled")),
                _ = tokio::time::sleep_until(deadline) => return Err(fail("timeout", "total_deadline")),
                result = tokio::time::timeout(Duration::from_millis(self.config.idle_timeout_ms), stream.next()) => {
                    result.map_err(|_| fail("timeout", "stream_idle"))?
                }
            };
            match chunk {
                Some(Ok(chunk)) => {
                    if chunk.len() > MAX_PROBE_BYTES.saturating_sub(bytes.len()) {
                        return Err(fail("protocol", "probe_response_too_large"));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Some(Err(error)) => return Err(transport_error(error)),
                None => break,
            }
        }
        let value: Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => {
                report.diagnostic = Some("invalid_models_json");
                return Ok(report);
            }
        };
        let Some(models) = value
            .as_object()
            .and_then(|o| o.get("data"))
            .and_then(Value::as_array)
        else {
            report.diagnostic = Some("invalid_models_structure");
            return Ok(report);
        };
        if models.len() > MAX_PROBE_MODELS {
            return Err(fail("protocol", "too_many_probe_models"));
        }
        let mut ids = Vec::with_capacity(models.len());
        for model in models {
            let Some(id) = model
                .as_object()
                .and_then(|o| o.get("id"))
                .and_then(Value::as_str)
            else {
                report.diagnostic = Some("invalid_models_structure");
                return Ok(report);
            };
            if id.is_empty()
                || id.len() > 256
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b))
                || !id.bytes().any(|b| b.is_ascii_alphanumeric())
            {
                report.diagnostic = Some("invalid_model_id");
                return Ok(report);
            }
            ids.push(id.to_owned());
        }
        if cancel.is_cancelled() {
            return Err(fail("cancelled", "cancelled"));
        }
        if Instant::now() >= deadline {
            return Err(fail("timeout", "total_deadline"));
        }
        report.model_ids = ids;
        report.model_endpoint = ModelEndpointSupport::Supported;
        Ok(report)
    }

    /// Performs exactly one HTTP attempt. Supply a body returned by build_request;
    /// changing its settings/adding unknown extensions is rejected before send.
    /// Dropping this future drops the response stream (no spawned reader).
    pub async fn complete(
        &self,
        body: Value,
        cancel: CancellationToken,
        deltas: Option<Sender<Value>>,
    ) -> Result<Completion, ProviderError> {
        self.complete_with_admission(body, cancel, deltas, None)
            .await
    }

    /// Recheck authority at transport admission, after any plugin handshake.
    /// This callback is synchronous and must perform no I/O or waiting.
    pub(crate) async fn complete_with_admission(
        &self,
        body: Value,
        cancel: CancellationToken,
        deltas: Option<Sender<Value>>,
        admission: Admission<'_>,
    ) -> Result<Completion, ProviderError> {
        self.complete_for(
            CompletionMode::Conversation,
            None,
            body,
            cancel,
            deltas,
            admission,
        )
        .await
    }

    pub(crate) async fn complete_for(
        &self,
        mode: CompletionMode,
        session: Option<uuid::Uuid>,
        body: Value,
        cancel: CancellationToken,
        deltas: Option<Sender<Value>>,
        admission: Admission<'_>,
    ) -> Result<Completion, ProviderError> {
        if cancel.is_cancelled() {
            return Err(fail("cancelled", "cancelled"));
        }
        if self.config.profile == Profile::OpenAiResponses {
            return super::responses::complete(self, mode, body, cancel, deltas, admission).await;
        }
        if self.config.profile == Profile::AnthropicMessages {
            return super::anthropic::complete(self, mode, body, cancel, deltas, admission).await;
        }
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(self.config.total_timeout_ms))
            .ok_or_else(|| fail("configuration", "invalid_timeout"))?;
        self.validate_body(&body)?;
        if let Some(v2) = &self.config.provider_v2
            && !matches!(self.plugin.as_ref(),Some(super::plugin::Route::Installed(p)) if p.id == v2.plugin)
        {
            return Err(fail("configuration", "plugin_route_mismatch"));
        }
        if let Some(route) = &self.plugin {
            return self
                .complete_with_plugin((route, session), body, cancel, deltas, deadline, admission)
                .await;
        }
        let request = self
            .http()?
            .post(self.endpoint.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .header(ACCEPT, "text/event-stream")
            .json(&body);
        admit(admission)?;
        let idle = Duration::from_millis(self.config.idle_timeout_ms);
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(fail("cancelled", "cancelled")),
            _ = tokio::time::sleep_until(deadline) => return Err(fail("timeout", "total_deadline")),
            result = tokio::time::timeout(idle, request.send()) => {
                result.map_err(|_| fail("timeout", "response_headers_idle"))?.map_err(transport_error)?
            }
        };
        if !response.status().is_success() {
            return Err(inference_http_error(response, &cancel, deadline, idle).await);
        }
        let mut stream = response.bytes_stream();
        let mut collector = Collector::new(self.config.profile);
        let mut decoder = Decoder::new(MAX_EVENT_BYTES);
        let mut total = 0usize;
        loop {
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(collector.attach(fail("cancelled", "cancelled"))),
                _ = tokio::time::sleep_until(deadline) => return Err(collector.attach(fail("timeout", "total_deadline"))),
                result = tokio::time::timeout(idle, stream.next()) => {
                    match result {
                        Err(_) => return Err(collector.attach(fail("timeout", "stream_idle"))),
                        Ok(Some(Err(error))) => return Err(collector.attach(transport_error(error))),
                        Ok(chunk) => chunk,
                    }
                }
            };
            match chunk {
                Some(Ok(bytes)) => {
                    total = total
                        .checked_add(bytes.len())
                        .ok_or_else(|| collector.attach(fail("protocol", "response_too_large")))?;
                    if total > MAX_RESPONSE_BYTES {
                        return Err(collector.attach(fail("protocol", "response_too_large")));
                    }
                    let events = decoder
                        .push(&bytes)
                        .map_err(|e| collector.attach(sse_error(e)))?;
                    consume_events(&mut collector, events, deltas.as_ref())?;
                    if collector.done {
                        // Validate any tail already received with DONE; do not keep a
                        // background reader alive waiting for a server to close TCP.
                        let tail = decoder
                            .finish()
                            .map_err(|e| collector.attach(sse_error(e)))?;
                        consume_events(&mut collector, tail, deltas.as_ref())?;
                        break;
                    }
                }
                None => {
                    let tail = decoder
                        .finish()
                        .map_err(|e| collector.attach(sse_error(e)))?;
                    consume_events(&mut collector, tail, deltas.as_ref())?;
                    break;
                }
                Some(Err(_)) => unreachable!("transport errors handled in select"),
            }
        }
        if cancel.is_cancelled() {
            return Err(collector.attach(fail("cancelled", "cancelled")));
        }
        if Instant::now() >= deadline {
            return Err(collector.attach(fail("timeout", "total_deadline")));
        }
        collector.complete()
    }

    async fn complete_with_plugin(
        &self,
        (route, session): (&super::plugin::Route, Option<uuid::Uuid>),
        body: Value,
        cancel: CancellationToken,
        deltas: Option<Sender<Value>>,
        deadline: Instant,
        admission: Admission<'_>,
    ) -> Result<Completion, ProviderError> {
        let mut params = self.plugin_params()?;
        let mut ordered = if self.config.provider_v2.is_some() {
            params["base_url"] = self.config.base_url.clone().into();
            Some(semantic_v2::Output::new(&body)?)
        } else {
            params["endpoint"] = self.endpoint.as_str().into();
            None
        };
        let mut collector = Collector::new(self.config.profile);
        let mut decoder = Decoder::new(MAX_EVENT_BYTES);
        let mut total = 0usize;
        let result = super::plugin::call(
            (
                route,
                super::plugin::Operation::Inference {
                    session,
                    config: &self.config,
                    body,
                },
            ),
            params,
            Duration::from_millis(self.config.idle_timeout_ms),
            deadline,
            cancel.clone(),
            admission,
            |chunk| {
                use super::plugin::Chunk;
                match chunk {
                    Chunk::Legacy(bytes) => {
                        total = total.saturating_add(bytes.len());
                        if total > MAX_RESPONSE_BYTES {
                            return Err(fail("protocol", "response_too_large"));
                        }
                        let events = decoder.push(bytes).map_err(sse_error)?;
                        consume_events(&mut collector, events, deltas.as_ref())?;
                    }
                    Chunk::Semantic(event) => collector.event(event, deltas.as_ref())?,
                    Chunk::Ordered(event) => ordered
                        .as_mut()
                        .ok_or_else(|| fail("protocol", "plugin_event"))?
                        .event(&mut collector, event, deltas.as_ref())?,
                    Chunk::End => collector.done = true,
                }
                Ok(collector.done)
            },
        )
        .await;
        // HTTP failures precede the stream and carry no audit partial.
        result.map_err(|error| {
            if error.http_status().is_some() {
                error
            } else {
                collector.attach(error)
            }
        })?;
        let tail = decoder
            .finish()
            .map_err(|error| collector.attach(sse_error(error)))?;
        consume_events(&mut collector, tail, deltas.as_ref())?;
        if cancel.is_cancelled() {
            return Err(collector.attach(fail("cancelled", "cancelled")));
        }
        if Instant::now() >= deadline {
            return Err(collector.attach(fail("timeout", "total_deadline")));
        }
        let mut completion = collector.complete()?;
        if let Some(output) = ordered {
            output.bind(&mut completion)?;
        }
        Ok(completion)
    }

    fn validate_body(&self, body: &Value) -> Result<(), ProviderError> {
        if self.config.provider_v2.is_some() {
            return semantic_v2::validate_body(&self.config, body);
        }
        if self.config.profile == Profile::OpenAiResponses {
            return super::responses::validate_body(&self.config, body);
        }
        if self.config.profile == Profile::AnthropicMessages {
            return super::anthropic::validate_body(&self.config, body);
        }
        let object = body
            .as_object()
            .ok_or_else(|| fail("configuration", "invalid_request_body"))?;
        let messages = object
            .get("messages")
            .and_then(Value::as_array)
            .ok_or_else(|| fail("configuration", "invalid_request_messages"))?;
        let tools = match object.get("tools") {
            None => &[][..],
            Some(Value::Array(tools)) => tools.as_slice(),
            _ => return Err(fail("configuration", "invalid_request_tools")),
        };
        self.config.validate()?;
        validate_tools(tools)?;
        let has_tools = !tools.is_empty();
        project_messages(messages, &self.config, has_tools, false, None)?;
        let envelope = chat_envelope(&self.config, Value::Null, has_tools.then_some(Value::Null));
        if object.len() != envelope.len()
            || envelope.iter().any(|(key, value)| {
                !matches!(key.as_str(), "messages" | "tools") && object.get(key) != Some(value)
            })
        {
            return Err(fail("unsupported", "noncanonical_request_body"));
        }
        Ok(())
    }
}

pub(super) fn object(value: &Value) -> Result<&Map<String, Value>, ProviderError> {
    value
        .as_object()
        .ok_or_else(|| fail("protocol", "expected_object"))
}

pub(super) fn nonempty_string<'a>(
    value: Option<&'a Value>,
    code: &'static str,
) -> Result<&'a str, ProviderError> {
    value
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| fail("protocol", code))
}

pub(super) fn function_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn only_keys(value: &Map<String, Value>, allowed: &[&str]) -> Result<(), ProviderError> {
    if value.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(fail("unsupported", "unknown_tool_definition_field"));
    }
    Ok(())
}

pub(super) fn project_tools(tools: &[Value]) -> Result<Vec<Value>, ProviderError> {
    validate_tools(tools)?;
    Ok(tools.to_vec())
}

fn validate_tools(tools: &[Value]) -> Result<(), ProviderError> {
    if tools.len() > MAX_TOOLS {
        return Err(fail("configuration", "too_many_tools"));
    }
    let mut names = HashSet::new();
    for tool in tools {
        let tool = object(tool)?;
        only_keys(tool, &["type", "function"])?;
        if tool.get("type").and_then(Value::as_str) != Some("function") {
            return Err(fail("unsupported", "tool_type"));
        }
        let function = object(
            tool.get("function")
                .ok_or_else(|| fail("protocol", "missing_function"))?,
        )?;
        only_keys(function, &["name", "description", "parameters"])?;
        let name = nonempty_string(function.get("name"), "invalid_function_name")?;
        if !function_name(name) || !names.insert(name) {
            return Err(fail("configuration", "invalid_or_duplicate_function_name"));
        }
        if !function.get("parameters").is_some_and(Value::is_object) {
            return Err(fail("configuration", "function_schema_must_be_object"));
        }
        if function.get("description").is_some_and(|v| !v.is_string()) {
            return Err(fail("configuration", "invalid_function_description"));
        }
    }
    Ok(())
}

fn reject_content_extensions(
    value: &Map<String, Value>,
    ordered: bool,
) -> Result<(), ProviderError> {
    if !ordered && value.contains_key(super::responses::continuation::FIELD) {
        return Err(fail("unsupported", "continuation_configuration_changed"));
    }
    for key in [
        "function_call",
        "audio",
        "images",
        "image",
        "video",
        "refusal",
        "content_blocks",
        "annotations",
    ] {
        if value.get(key).is_some_and(|v| !v.is_null()) {
            return Err(fail("unsupported", "content_extension"));
        }
    }
    Ok(())
}

/// Match only standalone, text-free calls with an explicit no-effect format
/// rejection. Compare the complete receipt too: a new hint is new information.
fn rejected_call<'a>(assistant: &'a Value, tool: &'a Value) -> Option<(&'a str, &'a str, &'a str)> {
    let [call] = assistant["tool_calls"].as_array()?.as_slice() else {
        return None;
    };
    if assistant["content"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
        || call["id"] != tool["tool_call_id"]
    {
        return None;
    }
    let raw = tool["content"].as_str()?;
    // Ordinary command output and file reads can be very large.
    if raw.len() > 4096 || !raw.contains("format_error") {
        return None;
    }
    let receipt: Value = serde_json::from_str(raw).ok()?;
    if receipt["status"] != "failed"
        || receipt["effect"] != "none"
        || receipt["result"]["format_error"] != true
    {
        return None;
    }
    let function = &call["function"];
    Some((
        function["name"].as_str()?,
        function["arguments"].as_str()?,
        raw,
    ))
}

/// With a destination, emit the canonical request messages. Without one,
/// require that same shape while borrowing the supplied payloads throughout.
fn project_messages(
    messages: &[Value],
    config: &ProviderConfig,
    has_tools: bool,
    omit_repeated_rejections: bool,
    mut projected: Option<&mut Vec<Value>>,
) -> Result<(), ProviderError> {
    if messages.is_empty() {
        return Err(fail("configuration", "empty_messages"));
    }
    let mut pending = HashSet::<&str>::new();
    let mut pending_tool_images: Vec<crate::images::InlineImage> = Vec::new();
    let mut image_budget = super::images::ImageBudget::default();
    let projection = config.deepseek_projection();
    let mut canonical = true;
    let mut rejected = HashSet::new();
    // The latest call's correction must reach the model. Once an assistant
    // has responded, only the first identical pair remains in the wire view.
    let observed_end = if omit_repeated_rejections {
        messages
            .iter()
            .rposition(|m| m["role"] == "assistant")
            .unwrap_or(0)
    } else {
        0
    };
    for (index, original) in messages.iter().enumerate() {
        let message = object(original)?;
        reject_content_extensions(message, config.provider_v2.is_some())?;
        let role = nonempty_string(message.get("role"), "missing_message_role")?;
        if !matches!(role, "system" | "user" | "assistant" | "tool") {
            return Err(fail("unsupported", "message_role"));
        }
        if !pending.is_empty() && role != "tool" {
            return Err(fail("protocol", "unresolved_tool_results"));
        }
        let content = message.get("content");
        let images = super::images::project(config, message, &mut image_budget)?;
        let wire_images = config.provider_v2.is_none()
            && config.profile == Profile::OpenAi
            && config.vision_enabled
            && role == "user"
            && content.is_some_and(Value::is_array);
        if content.is_some_and(|v| !v.is_null() && !v.is_string()) && !wire_images {
            return Err(fail("unsupported", "message_content_type"));
        }
        if content.is_none() && !(role == "assistant" && message.get("tool_calls").is_some()) {
            return Err(fail("protocol", "missing_message_content"));
        }
        if images.is_empty() && wire_images {
            let parts = content.unwrap().as_array().unwrap();
            if parts.len() < 2
                || parts.len() > crate::images::MAX_IMAGES + 1
                || parts[0].as_object().is_none_or(|part| part.len() != 2)
                || parts[0]["type"] != "text"
                || !parts[0]["text"].is_string()
            {
                return Err(fail("unsupported", "image_input_fields"));
            }
            for part in &parts[1..] {
                super::images::validate_wire(
                    config,
                    part,
                    super::images::WireImage::Chat,
                    &mut image_budget,
                )?;
            }
        }
        let tool_result_id = if role == "tool" {
            let id = nonempty_string(message.get("tool_call_id"), "missing_tool_result_id")?;
            if !pending.remove(id) {
                return Err(fail("protocol", "orphan_or_duplicate_tool_result"));
            }
            Some(id)
        } else {
            if message.get("tool_call_id").is_some_and(|v| !v.is_null()) {
                return Err(fail("protocol", "tool_result_id_on_wrong_role"));
            }
            None
        };
        let tool_calls = message.get("tool_calls").filter(|v| !v.is_null());
        let mut projected_calls = None;
        if let Some(calls) = tool_calls {
            if role != "assistant" {
                return Err(fail("protocol", "tool_calls_on_wrong_role"));
            }
            let calls = calls
                .as_array()
                .ok_or_else(|| fail("unsupported", "tool_calls_type"))?;
            if calls.is_empty() || calls.len() > MAX_TOOLS {
                return Err(fail("protocol", "invalid_tool_call_count"));
            }
            let mut result = (projected.is_some() && config.provider_v2.is_none())
                .then(|| Vec::with_capacity(calls.len()));
            for call in calls {
                let call = object(call)?;
                let id = nonempty_string(call.get("id"), "missing_tool_call_id")?;
                if !pending.insert(id) {
                    return Err(fail("protocol", "duplicate_tool_call_id"));
                }
                if call.get("type").and_then(Value::as_str) != Some("function") {
                    return Err(fail("unsupported", "tool_type"));
                }
                let function = object(
                    call.get("function")
                        .ok_or_else(|| fail("protocol", "missing_function"))?,
                )?;
                let name = nonempty_string(function.get("name"), "missing_function_name")?;
                if !function_name(name) {
                    return Err(fail("protocol", "invalid_function_name"));
                }
                let arguments = function
                    .get("arguments")
                    .and_then(Value::as_str)
                    .ok_or_else(|| fail("protocol", "arguments_must_be_string"))?;
                // JSON parsing and schema admission belong to tool governance.
                if let Some(result) = &mut result {
                    result.push(json!({ "id": id, "type": "function", "function": { "name": name, "arguments": arguments } }));
                } else {
                    // The three call keys and two function keys were all checked.
                    canonical &= call.len() == 3 && function.len() == 2;
                }
            }
            projected_calls = result;
        }
        let reasoning = match (&projection, role) {
            (Some(dialect), "assistant") => dialect
                .assistant_reasoning(message, has_tools)
                .map_err(|code| fail("unsupported", code))?,
            _ => None,
        };
        if let Some(projected) = projected.as_deref_mut() {
            if index < observed_end
                && role == "tool"
                && images.is_empty()
                && original.get(super::continuation::FIELD).is_none()
                && let Some(key) = rejected_call(&messages[index - 1], original)
                && !rejected.insert(key)
            {
                // Pairing and the assistant's carrier have already been checked.
                // Never rewrite a tool name, reconstruct arguments or split a batch.
                projected.pop();
                continue;
            }
            if config.provider_v2.is_some() {
                projected.push(semantic_v2::message(config, original, role, images)?);
                continue;
            }
            let content = if images.is_empty() || role == "tool" {
                content.cloned().unwrap_or(Value::Null)
            } else {
                let mut parts = vec![json!({"type":"text","text":content.unwrap()})];
                parts.extend(images.iter().map(super::images::chat_block));
                Value::Array(parts)
            };
            let mut output =
                Map::from_iter([("role".into(), role.into()), ("content".into(), content)]);
            if let Some(id) = tool_result_id {
                output.insert("tool_call_id".into(), id.into());
            }
            if let Some(calls) = projected_calls {
                output.insert("tool_calls".into(), Value::Array(calls));
            }
            if let Some(reasoning) = reasoning {
                output.insert(
                    pa_deepseek_projection::REASONING_FIELD.into(),
                    reasoning.clone(),
                );
            }
            projected.push(Value::Object(output));
            if role == "tool" && !images.is_empty() {
                pending_tool_images.extend(images);
            }
            if role == "tool" && pending.is_empty() && !pending_tool_images.is_empty() {
                // OpenAI Chat Completions only accepts string content in role="tool";
                // attach hydrated tool screenshots in one follow-up user message once
                // the contiguous tool-result batch completes.
                let mut parts = vec![json!({
                    "type": "text",
                    "text": "[Attached images from preceding tool result(s)]"
                })];
                parts.extend(
                    pending_tool_images
                        .drain(..)
                        .map(|img| super::images::chat_block(&img)),
                );
                projected.push(json!({"role": "user", "content": parts}));
            }
        } else {
            // All these keys except content already had to be present to be
            // counted. Extras (including private image inputs) would be dropped.
            canonical &= content.is_some()
                && message.len()
                    == 2 + usize::from(tool_result_id.is_some())
                        + usize::from(tool_calls.is_some())
                        + usize::from(reasoning.is_some());
        }
    }
    if !pending.is_empty() {
        return Err(fail("protocol", "unresolved_tool_results"));
    }
    if !canonical {
        return Err(fail("unsupported", "noncanonical_request_body"));
    }
    Ok(())
}

#[derive(Default)]
struct ToolDelta {
    id: Option<String>,
    kind: Option<String>,
    name: Option<String>,
    arguments: String,
    arguments_seen: bool,
}

impl ToolDelta {
    fn message(&self) -> Value {
        let mut function = Map::new();
        if let Some(name) = &self.name {
            function.insert("name".into(), name.clone().into());
        }
        if self.arguments_seen {
            function.insert("arguments".into(), self.arguments.clone().into());
        }
        let mut call = json!({ "function": function });
        if let Some(id) = &self.id {
            call["id"] = id.clone().into();
        }
        if let Some(kind) = &self.kind {
            call["type"] = kind.clone().into();
        }
        call
    }
}

fn identity(
    slot: &mut Option<String>,
    value: Option<&Value>,
    invalid_code: &'static str,
) -> Result<(), ProviderError> {
    if let Some(value) = value.filter(|v| !v.is_null()) {
        let value = value
            .as_str()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| tool_call_protocol_error(invalid_code))?;
        if let Some(previous) = slot {
            if previous != value {
                return Err(tool_call_protocol_error("conflicting_tool_identity"));
            }
        } else {
            *slot = Some(value.into());
        }
    }
    Ok(())
}

fn append_text(slot: &mut Option<String>, value: Option<&Value>) -> Result<(), ProviderError> {
    if let Some(value) = value.filter(|v| !v.is_null()) {
        let text = value
            .as_str()
            .ok_or_else(|| fail("unsupported", "delta_content_type"))?;
        slot.get_or_insert_with(String::new).push_str(text);
    }
    Ok(())
}

struct Collector {
    profile: Profile,
    content: Option<String>,
    reasoning: Option<String>,
    calls: BTreeMap<u64, ToolDelta>,
    finish: Option<String>,
    usage: Option<Value>,
    metadata: Value,
    done: bool,
    data_bytes: usize,
}

impl Collector {
    fn new(profile: Profile) -> Self {
        Self {
            profile,
            content: None,
            reasoning: None,
            calls: BTreeMap::new(),
            finish: None,
            usage: None,
            done: false,
            data_bytes: 0,
            metadata: json!({ "profile": profile, "profile_version": 1, "usage_state": "missing",
                "response": {}, "choice": {}, "delta": {}, "tools": {} }),
        }
    }

    fn message(&self) -> Value {
        let mut message = json!({ "role": "assistant", "content": self.content });
        if let Some(reasoning) = &self.reasoning {
            message["reasoning_content"] = reasoning.clone().into();
        }
        if !self.calls.is_empty() {
            message["tool_calls"] = self
                .calls
                .values()
                .map(ToolDelta::message)
                .collect::<Vec<_>>()
                .into();
        }
        message
    }

    fn attach(&self, mut error: ProviderError) -> ProviderError {
        if error.partial.is_none() {
            error.partial = Some(json!({ "message": self.message(), "usage": self.usage,
                "finish_reason": self.finish, "metadata": self.metadata, "audit_only": true }));
        }
        error
    }

    fn metadata_fields(
        &mut self,
        section: &str,
        source: &Map<String, Value>,
        known: &[&str],
    ) -> Result<(), ProviderError> {
        let target = self.metadata[section]
            .as_object_mut()
            .expect("metadata section is an object");
        for (key, value) in source {
            if !known.contains(&key.as_str()) {
                target.insert(key.clone(), value.clone());
            }
        }
        self.check_metadata()
    }

    fn check_metadata(&self) -> Result<(), ProviderError> {
        if serde_json::to_vec(&self.metadata)
            .map_err(|_| fail("protocol", "metadata_encoding"))?
            .len()
            > MAX_METADATA_BYTES
        {
            return Err(fail("protocol", "metadata_too_large"));
        }
        Ok(())
    }

    fn data(&mut self, data: &str) -> Result<(), ProviderError> {
        self.checked(|collector| collector.data_inner(data))
    }

    fn checked(
        &mut self,
        apply: impl FnOnce(&mut Self) -> Result<(), ProviderError>,
    ) -> Result<(), ProviderError> {
        let previous_metadata = self.metadata.clone();
        let result = apply(self);
        if let Err(error) = self.check_metadata() {
            // Failed attempts must obey the metadata bound as well.
            self.metadata = previous_metadata;
            return Err(self.attach(error));
        }
        result.map_err(|error| self.attach(error))
    }

    fn event(&mut self, event: Event, deltas: Option<&Sender<Value>>) -> Result<(), ProviderError> {
        match event {
            Event::Delta {
                delta,
                choice_metadata,
            } => {
                self.checked(|collector| {
                    collector.metadata_fields("choice", &choice_metadata, &[])?;
                    collector.apply_delta(&delta)
                })?;
                self.preview(deltas);
                Ok(())
            }
            Event::Metadata { response } => {
                self.checked(|collector| collector.metadata_fields("response", &response, &[]))
            }
            Event::Usage { usage } => self.apply_usage(usage),
            Event::Finish { reason } => self.apply_finish(&reason),
            Event::Error { kind } => Err(classify_stream_error(kind, "provider_error_event")),
            Event::Progress => Ok(()),
        }
    }

    fn preview(&self, deltas: Option<&Sender<Value>>) {
        // Bounded, lossy previews never become durable or executable messages.
        if let Some(sender) = deltas
            && sender.capacity() > 0
            && !sender.is_closed()
        {
            let _ = sender.try_send(json!({ "type": "preview", "message": self.message() }));
        }
    }

    fn apply_usage(&mut self, usage: Value) -> Result<(), ProviderError> {
        if !usage.is_null() && !usage.is_object() {
            return Err(fail("protocol", "invalid_usage"));
        }
        self.metadata["usage_state"] = if usage.is_null() { "null" } else { "value" }.into();
        self.usage = Some(usage);
        Ok(())
    }

    fn data_inner(&mut self, data: &str) -> Result<(), ProviderError> {
        if self.done {
            return Err(fail("protocol", "data_after_done"));
        }
        self.data_bytes = self
            .data_bytes
            .checked_add(data.len())
            .ok_or_else(|| fail("protocol", "response_too_large"))?;
        if data.len() > MAX_EVENT_BYTES || self.data_bytes > MAX_RESPONSE_BYTES {
            return Err(fail("protocol", "response_too_large"));
        }
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let value: Value =
            serde_json::from_str(data).map_err(|_| fail("protocol", "invalid_json"))?;
        let root = object(&value)?;
        if root.is_empty() {
            return Ok(());
        }
        if root.contains_key("error") {
            return Err(chat_error_event(&value));
        }
        self.metadata_fields("response", root, &["choices", "usage", "error"])?;
        if let Some(usage) = root.get("usage") {
            self.apply_usage(usage.clone())?;
        }
        let choices = root
            .get("choices")
            .and_then(Value::as_array)
            .ok_or_else(|| fail("protocol", "missing_choices"))?;
        if choices.len() > 1 {
            return Err(fail("unsupported", "multiple_choices"));
        }
        if choices.is_empty() {
            return Ok(());
        }
        let choice = object(&choices[0])?;
        match choice.get("index").and_then(Value::as_u64) {
            Some(0) => {}
            Some(_) => return Err(fail("unsupported", "choice_index")),
            None => return Err(fail("protocol", "missing_choice_index")),
        }
        self.metadata_fields("choice", choice, &["index", "delta", "finish_reason"])?;
        let delta = object(
            choice
                .get("delta")
                .ok_or_else(|| fail("protocol", "missing_delta"))?,
        )?;
        self.apply_delta(delta)?;
        if let Some(finish) = choice.get("finish_reason").filter(|v| !v.is_null()) {
            self.apply_finish(
                finish
                    .as_str()
                    .ok_or_else(|| fail("protocol", "invalid_finish_reason"))?,
            )?;
        }
        Ok(())
    }

    fn apply_delta(&mut self, delta: &Map<String, Value>) -> Result<(), ProviderError> {
        reject_content_extensions(delta, false)?;
        if self.finish.is_some() {
            // Only usage-only chunks are accepted after the finishing choice.
            return Err(fail("protocol", "choice_after_finish"));
        }
        if delta
            .get("role")
            .is_some_and(|role| !role.is_null() && role.as_str() != Some("assistant"))
        {
            return Err(fail("protocol", "invalid_delta_role"));
        }
        self.metadata_fields(
            "delta",
            delta,
            &["role", "content", "reasoning_content", "tool_calls"],
        )?;
        append_text(&mut self.content, delta.get("content"))?;
        if self.profile == Profile::OpenAi
            && delta.get("reasoning_content").is_some_and(|v| !v.is_null())
        {
            return Err(fail("unsupported", "openai_reasoning_carrier"));
        }
        append_text(&mut self.reasoning, delta.get("reasoning_content"))?;
        if let Some(calls) = delta.get("tool_calls").filter(|v| !v.is_null()) {
            let calls = calls
                .as_array()
                .ok_or_else(|| fail("unsupported", "tool_calls_type"))?;
            for value in calls {
                let call = object(value)?;
                let index = call
                    .get("index")
                    .and_then(Value::as_u64)
                    .filter(|index| *index <= u32::MAX as u64)
                    .ok_or_else(|| tool_call_protocol_error("invalid_tool_index"))?;
                if !self.calls.contains_key(&index) && self.calls.len() >= MAX_TOOLS {
                    return Err(fail("protocol", "too_many_tool_calls"));
                }
                let accumulated = self.calls.entry(index).or_default();
                identity(&mut accumulated.id, call.get("id"), "invalid_tool_identity")?;
                identity(&mut accumulated.kind, call.get("type"), "invalid_tool_type")?;
                if accumulated
                    .kind
                    .as_deref()
                    .is_some_and(|kind| kind != "function")
                {
                    return Err(fail("unsupported", "tool_type"));
                }
                let function = match call.get("function").filter(|v| !v.is_null()) {
                    Some(value) => Some(object(value)?),
                    None => None,
                };
                if let Some(function) = function {
                    identity(
                        &mut accumulated.name,
                        function.get("name"),
                        "invalid_function_name",
                    )?;
                    if let Some(arguments) = function.get("arguments").filter(|v| !v.is_null()) {
                        accumulated.arguments.push_str(
                            arguments.as_str().ok_or_else(|| {
                                tool_call_protocol_error("arguments_must_be_string")
                            })?,
                        );
                        accumulated.arguments_seen = true;
                    }
                }
                let mut extras = Map::new();
                for (key, value) in call {
                    if !["index", "id", "type", "function"].contains(&key.as_str()) {
                        extras.insert(key.clone(), value.clone());
                    }
                }
                if let Some(function) = function {
                    let extra_function: Map<String, Value> = function
                        .iter()
                        .filter(|(key, _)| !["name", "arguments"].contains(&key.as_str()))
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect();
                    if !extra_function.is_empty() {
                        extras.insert("function".into(), extra_function.into());
                    }
                }
                if !extras.is_empty() {
                    let key = index.to_string();
                    let tools = self.metadata["tools"]
                        .as_object_mut()
                        .expect("tools metadata is an object");
                    let target = tools
                        .entry(key)
                        .or_insert_with(|| json!({}))
                        .as_object_mut()
                        .expect("tool metadata is an object");
                    target.extend(extras);
                    self.check_metadata()?;
                }
            }
        }
        Ok(())
    }

    fn apply_finish(&mut self, finish: &str) -> Result<(), ProviderError> {
        if self.finish.is_some() {
            return Err(fail("protocol", "choice_after_finish"));
        }
        self.finish = Some(finish.into());
        match finish {
            "stop" | "tool_calls" => Ok(()),
            "length" => Err(fail("incomplete", "output_length")),
            "content_filter" | "refusal" => Err(fail("incomplete", "restricted_output")),
            "insufficient_system_resource" | "aborted" => {
                Err(fail("incomplete", "provider_aborted"))
            }
            _ => Err(fail("unsupported", "finish_reason")),
        }
    }

    fn complete(self) -> Result<Completion, ProviderError> {
        if !self.done {
            return Err(self.attach(fail("incomplete", "missing_done")));
        }
        let finish = self
            .finish
            .as_deref()
            .ok_or_else(|| self.attach(fail("incomplete", "missing_finish")))?;
        match finish {
            "stop" if !self.calls.is_empty() => {
                return Err(self.attach(fail("protocol", "stop_with_tool_calls")));
            }
            "tool_calls" if self.calls.is_empty() => {
                return Err(self.attach(fail("protocol", "missing_tool_calls")));
            }
            "stop" | "tool_calls" => {}
            _ => return Err(self.attach(fail("unsupported", "finish_reason"))),
        }
        let mut ids = HashSet::new();
        for call in self.calls.values() {
            let Some(id) = call.id.as_deref().filter(|id| !id.is_empty()) else {
                return Err(self.attach(tool_call_protocol_error("missing_tool_call_id")));
            };
            if !ids.insert(id.to_owned()) {
                return Err(self.attach(tool_call_protocol_error("duplicate_tool_call_id")));
            }
            match call.kind.as_deref() {
                Some("function") => {}
                Some(_) => {
                    return Err(self.attach(tool_call_protocol_error("invalid_tool_type")));
                }
                None => {
                    return Err(self.attach(tool_call_protocol_error("missing_tool_type")));
                }
            }
            let Some(name) = call.name.as_deref() else {
                return Err(self.attach(tool_call_protocol_error("missing_function_name")));
            };
            if !function_name(name) {
                return Err(self.attach(tool_call_protocol_error("invalid_function_name")));
            }
            if !call.arguments_seen {
                return Err(self.attach(tool_call_protocol_error("missing_tool_arguments")));
            }
        }
        Ok(Completion {
            message: self.message(),
            usage: self.usage,
            finish_reason: self.finish.expect("checked above"),
            metadata: self.metadata,
        })
    }
}

pub(super) fn sse_error(error: SseError) -> ProviderError {
    match error {
        SseError::UnterminatedEvent => fail("incomplete", "unterminated_sse_event"),
        SseError::InvalidUtf8 => fail("protocol", "invalid_sse_utf8"),
        SseError::TooLarge => fail("protocol", "sse_event_too_large"),
        SseError::Poisoned => fail("protocol", "sse_decoder_poisoned"),
    }
}

fn chat_error_event(root: &Value) -> ProviderError {
    classify_stream_error(stream_error(root), "provider_error_event")
}

fn consume_events(
    collector: &mut Collector,
    events: Vec<SseEvent>,
    deltas: Option<&Sender<Value>>,
) -> Result<(), ProviderError> {
    for event in events {
        if let Some(name) = &event.event {
            if name == "error" {
                // An error after the terminal marker is a malformed tail,
                // not a transient provider failure that can be retried.
                let error = if collector.done {
                    fail("protocol", "provider_error_event")
                } else {
                    serde_json::from_str(&event.data)
                        .map(|root| chat_error_event(&root))
                        .unwrap_or_else(|_| fail("protocol", "provider_error_event"))
                };
                return Err(collector.attach(error));
            }
            if name != "message" {
                return Err(collector.attach(fail("unsupported", "sse_event_type")));
            }
        }
        collector.data(&event.data)?;
        collector.preview(deltas);
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/providers/chat.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/providers/chat_transport_probe.rs"]
mod transport_probe_tests;

#[cfg(test)]
#[path = "../../tests/unit/providers/preset.rs"]
mod preset_tests;

#[cfg(test)]
#[path = "../../tests/unit/providers/semantic.rs"]
mod semantic_tests;
