//! Exercise a real child process with no HTTP endpoint, key or account.
use super::*;
use crate::journal::ModelSelection;
use crate::plugin_registry::PluginRegistry;
use crate::providers::{
    catalog::{ModelDefinition, ProviderCatalog, ProviderDefinition},
    continuation,
    registry::ProviderRegistry,
};
use std::sync::Arc;

use crate::providers::subscription_fixture::install;

fn client(plugins: &PluginRegistry, account: &str) -> Arc<ChatClient> {
    let selection = ModelSelection {
        provider_id: "alias".into(),
        model_id: "default".into(),
    };
    let mut catalog = ProviderCatalog::default();
    catalog.providers.insert(
        selection.provider_id.clone(),
        ProviderDefinition {
            profile: Profile::OpenAi,
            base_url: "https://example.org/api".into(),
            plugin: Some("fixture".into()),
            provider_version: Some(2),
            account_ref: Some(account.into()),
            api_key_env: String::new(),
            models: BTreeMap::from([(
                selection.model_id.clone(),
                ModelDefinition {
                    wire_model: "alpha".into(),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        },
    );
    let registry = ProviderRegistry::with_test_lookup(
        catalog,
        Arc::new(|_| panic!("subscription attempted API key lookup")),
    )
    .unwrap();
    let rows = plugins.enabled_provider_plugins();
    registry
        .validate_plugin_changes(&ProviderCatalog::default(), &rows)
        .unwrap();
    registry.set_provider_plugins(&rows);
    registry.resolve(&selection).unwrap().client
}

fn tools() -> [Value; 1] {
    [json!({"type":"function","function":{"name":"read","parameters":{"type":"object"}}})]
}

fn subscription(account: &str) -> ProviderConfig {
    ProviderConfig {
        profile: Profile::OpenAi,
        base_url: "https://example.org/api".into(),
        model: "alpha".into(),
        api_key_env: String::new(),
        provider_v2: Some(v2::Route {
            plugin: "fixture".into(),
            account_ref: Some(account.into()),
            key_ref_sha256: None,
        }),
        ..Default::default()
    }
}

fn assistant(body: &Value, cursor: &str, call: bool) -> Value {
    let mut view = Collector::new(Profile::OpenAi);
    let mut output = semantic_v2::Output::new(body).unwrap();
    let reply = if call {
        v2::Block::ToolCall {
            id: "call1".into(),
            name: "read".into(),
            arguments: "{}".into(),
        }
    } else {
        v2::Block::Text {
            text: "previous answer".into(),
        }
    };
    for block in [
        reply,
        v2::Block::Continuation {
            data: json!(cursor),
        },
    ] {
        output
            .event(&mut view, v2::Event::Block { block }, None)
            .unwrap();
    }
    view.apply_finish(if call { "tool_calls" } else { "stop" })
        .unwrap();
    view.done = true;
    let mut response = view.complete().unwrap();
    output.bind(&mut response).unwrap();
    response.message
}

#[test]
fn repeated_rejections_preserve_v2_blocks_and_the_legacy_wire_view() {
    let config = subscription("demo");
    let mut history = vec![json!({"role":"user","content":"inspect"})];
    let body = build_request(&config, &history, &tools()).unwrap();
    let result = json!({"status":"failed","effect":"none","result":{"code":"unknown_tool","format_error":true}});
    let receipt = json!({"role":"tool","tool_call_id":"call1","content":result.to_string()});
    for cursor in ["first", "duplicate", "current"] {
        let mut message = assistant(&body, cursor, true);
        // The Messages subscription returns thinking, its signature and the
        // call in order. None may be left behind when the pair is omitted.
        message["reasoning_content"] = json!("checking");
        let blocks = &mut message["provider_continuation"]["blocks"];
        *blocks = json!([
            {"type":"reasoning","text":"checking"},
            {"type":"continuation","data":{"type":"thinking","signature":cursor}},
            blocks[0]
        ]);
        history.push(message);
        history.push(receipt.clone());
    }
    let project = |messages: &[Value]| {
        build_request_for_snapshot(
            &config,
            messages,
            &tools(),
            false,
            crate::providers::responses::ProjectionOptions {
                rejections: crate::providers::rejections::RejectionHistory::LegacyDedup,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let legacy = build_request(&config, &history, &tools()).unwrap();
    let current = project(&history);
    let full = legacy["messages"].as_array().unwrap();
    assert_eq!(full.len(), 7);
    assert_eq!(
        current["messages"],
        json!([full[0], full[1], full[2], full[5], full[6]])
    );
    assert_eq!(build_request(&config, &history, &tools()).unwrap(), legacy);
    let live = |history: &[Value]| {
        build_request_for_snapshot(
            &config,
            history,
            &tools(),
            false,
            crate::providers::responses::ProjectionOptions {
                rejections: crate::providers::rejections::RejectionHistory::live(&config),
                ..Default::default()
            },
        )
    };
    assert_eq!(
        live(&history).unwrap()["messages"],
        json!([full[0], full[5], full[6]])
    );
    // A discarded rejection still goes through carrier validation.
    let mut malformed = history.clone();
    malformed[1]["provider_continuation"]["blocks"][0]["text"] = json!("different");
    assert!(live(&malformed).is_err());
    // A denial or an uncertain outcome must not disappear from history.
    for (status, effect) in [("denied", "none"), ("failed", "unknown")] {
        history[4]["content"] =
            json!(json!({"status":status,"effect":effect,"result":result["result"]}).to_string());
        assert_eq!(project(&history)["messages"].as_array().unwrap().len(), 7);
        assert_eq!(
            live(&history).unwrap()["messages"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
    }
}

fn follow_up(config: &ProviderConfig, mut history: Vec<Value>, checkpoint_history: usize) {
    let project = |messages: &[Value]| {
        build_request_for_snapshot(
            config,
            messages,
            &tools(),
            true,
            crate::providers::responses::ProjectionOptions {
                checkpoint_history,
                ..Default::default()
            },
        )
        .unwrap()
    };
    history.push(json!({"role":"user","content":"read"}));
    let first = project(&history);
    assert!(!first.to_string().contains("old-cursor"));
    history.push(assistant(&first, "new-cursor", true));
    history.push(json!({"role":"tool","tool_call_id":"call1","content":"file data"}));
    let next = project(&history);
    let messages = next["messages"].as_array().unwrap();
    assert_eq!(
        messages[..history.len() - 2],
        first["messages"].as_array().unwrap()[..]
    );
    assert_eq!(
        messages[history.len() - 2]["blocks"][1],
        json!({"type":"continuation","data":"new-cursor"})
    );
    assert_eq!(messages.last().unwrap()["blocks"][0]["id"], "call1");
}

#[test]
fn empty_subscription_replies_keep_usage_and_share_the_empty_reply_limit() {
    for block in [
        v2::Block::Reasoning {
            text: "private".into(),
        },
        v2::Block::Text { text: "  ".into() },
    ] {
        let mut view = Collector::new(Profile::OpenAi);
        let mut output = semantic_v2::Output::new(&json!({})).unwrap();
        let usage = json!({"prompt_tokens":1200,"completion_tokens":13,"total_tokens":1213});
        for event in [
            v2::Event::Usage {
                usage: json!({"prompt_tokens":1200}),
            },
            v2::Event::Block { block },
            v2::Event::Usage {
                usage: usage.clone(),
            },
            v2::Event::Finish {
                reason: "stop".into(),
            },
        ] {
            output.event(&mut view, event, None).unwrap();
        }
        view.done = true;
        let mut completion = view.complete().unwrap();
        let error = output.bind(&mut completion).unwrap_err();
        assert_eq!(error.code(), "continuation_missing_visible_output");
        assert_eq!(error.retry_policy(), RetryPolicy::Empty);
        let audit = error.partial().unwrap();
        assert_eq!(audit["usage"], usage);
        assert_eq!(audit["audit_only"], true);
        assert!(!audit.to_string().contains("private"));
    }
}

#[test]
fn switching_accounts_keeps_subsequent_tool_continuation() {
    let mut history = vec![json!({"role":"user","content":"hello"})];
    let first = build_request(&subscription("account-a"), &history, &tools()).unwrap();
    history.push(assistant(&first, "old-cursor", false));
    follow_up(&subscription("account-b"), history, 0);
}

#[test]
fn checkpoint_excludes_system_and_preserves_new_tool_continuation() {
    let config = subscription("demo");
    let mut history = vec![
        json!({"role":"system","content":"assistant"}),
        json!({"role":"user","content":"first"}),
        json!({"role":"assistant","content":"earlier reply"}),
        json!({"role":"user","content":"next"}),
    ];
    let first = build_request(&config, &history, &tools()).unwrap();
    history.push(assistant(&first, "old-cursor", false));
    let view = crate::compaction::view_with_l2_summary(&history, 0..2, "summary", None, &config);
    let checkpoint_history = view.len() - 1;
    follow_up(&config, view, checkpoint_history);
}

#[test]
fn checkpoint_preserves_active_tool_continuation_through_a_reminder() {
    let config = subscription("demo");
    let mut view = vec![
        json!({"role":"system","content":"system"}),
        crate::compaction::l2_summary_message("summary", &config),
        json!({"role":"user","content":"read"}),
    ];
    let first = build_request(&config, &view, &tools()).unwrap();
    view.push(assistant(&first, "active-cursor", true));
    view.push(json!({"role":"tool","tool_call_id":"call1","content":"file data"}));
    view.push(json!({"role":"user","content":"repeat reminder"}));
    let checkpoint_history = semantic_v2::checkpoint_prefix(&view, &config);
    assert_eq!(checkpoint_history, 2);
    let projected = build_request_for_snapshot(
        &config,
        &view,
        &tools(),
        true,
        crate::providers::responses::ProjectionOptions {
            checkpoint_history,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(projected.to_string().contains("active-cursor"));
    view.push(json!({"role":"assistant","content":"done"}));
    assert_eq!(
        semantic_v2::checkpoint_prefix(&view, &config),
        view.len() - 1
    );
}

async fn first_turn(client: &ChatClient, prompt: &str) -> Vec<Value> {
    let user = json!({"role":"user","content":prompt});
    let body = client
        .build_request(std::slice::from_ref(&user), &tools())
        .unwrap();
    let digest = crate::compaction::digest(&serde_json::to_vec(&body).unwrap());
    let response = client
        .complete(body, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(response.finish_reason, "tool_calls");
    assert_eq!(response.usage.unwrap()["total_tokens"], 17);
    let message = response.message;
    assert_eq!(message["content"], "Reading now.");
    assert_eq!(message["reasoning_content"], "Checked the file name.");
    assert_eq!(message["tool_calls"].as_array().unwrap().len(), 1);
    assert_eq!(message["tool_calls"][0]["id"], "call1");
    continuation::validate_message(&message).unwrap();
    continuation::validate_metadata(&message, &response.metadata).unwrap();
    continuation::validate_response(&message, &client.config, &digest).unwrap();
    vec![
        user,
        message,
        json!({"role":"tool","tool_call_id":"call1","content":"file data"}),
    ]
}

#[tokio::test]
#[ignore = "requires Node.js for the independent subscription plugin"]
async fn ordered_blocks_survive_reopen_and_account_change_drops_private_state() {
    let (_tmp, plugins) = install("v2");
    let original = client(&plugins, "demo");
    let history = first_turn(&original, "read").await;
    let request = original.build_request(&history, &tools()).unwrap();
    let saved = serde_json::to_vec(&history).unwrap();
    drop(original);
    let messages: Vec<Value> = serde_json::from_slice(&saved).unwrap();
    let reopened = client(&plugins, "demo");
    let rebuilt = reopened.build_request(&messages, &tools()).unwrap();
    assert_eq!(
        serde_json::to_vec(&request).unwrap(),
        serde_json::to_vec(&rebuilt).unwrap()
    );
    let second = reopened
        .complete(rebuilt, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(second.message["content"], "received");
    assert!(!crate::compaction::has_provider_continuation(
        std::slice::from_ref(&second.message)
    ));
    continuation::validate_metadata(&second.message, &second.metadata).unwrap();
    let changed = client(&plugins, "replacement");
    assert!(
        changed
            .complete_with_admission(
                request,
                CancellationToken::new(),
                None,
                Some(&|| panic!("an earlier account's request reached admission")),
            )
            .await
            .is_err()
    );
    let err = changed.build_request(&messages, &tools()).unwrap_err();
    assert_eq!(err.code(), "continuation_configuration_changed");
    let mut switched = reopened.config.clone();
    switched.model = "beta".into();
    assert_eq!(
        build_request(&switched, &messages, &tools())
            .unwrap_err()
            .code(),
        "continuation_configuration_changed"
    );
    let clean = build_request_with_fallback(&changed.config, &messages, &tools(), true).unwrap();
    assert!(!clean.to_string().contains("private-channel"));
    let response = changed
        .complete(clean, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(response.message["content"], "received");
    assert_eq!(serde_json::to_vec(&messages).unwrap(), saved);
}

#[tokio::test]
#[ignore = "requires Node.js for the independent subscription plugin"]
async fn summary_replaces_the_completed_turn_without_replaying_its_cursor() {
    let (_tmp, plugins) = install("v2");
    let client = client(&plugins, "demo");
    let mut history = first_turn(&client, "read").await;
    let entry = crate::compaction::l2_summary_entry(
        &history[1],
        uuid::Uuid::new_v4(),
        "2",
        "model.response",
        false,
    );
    assert!(entry["message"].get(continuation::FIELD).is_none());
    assert_eq!(entry["message"]["tool_calls"][0]["id"], "call1");
    let request = client.build_request(&history, &tools()).unwrap();
    let response = client
        .complete(request, CancellationToken::new(), None)
        .await
        .unwrap();
    history.push(response.message);
    history.insert(0, json!({"role":"system","content":"assistant"}));
    history.push(json!({"role":"user","content":"continue"}));
    let view = crate::compaction::view_with_l2_summary(
        &history,
        0..4,
        "summary of read",
        None,
        &client.config,
    );
    let request = client.build_request(&view, &tools()).unwrap();
    let next = client
        .complete(request, CancellationToken::new(), None)
        .await
        .unwrap();
    assert_eq!(next.message["content"], "resumed");
}

#[tokio::test]
#[ignore = "requires Node.js for the independent subscription plugin"]
async fn expired_private_session_is_not_retried() {
    let (_tmp, plugins) = install("v2");
    let client = client(&plugins, "demo");
    let messages = first_turn(&client, "expired").await;
    let request = client.build_request(&messages, &tools()).unwrap();
    let error = client
        .complete(request, CancellationToken::new(), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.code(), "plugin_session_expired");
    assert_eq!(error.retry_policy(), RetryPolicy::Never);
}

#[tokio::test]
#[ignore = "requires Node.js for the independent subscription plugin"]
async fn cancellation_during_preview_stops_one_shot_plugin() {
    let (_tmp, plugins) = install("v2");
    let client = client(&plugins, "demo");
    let request = client
        .build_request(&[json!({"role":"user","content":"wait"})], &[])
        .unwrap();
    let cancel = CancellationToken::new();
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let (result, ()) = tokio::join!(client.complete(request, cancel.clone(), Some(tx)), async {
        let preview = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(preview["message"]["content"], "partial");
        cancel.cancel();
    });
    assert_eq!(result.err().unwrap().code(), "cancelled");
}

#[tokio::test]
#[ignore = "requires Node.js for the independent subscription plugin"]
async fn subscription_refuses_v1_before_admission() {
    let (_tmp, plugins) = install("old");
    let client = client(&plugins, "demo");
    let request = client
        .build_request(&[json!({"role":"user","content":"read"})], &tools())
        .unwrap();
    let error = client
        .complete_with_admission(
            request,
            CancellationToken::new(),
            None,
            Some(&|| panic!("v1 unexpectedly admitted an account request")),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(error.code(), "plugin_handshake");
}

fn oauth_preset() -> (
    tempfile::TempDir,
    PluginRegistry,
    ProviderCatalog,
    ModelSelection,
) {
    let dir = tempfile::tempdir().unwrap();
    let plugins = PluginRegistry::new(dir.path().into());
    let bundled = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins");
    let warnings = plugins.ensure_preset_plugins(Some(&bundled));
    assert!(warnings.is_empty(), "{warnings:?}");
    let selection = ModelSelection {
        provider_id: "subscription".into(),
        model_id: "model".into(),
    };
    let mut catalog = ProviderCatalog::default();
    catalog.providers.insert(
        selection.provider_id.clone(),
        ProviderDefinition {
            profile: Profile::OpenAi,
            plugin: Some("openai-oauth".into()),
            base_url: "https://chatgpt.com/backend-api/codex".into(),
            api_key_env: String::new(),
            account_ref: Some(format!("oa-{}", "a".repeat(32))),
            provider_version: Some(2),
            models: BTreeMap::from([(
                selection.model_id.clone(),
                ModelDefinition {
                    wire_model: "model".into(),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        },
    );
    (dir, plugins, catalog, selection)
}

#[tokio::test]
#[ignore = "requires Node.js for the independent quota plugin"]
async fn quota_shares_refreshes_and_backoff_across_saved_oauth_models() {
    let (dir, plugins, mut catalog, selection) = oauth_preset();
    let mut other = catalog.providers[&selection.provider_id].clone();
    other
        .models
        .get_mut(&selection.model_id)
        .unwrap()
        .wire_model = "other".into();
    catalog.providers.insert("second".into(), other);

    let mut rows = plugins.enabled_provider_plugins();
    let oauth = rows.iter_mut().find(|p| p.id == "openai-oauth").unwrap();
    let program = oauth.program.as_mut().unwrap();
    let file = "fixture-quota.mjs";
    std::fs::write(dir.path().join(file), include_str!("fixture-quota.mjs")).unwrap();
    program.directory = dir.path().into();
    program.command = crate::providers::subscription_fixture::node_command()
        .to_string_lossy()
        .into_owned();
    program.args = vec![file.to_owned()];

    let registry =
        ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| panic!("API key lookup")))
            .unwrap();
    registry.set_provider_plugins(&rows);
    registry
        .network()
        .set(Some("http://127.0.0.1:10101".into()));
    let query = |id: &str, refresh: bool| {
        let params =
            serde_json::from_value(json!({"provider_id":id,"model_id":"model","refresh":refresh}))
                .unwrap();
        registry.quota(params, CancellationToken::new())
    };
    let calls = || std::fs::read_to_string(dir.path().join("queries")).unwrap();
    let (first, second) = tokio::join!(query("subscription", true), query("second", true));
    let first = first.unwrap();
    let second = second.unwrap();
    assert_eq!(first["windows"].as_array().unwrap().len(), 1, "{first}");
    assert_eq!(second["windows"][1]["remaining_percent"], 24.0);
    assert!(second["windows"][1].get("models").is_none());
    assert!(second.get("account_ref").is_none());
    assert_eq!(calls(), "q");

    std::fs::write(dir.path().join("limit"), "").unwrap();
    let limited = query("second", true).await.unwrap();
    assert_eq!(limited["error"], "rate_limited");
    assert!(limited["stale"].as_bool().unwrap());
    assert!(!limited.to_string().contains("private"));
    let same = query("subscription", true).await.unwrap();
    assert_eq!(same["retry_at_ms"], limited["retry_at_ms"]);
    assert_eq!(same["windows"].as_array().unwrap().len(), 1);
    assert_eq!(calls(), "qq");
}

#[test]
fn bundled_coding_plans_resolve_using_only_the_selected_subscription_key() {
    let (_dir, plugins, mut catalog, selection) = oauth_preset();
    let rows = plugins.enabled_provider_plugins();
    let preset = rows.iter().find(|row| row.id == "coding-plans").unwrap();
    assert_eq!(preset.plans.len(), 4);
    for plan in &preset.plans {
        let provider = catalog.providers.get_mut(&selection.provider_id).unwrap();
        provider.plugin = Some(preset.id.clone());
        provider.account_ref = None;
        provider.api_key_env = "TEST_SUBSCRIPTION_KEY".into();
        provider.base_url = format!("{}/", plan.base_url);
        let model = provider.models.get_mut(&selection.model_id).unwrap();
        model.wire_model = plan.model.clone();
        model.vision = plan.vision;
        model.thinking = !plan.thinking_levels.is_empty();
        model.thinking_levels = plan.thinking_levels.clone();
        model.default_thinking_level = model.thinking.then(|| "high".into());
        let registry = ProviderRegistry::with_test_lookup(
            catalog.clone(),
            Arc::new(|name| {
                assert_eq!(name, "TEST_SUBSCRIPTION_KEY");
                Some("test-key".into())
            }),
        )
        .unwrap();
        registry
            .validate_plugin_changes(&ProviderCatalog::default(), &rows)
            .unwrap();
        registry.set_provider_plugins(&rows);
        let kind = match plan.id.as_str() {
            "minimax-m-plan" | "kimi-code" => json!(plan.id),
            _ => Value::Null,
        };
        assert_eq!(
            registry.describe()["providers"][&selection.provider_id]["quota_kind"],
            kind
        );
        let active = registry.resolve(&selection).unwrap();
        assert_eq!(active.config.base_url, plan.base_url);
        assert_eq!(
            active.config.provider_v2.as_ref().unwrap().plugin,
            preset.id
        );
    }
    catalog
        .providers
        .get_mut(&selection.provider_id)
        .unwrap()
        .provider_version = None;
    assert!(catalog.validate().is_err());
}

#[test]
fn only_unchanged_live_defaults_can_keep_a_missing_subscription_key() {
    let (_dir, plugins, mut catalog, selection) = oauth_preset();
    let rows = plugins.enabled_provider_plugins();
    let plans = &rows
        .iter()
        .find(|row| row.id == "coding-plans")
        .unwrap()
        .plans;
    catalog.default = Some(selection.clone());
    let provider = catalog.providers.get_mut(&selection.provider_id).unwrap();
    provider.plugin = Some("coding-plans".into());
    provider.base_url = plans[0].base_url.clone();
    provider.account_ref = None;
    let current = ProviderRegistry::new(catalog.clone()).unwrap();
    let mut previous = catalog.clone();
    previous
        .providers
        .get_mut(&selection.provider_id)
        .unwrap()
        .name = "Old".into();
    current.require_runnable_default(&previous).unwrap();
    for change in ["disabled", "model", "url", "key"] {
        let mut previous = catalog.clone();
        let old = previous.providers.get_mut(&selection.provider_id).unwrap();
        match change {
            "disabled" => old.enabled = false,
            "model" => old.models.get_mut(&selection.model_id).unwrap().wire_model = "other".into(),
            "url" => old.base_url = plans[1].base_url.clone(),
            _ => old.api_key_env = "PREVIOUS_KEY".into(),
        }
        assert!(
            current.require_runnable_default(&previous).is_err(),
            "{change}"
        );
    }
}

#[test]
fn unknown_plan_endpoint_stays_editable_but_is_never_routed() {
    let (_dir, plugins, mut catalog, selection) = oauth_preset();
    let rows = plugins.enabled_provider_plugins();
    let provider = catalog.providers.get_mut(&selection.provider_id).unwrap();
    provider.plugin = Some("coding-plans".into());
    provider.account_ref = None;
    provider.base_url = "https://example.org/anthropic/v1".into();
    let registry = ProviderRegistry::new(catalog.clone()).unwrap();
    registry.set_provider_plugins(&rows);
    assert!(
        registry
            .validate_plugin_changes(&ProviderCatalog::default(), &rows)
            .is_err()
    );
    registry.validate_plugin_changes(&catalog, &rows).unwrap();
    assert!(!registry.available_catalog().providers[&selection.provider_id].enabled);
    assert_eq!(
        registry
            .resolve_config(&selection, None)
            .err()
            .unwrap()
            .code(),
        "invalid_plan_endpoint"
    );
}

#[test]
fn plan_efforts_are_scoped_to_endpoint_wire_model_and_mapped_value() {
    let (_dir, plugins, mut catalog, selection) = oauth_preset();
    let rows = plugins.enabled_provider_plugins();
    let preset = rows.iter().find(|row| row.id == "coding-plans").unwrap();
    let plan = preset
        .plans
        .iter()
        .find(|p| p.id == "minimax-m-plan")
        .unwrap();
    let registry = |catalog: ProviderCatalog| {
        let registry =
            ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some("key".into()))).unwrap();
        registry.set_provider_plugins(&rows);
        registry
    };
    let provider = catalog.providers.get_mut(&selection.provider_id).unwrap();
    provider.plugin = Some(preset.id.clone());
    provider.account_ref = None;
    provider.api_key_env = "TEST_SUBSCRIPTION_KEY".into();
    provider.base_url = plan.base_url.clone();
    let model = provider.models.get_mut(&selection.model_id).unwrap();
    model.wire_model = plan.model.clone();
    model.thinking = true;
    model.thinking_levels = vec!["none".into(), "custom".into(), "high".into()];
    model.thinking_level_map.insert(
        "custom".into(),
        crate::providers::catalog::ThinkingLevelMapping {
            reasoning_effort: Some("none".into()),
            ..Default::default()
        },
    );

    let m4 = registry(catalog.clone());
    m4.validate_plugin_changes(&catalog, &rows).unwrap();
    assert!(
        m4.validate_plugin_changes(&ProviderCatalog::default(), &rows)
            .is_err()
    );
    assert_eq!(m4.selectable_thinking_levels(&selection).unwrap(), ["high"]);
    assert_eq!(
        m4.resolve_config(&selection, None)
            .unwrap()
            .capabilities
            .thinking_levels,
        ["high"]
    );
    for level in ["none", "custom"] {
        assert!(m4.resolve_config(&selection, Some(level)).is_err());
    }
    let mut other = catalog.clone();
    other
        .providers
        .get_mut(&selection.provider_id)
        .unwrap()
        .models
        .get_mut(&selection.model_id)
        .unwrap()
        .wire_model = "custom".into();
    assert!(m4.validate_plugin_changes(&other, &rows).is_err());
    let custom = registry(other);
    custom.resolve_config(&selection, Some("custom")).unwrap();
    let kimi = preset.plans.iter().find(|p| p.id == "kimi-code").unwrap();
    for wire_model in ["k3.1-pro", "k3.1-pro-highspeed"] {
        let mut config = catalog.clone();
        let provider = config.providers.get_mut(&selection.provider_id).unwrap();
        provider.base_url = kimi.base_url.clone();
        let model = provider.models.get_mut(&selection.model_id).unwrap();
        model.wire_model = wire_model.into();
        let registry = registry(config);
        assert_eq!(
            registry.selectable_thinking_levels(&selection).unwrap(),
            ["high"]
        );
        for level in ["none", "custom"] {
            assert!(registry.resolve_config(&selection, Some(level)).is_err());
        }
        registry.resolve_config(&selection, Some("high")).unwrap();
    }
    let qianwen = preset
        .plans
        .iter()
        .find(|p| p.id == "qianwen-token-plan")
        .unwrap();
    let provider = catalog.providers.get_mut(&selection.provider_id).unwrap();
    provider.base_url = qianwen.base_url.clone();
    provider
        .models
        .get_mut(&selection.model_id)
        .unwrap()
        .wire_model = qianwen.model.clone();
    registry(catalog)
        .resolve_config(&selection, Some("none"))
        .unwrap();
}

#[tokio::test]
async fn oauth_route_cannot_mix_api_credentials_hosts_or_disabled_plugins() {
    let (_dir, plugins, catalog, selection) = oauth_preset();
    let rows = plugins.enabled_provider_plugins();
    let preset = rows.iter().find(|p| p.id == "openai-oauth").unwrap();
    assert!(preset.program.as_ref().unwrap().auth_dir.is_some());
    catalog.validate().unwrap();
    assert_eq!(
        catalog.sanitized()["providers"][&selection.provider_id]["quota_kind"],
        "openai-oauth"
    );
    let provider = || {
        catalog
            .providers
            .get(&selection.provider_id)
            .unwrap()
            .clone()
    };
    for invalid in [
        ProviderDefinition {
            api_key_env: "KEY".into(),
            ..provider()
        },
        ProviderDefinition {
            base_url: "https://example.org".into(),
            ..provider()
        },
        ProviderDefinition {
            account_ref: None,
            ..provider()
        },
    ] {
        let mut draft = catalog.clone();
        draft
            .providers
            .insert(selection.provider_id.clone(), invalid);
        assert!(draft.validate().is_err());
    }
    let cancel = CancellationToken::new();
    let auth = crate::providers::plugin::provider_auth;
    let invalid =
        json!({"plugin":"openai-oauth","action":"begin","base_url":"https://example.org"});
    assert!(
        auth(&plugins, invalid, Default::default(), cancel.clone())
            .await
            .is_err()
    );
    let untrusted = json!({"plugin":"openai-oauth","action":"begin","proxy":"http://example.org"});
    assert_eq!(
        auth(&plugins, untrusted, Default::default(), cancel.clone())
            .await
            .unwrap_err()
            .message,
        "oauth_invalid_request"
    );
    plugins
        .dispatch_rpc(
            "plugin.disable",
            json!({"id":"openai-oauth","expected_revision":1}),
            &crate::plugin_registry::RuntimeSnapshot::default(),
        )
        .unwrap();
    let status = json!({"plugin":"openai-oauth","action":"status"});
    assert_eq!(
        auth(&plugins, status, Default::default(), cancel)
            .await
            .unwrap_err()
            .message,
        "oauth_plugin_unavailable"
    );
    // Stored settings remain readable even while the preset is disabled.
    catalog.validate().unwrap();
}

#[tokio::test]
#[ignore = "build pa-provider-openai-oauth first"]
async fn oauth_preset_stdio_uses_private_store_and_expired_account_never_falls_back() {
    let (_dir, plugins, catalog, selection) = oauth_preset();
    let auth = crate::providers::plugin::provider_auth;
    let status = json!({"plugin":"openai-oauth","action":"status"});
    assert_eq!(
        auth(
            &plugins,
            status,
            Default::default(),
            CancellationToken::new()
        )
        .await
        .unwrap(),
        json!({"state":"disconnected"})
    );
    let registry =
        ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| panic!("API key lookup")))
            .unwrap();
    let rows = plugins.enabled_provider_plugins();
    registry
        .validate_plugin_changes(&ProviderCatalog::default(), &rows)
        .unwrap();
    registry.set_provider_plugins(&rows);
    let client = registry.resolve(&selection).unwrap().client;
    let request = client
        .build_request(&[json!({"role":"user","content":"test"})], &tools())
        .unwrap();
    let error = client
        .complete(request, CancellationToken::new(), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.code(), "plugin_session_expired");
    assert_eq!(error.retry_policy(), RetryPolicy::Never);
}
