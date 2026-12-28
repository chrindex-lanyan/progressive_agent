//! Bounded, explicit provider model discovery.
//!
//! This adapter performs a management GET /models only: it never sends
//! inference, never retries, never caches and never mutates a catalog,
//! revision, default or credential. Provider-supplied text is treated as
//! bounded data; errors are static and never carry a response body, a URL or a
//! credential.
//!
//! OpenAI-compatible and Responses profiles issue one unpaginated request.
//! Anthropic Messages follows bounded after_id cursors. Every page is
//! streamed under connect/idle/total/cancel and aggregate byte bounds. The
//! page and model caps report truncation if more data remains.

use std::collections::HashSet;
use std::fmt;
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::header::{ACCEPT, AUTHORIZATION};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::catalog::{MAX_BASE_URL_BYTES, MAX_ID_BYTES, MAX_LABEL_BYTES, ProviderDefinition};
use super::chat::{
    ChatClient, Profile, ProviderConfig, ProviderError, fail, http_error, models_endpoint,
    transport_error,
};
use crate::plugin_registry::PlanDiscovery;

/// Anthropic pages are one bounded page at a time and at most this many pages.
pub(crate) const MAX_PAGES: usize = 8;
/// Maximum number of unique models returned by one discovery.
pub(crate) const MAX_MODELS: usize = 1024;
/// Anthropic page size requested from the provider.
pub(crate) const PAGE_LIMIT: usize = 1000;
/// Aggregate response bytes across every page of one discovery.
pub(crate) const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// Exact provider model IDs are bounded display data, not catalog IDs.
pub(crate) const MAX_WIRE_MODEL_BYTES: usize = 256;
/// Provider display names share the catalog label bound.
pub(crate) const MAX_DISPLAY_NAME_BYTES: usize = MAX_LABEL_BYTES;
/// Opaque Anthropic cursors are echoed only as a query value.
pub(crate) const MAX_CURSOR_BYTES: usize = 1024;
/// The discovery target's provider-level config needs a nonempty model string
/// for validation. It is never projected into a request body or URL.
const PLACEHOLDER_MODEL: &str = "discovery";
/// A bearer value is bounded slightly below one header value.
const MAX_KEY_BYTES: usize = 8192 - 7;
/// Leave room below the global frame limit for the rpc.dispatch forwarding
/// envelope and the host's line framing. The report itself is compact JSON.
const REPORT_FRAME_HEADROOM: usize = 64 * 1024;
pub(crate) const MAX_REPORT_BYTES: usize = crate::wire::MAX_FRAME_BYTES - REPORT_FRAME_HEADROOM;

/// Strict request shape for provider.models.discover.
///
/// Saved-target mode is exactly {provider_id}. Draft-target mode supplies
/// profile and base_url together and an optional one-time api_key. No env/file
/// reference, header or proxy draft is accepted in this version.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DiscoverModelsParams {
    pub provider_id: String,
    /// A subscription draft must match a discovery-enabled plan in the installed manifest.
    pub plugin: Option<String>,
    pub profile: Option<Profile>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
}

/// One non-secret candidate row. suggested_id is a suggestion only; discovery
/// never persists it.
#[derive(Clone, Serialize)]
pub(crate) struct DiscoveredModel {
    pub wire_model: String,
    pub display_name: String,
    pub suggested_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_image_input: Option<bool>,
}

/// Non-secret discovery metadata. There is intentionally no base URL, header,
/// credential or inferred capability in this result.
#[derive(Clone, Serialize)]
pub(crate) struct DiscoveryReport {
    pub provider_id: String,
    pub profile: Profile,
    pub models: Vec<DiscoveredModel>,
    pub truncated: bool,
    pub pages: usize,
}

impl fmt::Debug for DiscoveryReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never render provider-supplied model text from a diagnostic path.
        formatter
            .debug_struct("DiscoveryReport")
            .field("provider_id", &self.provider_id)
            .field("profile", &self.profile)
            .field("models", &self.models.len())
            .field("truncated", &self.truncated)
            .field("pages", &self.pages)
            .finish()
    }
}

/// Normalizes a draft target through the same endpoint projection as inference.
/// Saved and draft targets are compared by profile plus this normalized URL, so
/// a trailing slash or an explicit inference suffix is the same target.
pub(super) fn target_endpoint(
    profile: Profile,
    base_url: &str,
) -> Result<reqwest::Url, ProviderError> {
    if base_url.len() > MAX_BASE_URL_BYTES {
        return Err(fail("configuration", "invalid_base_url"));
    }
    ProviderConfig {
        profile,
        base_url: base_url.to_owned(),
        model: PLACEHOLDER_MODEL.into(),
        ..ProviderConfig::default()
    }
    .endpoint()
}

