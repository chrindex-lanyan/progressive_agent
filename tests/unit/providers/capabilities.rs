use super::*;
use crate::providers::catalog::ProviderCatalog;
use crate::providers::chat::{AnthropicThinking, ProviderConfig, build_request};

fn config(profile: Profile) -> ProviderConfig {
    ProviderConfig {
        profile,
        base_url: "http://127.0.0.1:9/v1".into(),
        model: "unrecognized-model-name".into(),
        ..ProviderConfig::default()
    }
}

#[test]
fn legacy_manifest_inherits_the_adapter_and_only_routable_plugins_are_listed() {
    let legacy = json!({"id":"deepseek","protocol":"deep_seek","supports_web_search":true});
    let plugins = serde_json::from_value::<Vec<PluginProviderDeclaration>>(json!([
        {"id":"another","protocol":"deep_seek"},
        {"id":"deepseek","protocol":"custom"},
        legacy,
    ]))
    .unwrap();
    let matrix = describe_with_plugins(&plugins);
    assert_eq!(matrix["plugins"].as_array().unwrap().len(), 1);
    let preset = &matrix["plugins"][0];
    assert_eq!(preset["id"], "deepseek");
    assert_eq!(preset["profile"], "deep_seek");
    assert_eq!(
        preset["thinking"],
        describe_profile(Profile::DeepSeek)["thinking"]
    );
    assert_eq!(
        preset["declared"]["thinking_levels"],
        preset["thinking"]["efforts"]
    );
    assert_eq!(preset["web_search"], true);
    assert_eq!(preset["web_extract"], false);
    assert_eq!(describe_with_plugins(&[])["plugins"], json!([]));
}

#[test]
fn plugin_limits_match_runtime_and_cannot_extend_the_native_adapter() {
    let plugin: PluginProviderDeclaration = serde_json::from_value(json!({
        "id":"deepseek", "protocol":"deep_seek",
        "thinking_levels":["high","future","none"],
        "supports_image_input":true, "supports_web_search":false, "supports_web_extract":true
    }))
    .unwrap();
    let caps = effective_plugin(&plugin).unwrap();
    assert!(caps.supports_thinking(Some(true), Some("high")));
    assert!(!caps.supports_thinking(Some(true), Some("max")));
    assert!(!caps.supports_thinking(None, Some("future")));
    let matrix = describe_with_plugins(&[plugin]);
    assert_eq!(matrix["profiles"], describe()["profiles"]);
    let row = &matrix["plugins"][0];
    assert_eq!(row["thinking"]["efforts"], json!(["high", "none"]));
    assert_eq!(
        row["thinking"]["mapping"]["implicit_efforts"],
        json!(caps.efforts)
    );
    assert_eq!(row["image_input"], false);
    assert_eq!(row["web_search"], false);
    assert_eq!(row["web_extract"], false);
    assert_eq!(
        row["declared"],
        json!({
            "thinking_levels":["high","future","none"],
            "image_input":true, "web_search":false, "web_extract":true
        })
    );
}

#[test]
fn empty_levels_keep_plain_requests_and_independent_search_available() {
    let plugin: PluginProviderDeclaration = serde_json::from_value(json!({
        "id":"deepseek","protocol":"deep_seek","thinking_levels":[],"supports_web_search":true
    }))
    .unwrap();
    let caps = effective_plugin(&plugin).unwrap();
    assert!(caps.supports_thinking(None, None));
    assert!(caps.supports_thinking(Some(false), None));
    assert!(!caps.supports_thinking(Some(true), None));
    assert!(!caps.supports_thinking(None, Some("high")));
    let matrix = describe_with_plugins(&[plugin]);
    assert_eq!(matrix["plugins"][0]["thinking"]["mode"], "unsupported");
    assert_eq!(matrix["plugins"][0]["thinking"]["efforts"], json!([]));
    assert_eq!(matrix["plugins"][0]["web_search"], true);
}

