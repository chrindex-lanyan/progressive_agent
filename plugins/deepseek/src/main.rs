#![forbid(unsafe_code)]

//! Native Rust preset DeepSeek provider and web tools plugin.
//!
//! Speaks the bounded stdio JSON-RPC 2.0 protocol expected by Core:
//! one managed process handles `initialize` followed by one `provider.infer`,
//! legacy `provider.complete`, `web.search` or `web.extract` operation. Core retains retries, approvals, credentials,
//! total deadlines, and process cancellation.

mod inference;

use std::collections::HashSet;
use std::process::ExitCode;
use std::time::Duration;

use base64::Engine;
use futures_util::StreamExt;
use pa_plugin_protocol::inference_error::{
    InferenceCode, InferenceErrorBody, error_body_timeout, retry_after,
};
use pa_plugin_protocol::provider::{Event, VERSION};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use url::Url;

const MAX_FRAME: usize = 24 * 1024 * 1024;
const MAX_BODY: usize = 16 * 1024 * 1024;
const MAX_WEB_BODY: usize = 2 * 1024 * 1024;
const MAX_EXTRACT_CHARS: usize = 32_768;
const STREAM_CHUNK_BYTES: usize = 16 * 1024;
const MAX_ENDPOINT_LEN: usize = 8192;
const MAX_API_KEY_LEN: usize = 8185;
const MAX_HEADERS: usize = 32;
const MAX_TIMEOUT_MS: i64 = 86_400_000;
const DEFAULT_CONNECT_TIMEOUT_MS: i64 = 10_000;
const DEFAULT_IDLE_TIMEOUT_MS: i64 = 30_000;
const MAX_QUERIES: usize = 4;
const MAX_QUERY_CHARS: usize = 128;
const DEFAULT_SEARCH_COUNT: usize = 5;
const MAX_SEARCH_COUNT: usize = 20;
const SEARCH_CONCURRENCY: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
struct PluginError {
    code: &'static str,
    http_status: Option<u16>,
    retry_after_ms: Option<u64>,
    inference_code: Option<InferenceCode>,
}

impl PluginError {
    fn code(code: &'static str) -> Self {
        Self {
            code,
            http_status: None,
            retry_after_ms: None,
            inference_code: None,
        }
    }

    fn http_status(status: u16) -> Self {
        Self {
            http_status: Some(status),
            ..Self::code("http_status")
        }
    }
}

struct Transport {
    endpoint: Url,
    client: reqwest::Client,
    idle_timeout: Duration,
}

#[tokio::main]
async fn main() -> ExitCode {
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut writer = tokio::io::stdout();
    let mut request_id: Option<i64> = None;

    match run_session(&mut reader, &mut writer, &mut request_id).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            let id_value = request_id.map(Value::from).unwrap_or(Value::Null);
            let error_frame = json!({
                "jsonrpc": "2.0",
                "id": id_value,
                "error": {
                    "code": -32000,
                    "message": problem.code,
                    "data": {
                        "code": problem.code,
                        "http_status": problem.http_status,
                        "retry_after_ms": problem.retry_after_ms,
                        "inference_code": problem.inference_code,
                    },
                },
            });
            let _ = emit(&mut writer, &error_frame).await;
            ExitCode::FAILURE
        }
    }
}

async fn run_session<R, W>(
    reader: &mut R,
    writer: &mut W,
    request_id: &mut Option<i64>,
) -> Result<(), PluginError>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let init = read_frame(reader).await?;
    let init_id = extract_id(&init)?;
    *request_id = Some(init_id);
    let init_method = init.get("method").and_then(Value::as_str);
    let protocol_version = init
        .get("params")
        .and_then(Value::as_object)
        .and_then(|params| params.get("protocol_version"))
        .and_then(Value::as_i64);
    if init_method != Some("initialize") || protocol_version != Some(1) {
        return Err(PluginError::code("protocol_version"));
    }
    let semantic = init["params"]["provider_versions"]
        .as_array()
        .is_some_and(|versions| versions.iter().any(|v| v == VERSION));
    let mut capabilities = vec!["provider.complete", "web.search", "web.extract"];
    if semantic {
        capabilities.push("provider.infer");
    }
    let mut result = json!({
        "protocol_version": 1,
        "name": "deepseek",
        "capabilities": capabilities,
    });
    if semantic {
        result["provider_version"] = VERSION.into();
    }
    emit(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": init_id,
            "result": result,
        }),
    )
    .await?;

    let request = read_frame(reader).await?;
    let id = extract_id(&request)?;
    *request_id = Some(id);
    let params = request
        .get("params")
        .and_then(Value::as_object)
        .ok_or_else(|| PluginError::code("invalid_request"))?;
    let result = match request.get("method").and_then(Value::as_str) {
        Some("provider.infer") if semantic => complete(params, id, writer, true).await?,
        Some("provider.complete") => complete(params, id, writer, false).await?,
        Some("web.search") => search(params).await?,
        Some("web.extract") => extract(params).await?,
        _ => return Err(PluginError::code("unknown_method")),
    };
    emit(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }),
    )
    .await
}