/// Exact saved-target comparison. A credential, header or proxy is never part
/// of the identity, and an invalid saved URL never matches.
pub(super) fn same_target(provider: &ProviderDefinition, profile: Profile, base_url: &str) -> bool {
    if provider.profile != profile {
        return false;
    }
    match (
        target_endpoint(provider.profile, &provider.base_url),
        target_endpoint(profile, base_url),
    ) {
        (Ok(saved), Ok(draft)) => saved == draft,
        _ => false,
    }
}

/// Provider-level discovery config with the saved provider's timeouts. The
/// placeholder model is required by validation only.
pub(super) fn provider_config(provider: &ProviderDefinition) -> ProviderConfig {
    ProviderConfig {
        profile: provider.profile,
        provider_v2: None,
        base_url: provider.base_url.clone(),
        model: PLACEHOLDER_MODEL.into(),
        api_key_env: String::new(),
        max_output_tokens: ProviderConfig::default().max_output_tokens,
        max_output_tokens_declared: false,
        thinking: None,
        reasoning_effort: None,
        responses_dynamic_tools: false,
        responses_configuration_updates: false,
        responses_unencrypted_reasoning_replay: false,
        anthropic_allow_empty_signature: false,
        anthropic_thinking: None,
        vision_enabled: false,
        connect_timeout_ms: provider.connect_timeout_ms,
        idle_timeout_ms: provider.idle_timeout_ms,
        total_timeout_ms: provider.total_timeout_ms,
    }
}

/// New or changed draft target: default timeouts and no saved transport. The
/// caller supplies TransportConfig::default() separately.
const DISCOVERY_MAX_IDLE_TIMEOUT_MS: u64 = 30_000;
const DISCOVERY_MAX_TOTAL_TIMEOUT_MS: u64 = 120_000;

pub(super) fn draft_config(profile: Profile, base_url: String) -> ProviderConfig {
    let default = ProviderConfig::default();
    ProviderConfig {
        profile,
        base_url,
        model: PLACEHOLDER_MODEL.into(),
        api_key_env: String::new(),
        idle_timeout_ms: default.idle_timeout_ms.min(DISCOVERY_MAX_IDLE_TIMEOUT_MS),
        total_timeout_ms: default.total_timeout_ms.min(DISCOVERY_MAX_TOTAL_TIMEOUT_MS),
        ..default
    }
}

/// Trims and validates a request-only key with the same bounds the client
/// applies to an authentication header. The value is never formatted.
pub(super) fn normalize_key(key: String) -> Result<String, ProviderError> {
    let key = key.trim().to_owned();
    if key.is_empty()
        || key.len() > MAX_KEY_BYTES
        || key.chars().any(char::is_whitespace)
        || key.chars().any(char::is_control)
    {
        return Err(fail("configuration", "invalid_discovery_key"));
    }
    Ok(key)
}

/// Explicit bounded management GET. The caller has already selected the
/// target, credential and transport; nothing here can mutate provider state.
pub(crate) async fn discover(
    client: &ChatClient,
    provider_id: String,
    plan: Option<&PlanDiscovery>,
    cancel: CancellationToken,
) -> Result<DiscoveryReport, ProviderError> {
    let mut endpoint = models_endpoint(&client.endpoint)?;
    if let Some(PlanDiscovery::OpenAi { path: Some(path) }) = plan {
        // Only change the path on the validated subscription origin.
        endpoint.set_path(path);
    }
    if endpoint.origin() != client.endpoint.origin() {
        return Err(fail("configuration", "cross_origin_models_endpoint"));
    }
    let request = match client.config.profile {
        Profile::AnthropicMessages => client
            .http()?
            .get(endpoint)
            .header(
                super::anthropic::API_KEY_HEADER,
                client
                    .anthropic_key()
                    .cloned()
                    .ok_or_else(|| fail("configuration", "invalid_api_key_header"))?,
            )
            .header(super::anthropic::VERSION_HEADER, super::anthropic::VERSION),
        _ => client
            .http()?
            .get(endpoint)
            .header(AUTHORIZATION, client.authorization.clone()),
    };
    let format = if client.config.profile == Profile::AnthropicMessages {
        ListFormat::Anthropic
    } else if plan.is_some() {
        ListFormat::Plan
    } else {
        ListFormat::OpenAi
    };
    discover_request(&client.config, request, provider_id, format, cancel).await
}

