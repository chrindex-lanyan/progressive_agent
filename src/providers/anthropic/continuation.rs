//! Signed Messages content and fixed reminder insertions. No opaque field is
//! exposed through previews or error diagnostics.
use super::*;
use sha2::{Digest, Sha256};

pub(crate) const CONTRACT: &str = "anthropic_messages/thinking-v1";
const COMPAT_CONTRACT: &str = "anthropic_messages/thinking-v2";
pub(crate) const COMPAT_WARNING_FIELD: &str = "anthropic_thinking_compat";
pub(crate) const FIELD: &str = "provider_continuation";
const MAX_BLOCKS: usize = 1024;
const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Contract {
    Strict,
    AllowEmptySignature,
}

impl Contract {
    pub(super) fn for_config(config: &ProviderConfig) -> Option<Self> {
        if config.profile != Profile::AnthropicMessages || config.anthropic_thinking.is_none() {
            return None;
        }
        Some(if config.anthropic_allow_empty_signature {
            Self::AllowEmptySignature
        } else {
            Self::Strict
        })
    }

    fn from_carrier(carrier: &Value) -> Option<Self> {
        match carrier["contract"].as_str()? {
            CONTRACT => Some(Self::Strict),
            COMPAT_CONTRACT => Some(Self::AllowEmptySignature),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Strict => CONTRACT,
            Self::AllowEmptySignature => COMPAT_CONTRACT,
        }
    }

    pub(super) fn profile_version(self) -> u64 {
        match self {
            Self::Strict => 2,
            Self::AllowEmptySignature => 3,
        }
    }

    pub(super) fn allows_empty_signature(self) -> bool {
        self == Self::AllowEmptySignature
    }
}

pub(crate) fn enabled(config: &ProviderConfig) -> bool {
    Contract::for_config(config).is_some()
}

pub(crate) fn has_carrier(message: &Value) -> bool {
    Contract::from_carrier(&message[FIELD]).is_some()
}

/// Select cases where the observer must read the reply even without an advisory.
pub(crate) fn needs_compat_validation(message: &Value, metadata: &Value) -> bool {
    Contract::from_carrier(&message[FIELD]) == Some(Contract::AllowEmptySignature)
        || (metadata["profile"] == "anthropic_messages"
            && metadata["profile_version"].as_u64()
                == Some(Contract::AllowEmptySignature.profile_version()))
}

fn digest(value: &Value) -> Result<String, ProviderError> {
    Ok(format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(value).map_err(|_| fail("protocol", "continuation_encoding"))?
        )
    ))
}

fn endpoint(config: &ProviderConfig) -> Result<String, ProviderError> {
    Ok(format!(
        "{:x}",
        Sha256::digest(config.endpoint()?.as_str().as_bytes())
    ))
}

fn keys(value: &Map<String, Value>, allowed: &[&str]) -> Result<(), ProviderError> {
    only_keys(value, allowed, "continuation_unknown_field")
}

fn identity(value: &Value) -> Result<&str, ProviderError> {
    value
        .as_str()
        .filter(|text| !text.is_empty() && text.len() <= 256 && !text.chars().any(char::is_control))
        .ok_or_else(|| fail("protocol", "continuation_identity"))
}

pub(super) fn validate_block(value: &Value, contract: Contract) -> Result<(), ProviderError> {
    let block = object(value)?;
    match block.get("type").and_then(Value::as_str) {
        Some("thinking") => {
            keys(block, &["type", "thinking", "signature"])?;
            if !block.get("thinking").is_some_and(Value::is_string)
                || block
                    .get("signature")
                    .and_then(Value::as_str)
                    .is_none_or(|signature| {
                        signature.is_empty() && !contract.allows_empty_signature()
                    })
            {
                return Err(fail("protocol", "continuation_thinking_signature"));
            }
        }
        Some("redacted_thinking") => {
            keys(block, &["type", "data"])?;
            if block
                .get("data")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                return Err(fail("protocol", "continuation_redacted_thinking"));
            }
        }
        Some("text") => {
            keys(block, &["type", "text"])?;
            if !block.get("text").is_some_and(Value::is_string) {
                return Err(fail("protocol", "continuation_text"));
            }
        }
        Some("tool_use") => {
            keys(block, &["type", "id", "name", "input"])?;
            identity(&value["id"])?;
            if !function_name(identity(&value["name"])?) || !value["input"].is_object() {
                return Err(fail("protocol", "continuation_tool_use"));
            }
        }
        _ => return Err(fail("unsupported", "continuation_content_type")),
    }
    Ok(())
}

