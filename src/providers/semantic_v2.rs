//! PA inference v2. A plugin sees ordered blocks, never a Chat request.
//! The durable assistant view remains usable without the originating plugin.
use super::{
    Collector, Completion, Profile, ProviderConfig, ProviderError, classify_stream_error, fail,
};
use crate::providers::continuation::FIELD;
use pa_plugin_protocol::provider::v2::{self, Block};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::Sender;

const CONTRACT: &str = "pa_provider/v2";

fn digest(value: &Value) -> Result<String, ProviderError> {
    let bytes =
        serde_json::to_vec(value).map_err(|_| fail("protocol", "plugin_request_encoding"))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn scope(config: &ProviderConfig) -> Result<String, ProviderError> {
    digest(&json!([
        CONTRACT,
        config.provider_v2,
        config.endpoint()?.as_str(),
        config.model
    ]))
}

pub(super) fn request(
    config: &ProviderConfig,
    messages: Vec<Value>,
    tools: Vec<Value>,
) -> Result<Value, ProviderError> {
    let tools: Vec<_> = tools
        .into_iter()
        .map(|mut tool| tool["function"].take())
        .collect();
    Ok(json!({"scope_sha256":scope(config)?, "model":config.model,
        "messages":messages,"tools":tools, "max_output_tokens":config.max_output_tokens,
        "thinking":config.thinking, "reasoning_effort":config.reasoning_effort}))
}

// Roles, images and tool pairs are already checked by project_messages.
pub(super) fn message(
    config: &ProviderConfig,
    original: &Value,
    role: &str,
    images: Vec<crate::images::InlineImage>,
) -> Result<Value, ProviderError> {
    let source = super::object(original)?;
    if let Some(carrier) = source.get(FIELD) {
        if role != "assistant"
            || carrier["contract"] != CONTRACT
            || carrier["scope_sha256"] != scope(config)?
        {
            return Err(fail("unsupported", "continuation_configuration_changed"));
        }
        validate_message(original)?;
        return Ok(json!({"role":role,"blocks":carrier["blocks"]}));
    }
    let mut blocks = Vec::new();
    if role == "tool" {
        blocks.push(json!({"type":"tool_result","id":source["tool_call_id"],"content":source.get("content").and_then(Value::as_str).unwrap_or_default()}));
    } else if let Some(text) = source.get("content").and_then(Value::as_str) {
        blocks.push(json!({"type":"text","text":text}));
    }
    if let Some(calls) = source.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            blocks.push(json!({"type":"tool_call","id":call["id"],"name":call["function"]["name"],"arguments":call["function"]["arguments"]}));
        }
    }
    for image in images {
        blocks.push(
            json!({"type":"image","media_type":image.media_type,"data_base64":image.data_base64}),
        );
    }
    Ok(json!({"role":role,"blocks":blocks}))
}

pub(super) fn validate_body(config: &ProviderConfig, body: &Value) -> Result<(), ProviderError> {
    let invalid = || fail("unsupported", "noncanonical_request_body");
    if body["scope_sha256"] != scope(config)?
        || body.as_object().is_none_or(|o| {
            o.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "scope_sha256"
                        | "model"
                        | "messages"
                        | "tools"
                        | "max_output_tokens"
                        | "thinking"
                        | "reasoning_effort"
                )
            })
        })
    {
        return Err(invalid());
    }
    let request = v2::InferenceRequest::deserialize(body).map_err(|_| invalid())?;
    if request.model != config.model
        || request.max_output_tokens != config.max_output_tokens
        || request.thinking != config.thinking
        || request.reasoning_effort != config.reasoning_effort
        || request.messages.is_empty()
        || (!config.vision_enabled
            && request
                .messages
                .iter()
                .flat_map(|m| &m.blocks)
                .any(|b| matches!(b, Block::Image { .. })))
    {
        return Err(invalid());
    }
    Ok(())
}

pub(crate) fn has_carrier(message: &Value) -> bool {
    message[FIELD]["contract"] == CONTRACT
}

/// On a route change only history through the last incompatible carrier is stale.
pub(crate) fn stale_prefix(messages: &[Value], config: &ProviderConfig) -> usize {
    messages
        .iter()
        .rposition(|m| m.get(FIELD).is_some() && validate_config(m, config).is_err())
        .map_or(0, |i| i + 1)
}

/// After an L2 rewrite, reset completed turns but keep the ordered assistant
/// blocks of the tool exchange that the model is still answering. The system
/// message is not counted. The inserted summary is always a boundary.
pub(crate) fn checkpoint_prefix(messages: &[Value], config: &ProviderConfig) -> usize {
    let full = messages.len() - 1;
    if config.provider_v2.is_none() {
        return full;
    }
    // A reminder can look like a user message between calls. Only a final
    // assistant reply (including the inserted summary) closes the exchange.
    let mut prefix = full;
    for (index, message) in messages.iter().enumerate().rev() {
        if message["role"] == "assistant" {
            if message.get("tool_calls").is_none() {
                break;
            }
            if has_carrier(message) {
                prefix = index - 1;
            }
        }
    }
    prefix
}

pub(crate) fn validate_config(
    message: &Value,
    config: &ProviderConfig,
) -> Result<(), ProviderError> {
    if config.provider_v2.is_none()
        || !has_carrier(message)
        || message[FIELD]["scope_sha256"] != scope(config)?
    {
        return Err(fail("unsupported", "continuation_configuration_changed"));
    }
    Ok(())
}