pub(super) async fn discover_go(
    config: &ProviderConfig,
    path: &str,
    network: &crate::network::NetworkProxy,
    provider_id: String,
    cancel: CancellationToken,
) -> Result<DiscoveryReport, ProviderError> {
    let mut url = config.endpoint()?;
    url.set_path(path);
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_millis(config.connect_timeout_ms));
    let proxy = network
        .route(&url, None)
        .resolve()
        .map_err(|code| fail("configuration", code))?;
    let request = crate::network::build_http(builder, proxy.as_deref())
        .map_err(|_| fail("configuration", "http_client_initialization"))?
        .get(url);
    discover_request(
        config,
        request,
        provider_id,
        ListFormat::Go(&config.base_url),
        cancel,
    )
    .await
}

async fn discover_request(
    config: &ProviderConfig,
    request: reqwest::RequestBuilder,
    provider_id: String,
    format: ListFormat<'_>,
    cancel: CancellationToken,
) -> Result<DiscoveryReport, ProviderError> {
    if cancel.is_cancelled() {
        return Err(fail("cancelled", "cancelled"));
    }
    let total_timeout_ms = config.total_timeout_ms.min(DISCOVERY_MAX_TOTAL_TIMEOUT_MS);
    let deadline = Instant::now()
        .checked_add(Duration::from_millis(total_timeout_ms))
        .ok_or_else(|| fail("configuration", "invalid_timeout"))?;
    let idle = Duration::from_millis(config.idle_timeout_ms.min(DISCOVERY_MAX_IDLE_TIMEOUT_MS));
    let request = request.header(ACCEPT, "application/json");
    let mut state = Accumulator {
        provider_id,
        profile: config.profile,
        models: Vec::new(),
        seen: HashSet::new(),
        used_ids: HashSet::new(),
        truncated: false,
        bytes: 0,
        pages: 0,
    };
    if matches!(format, ListFormat::Anthropic) {
        discover_anthropic(request, idle, &mut state, deadline, &cancel).await?;
    } else {
        let body = read_page(request, idle, deadline, &cancel, MAX_RESPONSE_BYTES).await?;
        state.bytes = state.bytes.saturating_add(body.len());
        state.pages = 1;
        // A single unpaginated response; a model cap still stops parsing early.
        consume_page(&body, format, &mut state)?;
    }
    if cancel.is_cancelled() {
        return Err(fail("cancelled", "cancelled"));
    }
    if Instant::now() >= deadline {
        return Err(fail("timeout", "total_deadline"));
    }
    bounded_report(DiscoveryReport {
        provider_id: state.provider_id,
        profile: state.profile,
        models: state.models,
        truncated: state.truncated,
        pages: state.pages,
    })
}

/// Keeps the final compact report below the rpc.dispatch forwarded result's
/// frame budget.
///
/// The provider body budget and the model/page caps are independent: a valid
/// 1 MiB response can still expand into a larger JSON report because every
/// model repeats its wire id as a display fallback and as a suggested catalog
/// id, and quote-heavy provider text needs JSON escaping. If the report does
/// not fit, discard complete models from the tail so the already-parsed
/// prefix, ids and page count stay stable. Only a report that cannot fit even
/// with zero models is a static protocol error.
fn bounded_report(mut report: DiscoveryReport) -> Result<DiscoveryReport, ProviderError> {
    if report_len(&report)? <= MAX_REPORT_BYTES {
        return Ok(report);
    }

    report.truncated = true;
    let mut low = 0usize;
    let mut high = report.models.len();
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        let candidate = report_prefix(&report, mid);
        if report_len(&candidate)? <= MAX_REPORT_BYTES {
            low = mid;
        } else {
            high = mid - 1;
        }
    }

    if low == 0 {
        let minimal = report_prefix(&report, 0);
        if report_len(&minimal)? > MAX_REPORT_BYTES {
            return Err(fail("protocol", "discovery_result_too_large"));
        }
        report.models.clear();
    } else {
        report.models.truncate(low);
    }

    // Keep the invariant explicit even though the binary search selected this
    // prefix from the same serializer used by the RPC result.
    if report_len(&report)? > MAX_REPORT_BYTES {
        return Err(fail("protocol", "discovery_result_too_large"));
    }
    Ok(report)
}

fn report_prefix(report: &DiscoveryReport, models: usize) -> DiscoveryReport {
    DiscoveryReport {
        provider_id: report.provider_id.clone(),
        profile: report.profile,
        models: report.models[..models].to_vec(),
        truncated: true,
        pages: report.pages,
    }
}

