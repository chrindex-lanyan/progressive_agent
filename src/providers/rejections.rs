//! Visibility of pre-execution tool errors in the next model request.
//! The canonical history, including signatures and receipts, stays intact.
use std::collections::HashSet;

use serde_json::Value;

use super::chat::ProviderConfig;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum RejectionHistory {
    #[default]
    All,
    LegacyDedup,
    UntilObserved,
}

impl RejectionHistory {
    pub(crate) fn live(config: &ProviderConfig) -> Self {
        // These carriers authenticate the previous input, including every tool
        // pair. PA v2 instead validates each ordered assistant block as a unit.
        if super::responses::continuation::enabled(config)
            || super::anthropic::continuation::enabled(config)
        {
            Self::All
        } else {
            Self::UntilObserved
        }
    }

    pub(crate) fn record(self, payload: &mut Value) {
        if self == Self::UntilObserved {
            payload["omit_observed_rejections"] = Value::Bool(true);
        }
    }

    pub(crate) fn from_snapshot(payload: &Value) -> Self {
        if payload["omit_observed_rejections"] == true {
            Self::UntilObserved
        } else if payload["omit_repeated_rejections"] == true {
            Self::LegacyDedup
        } else {
            Self::All
        }
    }

    /// Indices refer to the original slice. Adapters still validate the full
    /// sequence before omitting either side from their wire representation.
    pub(super) fn omissions(self, messages: &[Value]) -> HashSet<usize> {
        let mut omitted = HashSet::new();
        if self == Self::All {
            return omitted;
        }
        // An appended user message, retry or reminder does not acknowledge
        // feedback. A later assistant response does.
        let Some(end) = messages.iter().rposition(|m| m["role"] == "assistant") else {
            return omitted;
        };
        let mut seen = HashSet::new();
        for (i, pair) in messages[..end].windows(2).enumerate() {
            let (assistant, tool) = (&pair[0], &pair[1]);
            if tool["role"] != "tool"
                || assistant["role"] != "assistant"
                || tool.get(crate::images::MESSAGE_FIELD).is_some()
                || tool.get(super::continuation::FIELD).is_some()
            {
                continue;
            }
            if let Some(key) = self.rejected_call(assistant, tool)
                && (self == Self::UntilObserved || !seen.insert(key))
            {
                omitted.extend([i, i + 1]);
            }
        }
        omitted
    }

    fn rejected_call<'a>(
        self,
        assistant: &'a Value,
        tool: &'a Value,
    ) -> Option<(&'a str, &'a str, &'a str)> {
        let [call] = assistant["tool_calls"].as_array()?.as_slice() else {
            return None;
        };
        if assistant["content"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
            || call["id"] != tool["tool_call_id"]
        {
            return None;
        }
        // Most tool results are file reads or command output. Only parse
        // small receipts, using the same bound as legacy snapshot replay.
        let raw = tool["content"].as_str()?;
        if raw.len() > 4096 || !raw.contains("format_error") {
            return None;
        }
        let receipt: Value = serde_json::from_str(raw).ok()?;
        let result = &receipt["result"];
        if receipt["status"] != "failed"
            || receipt["effect"] != "none"
            || result["format_error"] != true
        {
            return None;
        }
        if self == Self::UntilObserved
            && (result["not_executed"] == false
                || result.get("scripts").is_some()
                || receipt
                    .get("artifacts")
                    .is_some_and(|a| a.as_array().is_none_or(|items| !items.is_empty())))
        {
            return None;
        }
        let function = &call["function"];
        Some((
            function["name"].as_str()?,
            function["arguments"].as_str()?,
            raw,
        ))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/providers/rejections.rs"]
mod tests;
