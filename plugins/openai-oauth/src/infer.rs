//! ChatGPT subscription transport. The backend speaks stateless Responses
//! over SSE, even for non-interactive requests such as context summaries.
mod stream;
#[cfg(test)]
mod tests;

use std::{collections::BTreeSet, time::Duration};

use pa_plugin_protocol::inference_error::{
    InferenceCode, StreamError, error_body_timeout, retry_after,
};
use pa_plugin_protocol::provider::v2::{Block, Event, InferenceRequest};
use reqwest::{Client, RequestBuilder, Response};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::auth::Credentials;

const RESPONSES: &str = "https://chatgpt.com/backend-api/codex/responses";
const LITE_HEADER: &str = "x-openai-internal-codex-responses-lite";
// Compatibility level of the catalog schema, independent of PA's User-Agent.
const MODELS: &str = "https://chatgpt.com/backend-api/codex/models?client_version=0.177.4";
const EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

fn authorize(request: RequestBuilder, credentials: &Credentials) -> RequestBuilder {
    request
        .bearer_auth(&credentials.access_token)
        .header("ChatGPT-Account-Id", &credentials.account_id)
        .header("originator", "pa-harness")
}

fn network(error: reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "timeout"
    } else {
        "transport"
    }
}

// Only static codes and retry metadata cross the RPC boundary.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Failure {
    pub code: &'static str,
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inference_code: Option<InferenceCode>,
}

impl From<&'static str> for Failure {
    fn from(code: &'static str) -> Self {
        Self {
            code,
            http_status: None,
            retry_after_ms: None,
            inference_code: None,
        }
    }
}

pub(crate) fn http_error(response: &Response) -> Failure {
    http_error_with_retry(response, retry_after)
}

fn http_error_with_retry(
    response: &Response,
    parse_retry: fn(&str) -> Option<Duration>,
) -> Failure {
    let status = response.status().as_u16();
    let code = match status {
        401 => "oauth_unauthorized",
        403 => "oauth_forbidden",
        429 => "oauth_rate_limit",
        500..=599 => "oauth_server",
        _ => "oauth_request",
    };
    let retry_after_ms = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry)
        .and_then(|delay| u64::try_from(delay.as_millis()).ok());
    Failure {
        code,
        http_status: Some(status),
        retry_after_ms,
        inference_code: None,
    }
}

pub(crate) async fn read_json(mut response: Response, limit: usize) -> Result<Value, &'static str> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network)? {
        if bytes.len() + chunk.len() > limit {
            return Err("response_too_large");
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid_json")
}

pub(crate) async fn get_json(
    request: RequestBuilder,
    credentials: &Credentials,
    limit: usize,
    parse_retry: fn(&str) -> Option<Duration>,
) -> Result<Value, Failure> {
    let response = authorize(request, credentials)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(network)?;
    if !response.status().is_success() {
        return Err(http_error_with_retry(&response, parse_retry));
    }
    read_json(response, limit).await.map_err(Into::into)
}

pub async fn models(
    client: &Client,
    credentials: &Credentials,
) -> Result<(Value, BTreeSet<String>), Failure> {
    let body = get_json(
        client.get(MODELS),
        credentials,
        4 * 1024 * 1024,
        retry_after,
    )
    .await?;
    catalog(&body).map_err(Into::into)
}