fn report_len(report: &DiscoveryReport) -> Result<usize, ProviderError> {
    serde_json::to_vec(report)
        .map(|bytes| bytes.len())
        .map_err(|_| fail("protocol", "discovery_result_too_large"))
}

struct Accumulator {
    provider_id: String,
    profile: Profile,
    models: Vec<DiscoveredModel>,
    seen: HashSet<String>,
    used_ids: HashSet<String>,
    truncated: bool,
    bytes: usize,
    pages: usize,
}

struct PageMeta {
    has_more: bool,
    cursor: Option<String>,
}

async fn discover_anthropic(
    request: reqwest::RequestBuilder,
    idle: Duration,
    state: &mut Accumulator,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<(), ProviderError> {
    let mut cursors: HashSet<String> = HashSet::new();
    let mut after_id: Option<String> = None;
    loop {
        if state.pages >= MAX_PAGES {
            // The previous page reported more data but the page budget is spent.
            state.truncated = true;
            break;
        }
        let remaining = MAX_RESPONSE_BYTES.saturating_sub(state.bytes);
        let mut page = request
            .try_clone()
            .ok_or_else(|| fail("configuration", "invalid_models_request"))?
            .query(&[("limit", PAGE_LIMIT)]);
        if let Some(cursor) = &after_id {
            page = page.query(&[("after_id", cursor)]);
        }
        let body = read_page(page, idle, deadline, cancel, remaining).await?;
        state.bytes = state.bytes.saturating_add(body.len());
        state.pages += 1;
        let Some(meta) = consume_page(&body, ListFormat::Anthropic, state)? else {
            break;
        };
        if !meta.has_more {
            break;
        }
        if state.models.len() >= MAX_MODELS {
            state.truncated = true;
            break;
        }
        let cursor = meta
            .cursor
            .ok_or_else(|| fail("protocol", "invalid_models_cursor"))?;
        if !cursors.insert(cursor.clone()) {
            return Err(fail("protocol", "repeated_models_cursor"));
        }
        after_id = Some(cursor);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum ListFormat<'a> {
    OpenAi,
    Anthropic,
    Plan,
    Go(&'a str),
}

/// Parses one already size-bounded page. Returns None if another unique model
/// would exceed the cap, which stops discovery with truncated=true.
fn consume_page(
    bytes: &[u8],
    format: ListFormat<'_>,
    state: &mut Accumulator,
) -> Result<Option<PageMeta>, ProviderError> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| fail("protocol", "invalid_models_json"))?;
    let object = value
        .as_object()
        .ok_or_else(|| fail("protocol", "invalid_models_structure"))?;
    let data = object
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| fail("protocol", "invalid_models_structure"))?;
    for item in data {
        let item = item
            .as_object()
            .ok_or_else(|| fail("protocol", "invalid_models_structure"))?;
        // Go mixes multiple inference protocols. Match the advertised Messages
        // route but never follow a URL supplied in the catalog.
        if let ListFormat::Go(base) = format
            && item
                .get("api")
                .and_then(|v| v["messages"]["base_url"].as_str())
                != Some(base)
        {
            continue;
        }
        let wire_model = item
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| fail("protocol", "invalid_model_id"))?;
        if !valid_wire_model(wire_model) {
            return Err(fail("protocol", "invalid_model_id"));
        }
        if state.seen.contains(wire_model) {
            continue;
        }
        if state.models.len() >= MAX_MODELS {
            state.truncated = true;
            return Ok(None);
        }
        let mut display_name = display_name(item, wire_model)?;
        let mut context_window = None;
        let mut supports_image_input = None;
        if matches!(format, ListFormat::Go(_)) {
            if let Some(name) = item
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| valid_display_name(s))
            {
                display_name = name.to_owned();
            }
            context_window = item.get("limit").and_then(|v| v["context"].as_u64());
            supports_image_input = item
                .get("modalities")
                .and_then(|v| v["input"].as_array())
                .map(|types| {
                    types
                        .iter()
                        .any(|v| v.as_str().is_some_and(|t| t.starts_with("image/")))
                });
        } else if matches!(format, ListFormat::Plan) {
            context_window = item.get("context_length").and_then(Value::as_u64);
            supports_image_input = item.get("supports_image_in").and_then(Value::as_bool);
        }
        let suggested_id = suggest_id(wire_model, &mut state.used_ids);
        state.seen.insert(wire_model.to_owned());
        state.models.push(DiscoveredModel {
            wire_model: wire_model.to_owned(),
            display_name,
            suggested_id,
            context_window: context_window
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0),
            supports_image_input,
        });
    }
    if !matches!(format, ListFormat::Anthropic) {
        return Ok(Some(PageMeta {
            has_more: false,
            cursor: None,
        }));
    }
    let has_more = object
        .get("has_more")
        .and_then(Value::as_bool)
        .ok_or_else(|| fail("protocol", "invalid_models_page"))?;
    let cursor = match object.get("last_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(cursor)) if valid_cursor(cursor) => Some(cursor.clone()),
        Some(_) => return Err(fail("protocol", "invalid_models_cursor")),
    };
    if has_more && cursor.is_none() {
        return Err(fail("protocol", "invalid_models_cursor"));
    }
    Ok(Some(PageMeta { has_more, cursor }))
}