pub(super) fn normalized(content: &[Value], contract: Contract) -> Result<Value, ProviderError> {
    if content.is_empty()
        || content.len() > MAX_BLOCKS
        || serde_json::to_vec(content)
            .map_err(|_| fail("protocol", "continuation_encoding"))?
            .len()
            > MAX_BYTES
    {
        return Err(fail("protocol", "continuation_limit"));
    }
    let mut text = String::new();
    let mut calls = Vec::new();
    let mut ids = HashSet::new();
    for block in content {
        validate_block(block, contract)?;
        match block["type"].as_str().unwrap() {
            "text" => text.push_str(block["text"].as_str().unwrap()),
            "tool_use" => {
                if !ids.insert(block["id"].as_str().unwrap()) {
                    return Err(fail("protocol", "continuation_duplicate_tool"));
                }
                calls.push(json!({"id":block["id"],"type":"function","function":{
                    "name":block["name"],"arguments":block["input"].to_string()}}));
            }
            _ => {}
        }
    }
    if text.is_empty() && calls.is_empty() {
        return Err(fail("protocol", "continuation_missing_visible_output"));
    }
    let mut result =
        json!({"role":"assistant","content":if text.is_empty(){Value::Null}else{json!(text)}});
    if !calls.is_empty() {
        result["tool_calls"] = json!(calls);
    }
    Ok(result)
}

fn insertion<'a>(
    carrier: &'a Map<String, Value>,
    field: &str,
) -> Result<(usize, usize, &'a Value), ProviderError> {
    let selected = object(&carrier[field])?;
    keys(selected, &["message_index", "block_index", "item"])?;
    let index = |key| {
        selected
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| fail("protocol", "continuation_input_position"))
    };
    let message = index("message_index")?;
    let block = index("block_index")?;
    if message.checked_add(1).map(|n| n as u64) != carrier["message_count"].as_u64()
        || block >= MAX_CONTENT_BLOCKS
    {
        return Err(fail("protocol", "continuation_input_position"));
    }
    let item = selected
        .get("item")
        .ok_or_else(|| fail("protocol", "continuation_input_missing"))?;
    validate_block(item, Contract::Strict)?;
    let limit = if field == "progress" {
        128 * 1024
    } else {
        8 * 1024
    };
    if item["type"] != "text"
        || item["text"].as_str().is_none_or(str::is_empty)
        || serde_json::to_vec(item)
            .map_err(|_| fail("protocol", "continuation_encoding"))?
            .len()
            > limit
    {
        return Err(fail("protocol", "continuation_input_source"));
    }
    Ok((message, block, item))
}