fn catalog(body: &Value) -> Result<(Value, BTreeSet<String>), &'static str> {
    let entries = body
        .as_array()
        .or_else(|| body["models"].as_array())
        .ok_or("invalid_json")?;
    let mut models = Vec::new();
    let mut hidden = Vec::new();
    let mut lite_models = BTreeSet::new();
    for entry in entries {
        let Some(id) = entry["slug"]
            .as_str()
            .or_else(|| entry["id"].as_str())
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        if entry["use_responses_lite"]
            .as_bool()
            .or_else(|| entry["useResponsesLite"].as_bool())
            == Some(true)
        {
            lite_models.insert(id.to_owned());
        }
        let mut model = json!({"id":id});
        if let Some(window) = entry["context_window"].as_u64().filter(|n| *n > 0) {
            model["context_window"] = window.into();
        }
        if let Some(modalities) = entry["input_modalities"].as_array() {
            model["supports_image_input"] = modalities.iter().any(|v| v == "image").into();
        }
        if let Some(levels) = entry["supported_reasoning_levels"].as_array() {
            let mut efforts = Vec::new();
            for level in levels {
                if let Some(name) = level.as_str().or_else(|| level["effort"].as_str())
                    && EFFORTS.contains(&name)
                    && !efforts.contains(&name)
                {
                    efforts.push(name);
                }
            }
            if !efforts.is_empty() {
                model["thinking_levels"] = json!(efforts);
            }
        }
        if entry["visibility"] == "hide" {
            hidden.push(model);
        } else {
            models.push(model);
        }
    }
    // Visibility is a display preference, not an entitlement check.
    if models.is_empty() {
        models = hidden;
    }
    if models.is_empty() {
        return Err("oauth_models_empty");
    }
    Ok((json!({"models":models}), lite_models))
}

// Only replay the encrypted reasoning fields. Never forward an untyped
// continuation as a call or a privileged message.
fn reasoning(item: &Value) -> Option<Value> {
    if item["type"] != "reasoning" {
        return None;
    }
    let encrypted = item["encrypted_content"]
        .as_str()
        .filter(|s| !s.is_empty())?;
    let mut data = json!({"type":"reasoning","encrypted_content":encrypted,
        "summary":item["summary"].as_array().map(Vec::as_slice).unwrap_or_default()});
    if let Some(id) = item["id"].as_str() {
        data["id"] = id.into();
    }
    Some(data)
}

// Keep prefix IDs stable while the same declarations are replayed across turns.
fn prefix_id(kind: &str, content: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(content));
    format!("{kind}_{}", &digest[..32])
}

fn lite_prefix(instructions: &str, tools: Vec<Value>) -> Vec<Value> {
    let mut prefix = Vec::new();
    if !tools.is_empty() {
        let declarations =
            json!([{"type":"namespace","name":"functions","description":"","tools":tools}]);
        prefix.push(json!({
            "type":"additional_tools","role":"developer",
            "id":prefix_id("at", &declarations.to_string()),"tools":declarations
        }));
    }
    if !instructions.is_empty() {
        prefix.push(json!({
            "type":"message","role":"developer","id":prefix_id("msg", instructions),
            "content":[{"type":"input_text","text":instructions}],
            "internal_chat_message_metadata_passthrough":{
                "content_item_kinds":["model.base_instructions"],
                "content_item_metadata":[{"provenance":{"type":"harness","hook":false}}]
            }
        }));
    }
    prefix
}

