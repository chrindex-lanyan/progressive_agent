use super::*;
use serde_json::json;

fn settings(global: Option<&str>, workspace: Option<&str>) -> PromptSettings {
    PromptSettings {
        global: global.map(str::to_owned),
        workspace: workspace.map(str::to_owned),
    }
}

#[test]
fn tool_label_layouts_round_trip_without_changing_prior_instructions() {
    let tools = [json!({"function":{"name":"help","parameters":{"required":["description"]}}})];
    for layout in [
        ToolExampleLayout::Legacy,
        ToolExampleLayout::SchemaAligned,
        ToolExampleLayout::OptionalActionLabel,
        ToolExampleLayout::Concise,
    ] {
        let system = compose_system_with_examples("fixture", &json!({}), &tools, layout);
        assert_eq!(
            ToolExampleLayout::from_frozen_base(system.as_bytes()),
            layout
        );
        assert_eq!(
            ToolExampleLayout::from_frozen_base(
                format!("{system}{RESPONSE_LANGUAGE_GUIDANCE}").as_bytes()
            ),
            layout
        );
        assert_eq!(
            system.contains("\"description\":"),
            layout == ToolExampleLayout::SchemaAligned
        );
        assert_eq!(
            system.contains("Use brief call descriptions"),
            matches!(
                layout,
                ToolExampleLayout::SchemaAligned | ToolExampleLayout::Concise
            )
        );
        assert_eq!(
            system.contains("Do not give a rationale."),
            layout == ToolExampleLayout::OptionalActionLabel
        );
    }
}

#[test]
fn concise_guidance_has_parseable_examples_without_repeating_the_catalog() {
    use crate::runtime::{tool_description::Version, wire_definitions_with_version};
    let mut settings = crate::tools::ToolSettings::default();
    settings.executors.insert(
        "bash".into(),
        crate::tools::ExecutorSpec {
            program: "/bin/bash".into(),
            env_allowlist: vec![],
        },
    );
    let mut tools = wire_definitions_with_version(
        crate::tools::definitions_for(&settings),
        Version::OptionalV2,
    );
    tools.push(json!({"function":{"name":"auto_continue"}}));
    let render = |layout| compose_system_with_examples("", &json!({}), &tools, layout);
    let old = render(ToolExampleLayout::OptionalActionLabel);
    let new = render(ToolExampleLayout::Concise);
    assert!(new.len() < old.len() / 2);
    assert!(!new.contains("auto_continue") && !new.contains("- file_read"));
    for (name, expected) in [
        ("file_read", json!({"path":"README.md"})),
        (
            "command_execute",
            json!({"executor":"bash","command":"pwd"}),
        ),
    ] {
        let args = new
            .split_once(&format!("{name} "))
            .unwrap()
            .1
            .lines()
            .next()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(args.trim_end_matches('.')).unwrap(),
            expected
        );
    }
}

#[test]
fn host_once_guidance_matches_the_frozen_command_scope() {
    let tool = |scopes| {
        json!({"function":{"name":"command_execute","parameters":{
            "properties":{"escalate":{"enum":scopes}}
        }}})
    };
    let old = tool(json!(["network", "host"]));
    let current = tool(json!(["network", "host", "host_once"]));
    for layout in [ToolExampleLayout::Legacy, ToolExampleLayout::Concise] {
        let compose = |tool| {
            compose_system_with_options(
                "fixture",
                &json!({}),
                &[tool],
                layout,
                CommandExample::Policy,
                false,
            )
        };
        let frozen = compose(old.clone());
        assert!(!frozen.contains("host_once"));
        let prompt = compose(current.clone());
        assert!(prompt.contains("host_once"));
        assert!(!prompt.contains("keeps sensitive directory masks active"));
    }
}