async fn read_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Map<String, Value>, PluginError> {
    let mut buf = Vec::new();
    loop {
        let chunk = reader
            .fill_buf()
            .await
            .map_err(|_| PluginError::code("invalid_frame"))?;
        if chunk.is_empty() {
            return Err(PluginError::code("invalid_frame"));
        }
        if let Some(pos) = chunk.iter().position(|&byte| byte == b'\n') {
            let take = pos + 1;
            if buf.len().saturating_add(take) > MAX_FRAME {
                return Err(PluginError::code("invalid_frame"));
            }
            buf.extend_from_slice(&chunk[..take]);
            reader.consume(take);
            break;
        }
        let len = chunk.len();
        if buf.len().saturating_add(len) > MAX_FRAME {
            return Err(PluginError::code("invalid_frame"));
        }
        buf.extend_from_slice(chunk);
        reader.consume(len);
    }
    if buf.is_empty() || !buf.ends_with(b"\n") {
        return Err(PluginError::code("invalid_frame"));
    }
    let value: Value =
        serde_json::from_slice(&buf).map_err(|_| PluginError::code("invalid_frame"))?;
    let Value::Object(object) = value else {
        return Err(PluginError::code("invalid_frame"));
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || extract_id(&object).is_err()
    {
        return Err(PluginError::code("invalid_frame"));
    }
    Ok(object)
}

fn extract_id(object: &Map<String, Value>) -> Result<i64, PluginError> {
    object
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| PluginError::code("invalid_frame"))
}

async fn emit<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) -> Result<(), PluginError> {
    let payload = serde_json::to_string(value).map_err(|_| PluginError::code("plugin_failure"))?;
    if payload.len() > MAX_FRAME {
        return Err(PluginError::code("frame_too_large"));
    }
    writer
        .write_all(payload.as_bytes())
        .await
        .map_err(|_| PluginError::code("plugin_failure"))?;
    writer
        .write_all(b"\n")
        .await
        .map_err(|_| PluginError::code("plugin_failure"))?;
    writer
        .flush()
        .await
        .map_err(|_| PluginError::code("plugin_failure"))
}

fn authority_has_userinfo(raw: &str) -> bool {
    let Some((_, rest)) = raw.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority.contains('@')
}

fn validate_endpoint(value: Option<&Value>) -> Result<Url, PluginError> {
    let raw = value
        .and_then(Value::as_str)
        .ok_or_else(|| PluginError::code("invalid_endpoint"))?;
    if raw.len() > MAX_ENDPOINT_LEN || raw.chars().any(|ch| (ch as u32) < 33) {
        return Err(PluginError::code("invalid_endpoint"));
    }
    if authority_has_userinfo(raw) {
        return Err(PluginError::code("invalid_endpoint"));
    }
    let parsed = Url::parse(raw).map_err(|_| PluginError::code("invalid_endpoint"))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none_or(str::is_empty)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(PluginError::code("invalid_endpoint"));
    }
    Ok(parsed)
}

fn is_valid_result_url(raw: &str) -> bool {
    raw.len() <= MAX_ENDPOINT_LEN && valid_web_url(raw)
}

fn valid_web_url(raw: &str) -> bool {
    if raw.chars().any(|ch| (ch as u32) < 33) {
        return false;
    }
    if authority_has_userinfo(raw) {
        return false;
    }
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| !host.is_empty())
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

fn parse_timeout_ms(
    params: &Map<String, Value>,
    key: &str,
    default_ms: i64,
) -> Result<Duration, PluginError> {
    let raw = match params.get(key) {
        None => default_ms,
        Some(value) => value
            .as_i64()
            .ok_or_else(|| PluginError::code("invalid_timeout"))?,
    };
    if !(1..=MAX_TIMEOUT_MS).contains(&raw) {
        return Err(PluginError::code("invalid_timeout"));
    }
    Ok(Duration::from_millis(raw as u64))
}