fn payload(request: &InferenceRequest, lite: bool) -> Result<Value, &'static str> {
    let mut input: Vec<Value> = Vec::new();
    let mut instructions = Vec::new();
    for message in &request.messages {
        let mut content = Vec::new();
        for block in &message.blocks {
            match (message.role.as_str(), block) {
                ("system", Block::Text { text }) if input.is_empty() => instructions.push(text.as_str()),
                ("system" | "developer" | "user", Block::Text { text }) =>
                    content.push(json!({"type":"input_text","text":text})),
                ("user" | "tool", Block::Image { media_type, data_base64 }) =>
                    content.push(json!({"type":"input_image","image_url":format!("data:{media_type};base64,{data_base64}")})),
                ("assistant", Block::Text { text }) if !text.is_empty() =>
                    input.push(json!({"role":"assistant","content":[{"type":"output_text","text":text}]})),
                ("assistant", Block::Text { .. } | Block::Reasoning { .. }) => (),
                ("assistant", Block::Continuation { data }) if data["type"] == "message_phase" => {
                    let previous = input.last_mut().filter(|item| item["role"] == "assistant")
                        .ok_or("oauth_invalid_request")?;
                    let phase = data["phase"].as_str().filter(|p| matches!(*p,"commentary" | "final_answer"))
                        .ok_or("oauth_invalid_request")?;
                    previous["phase"] = phase.into();
                }
                ("assistant", Block::Continuation { data }) =>
                    input.push(reasoning(data).ok_or("oauth_invalid_request")?),
                ("assistant", Block::ToolCall { id, name, arguments }) => {
                    let mut call = json!({"type":"function_call","call_id":id,"name":name,"arguments":arguments});
                    if lite {
                        call["namespace"] = "functions".into();
                    }
                    input.push(call);
                }
                ("tool", Block::ToolResult { id, content }) =>
                    input.push(json!({"type":"function_call_output","call_id":id,"output":content})),
                _ => return Err("oauth_invalid_request"),
            }
        }
        if !content.is_empty() {
            let role = match message.role.as_str() {
                "system" | "developer" => "developer",
                _ => "user",
            };
            input.push(json!({"role":role,"content":content}));
        }
    }
    let tools: Vec<_> = request
        .tools
        .iter()
        .map(|tool| {
            json!({
                "type":"function", "name":tool.name, "parameters":tool.parameters, "strict":false,
                "description":tool.description.as_deref().unwrap_or_default()
            })
        })
        .collect();
    // The subscription endpoint has no max_output_tokens parameter.
    let instructions = instructions.join("\n\n");
    let mut body = json!({"model":request.model,"tool_choice":"auto","parallel_tool_calls":!lite,
        "stream":true,"store":false,"include":["reasoning.encrypted_content"]});
    if lite {
        input.splice(..0, lite_prefix(&instructions, tools));
        body["reasoning"] = json!({"context":"all_turns"});
    } else {
        body["instructions"] = instructions.into();
        body["tools"] = Value::Array(tools);
    }
    body["input"] = Value::Array(input);
    let effort = match request.thinking {
        Some(false) => Some("none"),
        _ => request.reasoning_effort.as_deref(),
    };
    if let Some(effort) = effort {
        body["reasoning"]["effort"] = effort.into();
    }
    if !lite && effort != Some("none") && (effort.is_some() || request.thinking == Some(true)) {
        body["reasoning"]["summary"] = "auto".into();
    }
    Ok(body)
}

pub async fn infer(
    client: &Client,
    credentials: &Credentials,
    request: &InferenceRequest,
    idle: Duration,
    emit: impl FnMut(Event),
) -> Result<(), Failure> {
    send(client.post(RESPONSES), credentials, request, idle, emit).await
}

async fn send(
    builder: RequestBuilder,
    credentials: &Credentials,
    request: &InferenceRequest,
    idle: Duration,
    emit: impl FnMut(Event),
) -> Result<(), Failure> {
    let lite = credentials.lite_models.contains(&request.model);
    let builder = authorize(builder, credentials);
    let builder = if lite {
        builder
            .header(LITE_HEADER, "true")
            .header("x-codex-routing-hint", format!("model={}", request.model))
    } else {
        builder.header("OpenAI-Beta", "responses=experimental")
    };
    let response = builder
        .header("Accept", "text/event-stream")
        .json(&payload(request, lite)?)
        .send()
        .await
        .map_err(network)?;
    let status = response.status().as_u16();
    if response.status().is_success() {
        return stream::read(response, emit).await.map_err(Into::into);
    }
    let mut failure = http_error(&response);
    if matches!(status, 400 | 413 | 429)
        && let Ok(Ok(error)) =
            tokio::time::timeout(error_body_timeout(idle), read_json(response, 4096)).await
    {
        failure.inference_code = match (status, stream::classify(&error)) {
            (429, StreamError::Quota) => Some(InferenceCode::InsufficientQuota),
            (400 | 413, StreamError::Context) => Some(InferenceCode::ContextLengthExceeded),
            _ => None,
        };
    }
    Err(failure)
}