pub(crate) fn validate_message(message: &Value) -> Result<(), ProviderError> {
    let Some(value) = message.get(FIELD) else {
        return Ok(());
    };
    let carrier = object(value)?;
    keys(
        carrier,
        &[
            "contract",
            "endpoint_sha256",
            "model",
            "thinking",
            "reasoning_effort",
            "request_sha256",
            "message_count",
            "content",
            "progress",
            "failure_reminder",
        ],
    )?;
    let contract = Contract::from_carrier(value)
        .ok_or_else(|| fail("unsupported", "continuation_contract"))?;
    if carrier
        .get("message_count")
        .and_then(Value::as_u64)
        .is_none_or(|n| n == 0 || n > MAX_MESSAGES as u64)
    {
        return Err(fail("unsupported", "continuation_contract"));
    }
    identity(&carrier["model"])?;
    let thinking: super::super::chat::AnthropicThinking = serde_json::from_value(
        carrier
            .get("thinking")
            .cloned()
            .ok_or_else(|| fail("protocol", "continuation_configuration_missing"))?,
    )
    .map_err(|_| fail("protocol", "continuation_configuration"))?;
    thinking.validate(u32::MAX)?;
    if !carrier.contains_key("reasoning_effort")
        || !(carrier["reasoning_effort"].is_null()
            || matches!(
                carrier["reasoning_effort"].as_str(),
                Some("low" | "medium" | "high" | "xhigh" | "max")
            ))
    {
        return Err(fail("protocol", "continuation_configuration"));
    }
    for field in ["endpoint_sha256", "request_sha256"] {
        if carrier.get(field).and_then(Value::as_str).is_none_or(|s| {
            s.len() != 64
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }) {
            return Err(fail("protocol", "continuation_binding"));
        }
    }
    let mut positions = HashSet::new();
    for field in ["progress", "failure_reminder"] {
        if carrier.contains_key(field) {
            let (message, block, _) = insertion(carrier, field)?;
            if !positions.insert((message, block)) {
                return Err(fail("protocol", "continuation_input_position"));
            }
        }
    }
    let expected = normalized(
        carrier
            .get("content")
            .and_then(Value::as_array)
            .ok_or_else(|| fail("protocol", "continuation_content"))?,
        contract,
    )?;
    let mut actual = message.clone();
    actual
        .as_object_mut()
        .ok_or_else(|| fail("protocol", "continuation_message"))?
        .remove(FIELD);
    if actual != expected {
        return Err(fail("protocol", "continuation_message_mismatch"));
    }
    Ok(())
}

/// A carrier binds what the signed history actually depends on: the thinking
/// mode, the wire model, the canonical endpoint and the compatibility contract.
/// The reasoning effort is not bound: it travels as `output_config.effort` on
/// each request, Anthropic prefix validation compares only `system`, `tools`
/// and `messages`, and a changed effort only invalidates cache breakpoints.
/// Moving the effort therefore keeps the history replayable, while a changed
/// thinking mode (adaptive/enabled/budget) still requires a new session.
pub(crate) fn validate_config(
    message: &Value,
    config: &ProviderConfig,
) -> Result<(), ProviderError> {
    validate_message(message)?;
    let expected = Contract::for_config(config)
        .ok_or_else(|| fail("unsupported", "continuation_configuration_changed"))?;
    if Contract::from_carrier(&message[FIELD]) != Some(expected)
        || message[FIELD]["model"] != config.model
        || message[FIELD]["endpoint_sha256"] != endpoint(config)?
        || message[FIELD]["thinking"] != json!(config.anthropic_thinking)
    {
        return Err(fail("unsupported", "continuation_configuration_changed"));
    }
    Ok(())
}

/// The frozen request digest covers the whole body, including the per-request
/// `output_config.effort`. Replay therefore compares the body at the effort
/// recorded in the carrier: a level change that only moved the effort still
/// matches the stored prefix, while any other wire difference does not.
fn recorded_digest(carrier: &Value, body: &Value) -> Result<String, ProviderError> {
    let mut normalized = body.clone();
    let Some(object) = normalized.as_object_mut() else {
        return digest(body);
    };
    match carrier["reasoning_effort"].as_str() {
        Some(effort) => {
            object.insert("output_config".into(), json!({"effort":effort}));
        }
        None => {
            object.remove("output_config");
        }
    }
    digest(&normalized)
}