fn parse_transport(params: &Map<String, Value>) -> Result<Transport, PluginError> {
    let api_key = params
        .get("api_key")
        .and_then(Value::as_str)
        .ok_or_else(|| PluginError::code("invalid_credential"))?;
    if api_key.is_empty()
        || api_key.len() > MAX_API_KEY_LEN
        || api_key
            .chars()
            .any(|ch| ch.is_whitespace() || (ch as u32) < 32)
    {
        return Err(PluginError::code("invalid_credential"));
    }
    let auth_header = HeaderValue::from_str(&format!("Bearer {api_key}"))
        .map_err(|_| PluginError::code("invalid_credential"))?;

    let mut header_map = HeaderMap::new();
    if let Some(headers_value) = params.get("headers") {
        let headers_obj = headers_value
            .as_object()
            .ok_or_else(|| PluginError::code("invalid_transport"))?;
        if headers_obj.len() > MAX_HEADERS {
            return Err(PluginError::code("invalid_transport"));
        }
        for (key, value) in headers_obj {
            let value_str = value
                .as_str()
                .ok_or_else(|| PluginError::code("invalid_transport"))?;
            if value_str.contains('\r') || value_str.contains('\n') {
                return Err(PluginError::code("invalid_transport"));
            }
            if matches!(
                key.to_ascii_lowercase().as_str(),
                "authorization" | "host" | "content-length" | "proxy-authorization"
            ) {
                return Err(PluginError::code("invalid_transport"));
            }
            let header_name = HeaderName::from_bytes(key.as_bytes())
                .map_err(|_| PluginError::code("invalid_transport"))?;
            let header_value = HeaderValue::from_str(value_str)
                .map_err(|_| PluginError::code("invalid_transport"))?;
            header_map.insert(header_name, header_value);
        }
    }
    header_map.insert(AUTHORIZATION, auth_header);
    header_map.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    header_map.insert(
        ACCEPT,
        HeaderValue::from_static("text/event-stream, application/json"),
    );

    let idle_timeout = parse_timeout_ms(params, "idle_timeout_ms", DEFAULT_IDLE_TIMEOUT_MS)?;
    let connect_timeout =
        parse_timeout_ms(params, "connect_timeout_ms", DEFAULT_CONNECT_TIMEOUT_MS)?;

    let proxy = match params.get("proxy") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            // Workbench HTTP(S) proxies have no userinfo. Keep the previous
            // credential-bearing proxy policy for provider-specific routes.
            let parsed =
                Url::parse(raw).map_err(|_| PluginError::code("unsupported_proxy_scheme"))?;
            if parsed.scheme() != "http"
                && (parsed.scheme() != "https" || authority_has_userinfo(raw))
            {
                return Err(PluginError::code("unsupported_proxy_scheme"));
            }
            Some(
                reqwest::Proxy::all(raw.as_str())
                    .map_err(|_| PluginError::code("invalid_transport"))?,
            )
        }
        Some(_) => return Err(PluginError::code("invalid_transport")),
    };

    let endpoint = validate_endpoint(params.get("endpoint"))?;

    let mut builder = reqwest::Client::builder()
        .use_rustls_tls()
        // Explicit proxy only. Environment proxy settings never affect this route.
        .no_proxy()
        .default_headers(header_map)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(connect_timeout)
        .read_timeout(idle_timeout);
    if let Some(proxy) = proxy {
        builder = builder.proxy(proxy);
    }
    let client = builder
        .build()
        .map_err(|_| PluginError::code("invalid_transport"))?;

    Ok(Transport {
        endpoint,
        client,
        idle_timeout,
    })
}

fn map_reqwest_error(error: &reqwest::Error) -> PluginError {
    if error.is_timeout() {
        PluginError::code("timeout")
    } else {
        PluginError::code("transport")
    }
}

async fn send_post(
    transport: &Transport,
    encoded: Vec<u8>,
) -> Result<reqwest::Response, PluginError> {
    if encoded.len() > MAX_BODY {
        return Err(PluginError::code("request_too_large"));
    }
    let response = transport
        .client
        .post(transport.endpoint.clone())
        .body(encoded)
        .send()
        .await
        .map_err(|error| map_reqwest_error(&error))?;
    Ok(response)
}