pub(crate) fn validate_metadata(message: &Value, metadata: &Value) -> Result<(), ProviderError> {
    if has_carrier(message) != (metadata["ordered_output"] == true)
        || metadata["provider_version"] != v2::VERSION
        || metadata["profile"] != "open_ai"
    {
        return Err(fail("protocol", "continuation_metadata_contract"));
    }
    Ok(())
}

pub(crate) fn validate_message(message: &Value) -> Result<(), ProviderError> {
    let invalid = || fail("protocol", "plugin_continuation_invalid");
    let carrier = &message[FIELD];
    for field in ["scope_sha256", "request_sha256"] {
        if !carrier[field]
            .as_str()
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(invalid());
        }
    }
    let blocks = carrier["blocks"].as_array().ok_or_else(invalid)?;
    let mut view = Collector::new(Profile::OpenAi);
    for value in blocks {
        let block = Block::deserialize(value).map_err(|_| invalid())?;
        apply(&mut view, &block)?;
    }
    view.done = true;
    view.finish = Some(
        if view.calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        }
        .into(),
    );
    let expected = view.complete()?.message;
    if message["role"] != "assistant"
        || message["content"] != expected["content"]
        || message.get("tool_calls") != expected.get("tool_calls")
        || message.get("reasoning_content") != expected.get("reasoning_content")
        || (message["content"]
            .as_str()
            .is_none_or(|s| s.trim().is_empty())
            && message.get("tool_calls").is_none())
    {
        return Err(invalid());
    }
    Ok(())
}

fn apply(view: &mut Collector, block: &Block) -> Result<(), ProviderError> {
    if view.finish.is_some() {
        return Err(fail("protocol", "choice_after_finish"));
    }
    match block {
        Block::Text { text } => view.content.get_or_insert_with(String::new).push_str(text),
        Block::Reasoning { text } => view
            .reasoning
            .get_or_insert_with(String::new)
            .push_str(text),
        Block::ToolCall {
            id,
            name,
            arguments,
        } => {
            if view.calls.len() >= super::MAX_TOOLS {
                return Err(fail("protocol", "too_many_tool_calls"));
            }
            view.calls.insert(
                view.calls.len() as u64,
                super::ToolDelta {
                    id: Some(id.clone()),
                    kind: Some("function".into()),
                    name: Some(name.clone()),
                    arguments: arguments.clone(),
                    arguments_seen: true,
                },
            );
        }
        Block::Continuation { .. } => (),
        _ => return Err(fail("protocol", "plugin_output_block")),
    }
    Ok(())
}

pub(super) struct Output {
    blocks: Vec<Block>,
    scope: Value,
    digest: String,
}

impl Output {
    pub(super) fn new(body: &Value) -> Result<Self, ProviderError> {
        Ok(Self {
            blocks: Vec::new(),
            scope: body["scope_sha256"].clone(),
            digest: digest(body)?,
        })
    }
    pub(super) fn event(
        &mut self,
        view: &mut Collector,
        event: v2::Event,
        deltas: Option<&Sender<Value>>,
    ) -> Result<(), ProviderError> {
        match event {
            v2::Event::Block { block } => {
                apply(view, &block)?;
                if !matches!(block, Block::Continuation { .. }) {
                    view.preview(deltas);
                }
                match (self.blocks.last_mut(), &block) {
                    (Some(Block::Text { text }), Block::Text { text: part })
                    | (Some(Block::Reasoning { text }), Block::Reasoning { text: part }) => {
                        text.push_str(part)
                    }
                    _ => self.blocks.push(block),
                }
                Ok(())
            }
            v2::Event::Usage { usage } => view.apply_usage(usage),
            v2::Event::Finish { reason } => view.apply_finish(&reason),
            v2::Event::SessionExpired => Err(fail("unsupported", "plugin_session_expired")),
            v2::Event::Error { kind } => Err(classify_stream_error(kind, "provider_error_event")),
            v2::Event::Progress => Ok(()),
        }
    }

    pub(super) fn bind(self, completion: &mut Completion) -> Result<(), ProviderError> {
        if completion.message["content"]
            .as_str()
            .is_none_or(|s| s.trim().is_empty())
            && completion.message.get("tool_calls").is_none()
        {
            return Err(fail("incomplete", "continuation_missing_visible_output")
                .with_attached_partial(json!({
                    "usage": completion.usage,
                    "finish_reason": completion.finish_reason,
                    "audit_only": true,
                })));
        }
        // Ordinary text followed by calls already round-trips through the PA
        // message. Protect only opaque data or interleaving lost in that view.
        let mut seen_call = false;
        let needs_carrier = self.blocks.iter().any(|block| match block {
            Block::ToolCall { .. } => {
                seen_call = true;
                false
            }
            Block::Text { .. } => seen_call,
            Block::Continuation { .. } | Block::Reasoning { .. } => true,
            _ => false,
        });
        if needs_carrier {
            completion.metadata["ordered_output"] = true.into();
            completion.message[FIELD] = json!({"contract":CONTRACT,"scope_sha256":self.scope,"request_sha256":self.digest,"blocks":self.blocks});
        }
        completion.metadata["provider_version"] = json!(v2::VERSION);
        Ok(())
    }
}