#[test]
fn matrix_text_tools_and_explicit_image_activation_match_every_adapter() {
    let matrix = describe();
    assert_eq!(matrix["version"], 1);
    assert_eq!(matrix["unsupported_behavior"], "reject");
    let rows = matrix["profiles"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    let tools = vec![json!({"type":"function","function":{
        "name":"read","description":"Read a file","parameters":{"type":"object"}
    }})];
    for row in rows {
        let profile = serde_json::from_value(row["profile"].clone()).unwrap();
        let mut selected = config(profile);
        if profile == Profile::DeepSeek {
            selected.thinking = Some(false);
        }
        for key in ["text_input", "function_tools", "multiple_function_calls"] {
            assert_eq!(row[key], true, "{profile:?}: {key}");
        }
        let messages = vec![
            json!({"role":"system","content":"Be useful."}),
            json!({"role":"user","content":"Read two files."}),
            json!({"role":"assistant","content":null,"tool_calls":[
                {"id":"call_1","type":"function","function":{"name":"read","arguments":"{}"}},
                {"id":"call_2","type":"function","function":{"name":"read","arguments":"{}"}}
            ]}),
            json!({"role":"tool","tool_call_id":"call_1","content":"First file"}),
            json!({"role":"tool","tool_call_id":"call_2","content":"Second file"}),
            json!({"role":"user","content":"Continue."}),
        ];
        let request = build_request(&selected, &messages, &tools).unwrap();
        let encoded = request.to_string();
        for expected in ["First file", "Second file", "call_1", "call_2", "Continue."] {
            assert!(encoded.contains(expected), "{profile:?}: {expected}");
        }
        assert_eq!(row["image_input"], profile != Profile::DeepSeek);
        for block in [
            json!({"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}),
            json!({"type":"input_image","image_url":"data:image/png;base64,AA=="}),
            json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}}),
        ] {
            let image = json!({"role":"user","content":[{"type":"text","text":"Describe"},block]});
            let error = build_request(&selected, &[messages[0].clone(), image], &[]).unwrap_err();
            assert_eq!(error.kind(), "unsupported", "{profile:?}: {}", error.code());
        }
        let mut catalog = ProviderCatalog::from_legacy(Some(selected));
        let selection = catalog.default.clone().unwrap();
        let model = catalog
            .providers
            .get_mut("legacy")
            .unwrap()
            .models
            .get_mut("default")
            .unwrap();
        model.vision = true;
        model.vision_enabled = true;
        assert_eq!(
            catalog.resolve(&selection).is_ok(),
            profile != Profile::DeepSeek,
            "{profile:?}: image support requires explicit vision activation"
        );
        assert_eq!(row["structured_output"], false);
        for field in ["response_format", "text", "output_config"] {
            let mut value = serde_json::to_value(config(profile)).unwrap();
            value[field] = json!({"type":"json_schema"});
            assert!(serde_json::from_value::<ProviderConfig>(value).is_err());
        }
    }
}

#[test]
fn matrix_reasoning_modes_match_explicit_configuration_without_inference() {
    for row in describe()["profiles"].as_array().unwrap() {
        let profile: Profile = serde_json::from_value(row["profile"].clone()).unwrap();
        let mut selected = config(profile);
        let messages = [
            json!({"role":"system","content":"Be useful."}),
            json!({"role":"user","content":"Think."}),
        ];
        let mapping = &row["thinking"]["mapping"];
        assert_eq!(
            mapping["implicit_efforts"],
            if profile != Profile::AnthropicMessages {
                row["thinking"]["efforts"].clone()
            } else {
                json!([])
            }
        );
        assert_eq!(
            mapping["modes"],
            if profile == Profile::AnthropicMessages {
                json!(["adaptive", "enabled"])
            } else {
                json!([])
            }
        );
        assert_eq!(
            mapping["budget_min_tokens"],
            json!((profile == Profile::AnthropicMessages).then_some(1024))
        );
        let plain = build_request(&selected, &messages, &[]).unwrap();
        for key in ["thinking", "reasoning", "reasoning_effort", "output_config"] {
            assert!(
                plain.get(key).is_none(),
                "{profile:?}: no name-based activation"
            );
        }
        for effort in row["thinking"]["efforts"].as_array().unwrap() {
            selected.reasoning_effort = Some(effort.as_str().unwrap().into());
            if profile == Profile::AnthropicMessages {
                selected.anthropic_thinking = Some(AnthropicThinking::Adaptive {});
            }
            let body = build_request(&selected, &messages, &[]).unwrap();
            match profile {
                Profile::OpenAi | Profile::DeepSeek => {
                    assert_eq!(body["reasoning_effort"], *effort);
                    assert!(body.get("include").is_none());
                }
                Profile::OpenAiResponses => {
                    assert_eq!(body["reasoning"]["effort"], *effort);
                    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
                }
                Profile::AnthropicMessages => assert_eq!(body["output_config"]["effort"], *effort),
            }
        }
        selected.reasoning_effort = Some("invented-effort".into());
        assert!(build_request(&selected, &messages, &[]).is_err());
        selected = config(profile);
        selected.anthropic_thinking = Some(AnthropicThinking::Enabled {
            budget_tokens: 1024,
        });
        assert_eq!(
            build_request(&selected, &messages, &[]).is_ok(),
            profile == Profile::AnthropicMessages
        );
        selected = config(profile);
        selected.reasoning_effort = Some("high".into());
        selected.responses_dynamic_tools = true;
        selected.responses_configuration_updates = true;
        assert_eq!(
            build_request(&selected, &messages, &[]).is_ok(),
            profile == Profile::OpenAiResponses
        );
    }
}

#[test]
fn protected_continuations_describe_turn_checkpoints() {
    for profile in [Profile::OpenAiResponses, Profile::AnthropicMessages] {
        assert_eq!(
            describe_profile(profile)["continuation"]["compaction"],
            "checkpoint"
        );
    }
}