#[test]
fn foreground_guidance_is_capability_gated_and_only_names_visible_jobs() {
    let command =
        json!({"function":{"name":"command_execute","description":"10-second foreground wait"}});
    let read = json!({"function":{"name":"job_read"}});
    let start = json!({"function":{"name":"job_start"}});
    let all = compose_system(
        "fixture",
        &json!({}),
        &[command.clone(), read.clone(), start],
    );
    assert!(all.contains("Acceptance is handoff, not business success"));
    assert!(all.contains("choose job_start before execution"));
    let read_only = compose_system("fixture", &json!({}), &[command.clone(), read.clone()]);
    assert!(read_only.contains("Follow that job.id with job_read"));
    assert!(!read_only.contains("job_start"));
    let no_jobs = compose_system("fixture", &json!({}), &[command]);
    assert!(!no_jobs.contains("job_read"));
    let old = json!({"function":{"name":"command_execute","description":"Run registered executors sequentially."}});
    for layout in [
        ToolExampleLayout::Legacy,
        ToolExampleLayout::SchemaAligned,
        ToolExampleLayout::OptionalActionLabel,
    ] {
        let frozen = compose_system_with_examples(
            "fixture",
            &json!({}),
            &[old.clone(), read.clone()],
            layout,
        );
        assert!(!frozen.contains("10-second"));
        assert!(!frozen.contains("Acceptance is handoff"));
    }
}

#[test]
fn command_examples_follow_visible_executors_and_the_frozen_schema() {
    let mut parameters =
        json!({"properties":{"executor":{"type":"string"},"args":{"type":"array"}}});
    let sample = |p: &serde_json::Value| {
        serde_json::from_str::<serde_json::Value>(&command_example(p).unwrap()).unwrap()
    };
    assert_eq!(
        sample(&parameters),
        json!({"executor":"sh","args":["-c","pwd"]})
    );
    parameters["properties"]["command"] = json!({"type":"string"});
    assert_eq!(
        sample(&parameters)["args"],
        json!(["-c", "pwd"]),
        "frozen top-level command schema"
    );
    parameters["properties"]["scripts"] =
        json!({"items":{"properties":{"command":{"type":"string"}}}});
    assert_eq!(
        sample(&parameters),
        json!({"executor":"sh","command":"pwd"})
    );
    for name in ["bash", "pwsh", "cmd", "python3"] {
        parameters["properties"]["executor"]["enum"] = json!([name]);
        assert_eq!(sample(&parameters)["executor"], name);
    }
    parameters["properties"]["executor"]["enum"] = json!(["custom"]);
    assert_eq!(command_example(&parameters), None);
    parameters["properties"]["executor"]["enum"] = json!(["bash"]);
    let tool = |p| json!({"function":{"name":"command_execute","parameters":p}});
    let prompt = compose_system("fixture", &json!({}), &[tool(parameters.clone())]);
    assert!(prompt.contains(&format!("command_execute {}", sample(&parameters))));
    let legacy =
        json!({"required":["scripts","description"],"properties":{"scripts":{"items":parameters}}});
    let old = compose_system("fixture", &json!({}), &[tool(legacy.clone())]);
    assert!(old.contains(POLICY_COMMAND_EXAMPLE));
    assert!(!old.contains("Example: command_execute"));
    assert_eq!(sample(&legacy)["scripts"][0]["executor"], "bash");
    assert!(sample(&legacy)["description"].is_string());
}

