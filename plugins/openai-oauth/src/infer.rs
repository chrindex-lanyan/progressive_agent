//! ChatGPT subscription transport. The backend speaks stateless Responses
//! over SSE, even for non-interactive requests such as context summaries.
mod stream;
#[cfg(test)]
mod tests;

use std::time::Duration;

use pa_plugin_protocol::inference_error::StreamError;
use pa_plugin_protocol::provider::v2::{Block, Event, InferenceRequest};
use reqwest::{Client, RequestBuilder, Response};
use serde_json::{Value, json};

use crate::auth::Credentials;

const RESPONSES: &str = "https://chatgpt.com/backend-api/codex/responses";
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

fn http_error(status: u16) -> &'static str {
    match status {
        401 => "oauth_unauthorized",
        403 => "oauth_forbidden",
        429 => "oauth_rate_limit",
        500..=599 => "oauth_server",
        _ => "oauth_request",
    }
}

async fn read_json(mut response: Response, limit: usize) -> Result<Value, &'static str> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network)? {
        if bytes.len() + chunk.len() > limit {
            return Err("response_too_large");
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid_json")
}

pub async fn models(client: &Client, credentials: &Credentials) -> Result<Value, &'static str> {
    let response = authorize(client.get(MODELS), credentials)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(network)?;
    if !response.status().is_success() {
        return Err(http_error(response.status().as_u16()));
    }
    catalog(&read_json(response, 4 * 1024 * 1024).await?)
}

fn catalog(body: &Value) -> Result<Value, &'static str> {
    let entries = body
        .as_array()
        .or_else(|| body["models"].as_array())
        .ok_or("invalid_json")?;
    let mut models = Vec::new();
    let mut hidden = Vec::new();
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
            continue;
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
    Ok(json!({"models":models}))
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

fn payload(request: &InferenceRequest) -> Result<Value, &'static str> {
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
                ("assistant", Block::ToolCall { id, name, arguments }) =>
                    input.push(json!({"type":"function_call","call_id":id,"name":name,"arguments":arguments})),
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
    let mut body = json!({"model":request.model,"instructions":instructions.join("\n\n"),
        "input":input,"tools":tools,"tool_choice":"auto","parallel_tool_calls":true,
        "stream":true,"store":false,"include":["reasoning.encrypted_content"]});
    let effort = match request.thinking {
        Some(false) => Some("none"),
        _ => request.reasoning_effort.as_deref(),
    };
    if let Some(effort) = effort {
        body["reasoning"] = json!({"effort":effort});
    }
    if effort != Some("none") && (effort.is_some() || request.thinking == Some(true)) {
        body["reasoning"]["summary"] = "auto".into();
    }
    Ok(body)
}

pub async fn infer(
    client: &Client,
    credentials: &Credentials,
    request: &InferenceRequest,
    emit: impl FnMut(Event),
) -> Result<(), &'static str> {
    send(
        authorize(client.post(RESPONSES), credentials),
        request,
        emit,
    )
    .await
}

async fn send(
    builder: RequestBuilder,
    request: &InferenceRequest,
    mut emit: impl FnMut(Event),
) -> Result<(), &'static str> {
    let response = builder
        .header("Accept", "text/event-stream")
        .header("OpenAI-Beta", "responses=experimental")
        .json(&payload(request)?)
        .send()
        .await
        .map_err(network)?;
    let status = response.status().as_u16();
    if response.status().is_success() {
        return stream::read(response, emit).await;
    }
    if matches!(status, 400 | 413 | 429)
        && let Ok(Ok(error)) =
            tokio::time::timeout(Duration::from_secs(1), read_json(response, 4096)).await
    {
        let kind = stream::classify(&error);
        if matches!(kind, StreamError::Context | StreamError::Quota) {
            emit(Event::Error { kind });
            return Ok(());
        }
    }
    Err(http_error(status))
}
