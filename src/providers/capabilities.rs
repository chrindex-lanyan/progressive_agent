//! Read-only adapter support, distinct from a model's declared capabilities.
//! Never consults model names, credentials, discovery or a remote endpoint.

use serde_json::{Value, json};

use super::chat::Profile;

// Wire values accepted by the adapters, not assertions about a given model.
pub(super) const DEEPSEEK_EFFORTS: &[&str] = &["none", "low", "high", "max"];
pub(super) const RESPONSES_EFFORTS: &[&str] =
    &["none", "minimal", "low", "medium", "high", "xhigh", "max"];
pub(super) const OPENAI_CHAT_EFFORTS: &[&str] = RESPONSES_EFFORTS;
pub(super) const ANTHROPIC_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
pub(super) const ANTHROPIC_MIN_BUDGET_TOKENS: u32 = 1024;

pub(super) fn thinking_mode(profile: Profile) -> &'static str {
    match profile {
        Profile::OpenAi => "chat_effort",
        Profile::DeepSeek => "deepseek",
        Profile::OpenAiResponses => "responses_effort",
        Profile::AnthropicMessages => "anthropic_thinking",
    }
}

pub(crate) fn describe() -> Value {
    let profiles = [
        Profile::OpenAi,
        Profile::DeepSeek,
        Profile::OpenAiResponses,
        Profile::AnthropicMessages,
    ]
    .into_iter()
    .map(describe_profile)
    .collect::<Vec<_>>();
    json!({
        "version": 1,
        "scope": "adapter_implementation",
        "unsupported_behavior": "reject",
        "profiles": profiles,
    })
}

fn describe_profile(profile: Profile) -> Value {
    // These describe the active reasoning contract. With no explicit reasoning
    // configuration, Responses and Anthropic retain their original text mode.
    let (efforts, state, instructions, tools, effort, compaction) = match profile {
        Profile::OpenAi => (
            OPENAI_CHAT_EFFORTS,
            "text",
            "reproject",
            "reproject",
            "reproject",
            "text",
        ),
        Profile::DeepSeek => (
            DEEPSEEK_EFFORTS,
            "reasoning_content",
            "reproject",
            "reproject",
            "reproject",
            "text",
        ),
        Profile::OpenAiResponses => (
            RESPONSES_EFFORTS,
            "encrypted_items",
            "append",
            "explicit_dynamic_tools",
            "explicit_user_boundary",
            "blocked",
        ),
        // Signed thinking blocks bind the mode/model/endpoint, but the effort
        // travels as `output_config.effort` on each request: a level change that
        // only moves the effort keeps the history replayable (cache only).
        Profile::AnthropicMessages => (
            ANTHROPIC_EFFORTS,
            "signed_blocks",
            "blocked",
            "blocked",
            "per_request",
            "blocked",
        ),
    };
    let (modes, budget_min_tokens) = if profile == Profile::AnthropicMessages {
        (
            &["adaptive", "enabled"][..],
            Some(ANTHROPIC_MIN_BUDGET_TOKENS),
        )
    } else {
        (&[][..], None)
    };
    let implicit_efforts = if profile == Profile::AnthropicMessages {
        &[][..]
    } else {
        efforts
    };
    json!({
        "profile": profile,
        "text_input": true,
        "function_tools": true,
        "multiple_function_calls": true,
        "image_input": profile != Profile::DeepSeek,
        "structured_output": false,
        "thinking": {"mode": thinking_mode(profile), "efforts": efforts, "mapping": {
            "implicit_efforts": implicit_efforts,
            "modes": modes,
            "budget_min_tokens": budget_min_tokens,
        }},
        "continuation": {
            "state": state, "instructions": instructions, "tools": tools,
            "effort": effort, "compaction": compaction,
        },
    })
}

#[cfg(test)]
#[path = "../../tests/unit/providers/capabilities.rs"]
mod tests;
