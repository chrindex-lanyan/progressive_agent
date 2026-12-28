//! Shared durable boundary; each protocol owns its carrier and wire validation.
use super::chat::{Profile, ProviderConfig, ProviderError, fail};
use super::{anthropic, chat::semantic_v2, responses};
use pa_deepseek_projection::REASONING_FIELD;
use serde_json::Value;

pub(crate) const FIELD: &str = "provider_continuation";

pub(crate) fn enabled(config: &ProviderConfig) -> bool {
    config.provider_v2.is_some()
        || responses::continuation::enabled(config)
        || anthropic::continuation::enabled(config)
}

/// Errors caused purely by a changed model, thinking level, toolset or system
/// prefix relative to an earlier provider continuation carrier. Dropping stale
/// carriers and projecting canonical messages recovers cleanly without forcing
/// the user to start a new session.
pub(crate) fn is_resettable_error(error: &ProviderError) -> bool {
    error.code().starts_with("continuation_")
        || matches!(
            error.code(),
            "incompatible_history_missing_reasoning" | "incompatible_history_reasoning_content"
        )
}

/// Deterministically strip stale provider continuation carriers (and adapt
/// DeepSeek `reasoning_content`) so canonical message history can be projected
/// cleanly after a mid-session model, thinking, team or blackboard change.
pub(crate) fn strip_carriers(messages: &mut [Value], config: &ProviderConfig) {
    let deepseek = config.deepseek_projection();
    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        if object.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        object.remove(FIELD);
        if let Some(projection) = &deepseek {
            projection.reset_assistant(object);
        } else {
            object.remove(REASONING_FIELD);
        }
    }
}

/// Plan against the same canonical history the target adapter will send.
/// A stale native signature must not protect unrelated history on a v2 route.
pub(crate) fn strip_stale_history(messages: &mut [Value], config: &ProviderConfig) -> bool {
    let end = if config.provider_v2.is_some() {
        semantic_v2::stale_prefix(messages, config)
    } else if !enabled(config) && messages.iter().any(|m| m.get(FIELD).is_some()) {
        messages.len()
    } else {
        return false;
    };
    strip_carriers(&mut messages[..end], config);
    end > 0
}

/// A member waking with persisted text may lack the reasoning carried by
/// normal assistant turns. Keep the selected mode whenever it can replay.
pub(crate) fn plain_history_fallback(
    config: &ProviderConfig,
    messages: &[Value],
    has_tools: bool,
) -> Option<ProviderConfig> {
    let deepseek = config.deepseek_projection();
    if !responses::continuation::enabled(config)
        && !deepseek
            .as_ref()
            .is_some_and(|p| p.requires_reasoning(has_tools))
    {
        return None;
    }
    if !messages.iter().any(|message| {
        message["role"] == "assistant"
            && message.get(FIELD).is_none()
            && !message.get(REASONING_FIELD).is_some_and(Value::is_string)
    }) {
        return None;
    }
    let mut fallback = config.clone();
    fallback.reasoning_effort = None;
    if deepseek.is_some() {
        // Omitting the switch can re-enable thinking by default.
        fallback.thinking = Some(false);
    } else {
        fallback.responses_dynamic_tools = false;
        fallback.responses_configuration_updates = false;
    }
    Some(fallback)
}

fn is_anthropic(message: &Value) -> bool {
    anthropic::continuation::has_carrier(message)
}

