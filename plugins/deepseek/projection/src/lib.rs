//! Pure DeepSeek request projection shared by offline replay and live inference.
#![forbid(unsafe_code)]

use serde_json::{Map, Value, json};

pub const EFFORTS: &[&str] = &["none", "low", "high", "max"];
pub const REASONING_FIELD: &str = "reasoning_content";

/// Keep the legacy search approval and the actual plugin call on the same path.
pub fn web_tool_path(models_path: &str, extract: bool) -> String {
    let base = models_path
        .trim_end_matches("/models")
        .trim_end_matches('/');
    let version = if base.ends_with("/v1") { "" } else { "/v1" };
    let operation = if extract { "fetch" } else { "search" };
    format!("{base}{version}/tools/{operation}")
}

#[cfg(test)]
#[test]
fn web_tools_preserve_gateway_prefix_and_version() {
    assert_eq!(web_tool_path("/models", false), "/v1/tools/search");
    assert_eq!(web_tool_path("/api/v1/models", true), "/api/v1/tools/fetch");
    assert_eq!(web_tool_path("/api/models", false), "/api/v1/tools/search");
}

/// Explicit mappings may omit either the thinking switch or the effort.
pub type Level<'a> = (Option<bool>, Option<&'a str>);

pub fn resolve_level<'a>(
    level: &'a str,
    mapping: Option<Level<'a>>,
) -> Result<Level<'a>, &'static str> {
    match mapping {
        Some((_, Some(effort))) if !EFFORTS.contains(&effort) => Err("deepseek_thinking_mapping"),
        Some(mapped) => Ok(mapped),
        None if EFFORTS.contains(&level) => Ok((Some(level != "none"), Some(level))),
        None => Err("unmapped_thinking_level"),
    }
}

pub struct Projection<'a> {
    pub model: &'a str,
    pub max_output_tokens: u32,
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<&'a str>,
}

impl Projection<'_> {
    pub fn thinking_enabled(&self) -> bool {
        self.thinking
            .unwrap_or(self.reasoning_effort != Some("none"))
    }

    pub fn requires_reasoning(&self, has_tools: bool) -> bool {
        has_tools && self.thinking_enabled()
    }

    /// A missing carrier in a thinking tool conversation is resettable. An
    /// explicit empty string is already a valid carrier and must round-trip.
    pub fn assistant_reasoning<'m>(
        &self,
        message: &'m Map<String, Value>,
        has_tools: bool,
    ) -> Result<Option<&'m Value>, &'static str> {
        match message.get(REASONING_FIELD) {
            Some(value) if value.is_string() => Ok(Some(value)),
            _ if self.requires_reasoning(has_tools) => {
                Err("incompatible_history_missing_reasoning")
            }
            None | Some(Value::Null) => Ok(None),
            _ => Err("reasoning_content_type"),
        }
    }

    /// Called only when Core has explicitly selected canonical history fallback.
    pub fn reset_assistant(&self, message: &mut Map<String, Value>) {
        if self.thinking_enabled() && !message.get(REASONING_FIELD).is_some_and(Value::is_string) {
            message.insert(REASONING_FIELD.into(), Value::String(String::new()));
        }
    }

    /// Consume v1 messages without copying tool arguments or reasoning text.
    pub fn request(
        &self,
        mut messages: Vec<Value>,
        tools: Vec<Value>,
    ) -> Result<Map<String, Value>, &'static str> {
        let has_tools = !tools.is_empty();
        for message in &mut messages {
            let message = message.as_object_mut().ok_or("expected_object")?;
            if message.get("role").and_then(Value::as_str) != Some("assistant")
                || self.assistant_reasoning(message, has_tools)?.is_none()
            {
                message.remove(REASONING_FIELD);
            }
        }
        Ok(self.envelope(
            Value::Array(messages),
            has_tools.then_some(Value::Array(tools)),
        ))
    }

    /// The same keys are used for the HTTP request and for validating a
    /// frozen body with null placeholders in place of its large payloads.
    pub fn envelope(&self, messages: Value, tools: Option<Value>) -> Map<String, Value> {
        let mut body = Map::from_iter([
            ("model".into(), self.model.into()),
            ("messages".into(), messages),
            ("stream".into(), true.into()),
            ("n".into(), 1.into()),
            ("stream_options".into(), json!({"include_usage":true})),
            ("max_tokens".into(), self.max_output_tokens.into()),
        ]);
        if let Some(enabled) = self.thinking {
            body.insert(
                "thinking".into(),
                json!({"type": if enabled { "enabled" } else { "disabled" }}),
            );
        }
        if let Some(effort) = self.reasoning_effort {
            body.insert("reasoning_effort".into(), effort.into());
        }
        if let Some(tools) = tools {
            body.insert("tools".into(), tools);
            body.insert("tool_choice".into(), "auto".into());
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn projection() -> Projection<'static> {
        Projection {
            model: "deepseek-flash",
            max_output_tokens: 2048,
            thinking: None,
            reasoning_effort: None,
        }
    }

    #[test]
    fn only_unmapped_standard_levels_imply_a_switch() {
        assert_eq!(resolve_level("none", None), Ok((Some(false), Some("none"))));
        assert_eq!(resolve_level("max", None), Ok((Some(true), Some("max"))));
        for mapping in [(None, Some("high")), (Some(false), None), (None, None)] {
            assert_eq!(resolve_level("custom", Some(mapping)), Ok(mapping));
        }
        assert_eq!(
            resolve_level("custom", None),
            Err("unmapped_thinking_level")
        );
        assert_eq!(
            resolve_level("high", Some((None, Some("unknown")))),
            Err("deepseek_thinking_mapping")
        );
    }

    #[test]
    fn explicit_switch_takes_precedence_but_omitted_fields_stay_omitted() {
        let mut p = projection();
        assert!(p.requires_reasoning(true));
        let body = p.envelope(Value::Null, None);
        assert!(!body.contains_key("thinking"));
        assert!(!body.contains_key("reasoning_effort"));
        assert!(!body.contains_key("tools"));
        assert!(!body.contains_key("tool_choice"));
        p.reasoning_effort = Some("none");
        assert!(!p.requires_reasoning(true));
        p.thinking = Some(true);
        assert!(p.requires_reasoning(true));
        assert!(!p.requires_reasoning(false));
        let body = p.envelope(Value::Null, Some(Value::Null));
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["reasoning_effort"], "none");
        assert_eq!(body["tools"], Value::Null);
        assert_eq!(body["tool_choice"], "auto");
    }

    #[test]
    fn only_explicit_fallback_fills_missing_reasoning_and_keeps_existing_text() {
        let mut p = projection();
        let mut message = Map::from_iter([(REASONING_FIELD.into(), json!(42))]);
        assert_eq!(
            p.assistant_reasoning(&message, true),
            Err("incompatible_history_missing_reasoning")
        );
        assert_eq!(
            p.assistant_reasoning(&message, false),
            Err("reasoning_content_type")
        );
        p.reset_assistant(&mut message);
        assert_eq!(message[REASONING_FIELD], "");
        message.insert(REASONING_FIELD.into(), json!(" \noriginal\t "));
        p.reset_assistant(&mut message);
        assert_eq!(message[REASONING_FIELD], " \noriginal\t ");
        p.thinking = Some(false);
        message.clear();
        p.reset_assistant(&mut message);
        assert_eq!(p.assistant_reasoning(&message, true), Ok(None));
    }
}
