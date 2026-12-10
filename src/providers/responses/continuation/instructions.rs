//! Only the adapter may append a replacement for the composed instructions.
//! Keep the first request's header and all previous input positions unchanged.
use super::*;

pub(super) const CONTRACT: &str = "open_ai_responses/reasoning-v4";
pub(super) fn has_anchor(contract: Option<&str>) -> bool {
    matches!(contract, Some(CONTRACT | dynamic_tools::CONTRACT))
        || configuration_updates::has_anchor(contract)
}

const MAX_INSTRUCTIONS_BYTES: usize = 1024 * 1024;
pub(super) const MAX_ITEM_BYTES: usize = 8 * 1024 * 1024;
const PREFIX: &str = "[Harness instructions update v1]\nThe following is the complete current developer instruction set. It replaces the original request instructions and all earlier Harness instruction updates from this boundary onward. Follow this set; earlier copies remain only as historical context. This update does not change tool permissions or execution approvals.\n\n";

fn bounded(text: &str) -> Result<&str, ProviderError> {
    if text.len() > MAX_INSTRUCTIONS_BYTES {
        return Err(fail("unsupported", "continuation_instructions_limit"));
    }
    Ok(text)
}

pub(super) fn content(item: &Value) -> Result<&str, ProviderError> {
    let item = object(item)?;
    keys(item, &["type", "role", "content"])?;
    let parts = item
        .get("content")
        .and_then(Value::as_array)
        .filter(|parts| parts.len() == 1)
        .ok_or_else(|| fail("protocol", "continuation_instruction_item"))?;
    let part = object(&parts[0])?;
    keys(part, &["type", "text"])?;
    if item.get("type").and_then(Value::as_str) != Some("message")
        || item.get("role").and_then(Value::as_str) != Some("developer")
        || part.get("type").and_then(Value::as_str) != Some("input_text")
    {
        return Err(fail("protocol", "continuation_instruction_item"));
    }
    bounded(
        part.get("text")
            .and_then(Value::as_str)
            .and_then(|text| text.strip_prefix(PREFIX))
            .ok_or_else(|| fail("protocol", "continuation_instruction_item"))?,
    )
}

pub(super) fn validate_carrier(carrier: &Map<String, Value>) -> Result<(), ProviderError> {
    bounded(
        carrier
            .get("request_instructions")
            .and_then(Value::as_str)
            .ok_or_else(|| fail("protocol", "continuation_instructions_missing"))?,
    )?;
    if carrier.contains_key("instruction_update") {
        let (index, item) = injected_input(carrier, "instruction_update", MAX_ITEM_BYTES)?;
        content(item)?;
        if carrier["input_count"].as_u64() != Some(index as u64 + 1) {
            return Err(fail("protocol", "continuation_instruction_position"));
        }
    }
    Ok(())
}

pub(super) fn base(
    messages: &[Value],
    config: &ProviderConfig,
    current: &str,
) -> Result<String, ProviderError> {
    bounded(current)?;
    for message in messages {
        if message["role"] == "assistant" && has_anchor(message[FIELD]["contract"].as_str()) {
            validate_config(message, config)?;
            return Ok(message[FIELD]["request_instructions"]
                .as_str()
                .unwrap()
                .to_owned());
        }
    }
    // Before the first v4 response, old digests still decide compatibility.
    // A changed legacy prefix cannot be recovered from a digest alone.
    Ok(current.to_owned())
}

fn effective<'a>(base: &'a str, input: &'a [Value]) -> Result<&'a str, ProviderError> {
    input
        .iter()
        .rev()
        .find(|item| item["type"] == "message" && item["role"] == "developer")
        .map_or(Ok(base), content)
}

pub(super) fn append(
    base: &str,
    current: &str,
    input: &mut Vec<Value>,
) -> Result<(), ProviderError> {
    bounded(base)?;
    bounded(current)?;
    if effective(base, input)? != current {
        input.push(json!({"type":"message","role":"developer","content":[{
            "type":"input_text","text":format!("{PREFIX}{current}")
        }]}));
    }
    Ok(())
}

fn selection(body: &Value) -> Result<Option<Value>, ProviderError> {
    let input = body["input"]
        .as_array()
        .ok_or_else(|| fail("protocol", "continuation_binding"))?;
    let Some(item) = input
        .last()
        .filter(|item| item["type"] == "message" && item["role"] == "developer")
    else {
        return Ok(None);
    };
    content(item)?;
    Ok(Some(json!({"index":input.len()-1,"item":item})))
}

pub(super) fn initialize(carrier: &mut Value, body: &Value) -> Result<(), ProviderError> {
    let base = bounded(
        body["instructions"]
            .as_str()
            .ok_or_else(|| fail("protocol", "continuation_instructions_missing"))?,
    )?;
    carrier["contract"] = json!(CONTRACT);
    carrier["request_instructions"] = json!(base);
    if let Some(selected) = selection(body)? {
        carrier["instruction_update"] = selected;
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn validate_source(
    message: &Value,
    body: &Value,
    current: &str,
) -> Result<(), ProviderError> {
    validate_message(message)?;
    let carrier = &message[FIELD];
    if !has_anchor(carrier["contract"].as_str()) {
        if body["input"]
            .as_array()
            .is_some_and(|input| input.iter().any(|item| item["role"] == "developer"))
        {
            return Err(fail("protocol", "continuation_instruction_source"));
        }
        return Ok(());
    }
    validate_request(message, body)?;
    let base = body["instructions"]
        .as_str()
        .ok_or_else(|| fail("protocol", "continuation_instructions_missing"))?;
    let input = body["input"].as_array().unwrap();
    if carrier["request_instructions"] != base
        || carrier.get("instruction_update") != selection(body)?.as_ref()
        || effective(base, input)? != current
    {
        return Err(fail("protocol", "continuation_instruction_source"));
    }
    Ok(())
}