pub(crate) fn validate_message(message: &Value) -> Result<(), ProviderError> {
    if semantic_v2::has_carrier(message) {
        return semantic_v2::validate_message(message);
    }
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
    if semantic_v2::has_carrier(message) || config.provider_v2.is_some() {
        return semantic_v2::validate_config(message, config);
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
    if semantic_v2::has_carrier(message) || metadata["provider_version"] == 2 {
        return semantic_v2::validate_metadata(message, metadata);
    }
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
    if config.provider_v2.is_some() && message.get(FIELD).is_none() {
        return Ok(());
    }
    if config.provider_v2.is_some() || semantic_v2::has_carrier(message) {
        semantic_v2::validate_config(message, config)?;
        if message[FIELD]["request_sha256"] != digest {
            return Err(fail("protocol", "continuation_request_mismatch"));
        }
        return Ok(());
    }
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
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

#[cfg(test)]
mod reset_tests {
    use super::*;
    use crate::providers::chat::{self, AnthropicThinking, Profile, ProviderConfig};
    use serde_json::json;

    fn anthropic_thinking_config(model: &str) -> ProviderConfig {
        ProviderConfig {
            profile: Profile::AnthropicMessages,
            base_url: "https://api.anthropic.com".into(),
            model: model.into(),
            api_key_env: "PA_TEST_KEY".into(),
            provider_v2: None,
            max_output_tokens: 4096,
            max_output_tokens_declared: true,
            thinking: None,
            reasoning_effort: None,
            anthropic_thinking: Some(AnthropicThinking::Adaptive {}),
            anthropic_allow_empty_signature: false,
            responses_dynamic_tools: false,
            responses_configuration_updates: false,
            responses_unencrypted_reasoning_replay: false,
            vision_enabled: false,
            connect_timeout_ms: 5000,
            idle_timeout_ms: 5000,
            total_timeout_ms: 30000,
        }
    }

    fn responses_reasoning_config(model: &str) -> ProviderConfig {
        ProviderConfig {
            profile: Profile::OpenAiResponses,
            base_url: "https://api.openai.com/v1".into(),
            model: model.into(),
            api_key_env: "PA_TEST_KEY".into(),
            provider_v2: None,
            max_output_tokens: 4096,
            max_output_tokens_declared: true,
            thinking: None,
            reasoning_effort: Some("high".into()),
            anthropic_thinking: None,
            anthropic_allow_empty_signature: false,
            responses_dynamic_tools: false,
            responses_configuration_updates: false,
            responses_unencrypted_reasoning_replay: false,
            vision_enabled: false,
            connect_timeout_ms: 5000,
            idle_timeout_ms: 5000,
            total_timeout_ms: 30000,
        }
    }

    #[test]
    fn deepseek_reset_preserves_reasoning_when_switching_back() {
        let history = [
            json!({"role":"assistant","content":"earlier","reasoning_content":" \noriginal\t "}),
            json!({"role":"assistant","content":"other model","provider_continuation":{}}),
        ];
        let mut messages = history.clone();
        strip_carriers(&mut messages, &ProviderConfig::default());
        assert_eq!(messages[0], history[0]);
        assert_eq!(
            messages[1],
            json!({"role":"assistant","content":"other model","reasoning_content":""})
        );

        let mut messages = history.clone();
        strip_carriers(
            &mut messages,
            &ProviderConfig {
                thinking: Some(false),
                ..ProviderConfig::default()
            },
        );
        assert_eq!(messages[0], history[0]);
        assert_eq!(
            messages[1],
            json!({"role":"assistant","content":"other model"})
        );
    }

    #[test]
    fn deepseek_reasoning_content_is_resettable_on_anthropic_and_responses() {
        let messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": "hello", "reasoning_content": "thought"}),
            json!({"role": "user", "content": "next"}),
        ];
        for config in [
            anthropic_thinking_config("claude-sonnet-4-5"),
            responses_reasoning_config("gpt-5"),
        ] {
            let err = chat::build_request(&config, &messages, &[]).unwrap_err();
            assert_eq!(err.code(), "incompatible_history_reasoning_content");
            assert!(is_resettable_error(&err));
            let body = chat::build_request_with_fallback(&config, &messages, &[], true).unwrap();
            assert!(body.is_object());
        }
    }

    #[test]
    fn scoped_anthropic_reset_preserves_new_thinking_tool_carrier_after_switch() {
        let old_cfg = anthropic_thinking_config("claude-old");
        let new_cfg = anthropic_thinking_config("claude-new");
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "file_read",
                "description": "read",
                "parameters": {"type": "object", "properties": {}}
            }
        })];

        // Turn 1 on old_cfg produces a signed carrier C1.
        let turn1_msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "turn 1"}),
        ];
        let body1 = chat::build_request(&old_cfg, &turn1_msgs, &tools).unwrap();
        let c1 = anthropic::continuation::finish(
            anthropic::continuation::carrier_for_test(&old_cfg, &body1),
            vec![
                json!({"type": "thinking", "thinking": "old thought", "signature": "sig-old"}),
                json!({"type": "text", "text": "old reply"}),
            ],
        )
        .unwrap();

        // Turn 2 Step 1 switches to new_cfg: C1 is incompatible -> canonical fallback.
        let turn2_step1_msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "turn 1"}),
            c1.clone(),
            json!({"role": "user", "content": "turn 2"}),
        ];
        let err = chat::build_request(&new_cfg, &turn2_step1_msgs, &tools).unwrap_err();
        assert!(is_resettable_error(&err));
        let body2_step1 =
            chat::build_request_with_fallback(&new_cfg, &turn2_step1_msgs, &tools, true).unwrap();

        // Model B produces C2 with signed thinking + tool_use bound to body2_step1!
        let c2 = anthropic::continuation::finish(
            anthropic::continuation::carrier_for_test(&new_cfg, &body2_step1),
            vec![
                json!({"type": "thinking", "thinking": "new thought", "signature": "sig-new"}),
                json!({"type": "tool_use", "id": "call_1", "name": "file_read", "input": {}}),
            ],
        )
        .unwrap();

        // Turn 2 Step 2 (tool result returned): C1 must fall back canonically while
        // C2 MUST preserve its signed thinking block before tool_use!
        let turn2_step2_msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "turn 1"}),
            c1,
            json!({"role": "user", "content": "turn 2"}),
            c2,
            json!({"role": "tool", "tool_call_id": "call_1", "content": "ok"}),
        ];
        let body2_step2 =
            chat::build_request_with_fallback(&new_cfg, &turn2_step2_msgs, &tools, true).unwrap();
        let wire_msgs = body2_step2["messages"].as_array().unwrap();
        let new_assistant = wire_msgs
            .iter()
            .rev()
            .find(|m| m["role"] == "assistant")
            .unwrap();
        let blocks = new_assistant["content"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["signature"], "sig-new");
        assert_eq!(blocks[1]["type"], "tool_use");
    }
}