// Only pass numeric delay and recognized identifiers across stdio. Never
// forward supplier text, arbitrary response headers or the original body.
async fn inference_error(
    mut response: reqwest::Response,
    deadline: tokio::time::Instant,
) -> PluginError {
    let status = response.status().as_u16();
    let mut error = PluginError::http_status(status);
    error.retry_after_ms = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(retry_after)
        .map(|delay| delay.as_millis() as u64);
    let Some(mut body) = InferenceErrorBody::new(status, response.content_length()) else {
        return error;
    };
    loop {
        match tokio::time::timeout_at(deadline, response.chunk()).await {
            Ok(Ok(Some(chunk))) if body.push(&chunk) => {}
            Ok(Ok(None)) => break,
            _ => return error,
        }
    }
    error.inference_code = body.finish();
    error
}

async fn complete<W: AsyncWrite + Unpin>(
    params: &Map<String, Value>,
    request_id: i64,
    writer: &mut W,
    semantic: bool,
) -> Result<Value, PluginError> {
    let encoded = if semantic {
        inference::encode_request(params)?
    } else {
        let body = params
            .get("body")
            .filter(|body| body["stream"] == true)
            .ok_or_else(|| PluginError::code("invalid_request"))?;
        serde_json::to_vec(body).map_err(|_| PluginError::code("invalid_request"))?
    };
    let transport = parse_transport(params)?;
    let mut events = semantic.then(|| inference::Stream::new(request_id));
    let started = tokio::time::Instant::now();
    let response = send_post(&transport, encoded).await?;
    if !response.status().is_success()
        || (!semantic && response.status() != reqwest::StatusCode::OK)
    {
        // The gateway may queue the request before returning headers. Only
        // v1 can refresh Core's idle window before reading the error body.
        let probe_start = if let Some(events) = &events {
            events.send(writer, Event::Progress).await?;
            tokio::time::Instant::now()
        } else {
            started
        };
        return Err(inference_error(
            response,
            probe_start + error_body_timeout(transport.idle_timeout),
        )
        .await);
    }

    let mut stream = response.bytes_stream();
    let mut total = 0usize;
    while let Some(chunk_result) = tokio::time::timeout(transport.idle_timeout, stream.next())
        .await
        .map_err(|_| PluginError::code("timeout"))?
    {
        let chunk = chunk_result.map_err(|error| map_reqwest_error(&error))?;
        if chunk.is_empty() {
            continue;
        }
        total = total.saturating_add(chunk.len());
        if total > MAX_BODY {
            return Err(PluginError::code("response_too_large"));
        }
        if let Some(events) = &mut events {
            if events.push(writer, &chunk).await? {
                break;
            }
            continue;
        }
        for piece in chunk.chunks(STREAM_CHUNK_BYTES) {
            let encoded_chunk = base64::engine::general_purpose::STANDARD.encode(piece);
            emit(
                writer,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "provider.stream",
                    "params": {
                        "request_id": request_id,
                        "data": encoded_chunk,
                    },
                }),
            )
            .await?;
        }
    }
    if let Some(events) = events {
        events.finish(writer).await?;
    }
    Ok(json!({ "stream_end": true }))
}

fn clipped(value: Option<&Value>, limit: usize) -> Result<(String, bool), PluginError> {
    match value {
        None | Some(Value::Null) => Ok((String::new(), false)),
        Some(Value::String(text)) => Ok(clip_text(text, limit)),
        Some(_) => Err(PluginError::code("invalid_search_response")),
    }
}

fn clip_text(text: &str, limit: usize) -> (String, bool) {
    match text.char_indices().nth(limit) {
        Some((byte_idx, _)) => (text[..byte_idx].to_owned(), true),
        None => (text.to_owned(), false),
    }
}

async fn post_web(transport: &Transport, encoded: Vec<u8>) -> Result<Vec<u8>, PluginError> {
    let response = send_post(transport, encoded).await?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(PluginError::http_status(response.status().as_u16()));
    }

    let mut stream = response.bytes_stream();
    let mut payload = Vec::new();
    while let Some(chunk_result) = tokio::time::timeout(transport.idle_timeout, stream.next())
        .await
        .map_err(|_| PluginError::code("timeout"))?
    {
        let chunk = chunk_result.map_err(|error| map_reqwest_error(&error))?;
        if payload.len().saturating_add(chunk.len()) > MAX_WEB_BODY {
            return Err(PluginError::code("response_too_large"));
        }
        payload.extend_from_slice(&chunk);
    }

    Ok(payload)
}