fn valid_wire_model(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_WIRE_MODEL_BYTES && !value.chars().any(char::is_control)
}

fn valid_cursor(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_CURSOR_BYTES && !value.chars().any(char::is_control)
}

fn display_name(item: &Map<String, Value>, wire_model: &str) -> Result<String, ProviderError> {
    match item.get("display_name") {
        None | Some(Value::Null) => Ok(wire_model.to_owned()),
        Some(Value::String(display)) if valid_display_name(display) => Ok(display.clone()),
        Some(_) => Err(fail("protocol", "invalid_model_display_name")),
    }
}

fn valid_display_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_DISPLAY_NAME_BYTES
        && !value.chars().any(char::is_control)
}

/// Deterministic, catalog-charset-safe suggestion. Collisions and truncation
/// use stable numeric suffixes in result order.
fn suggest_id(wire_model: &str, used: &mut HashSet<String>) -> String {
    let base = sanitize_id(wire_model);
    let mut suffix = 1usize;
    loop {
        let candidate = if suffix == 1 {
            base.clone()
        } else {
            let tail = format!("-{suffix}");
            let keep = MAX_ID_BYTES.saturating_sub(tail.len());
            let mut root = base.clone();
            root.truncate(keep.min(root.len()));
            format!("{root}{tail}")
        };
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

fn sanitize_id(wire_model: &str) -> String {
    let mut id = String::new();
    for character in wire_model.chars() {
        let mapped = if character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-') {
            character
        } else {
            '-'
        };
        if mapped == '-' && id.ends_with('-') {
            continue;
        }
        if id.len() + mapped.len_utf8() > MAX_ID_BYTES {
            break;
        }
        id.push(mapped);
    }
    if id.is_empty() || !id.bytes().any(|byte| byte.is_ascii_alphanumeric()) {
        "model".into()
    } else {
        id
    }
}

/// Streams one page under aggregate, idle, total and cancellation bounds.
/// HTTP error bodies are never read.
async fn read_page(
    request: reqwest::RequestBuilder,
    idle: Duration,
    deadline: Instant,
    cancel: &CancellationToken,
    remaining: usize,
) -> Result<Vec<u8>, ProviderError> {
    if cancel.is_cancelled() {
        return Err(fail("cancelled", "cancelled"));
    }
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(fail("cancelled", "cancelled")),
        _ = tokio::time::sleep_until(deadline) => return Err(fail("timeout", "total_deadline")),
        result = tokio::time::timeout(idle, request.send()) => {
            result.map_err(|_| fail("timeout", "response_headers_idle"))?.map_err(transport_error)?
        }
    };
    let status = response.status();
    if !status.is_success() {
        // Never consume, decode or retain an error body.
        return Err(http_error(status.as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > remaining as u64)
    {
        return Err(fail("protocol", "discovery_response_too_large"));
    }
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(fail("cancelled", "cancelled")),
            _ = tokio::time::sleep_until(deadline) => return Err(fail("timeout", "total_deadline")),
            result = tokio::time::timeout(idle, stream.next()) => {
                result.map_err(|_| fail("timeout", "stream_idle"))?
            }
        };
        match chunk {
            Some(Ok(chunk)) => {
                if chunk.len() > remaining.saturating_sub(bytes.len()) {
                    return Err(fail("protocol", "discovery_response_too_large"));
                }
                bytes.extend_from_slice(&chunk);
            }
            Some(Err(error)) => return Err(transport_error(error)),
            None => break,
        }
    }
    if cancel.is_cancelled() {
        return Err(fail("cancelled", "cancelled"));
    }
    if Instant::now() >= deadline {
        return Err(fail("timeout", "total_deadline"));
    }
    Ok(bytes)
}

#[cfg(test)]
#[path = "../../tests/unit/providers/discovery.rs"]
mod tests;
