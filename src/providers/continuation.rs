//! Shared durable boundary; each protocol owns its carrier and wire validation.
use super::chat::{Profile, ProviderConfig, ProviderError, fail};
use super::{anthropic, responses};
use serde_json::Value;

pub(crate) const FIELD: &str = "provider_continuation";

pub(crate) fn enabled(config: &ProviderConfig) -> bool {
    responses::continuation::enabled(config) || anthropic::continuation::enabled(config)
}

fn is_anthropic(message: &Value) -> bool {
    anthropic::continuation::has_carrier(message)
}

pub(crate) fn validate_message(message: &Value) -> Result<(), ProviderError> {
    if is_anthropic(message) {
        anthropic::continuation::validate_message(message)
    } else {
        responses::continuation::validate_message(message)
    }
}

/// A future configuration must preserve the carrier actually stored in the
/// reply; an ordinary non-carrier reply has no protected configuration.
pub(crate) fn validate_config(
    message: &Value,
    config: &ProviderConfig,
) -> Result<(), ProviderError> {
    if message.get(FIELD).is_none() {
        return Ok(());
    }
    if is_anthropic(message) {
        anthropic::continuation::validate_config(message, config)
    } else {
        responses::continuation::validate_config(message, config)
    }
}

/// Presence alone triggers verification; even null is an invalid warning.
fn has_responses_compat_warning(metadata: &Value) -> bool {
    metadata
        .get(responses::continuation::COMPAT_WARNING_FIELD)
        .is_some()
}

fn has_anthropic_compat_warning(metadata: &Value) -> bool {
    metadata
        .get(anthropic::continuation::COMPAT_WARNING_FIELD)
        .is_some()
}

pub(crate) fn has_compat_warning(metadata: &Value) -> bool {
    has_responses_compat_warning(metadata) || has_anthropic_compat_warning(metadata)
}

pub(crate) fn needs_anthropic_compat_validation(message: &Value, metadata: &Value) -> bool {
    anthropic::continuation::needs_compat_validation(message, metadata)
}

/// Validate metadata against a message already accepted by `validate_message`.
pub(crate) fn validate_metadata(message: &Value, metadata: &Value) -> Result<(), ProviderError> {
    if is_anthropic(message) {
        if has_responses_compat_warning(metadata) {
            return Err(fail("protocol", "continuation_metadata_compat_warning"));
        }
        return anthropic::continuation::validate_metadata(message, metadata);
    }
    if has_anthropic_compat_warning(metadata) {
        return Err(fail("protocol", "continuation_metadata_compat_warning"));
    }
    responses::continuation::validate_metadata(message, metadata)?;
    // A claimed Anthropic version may require its carrier, but cannot select
    // or bypass the advisory check for the message actually stored.
    if metadata["profile"] == "anthropic_messages" {
        anthropic::continuation::validate_metadata(message, metadata)?;
    }
    Ok(())
}

pub(crate) fn validate_response(
    message: &Value,
    config: &ProviderConfig,
    digest: &str,
) -> Result<(), ProviderError> {
    if config.profile == Profile::AnthropicMessages {
        if !enabled(config) && message.get(FIELD).is_none() {
            return Ok(());
        }
        anthropic::continuation::validate_response(message, config, digest)
    } else {
        responses::continuation::validate_response(message, config, digest)
    }
}

#[cfg(test)]
pub(crate) fn bind_progress(
    message: &mut Value,
    config: &ProviderConfig,
    body: &Value,
    selected: &Value,
) -> Result<(), ProviderError> {
    if anthropic::continuation::enabled(config) {
        anthropic::continuation::bind_input(message, config, body, selected, "progress")
    } else {
        responses::continuation::bind_progress(message, config, body, selected)
    }
}

pub(crate) fn bind_failure_reminder(
    message: &mut Value,
    config: &ProviderConfig,
    body: &Value,
    selected: &Value,
) -> Result<(), ProviderError> {
    if anthropic::continuation::enabled(config) {
        anthropic::continuation::bind_input(message, config, body, selected, "failure_reminder")
    } else {
        responses::continuation::bind_failure_reminder(message, config, body, selected)
    }
}

pub(crate) fn validate_input_count(message: &Value, body: &Value) -> Result<(), ProviderError> {
    let (count, items) = if is_anthropic(message) {
        ("message_count", "messages")
    } else {
        ("input_count", "input")
    };
    if message[FIELD][count].as_u64() != body[items].as_array().map(|items| items.len() as u64) {
        return Err(fail("protocol", "continuation_input_count"));
    }
    Ok(())
}

pub(crate) fn validate_tools_source(
    message: &Value,
    body: &Value,
    tools: &[Value],
) -> Result<(), ProviderError> {
    if is_anthropic(message) {
        validate_message(message)?;
        let tools = anthropic::messages_tools(tools)?;
        let expected = (!tools.is_empty()).then_some(Value::Array(tools));
        if body.get("tools") != expected.as_ref() {
            return Err(fail("protocol", "continuation_tools_source"));
        }
        Ok(())
    } else {
        responses::continuation::validate_tools_source(message, body, tools)
    }
}

pub(crate) fn validate_configuration_source(
    message: &Value,
    config: &ProviderConfig,
    body: &Value,
) -> Result<(), ProviderError> {
    if is_anthropic(message) {
        anthropic::continuation::validate_source(message, config, body)
    } else {
        responses::continuation::validate_configuration_source(message, config, body)
    }
}

pub(crate) fn validate_instruction_source(
    message: &Value,
    body: &Value,
    current: &str,
) -> Result<(), ProviderError> {
    if is_anthropic(message) {
        validate_message(message)?;
        if body["system"] != current {
            return Err(fail("protocol", "continuation_instruction_source"));
        }
        Ok(())
    } else {
        responses::continuation::validate_instruction_source(message, body, current)
    }
}

pub(crate) fn validate_progress_source(
    message: &Value,
    body: &Value,
    selected: Option<&Value>,
) -> Result<(), ProviderError> {
    if is_anthropic(message) {
        anthropic::continuation::validate_input_source(message, body, selected, "progress")
    } else {
        responses::continuation::validate_progress_source(message, body, selected)
    }
}

pub(crate) fn validate_failure_reminder_source(
    message: &Value,
    body: &Value,
    selected: Option<&Value>,
) -> Result<(), ProviderError> {
    if is_anthropic(message) {
        anthropic::continuation::validate_input_source(message, body, selected, "failure_reminder")
    } else {
        responses::continuation::validate_failure_reminder_source(message, body, selected)
    }
}