async fn extract(params: &Map<String, Value>) -> Result<Value, PluginError> {
    // Fetch sends the reviewed URL to the configured service. Only the service
    // endpoint receives the provider credentials.
    let url = params
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| url.chars().nth(8192).is_none() && valid_web_url(url))
        .ok_or_else(|| PluginError::code("invalid_extract_request"))?;
    let transport = parse_transport(params)?;
    let encoded = serde_json::to_vec(&json!({"url":url}))
        .map_err(|_| PluginError::code("invalid_extract_request"))?;
    let payload = post_web(&transport, encoded).await?;
    #[derive(serde::Deserialize)]
    struct Page {
        #[serde(default)]
        title: String,
        content: String,
    }
    let page: Page = serde_json::from_slice(&payload)
        .map_err(|_| PluginError::code("invalid_extract_response"))?;
    if page.content.trim().is_empty() {
        return Err(PluginError::code("invalid_extract_response"));
    }
    let (title, title_cut) = clip_text(&page.title, 300);
    let (content, content_cut) = clip_text(&page.content, MAX_EXTRACT_CHARS);
    Ok(json!({
        "url":url,"title":title,"content":content,"provider":"deepseek",
        "untrusted":true,"truncated":title_cut || content_cut,
    }))
}

async fn fetch_search_page(
    transport: &Transport,
    query: String,
    count: usize,
) -> Result<Vec<Value>, PluginError> {
    let encoded = serde_json::to_vec(&json!({
        "query": query,
        "count": count,
        "need_content": false,
    }))
    .map_err(|_| PluginError::code("invalid_search_request"))?;
    let payload = post_web(transport, encoded).await?;
    let data: Value = serde_json::from_slice(&payload)
        .map_err(|_| PluginError::code("invalid_search_response"))?;
    let results = data
        .as_object()
        .and_then(|obj| obj.get("results"))
        .and_then(Value::as_array)
        .ok_or_else(|| PluginError::code("invalid_search_response"))?;
    Ok(results.clone())
}