fn validate_request(message: &Value, body: &Value) -> Result<(), ProviderError> {
    if message[FIELD]["request_sha256"] != recorded_digest(&message[FIELD], body)?
        || message[FIELD]["message_count"].as_u64()
            != body["messages"].as_array().map(|items| items.len() as u64)
    {
        return Err(fail("unsupported", "continuation_prefix_changed"));
    }
    Ok(())
}

pub(crate) fn validate_response(
    message: &Value,
    config: &ProviderConfig,
    request_sha256: &str,
) -> Result<(), ProviderError> {
    validate_config(message, config)?;
    if message[FIELD]["request_sha256"] != request_sha256 {
        return Err(fail("protocol", "continuation_request_mismatch"));
    }
    Ok(())
}

/// Only a validated, completed carrier may contribute this static advisory.
pub(super) fn compat_warning(message: &Value) -> Option<&'static str> {
    let carrier = message.get(FIELD)?;
    (Contract::from_carrier(carrier) == Some(Contract::AllowEmptySignature)
        && carrier["content"]
            .as_array()?
            .iter()
            .any(|block| block["type"] == "thinking" && block["signature"].as_str() == Some("")))
    .then_some("missing_signature")
}

pub(crate) fn validate_metadata(message: &Value, metadata: &Value) -> Result<(), ProviderError> {
    match (compat_warning(message), metadata.get(COMPAT_WARNING_FIELD)) {
        (None, None) => {}
        (Some(expected), Some(actual)) if actual.as_str() == Some(expected) => {}
        _ => return Err(fail("protocol", "continuation_metadata_compat_warning")),
    }
    let required = (metadata["profile"] == "anthropic_messages"
        && metadata["profile_version"]
            .as_u64()
            .is_some_and(|version| version >= 2))
        || message.get(FIELD).is_some();
    if required
        && !Contract::from_carrier(&message[FIELD]).is_some_and(|contract| {
            metadata["profile"] == "anthropic_messages"
                && metadata["profile_version"].as_u64() == Some(contract.profile_version())
        })
    {
        return Err(fail("protocol", "continuation_metadata_contract"));
    }
    Ok(())
}

pub(super) fn carrier(
    contract: Contract,
    config: &ProviderConfig,
    body: &Value,
) -> Result<Value, ProviderError> {
    Ok(
        json!({"contract":contract.name(),"model":config.model,"endpoint_sha256":endpoint(config)?,
        "thinking":config.anthropic_thinking,"reasoning_effort":config.reasoning_effort,
        "request_sha256":digest(body)?,"message_count":body["messages"].as_array()
            .ok_or_else(||fail("protocol","continuation_binding"))?.len()}),
    )
}

pub(crate) fn finish(mut carrier: Value, content: Vec<Value>) -> Result<Value, ProviderError> {
    let contract = Contract::from_carrier(&carrier)
        .ok_or_else(|| fail("unsupported", "continuation_contract"))?;
    let mut message = normalized(&content, contract)?;
    carrier["content"] = json!(content);
    message[FIELD] = carrier;
    validate_message(&message)?;
    Ok(message)
}

pub(super) fn project(
    message: &Value,
    config: &ProviderConfig,
    body: &mut Value,
) -> Result<Vec<Value>, ProviderError> {
    validate_config(message, config)?;
    let carrier = message[FIELD].as_object().unwrap();
    let mut positions = Vec::new();
    for field in ["progress", "failure_reminder"] {
        if carrier.contains_key(field) {
            positions.push(insertion(carrier, field)?);
        }
    }
    positions.sort_by_key(|(message, block, _)| (*message, *block));
    if message[FIELD]["request_sha256"] != recorded_digest(&message[FIELD], body)? {
        let messages = body["messages"]
            .as_array_mut()
            .ok_or_else(|| fail("protocol", "continuation_binding"))?;
        for (message, block, item) in &positions {
            if *message == messages.len() {
                messages.push(json!({"role":"user","content":[]}));
            }
            let target = messages
                .get_mut(*message)
                .ok_or_else(|| fail("protocol", "continuation_input_position"))?;
            if target["role"] != "user" {
                return Err(fail("protocol", "continuation_input_position"));
            }
            let content = target["content"]
                .as_array_mut()
                .ok_or_else(|| fail("protocol", "continuation_input_position"))?;
            if *block > content.len() {
                return Err(fail("protocol", "continuation_input_position"));
            }
            content.insert(*block, (*item).clone());
        }
    }
    for (message, block, item) in positions {
        if body["messages"][message]["role"] != "user"
            || body["messages"][message]["content"].get(block) != Some(item)
        {
            return Err(fail("protocol", "continuation_input_position"));
        }
    }
    validate_request(message, body)?;
    super::validate_body(config, body)?;
    Ok(carrier["content"].as_array().unwrap().clone())
}