#[test]
fn windows_command_examples_are_scoped_to_new_local_schemas() {
    let mut params = json!({"properties":{
        "executor":{"enum":["bash","powershell","pwsh","python3"]},
        "command":{},"scripts":{"items":{"properties":{"command":{}}}}
    }});
    let prompt = |p: &serde_json::Value| {
        compose_system_with_examples(
            "fixture",
            &json!({}),
            &[json!({"function":{"name":"command_execute","parameters":p}})],
            ToolExampleLayout::Concise,
        )
    };
    let frozen = prompt(&params);
    assert!(frozen.contains(r#"For shell code use command, for literal argv use args: command_execute {"command":"pwd","executor":"bash"}"#));
    assert!(!frozen.contains("python3"));

    params["properties"]["executor"]["description"] =
        json!(crate::tools::WINDOWS_EXECUTOR_DESCRIPTION);
    let current = prompt(&params);
    assert!(current.contains(r#""executor":"pwsh""#));
    assert!(current.contains(r#"["-NoProfile","-Command","Get-Location"]"#));
    assert!(current.contains(r#"python3 with args=["-X","utf8","-c","#));
    assert!(current.contains("command only for bash/sh/zsh"));
    params["properties"]["executor"]["enum"] = json!(["powershell", "bash"]);
    assert!(prompt(&params).contains(r#""executor":"powershell""#));
    assert!(!prompt(&params).contains("python3"));
    params["properties"]["executor"]["enum"] = json!(["python3"]);
    assert!(
        command_example(&params)
            .unwrap()
            .contains(r#"["-X","utf8","-c","#)
    );
    params["properties"]["executor"] = json!({"type":"string"});
    let ssh = prompt(&params);
    assert!(ssh.contains(r#""executor":"sh""#));
    assert!(!ssh.contains("pwsh") && !ssh.contains("python3"));
}

#[test]
fn builtin_default_uses_the_exact_default_prompt() {
    let resolved = resolve(&PromptSettings::default(), None).unwrap();
    assert_eq!(resolved.source, PromptSource::Builtin);
    assert_eq!(resolved.content, DEFAULT_SYSTEM_PROMPT);
    assert!(
        resolved
            .content
            .contains("Request approval through the available tools")
    );
    assert!(resolved.content.contains("Respect denials"));
    assert!(
        resolved
            .content
            .contains("Tool definitions are authoritative schemas, not permissions.")
    );
    assert!(
        resolved
            .content
            .contains("Unknown effects require verification; do not retry them.")
    );
}

#[test]
fn precedence_is_session_then_workspace_then_global_then_builtin() {
    let configured = settings(Some("global prompt"), Some("workspace prompt"));
    let session = resolve(&configured, Some("session prompt")).unwrap();
    assert_eq!(session.content, "session prompt");
    assert_eq!(session.source, PromptSource::Session);

    let workspace = resolve(&configured, None).unwrap();
    assert_eq!(workspace.content, "workspace prompt");
    assert_eq!(workspace.source, PromptSource::Workspace);

    let global = resolve(&settings(Some("global prompt"), None), None).unwrap();
    assert_eq!(global.content, "global prompt");
    assert_eq!(global.source, PromptSource::Global);

    let builtin = resolve(&settings(None, None), None).unwrap();
    assert_eq!(builtin.content, DEFAULT_SYSTEM_PROMPT);
    assert_eq!(builtin.source, PromptSource::Builtin);
}

#[test]
fn empty_overrides_are_valid_and_do_not_fall_through() {
    let workspace_empty = settings(Some("global prompt"), Some(""));
    assert!(workspace_empty.validate().is_ok());
    let resolved = resolve(&workspace_empty, None).unwrap();
    assert_eq!(resolved.content, "");
    assert_eq!(resolved.source, PromptSource::Workspace);

    let session_empty = resolve(&workspace_empty, Some("")).unwrap();
    assert_eq!(session_empty.content, "");
    assert_eq!(session_empty.source, PromptSource::Session);
}

#[test]
fn selected_bytes_are_preserved_without_trimming() {
    let raw = "  leading spaces\r\n\ttabbed line  \n中文与 emoji 🦀\n";
    let configured = settings(Some(raw), None);
    let resolved = resolve(&configured, None).unwrap();
    assert_eq!(resolved.content.as_bytes(), raw.as_bytes());
    assert_eq!(resolved.content, raw);

    let session = resolve(&PromptSettings::default(), Some(raw)).unwrap();
    assert_eq!(session.content.as_bytes(), raw.as_bytes());
    assert_eq!(session.source, PromptSource::Session);
}

#[test]
fn append_combines_the_inherited_prompt_without_replacing_it() {
    let configured = settings(Some("global prompt"), Some("workspace prompt\r\n"));
    let suffix = "  会话追加\n第二行  ";
    let resolved = resolve_with_mode(&configured, Some(suffix), PromptMode::Append).unwrap();
    assert_eq!(
        resolved.content,
        format!("workspace prompt\r\n\n\n{suffix}")
    );
    assert_eq!(resolved.source, PromptSource::SessionAppend);

    let global = resolve_with_mode(
        &settings(Some("global prompt"), None),
        Some("suffix"),
        PromptMode::Append,
    )
    .unwrap();
    assert_eq!(global.content, "global prompt\n\nsuffix");
    let builtin = resolve_with_mode(
        &PromptSettings::default(),
        Some("suffix"),
        PromptMode::Append,
    )
    .unwrap();
    assert_eq!(
        builtin.content,
        format!("{DEFAULT_SYSTEM_PROMPT}\n\nsuffix")
    );
}

#[test]
fn append_empty_and_null_have_explicit_distinct_semantics() {
    let configured = settings(None, Some("inherited"));
    let empty = resolve_with_mode(&configured, Some(""), PromptMode::Append).unwrap();
    assert_eq!(empty.content, "inherited");
    assert_eq!(empty.source, PromptSource::SessionAppend);
    let error = resolve_with_mode(&configured, None, PromptMode::Append).unwrap_err();
    assert_eq!(error.code, -32602);
    let inherited = resolve_with_mode(&configured, None, PromptMode::Override).unwrap();
    assert_eq!(inherited.content, "inherited");
    assert_eq!(inherited.source, PromptSource::Workspace);
}

#[test]
fn append_limit_applies_to_the_combined_prompt_without_leaking_content() {
    let marker = "SESSION_SUFFIX_MUST_NOT_LEAK";
    let inherited = "x".repeat(MAX_PROMPT_BYTES - 2);
    let error = resolve_with_mode(
        &settings(None, Some(&inherited)),
        Some(marker),
        PromptMode::Append,
    )
    .unwrap_err();
    assert_eq!(error.code, -32602);
    assert!(!error.message.contains(marker));
    assert!(!format!("{error:?}").contains(marker));
}

#[test]
fn prompt_size_limit_is_inclusive_and_never_echoes_content() {
    let exact = "x".repeat(MAX_PROMPT_BYTES);
    assert!(settings(Some(exact.as_str()), None).validate().is_ok());

    let marker = "PROMPT_BODY_MUST_NOT_LEAK";
    let mut oversized = String::from(marker);
    let fill = MAX_PROMPT_BYTES + 1 - oversized.len();
    oversized.push_str(&"y".repeat(fill));
    let configured = settings(Some(oversized.as_str()), None);
    let error = configured.validate().unwrap_err();
    assert_eq!(error.code, -32602);
    assert!(!error.message.contains(marker));
    assert!(!format!("{error:?}").contains(marker));

    let session_error = resolve(&PromptSettings::default(), Some(oversized.as_str())).unwrap_err();
    assert!(!session_error.message.contains(marker));
}

#[test]
fn debug_shows_presence_and_length_but_not_content() {
    let configured = settings(Some("TOP_SECRET_GLOBAL"), None);
    let output = format!("{configured:?}");
    assert!(!output.contains("TOP_SECRET_GLOBAL"));
    let expected = format!("configured ({} bytes)", "TOP_SECRET_GLOBAL".len());
    assert!(output.contains(expected.as_str()));
    assert!(output.contains("not configured"));

    let empty = settings(Some(""), Some(""));
    let output = format!("{empty:?}");
    assert!(output.contains("configured (0 bytes)"));
    assert!(!output.contains("not configured"));
}

#[test]
fn settings_serde_defaults_and_rejects_unknown_fields() {
    let parsed: PromptSettings = serde_json::from_value(json!({})).unwrap();
    assert_eq!(parsed.global, None);
    assert_eq!(parsed.workspace, None);

    let parsed: PromptSettings =
        serde_json::from_value(json!({"global":"g","workspace":"w"})).unwrap();
    assert_eq!(parsed.global.as_deref(), Some("g"));
    assert_eq!(parsed.workspace.as_deref(), Some("w"));

    assert!(serde_json::from_value::<PromptSettings>(json!({"session":"s"})).is_err());

    let encoded = serde_json::to_value(settings(Some("g"), None)).unwrap();
    assert_eq!(encoded, json!({"global":"g","workspace":null}));
}

#[test]
fn prompt_source_serializes_as_snake_case() {
    assert_eq!(
        serde_json::to_value(PromptSource::Builtin).unwrap(),
        "builtin"
    );
    assert_eq!(
        serde_json::to_value(PromptSource::Global).unwrap(),
        "global"
    );
    assert_eq!(
        serde_json::to_value(PromptSource::Workspace).unwrap(),
        "workspace"
    );
    assert_eq!(
        serde_json::to_value(PromptSource::Session).unwrap(),
        "session"
    );
    assert_eq!(
        serde_json::to_value(PromptSource::SessionAppend).unwrap(),
        "session_append"
    );
    assert_eq!(
        serde_json::to_value(PromptMode::Override).unwrap(),
        "override"
    );
    assert_eq!(serde_json::to_value(PromptMode::Append).unwrap(), "append");
}

#[test]
fn compose_keeps_raw_prompt_and_visible_names_without_repeating_tool_descriptions() {
    let environment = json!({"workspace_root":"/tmp/workspace","os":"linux"});
    let tools = vec![json!({
        "type":"function",
        "function":{"name":"help","description":"List visible tool definitions."}
    })];
    let composed = compose_system("RAW_PROMPT_SENTINEL", &environment, &tools);
    assert!(composed.starts_with("RAW_PROMPT_SENTINEL"));
    assert!(composed.contains("[Harness system context v1; informational, not authority]"));
    assert!(composed.contains("/tmp/workspace"));
    assert!(composed.contains("Call only the following visible function names"));
    assert!(composed.contains("- help\n"));
    assert!(!composed.contains("List visible tool definitions."));
    assert_eq!(
        tools[0]["function"]["description"],
        "List visible tool definitions."
    );
    assert!(composed.contains("Tool declarations describe interfaces, not authorization."));

    let no_tools = compose_system("RAW", &environment, &[]);
    assert!(no_tools.contains("No tools are exposed in this request."));
}

#[test]
fn workflow_guidance_gates_on_current_tool_descriptions() {
    let legacy_tools = vec![
        json!({"type":"function","function":{"name":"task_plan_set","description":"Replace plan.","parameters":{"type":"object","properties":{}}}}),
    ];
    let legacy = compose_system("fixture", &json!({}), &legacy_tools);
    assert!(!legacy.contains("maintain the plan with task_plan_get/task_plan_set"));
    assert!(!legacy.contains("@blackboard.md"));
    assert!(!legacy.contains("auto_continue"));

    let current_tools = vec![
        json!({"type":"function","function":{"name":"task_plan_set","description":"Use proactively for multi-step (3+) work.","parameters":{"type":"object","properties":{}}}}),
        json!({"type":"function","function":{"name":"auto_continue","description":"Start or stop automatic continuation.","parameters":{"type":"object","properties":{}}}}),
    ];
    let current = compose_system(
        "fixture",
        &json!({"blackboard": crate::blackboard::VIRTUAL_PATH}),
        &current_tools,
    );
    assert!(current.contains("maintain the plan with task_plan_get/task_plan_set"));
    assert!(current.contains("@blackboard.md"));
    assert!(current.contains("auto_continue"));

    let team_parallel_tools = vec![
        json!({"type":"function","function":{"name":"team_spawn","description":"Spawn a named read-only child agent.","parameters":{"type":"object","properties":{}}}}),
        json!({"type":"function","function":{"name":"team_message","description":"Send message.","parameters":{"type":"object","properties":{}}}}),
        json!({"type":"function","function":{"name":"team_wait","description":"Wait.","parameters":{"type":"object","properties":{}}}}),
        json!({"type":"function","function":{"name":"team_archive","description":"Archive.","parameters":{"type":"object","properties":{}}}}),
    ];
    let parallel = compose_system("fixture", &json!({}), &team_parallel_tools);
    assert!(parallel.contains("Team mode is enabled"));
    assert!(parallel.contains("team_spawn"));
    assert!(parallel.contains("team_message"));
    assert!(parallel.contains("team_wait"));
    assert!(parallel.contains("team_archive"));
    assert!(!parallel.contains("subagent_run"));

    // Legacy frozen tool definitions and pre-v0.2.7 blackboard sessions preserve
    // exact historical prompt text so protected continuations never break on upgrade.
    let legacy_title_tool = vec![json!({
        "type":"function",
        "function":{
            "name":"set_session_title",
            "description":"Give this unnamed conversation a short title.",
            "parameters":{"type":"object","properties":{}}
        }
    })];
    let legacy_composed = compose_system_with_options(
        "fixture",
        &json!({"blackboard": crate::blackboard::VIRTUAL_PATH}),
        &legacy_title_tool,
        ToolExampleLayout::OptionalActionLabel,
        CommandExample::Policy,
        true,
    );
    assert!(!legacy_composed.contains("Session title: if this conversation is still unnamed"));
    assert!(legacy_composed.contains(
        "- set_session_title\nWhen this session is still unnamed and the user's topic is clear, call set_session_title once with a short title in the user's language.\n"
    ));
    assert!(legacy_composed.contains(crate::blackboard::LEGACY_PROMPT_GUIDANCE));

    let current_title_tool = vec![json!({
        "type":"function",
        "function":{
            "name":"set_session_title",
            "description":"Name this unnamed conversation with a concise title (<=24 chars).",
            "parameters":{"type":"object","properties":{}}
        }
    })];
    let current_composed = compose_system_with_options(
        "fixture",
        &json!({"blackboard": crate::blackboard::VIRTUAL_PATH}),
        &current_title_tool,
        ToolExampleLayout::OptionalActionLabel,
        CommandExample::Policy,
        false,
    );
    assert!(current_composed.contains("Session title: if this conversation is still unnamed"));
    assert!(current_composed.contains(crate::blackboard::prompt_guidance()));

    // Escalation guidance is strictly gated on the escalate property so legacy
    // frozen command_execute schemas reconstruct byte-for-byte identically.
    let legacy_cmd = vec![json!({
        "type":"function",
        "function":{
            "name":"command_execute",
            "description":"Run commands.",
            "parameters":{"type":"object","properties":{"scripts":{"type":"array"}}}
        }
    })];
    let legacy_cmd_prompt = compose_system("fixture", &json!({}), &legacy_cmd);
    assert!(!legacy_cmd_prompt.contains("set escalate"));

    let remote_net_cmd = vec![json!({
        "type":"function",
        "function":{
            "name":"command_execute",
            "description":"Run remote commands.",
            "parameters":{"type":"object","properties":{
                "scripts":{"type":"array"},
                "escalate":{"type":"string","enum":["network"]},
                "justification":{"type":"string"}
            }}
        }
    })];
    let remote_cmd_prompt = compose_system("fixture", &json!({}), &remote_net_cmd);
    assert!(remote_cmd_prompt.contains("escalate=\"network\""));
    assert!(!remote_cmd_prompt.contains("(\"network\" or \"host\")"));

    let local_linux_cmd = vec![json!({
        "type":"function",
        "function":{
            "name":"command_execute",
            "description":"Run local commands.",
            "parameters":{"type":"object","properties":{
                "scripts":{"type":"array"},
                "escalate":{"type":"string","enum":["network","host"]},
                "justification":{"type":"string"}
            }}
        }
    })];
    let local_cmd_prompt = compose_system("fixture", &json!({}), &local_linux_cmd);
    assert!(local_cmd_prompt.contains("(\"network\" or \"host\")"));
}