async fn search(params: &Map<String, Value>) -> Result<Value, PluginError> {
    let raw_queries = params
        .get("queries")
        .and_then(Value::as_array)
        .ok_or_else(|| PluginError::code("invalid_search_request"))?;
    if raw_queries.is_empty() || raw_queries.len() > MAX_QUERIES {
        return Err(PluginError::code("invalid_search_request"));
    }
    let count_i64 = match params.get("count") {
        None => DEFAULT_SEARCH_COUNT as i64,
        Some(value) => value
            .as_i64()
            .ok_or_else(|| PluginError::code("invalid_search_request"))?,
    };
    if !(1..=(MAX_SEARCH_COUNT as i64)).contains(&count_i64) {
        return Err(PluginError::code("invalid_search_request"));
    }
    let count = count_i64 as usize;

    let mut queries = Vec::with_capacity(raw_queries.len());
    let mut seen_queries = HashSet::with_capacity(raw_queries.len());
    for entry in raw_queries {
        let text = entry
            .as_str()
            .ok_or_else(|| PluginError::code("invalid_search_request"))?;
        if text.trim().is_empty() || text.chars().count() > MAX_QUERY_CHARS {
            return Err(PluginError::code("invalid_search_request"));
        }
        if seen_queries.insert(text.to_owned()) {
            queries.push(text.to_owned());
        }
    }

    let transport = parse_transport(params)?;
    let mut page_stream = futures_util::stream::iter(
        queries
            .iter()
            .cloned()
            .map(|query| fetch_search_page(&transport, query, count)),
    )
    .buffered(SEARCH_CONCURRENCY);

    let mut pages = Vec::with_capacity(queries.len());
    while let Some(page) = page_stream.next().await {
        pages.push(page?);
    }

    let mut results = Vec::new();
    let mut seen_urls = HashSet::new();
    let mut truncated = false;
    let max_len = pages.iter().map(Vec::len).max().unwrap_or(0);
    // Interleave queries so one full first page cannot consume the whole
    // result budget and discard every other paid query's distinct sources.
    for idx in 0..max_len {
        for page in &pages {
            let Some(item) = page.get(idx) else {
                continue;
            };
            let item_obj = item
                .as_object()
                .ok_or_else(|| PluginError::code("invalid_search_response"))?;
            let url = item_obj.get("url").and_then(Value::as_str);
            // Result URLs may include a query; never follow them or fetch icons.
            let Some(url) = url.filter(|candidate| is_valid_result_url(candidate)) else {
                truncated = true;
                continue;
            };
            if !seen_urls.insert(url.to_owned()) {
                continue;
            }
            if results.len() >= count {
                truncated = true;
                continue;
            }
            let (title, title_cut) = clipped(item_obj.get("title"), 300)?;
            let (snippet, snippet_cut) = clipped(item_obj.get("snippet"), 500)?;
            let (summary, summary_cut) = clipped(item_obj.get("summary"), 1500)?;
            let (published, date_cut) = clipped(item_obj.get("date"), 80)?;
            truncated |= title_cut || snippet_cut || summary_cut || date_cut;
            let published_at = if published.is_empty() {
                Value::Null
            } else {
                Value::String(published)
            };
            results.push(json!({
                "url": url,
                "title": title,
                "snippet": snippet,
                "summary": summary,
                "publishedAt": published_at,
            }));
        }
    }

    Ok(json!({
        "queries": queries,
        "results": results,
        "truncated": truncated,
        "untrusted": true,
        "provider": "deepseek",
    }))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::io::BufReader;

    use super::*;

    #[tokio::test]
    async fn read_frame_requires_valid_newline_delimited_jsonrpc() {
        let mut reader = BufReader::new(b"{\"jsonrpc\":\"2.0\",\"id\":1}\n".as_slice());
        assert!(read_frame(&mut reader).await.is_ok());

        let mut missing_newline = BufReader::new(b"{\"jsonrpc\":\"2.0\",\"id\":1}".as_slice());
        assert_eq!(
            read_frame(&mut missing_newline).await,
            Err(PluginError::code("invalid_frame"))
        );

        let mut float_id = BufReader::new(b"{\"jsonrpc\":\"2.0\",\"id\":1.5}\n".as_slice());
        assert_eq!(
            read_frame(&mut float_id).await,
            Err(PluginError::code("invalid_frame"))
        );
    }

    #[test]
    fn https_proxy_without_credentials_is_a_valid_workbench_route() {
        let params = json!({
            "endpoint": "https://api.example.org/chat/completions",
            "api_key":"fixture",
            "proxy":"https://proxy.example.org:8443"
        });
        assert!(parse_transport(params.as_object().unwrap()).is_ok());
    }

    #[test]
    fn endpoint_validation_rejects_userinfo_query_fragment_and_control_chars() {
        assert!(
            validate_endpoint(Some(&json!("https://api.deepseek.com/chat/completions"))).is_ok()
        );
        for bad in [
            json!("https://@api.deepseek.com/chat"),
            json!("https://user:pass@api.deepseek.com/chat"),
            json!("https://api.deepseek.com/chat?x=1"),
            json!("https://api.deepseek.com/chat#frag"),
            json!("ftp://api.deepseek.com/chat"),
            json!("https://api.deepseek.com/chat with space"),
        ] {
            assert_eq!(
                validate_endpoint(Some(&bad)),
                Err(PluginError::code("invalid_endpoint")),
                "expected invalid_endpoint for {bad}"
            );
        }
    }

    #[test]
    fn result_url_allows_query_but_rejects_non_http_and_userinfo() {
        assert!(is_valid_result_url(
            "https://example.org/article?q=1&page=2"
        ));
        assert!(!is_valid_result_url("javascript:alert(1)"));
        assert!(!is_valid_result_url("https://user@example.org/article"));
        assert!(!is_valid_result_url("https://@example.org/article"));
    }

    #[test]
    fn clipped_respects_unicode_char_boundaries() {
        let (out, cut) = clipped(Some(&json!("长".repeat(5))), 3).expect("clipped");
        assert_eq!(out, "长长长");
        assert!(cut);
        let (out, cut) = clipped(Some(&json!("abc")), 3).expect("exact");
        assert_eq!(out, "abc");
        assert!(!cut);
        assert_eq!(clipped(None, 3).expect("none"), (String::new(), false));
        assert_eq!(
            clipped(Some(&json!(123)), 3),
            Err(PluginError::code("invalid_search_response"))
        );
    }
}