#[cfg(test)]
fn selected_block(selected: &Value) -> Result<Value, ProviderError> {
    keys(object(selected)?, &["role", "content"])?;
    if selected["role"] != "user" || selected["content"].as_str().is_none_or(str::is_empty) {
        return Err(fail("protocol", "continuation_input_source"));
    }
    Ok(json!({"type":"text","text":selected["content"]}))
}

#[cfg(test)]
pub(crate) fn bind_input(
    message: &mut Value,
    config: &ProviderConfig,
    body: &Value,
    selected: &Value,
    field: &str,
) -> Result<(), ProviderError> {
    validate_config(message, config)?;
    validate_request(message, body)?;
    if !matches!(field, "progress" | "failure_reminder") || message[FIELD].get(field).is_some() {
        return Err(fail("protocol", "continuation_input_already_bound"));
    }
    let item = selected_block(selected)?;
    let messages = body["messages"]
        .as_array()
        .ok_or_else(|| fail("protocol", "continuation_binding"))?;
    let mut found = Vec::new();
    for (message, turn) in messages
        .iter()
        .enumerate()
        .filter(|(_, turn)| turn["role"] == "user")
    {
        for (block, value) in turn["content"]
            .as_array()
            .ok_or_else(|| fail("protocol", "continuation_binding"))?
            .iter()
            .enumerate()
        {
            if value == &item {
                found.push((message, block));
            }
        }
    }
    if found.len() != 1 {
        return Err(fail("protocol", "continuation_input_position"));
    }
    let mut bound = message.clone();
    bound[FIELD][field] = json!({"message_index":found[0].0,"block_index":found[0].1,"item":item});
    validate_message(&bound)?;
    *message = bound;
    Ok(())
}

#[cfg(test)]
pub(crate) fn validate_input_source(
    message: &Value,
    body: &Value,
    selected: Option<&Value>,
    field: &str,
) -> Result<(), ProviderError> {
    validate_message(message)?;
    match (message[FIELD].get(field), selected) {
        (None, None) => Ok(()),
        (Some(_), Some(selected)) => {
            validate_request(message, body)?;
            let (m, b, item) = insertion(message[FIELD].as_object().unwrap(), field)?;
            if *item != selected_block(selected)?
                || body["messages"][m]["role"] != "user"
                || body["messages"][m]["content"].get(b) != Some(item)
            {
                return Err(fail("protocol", "continuation_input_source"));
            }
            Ok(())
        }
        _ => Err(fail("protocol", "continuation_input_source")),
    }
}

#[cfg(test)]
pub(crate) fn validate_source(
    message: &Value,
    config: &ProviderConfig,
    body: &Value,
) -> Result<(), ProviderError> {
    validate_config(message, config)?;
    validate_request(message, body)?;
    super::validate_body(config, body)
}

#[cfg(test)]
#[path = "../../../tests/unit/providers/anthropic_continuation.rs"]
mod tests;

#[cfg(test)]
pub(crate) fn carrier_for_test(config: &ProviderConfig, body: &Value) -> Value {
    carrier(Contract::for_config(config).unwrap(), config, body).unwrap()
}
