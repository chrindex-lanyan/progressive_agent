//! Read-only adapter support, distinct from a model's declared capabilities.
//! Model-specific limits come only from exact declarations in the bundled manifest.

use serde_json::{Value, json};

use super::chat::Profile;
use crate::plugin_registry::{
    PRESET_CODING_PLANS_ID, PRESET_DEEPSEEK_ID, PluginProviderDeclaration, SubscriptionPlan,
};

// Wire values accepted by the adapters, not assertions about a given model.
pub(super) const RESPONSES_EFFORTS: &[&str] =
    &["none", "minimal", "low", "medium", "high", "xhigh", "max"];
pub(super) const OPENAI_CHAT_EFFORTS: &[&str] = RESPONSES_EFFORTS;
pub(super) const ANTHROPIC_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
pub(super) const ANTHROPIC_MIN_BUDGET_TOKENS: u32 = 1024;

fn supports_images(profile: Profile) -> bool {
    profile != Profile::DeepSeek
}

/// Effective subset of the protocol supported by a registered plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PluginCapabilities {
    pub id: String,
    pub program: Option<crate::plugin_registry::ProviderProgram>,
    pub profile: Profile,
    pub efforts: Vec<&'static str>,
    plans: Vec<SubscriptionPlan>,
    pub image_input: bool,
    pub web_search: bool,
    pub web_extract: bool,
}

impl PluginCapabilities {
    pub(super) fn plan_discovery(
        &self,
        url: &str,
    ) -> Option<&crate::plugin_registry::PlanDiscovery> {
        self.plans
            .iter()
            .find(|plan| plan.base_url == url)?
            .model_discovery
            .as_ref()
    }

    pub(super) fn supports_endpoint(&self, url: &str) -> bool {
        self.id != PRESET_CODING_PLANS_ID || self.plans.iter().any(|plan| plan.base_url == url)
    }

    pub(super) fn search_for(&self, provider: &super::catalog::ProviderDefinition) -> bool {
        self.web_search
            && self.profile == provider.profile
            && (self.profile == Profile::DeepSeek || provider.plugin.as_ref() == Some(&self.id))
    }

    pub(super) fn allows_plan_effort(&self, base_url: &str, model: &str, effort: &str) -> bool {
        self.plans
            .iter()
            .find(|plan| {
                plan.base_url == base_url
                    && (plan.model == model
                        || plan.shared_thinking_models.iter().any(|m| m == model))
            })
            .is_none_or(|plan| {
                plan.thinking_levels.is_empty()
                    || plan.thinking_levels.iter().any(|id| id == effort)
            })
    }

    pub(super) fn project(
        &self,
        base_url: &str,
        model: &super::catalog::ModelDefinition,
        caps: &mut super::catalog::ModelCapabilities,
    ) {
        caps.vision &= self.image_input;
        caps.thinking_levels
            .retain(|level| self.supports_level(base_url, model, level));
        caps.default_thinking_level = caps
            .default_thinking_level
            .take()
            .filter(|level| caps.thinking_levels.contains(level));
        caps.thinking &= !caps.thinking_levels.is_empty();
    }

    pub(super) fn supports_level(
        &self,
        base_url: &str,
        model: &super::catalog::ModelDefinition,
        level: &str,
    ) -> bool {
        if self.profile == Profile::OpenAi {
            let effort = match model.thinking_level_map.get(level) {
                Some(mapping)
                    if mapping.thinking.is_none() && mapping.anthropic_thinking.is_none() =>
                {
                    mapping.reasoning_effort.as_deref()
                }
                Some(_) => None,
                None => Some(level),
            };
            return effort.is_some_and(|value| {
                self.efforts.contains(&value)
                    && self.allows_plan_effort(base_url, &model.wire_model, value)
            });
        }
        model
            .deepseek_level(level)
            .is_ok_and(|(thinking, effort)| self.supports_thinking(thinking, effort))
    }

    /// Check the resolved wire settings, not the user's local level name.
    /// No override and explicit off remain usable without an effort list.
    pub fn supports_thinking(&self, thinking: Option<bool>, effort: Option<&str>) -> bool {
        effort.is_none_or(|value| self.efforts.contains(&value))
            && (thinking != Some(true) || self.efforts.iter().any(|value| *value != "none"))
    }
}

pub(crate) fn effective_plugin(plugin: &PluginProviderDeclaration) -> Option<PluginCapabilities> {
    let (profile, supported) = match (plugin.id.as_str(), plugin.protocol.as_str()) {
        (PRESET_DEEPSEEK_ID, "deep_seek") => (Profile::DeepSeek, pa_deepseek_projection::EFFORTS),
        (_, "open_ai") if plugin.program.is_some() => (Profile::OpenAi, OPENAI_CHAT_EFFORTS),
        _ => return None,
    };
    let efforts = match &plugin.thinking_levels {
        None if profile == Profile::DeepSeek => supported.to_vec(),
        None => Vec::new(),
        Some(levels) => levels
            .iter()
            .filter_map(|level| supported.iter().copied().find(|id| *id == level.as_str()))
            .collect(),
    };
    Some(PluginCapabilities {
        id: plugin.id.clone(),
        program: plugin.program.clone(),
        profile,
        efforts,
        plans: if plugin.id == PRESET_CODING_PLANS_ID {
            plugin.plans.clone()
        } else {
            Vec::new()
        },
        image_input: supports_images(profile) && plugin.supports_image_input.unwrap_or(false),
        web_search: plugin.supports_web_search,
        web_extract: plugin.supports_web_search && plugin.supports_web_extract,
    })
}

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

pub(crate) fn describe_with_plugins(plugins: &[PluginProviderDeclaration]) -> Value {
    let mut matrix = describe();
    matrix["plugins"] = plugins
        .iter()
        .filter_map(|plugin| {
            let caps = effective_plugin(plugin)?;
            let mut row = describe_profile(caps.profile);
            if caps.id == PRESET_CODING_PLANS_ID {
                row["plans"] = json!(plugin.plans);
            }
            row["id"] = caps.id.into();
            row["default_base_url"] = json!(plugin.default_base_url);
            row["image_input"] = caps.image_input.into();
            row["web_search"] = caps.web_search.into();
            row["web_extract"] = caps.web_extract.into();
            if caps.efforts.is_empty() {
                row["thinking"]["mode"] = "unsupported".into();
            }
            row["thinking"]["efforts"] = json!(caps.efforts);
            row["thinking"]["mapping"]["implicit_efforts"] = json!(caps.efforts);
            // Diagnostics only. Older manifests inherit the adapter defaults.
            row["declared"] = json!({
                "image_input": plugin.supports_image_input.unwrap_or(caps.image_input),
                "web_search": plugin.supports_web_search,
                "web_extract": plugin.supports_web_extract,
                "thinking_levels": plugin.thinking_levels.as_ref().map_or_else(
                    || json!(caps.efforts), |levels| json!(levels)
                ),
            });
            Some(row)
        })
        .collect();
    matrix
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
            pa_deepseek_projection::EFFORTS,
            pa_deepseek_projection::REASONING_FIELD,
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
            "checkpoint",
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
            "checkpoint",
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
        "image_input": supports_images(profile),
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
