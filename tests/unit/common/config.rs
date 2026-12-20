use super::*;
use std::fs;

fn parse(text: &str) -> Config {
    toml::from_str(text).expect("configuration should parse")
}

#[cfg(target_os = "linux")]
#[test]
fn workspace_catalog_is_opt_in_and_requires_absolute_explicit_roots() {
    let config = parse(
        r#"
        [workspaces]
        data_dir = "/private/workspace-state"
        allowed_roots = ["/projects", "/scratch"]
    "#,
    );
    config.validate().unwrap();
    let settings = config.workspaces.unwrap();
    assert_eq!(settings.data_dir, PathBuf::from("/private/workspace-state"));
    assert_eq!(
        settings.allowed_roots,
        [PathBuf::from("/projects"), PathBuf::from("/scratch")]
    );
    for (state, roots) in [
        ("relative", "[\"/projects\"]"),
        ("/private/state", "[]"),
        ("/private/state", "[\".\"]"),
        ("/private/state", "[\"/\"]"),
    ] {
        assert!(
            parse(&format!(
                "[workspaces]\ndata_dir={state:?}\nallowed_roots={roots}"
            ))
            .validate()
            .is_err()
        );
    }
}

#[test]
fn defaults_match_the_documented_values() {
    let config = Config::default();
    assert!(config.workspaces.is_none());
    assert_eq!(config.data_dir, PathBuf::from(".progressive-agent"));
    assert_eq!(config.workspace_dir, PathBuf::from("."));
    assert_eq!(config.max_clients, 4);
    assert_eq!(config.log_level, "info");
    assert_eq!(config.ingress.name, "webui");
    assert_eq!(config.ingress.command, None);
    assert!(config.ingress.args.is_empty());
    assert_eq!(config.ingress.cwd, None);
    assert_eq!(
        config.ingress.env_allowlist,
        vec!["PATH", "HOME", "PA_DEBUG_UI_TOKEN"]
    );
    assert_eq!(config.ingress.startup_timeout_ms, 10_000);
    assert_eq!(config.ingress.shutdown_timeout_ms, 3_000);
    assert_eq!(config.ingress.restart_attempts, 3);
    assert_eq!(
        config.ingress.config,
        serde_json::json!({
            "bind": "127.0.0.1",
            "port": 8787,
            "token_env": "PA_DEBUG_UI_TOKEN",
            "idle_timeout_seconds": 1800,
        })
    );
}

#[test]
fn default_configuration_validates() {
    assert!(Config::default().validate().is_ok());
}

#[test]
fn omitted_fields_fall_back_to_defaults() {
    let config = parse("data_dir = \"/srv/pa\"\n\n[ingress]\nname = \"webui\"\n");
    assert_eq!(config.data_dir, PathBuf::from("/srv/pa"));
    assert_eq!(config.max_clients, 4);
    assert_eq!(config.log_level, "info");
    assert_eq!(config.ingress.env_allowlist.len(), 3);
    assert_eq!(config.ingress.startup_timeout_ms, 10_000);
    assert_eq!(config.ingress.config["port"], 8787);
}

#[test]
fn load_without_a_path_anchors_defaults_to_the_current_directory() {
    let current = std::env::current_dir().expect("current directory");
    // An injected empty lookup keeps this unit test independent of the
    // developer shell; the real-env path is exercised by the integration
    // tests and by the --check-config subprocess contract.
    let config = Config::load_with_env(None, |_| -> Option<OsString> { None })
        .expect("defaults should load");
    assert_eq!(config.data_dir, current.join(".progressive-agent"));
    assert_eq!(config.workspace_dir, current);
    assert!(config.validate().is_ok());
}

#[test]
fn max_clients_accepts_one_but_not_zero() {
    let mut config = Config {
        max_clients: 1,
        ..Config::default()
    };
    assert!(config.validate().is_ok());

    config.max_clients = 0;
    let error = config
        .validate()
        .expect_err("zero clients must be rejected");
    assert!(error.to_string().contains("max_clients"));
}

#[cfg(target_pointer_width = "64")]
#[test]
fn max_clients_must_fit_in_u32() {
    let mut config = Config {
        max_clients: u32::MAX as usize,
        ..Config::default()
    };
    assert!(config.validate().is_ok());

    config.max_clients = u32::MAX as usize + 1;
    assert!(config.validate().is_err());
}

#[test]
fn environment_allowlist_requires_variable_name_syntax() {
    let mut config = Config::default();
    config.ingress.env_allowlist = vec![
        String::from("_PA_1"),
        String::from("PATH"),
        String::from("A"),
    ];
    assert!(config.validate().is_ok());

    for invalid in [
        "",
        "1PATH",
        "PA-TH",
        "PATH ",
        "PA\nTH",
        "PA.TH",
        "P\u{e4}TH",
    ] {
        config.ingress.env_allowlist = vec![String::from(invalid)];
        let error = config
            .validate()
            .expect_err("invalid environment variable name must be rejected");
        let message = error.to_string();
        assert!(message.contains("env_allowlist"));
        assert!(!message.contains(invalid) || invalid.is_empty());
    }
}

#[test]
fn validation_rejects_an_empty_name_and_non_positive_timeouts() {
    let mut config = Config::default();
    config.ingress.name = String::from("   ");
    assert!(config.validate().is_err());
    config.ingress.name = String::from("webui");

    config.ingress.startup_timeout_ms = 0;
    assert!(config.validate().is_err());
    config.ingress.startup_timeout_ms = 1;

    config.ingress.shutdown_timeout_ms = 0;
    assert!(config.validate().is_err());
    config.ingress.shutdown_timeout_ms = 1;
    assert!(config.validate().is_ok());
}

#[test]
fn validation_rejects_invalid_log_levels_and_empty_directories() {
    let mut config = Config::default();
    for allowed in ["trace", "debug", "info", "warn", "error", "off"] {
        config.log_level = String::from(allowed);
        assert!(config.validate().is_ok());
    }
    config.log_level = String::from("verbose");
    assert!(config.validate().is_err());
    config.log_level = String::from("info");

    config.data_dir = PathBuf::new();
    assert!(config.validate().is_err());
    config.data_dir = PathBuf::from(".progressive-agent");

    config.workspace_dir = PathBuf::new();
    assert!(config.validate().is_err());
}

#[test]
fn ingress_configuration_must_be_an_object() {
    let mut config = Config::default();
    config.ingress.config = serde_json::json!([]);
    assert!(config.validate().is_err());

    config.ingress.config = serde_json::json!(null);
    assert!(config.validate().is_err());

    config.ingress.config = serde_json::json!({});
    assert!(config.validate().is_ok());
}

#[test]
fn opaque_configuration_is_preserved_and_not_interpreted() {
    let config = parse(
        "data_dir = \".data\"\n\n[ingress]\nname = \"webui\"\n\n[ingress.config]\nbind = \"127.0.0.1\"\nport = 9000\nfeatures = [\"a\", \"b\"]\n",
    );
    assert_eq!(config.ingress.config["bind"], "127.0.0.1");
    assert_eq!(config.ingress.config["port"], 9000);
    assert_eq!(config.ingress.config["features"][1], "b");
    assert!(config.validate().is_ok());
}

#[test]
fn unknown_fields_are_rejected_without_echoing_the_document() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("config.toml");
    fs::write(
        &path,
        "data_dir = \".data\"\nunknown_option = \"SECRET-MARKER\"\n",
    )
    .expect("write configuration");

    let error = Config::load(Some(path.as_path())).expect_err("unknown field must be rejected");
    let message = error.to_string();
    assert!(!message.contains("SECRET-MARKER"));
    assert!(message.contains("invalid TOML"));
}

#[test]
fn relative_paths_anchor_to_the_configuration_directory() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let config_directory = directory.path().join("conf");
    fs::create_dir(&config_directory).expect("create configuration directory");
    let path = config_directory.join("config.toml");
    fs::write(
            &path,
            "data_dir = \"state\"\nworkspace_dir = \"../workspace\"\n\n[ingress]\nname = \"webui\"\ncommand = \"bin/webui\"\ncwd = \"run\"\n",
        )
        .expect("write configuration");

    let config = Config::load(Some(path.as_path())).expect("configuration should load");
    assert_eq!(config.data_dir, config_directory.join("state"));
    assert_eq!(config.workspace_dir, directory.path().join("workspace"));
    assert_eq!(
        config.ingress.command,
        Some(config_directory.join("bin").join("webui"))
    );
    assert_eq!(config.ingress.cwd, Some(config_directory.join("run")));
}

#[test]
fn absolute_paths_are_kept_unchanged() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("config.toml");
    let absolute_data = directory.path().join("data");
    let absolute_command = directory.path().join("bin").join("webui");
    fs::write(
            &path,
            format!(
                "data_dir = '{}'\nworkspace_dir = '{}'\n\n[ingress]\nname = \"webui\"\ncommand = '{}'\n",
                absolute_data.display(),
                directory.path().display(),
                absolute_command.display()
            ),
        )
        .expect("write configuration");

    let config = Config::load(Some(path.as_path())).expect("configuration should load");
    assert_eq!(config.data_dir, absolute_data);
    assert_eq!(config.workspace_dir, directory.path());
    assert_eq!(config.ingress.command, Some(absolute_command));
}

#[test]
fn parse_errors_do_not_echo_configuration_values() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("config.toml");
    let secret = "pa-live-SECRET-0815";
    fs::write(
        &path,
        format!("data_dir = \".data\"\nmax_clients = \"{}\"\n", secret),
    )
    .expect("write configuration");

    let error = Config::load(Some(path.as_path())).expect_err("type mismatch must be rejected");
    let message = error.to_string();
    assert!(!message.contains(secret));
    assert!(message.contains("invalid TOML"));
}

#[test]
fn validation_errors_do_not_echo_arguments_or_opaque_values() {
    let mut config = Config::default();
    config.ingress.args = vec![
        String::from("--token"),
        String::from("argument-secret\u{0}"),
    ];
    config.ingress.config = serde_json::json!({"token": "opaque-secret"});

    let message = config
        .validate()
        .expect_err("NUL in arguments must be rejected")
        .to_string();
    assert!(message.contains("args"));
    assert!(!message.contains("argument-secret"));
    assert!(!message.contains("opaque-secret"));

    config.ingress.args.clear();
    config.ingress.env_allowlist = vec![String::from("bad-name")];
    let message = config
        .validate()
        .expect_err("invalid environment name must be rejected")
        .to_string();
    assert!(!message.contains("bad-name"));
    assert!(!message.contains("opaque-secret"));
}

#[test]
fn debug_summary_hides_arguments_and_opaque_configuration() {
    let mut config = Config::default();
    config.ingress.args = vec![String::from("--token"), String::from("argument-secret")];
    config.ingress.config = serde_json::json!({
        "token": "opaque-secret",
        "port": 8787,
    });

    let debug = format!("{:?}", config);
    assert!(!debug.contains("argument-secret"));
    assert!(!debug.contains("opaque-secret"));
    assert!(debug.contains("<opaque: not displayed>"));
    assert!(debug.contains("args_count"));
    assert!(debug.contains("webui"));
}

#[test]
fn paths_must_not_contain_nul() {
    let mut config = Config {
        data_dir: PathBuf::from("data\u{0}"),
        ..Config::default()
    };
    assert!(config.validate().is_err());
    config.data_dir = PathBuf::from("data");

    config.ingress.command = Some(PathBuf::from("bin/webui\u{0}"));
    assert!(config.validate().is_err());
    config.ingress.command = None;

    config.ingress.cwd = Some(PathBuf::from("run\u{0}"));
    assert!(config.validate().is_err());
}

#[test]
fn load_does_not_create_directories() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("config.toml");
    fs::write(
        &path,
        "data_dir = \"state\"\nworkspace_dir = \"workspace\"\n",
    )
    .expect("write configuration");

    let config = Config::load(Some(path.as_path())).expect("configuration should load");
    assert_eq!(config.data_dir, directory.path().join("state"));
    assert!(!config.data_dir.exists());
    assert!(!config.workspace_dir.exists());
}

#[test]
fn provider_runtime_and_tools_defaults_are_unconfigured_and_bounded() {
    let config = Config::default();
    assert!(
        config.provider.is_none(),
        "no provider may be configured by default"
    );

    let runtime = crate::runtime::RuntimeSettings::default();
    assert_eq!(config.runtime.max_steps, runtime.max_steps);
    assert_eq!(config.runtime.max_tool_calls, runtime.max_tool_calls);
    assert_eq!(config.runtime.max_requests, runtime.max_requests);
    assert_eq!(config.runtime.max_turn_seconds, runtime.max_turn_seconds);
    assert_eq!(
        config.runtime.context_budget_tokens,
        runtime.context_budget_tokens
    );
    assert_eq!(config.runtime.empty_reply_limit, runtime.empty_reply_limit);
    assert_eq!(config.runtime.model_retry_limit, runtime.model_retry_limit);
    let runtime_json = serde_json::to_value(&config.runtime).unwrap();
    assert!(runtime_json.get("ai_approval").is_none());
    assert_eq!(
        config.runtime.approval_timeout_seconds,
        runtime.approval_timeout_seconds
    );

    let tools = crate::tools::ToolSettings::default();
    assert!(config.tools.executors.is_empty());
    assert_eq!(config.tools.timeout_ms, tools.timeout_ms);
    assert_eq!(config.tools.preview_bytes, tools.preview_bytes);
    assert_eq!(config.tools.max_output_bytes, tools.max_output_bytes);
    assert_eq!(config.tools.max_file_bytes, tools.max_file_bytes);
    assert!(config.validate().is_ok());

    // Omitted sections fall back to the same defaults.
    let omitted = parse("data_dir = \"/srv/pa\"\n");
    assert!(omitted.provider.is_none());
    assert_eq!(omitted.runtime.max_steps, config.runtime.max_steps);
    assert!(omitted.tools.executors.is_empty());
    assert!(omitted.validate().is_ok());
}

#[test]
fn provider_runtime_and_tools_sections_parse() {
    #[cfg(windows)]
    let sh_program = r"C:\Windows\System32\cmd.exe";
    #[cfg(not(windows))]
    let sh_program = "/bin/sh";
    let config = parse(&format!(
        r#"
[provider]
profile = "deep_seek"
base_url = "https://api.deepseek.com"
model = "deepseek-flash"
api_key_env = "PA_PROVIDER_API_KEY"
max_output_tokens = 4096

[runtime]
max_steps = 40
max_tool_calls = 80
max_requests = 120
max_turn_seconds = 900
context_budget_tokens = 65536
empty_reply_limit = 4
model_retry_limit = 3
approval_timeout_seconds = 600

[tools]
timeout_ms = 5000
preview_bytes = 4096
max_output_bytes = 65536
max_file_bytes = 1048576

[tools.executors.sh]
program = '{sh_program}'
env_allowlist = ["PATH"]
"#
    ));
    let provider = config.provider.as_ref().expect("provider should parse");
    assert!(matches!(
        provider.profile,
        crate::providers::chat::Profile::DeepSeek
    ));
    assert_eq!(provider.base_url, "https://api.deepseek.com");
    assert_eq!(provider.model, "deepseek-flash");
    assert_eq!(provider.api_key_env, "PA_PROVIDER_API_KEY");
    assert_eq!(provider.max_output_tokens, 4096);

    assert_eq!(config.runtime.max_steps, 40);
    assert_eq!(config.runtime.max_tool_calls, 80);
    assert_eq!(config.runtime.max_requests, 120);
    assert_eq!(config.runtime.max_turn_seconds, 900);
    assert_eq!(config.runtime.context_budget_tokens, Some(65536));
    assert_eq!(config.runtime.empty_reply_limit, 4);
    assert_eq!(config.runtime.model_retry_limit, 3);
    assert_eq!(config.runtime.approval_timeout_seconds, 600);

    assert_eq!(config.tools.timeout_ms, 5000);
    assert_eq!(config.tools.preview_bytes, 4096);
    assert_eq!(config.tools.max_output_bytes, 65536);
    assert_eq!(config.tools.max_file_bytes, 1048576);
    let executor = config.tools.executors.get("sh").expect("executor");
    assert_eq!(executor.program, PathBuf::from(sh_program));
    assert_eq!(executor.env_allowlist, vec!["PATH"]);
    assert!(config.validate().is_ok());

    let openai = parse(
        "[provider]\nprofile = \"open_ai\"\nbase_url = \"https://api.openai.com/v1\"\nmodel = \"gpt-4.1\"\napi_key_env = \"PA_PROVIDER_API_KEY\"\nmax_output_tokens = 4096\n",
    );
    assert!(matches!(
        openai.provider.as_ref().map(|p| p.profile),
        Some(crate::providers::chat::Profile::OpenAi)
    ));
    assert!(openai.validate().is_ok());
}

#[test]
fn open_ai_responses_profile_parses_rejects_reasoning_and_unknown_values() {
    let config = parse(
        "[provider]\nprofile = \"open_ai_responses\"\nbase_url = \"https://api.openai.com/v1\"\nmodel = \"gpt-5\"\nmax_output_tokens = 1024\n",
    );
    let provider = config.provider.as_ref().expect("provider should parse");
    assert_eq!(
        provider.profile,
        crate::providers::chat::Profile::OpenAiResponses
    );
    assert!(
        serde_json::to_string(provider)
            .unwrap()
            .contains("\"open_ai_responses\"")
    );
    config
        .validate()
        .expect("responses profile should validate");

    let reasoning = parse(
        "[provider]\nprofile = \"open_ai_responses\"\nbase_url = \"https://api.openai.com/v1\"\nthinking = true\n",
    );
    assert!(reasoning.validate().is_err());

    // Unknown profile values still fail closed at deserialization.
    assert!(
        toml::from_str::<Config>(
            "[provider]\nprofile = \"open_ai_responses_v2\"\nbase_url = \"https://api.openai.com/v1\"\n"
        )
        .is_err()
    );
}

#[test]
fn anthropic_messages_profile_parses_rejects_reasoning_and_unknown_values() {
    let config = parse(
        "[provider]\nprofile = \"anthropic_messages\"\nbase_url = \"https://api.anthropic.com/v1\"\nmodel = \"claude-test\"\nmax_output_tokens = 1024\n",
    );
    let provider = config.provider.as_ref().expect("provider should parse");
    assert_eq!(
        provider.profile,
        crate::providers::chat::Profile::AnthropicMessages
    );
    assert!(
        serde_json::to_string(provider)
            .unwrap()
            .contains("\"anthropic_messages\"")
    );
    config
        .validate()
        .expect("anthropic_messages profile should validate");

    let reasoning = parse(
        "[provider]\nprofile = \"anthropic_messages\"\nbase_url = \"https://api.anthropic.com/v1\"\nthinking = true\n",
    );
    assert!(reasoning.validate().is_err());

    // Unknown profile values still fail closed at deserialization.
    assert!(
        toml::from_str::<Config>(
            "[provider]\nprofile = \"anthropic_messages_v2\"\nbase_url = \"https://api.anthropic.com/v1\"\n"
        )
        .is_err()
    );
}

#[test]
fn invalid_section_fields_are_rejected_without_echoing_values() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = directory.path().join("config.toml");
    let marker = "SECRET-MARKER-4711";
    let documents = [
        "[runtime]\nauto_approve = true\n".to_owned(),
        format!(
            r#"[runtime]
approval_model = {{ provider_id = "{marker}", model_id = "former-model" }}
"#
        ),
        "[runtime]\nai_approval = true\n".to_owned(),
        format!(
            "[runtime]\nmax_steps = 32\nunknown_budget = \"{}\"\n",
            marker
        ),
        format!(
            "[tools]\ntimeout_ms = 30000\nunknown_limit = \"{}\"\n",
            marker
        ),
        format!("[provider]\nunknown_option = \"{}\"\n", marker),
        format!(
            "[tools.executors.sh]\nprogram = \"/bin/sh\"\nunknown_executor = \"{}\"\n",
            marker
        ),
    ];
    for document in documents {
        fs::write(&path, &document).expect("write configuration");
        let error = Config::load_with_env(Some(path.as_path()), |_| None)
            .expect_err("invalid field must be rejected");
        let message = error.to_string();
        assert!(!message.contains(marker));
        assert!(message.contains("invalid TOML"));
    }
}

#[test]
fn retired_runtime_budgets_are_accepted_but_not_validated() {
    let mut config = Config::default();
    config.runtime.max_steps = u32::MAX;
    config.runtime.max_tool_calls = u32::MAX;
    config.runtime.max_requests = u32::MAX;
    config.runtime.max_turn_seconds = u64::MAX;
    assert!(config.validate().is_ok());
    config.runtime = crate::runtime::RuntimeSettings::default();
    assert!(config.validate().is_ok());

    config.runtime.context_budget_tokens = Some(0);
    assert!(config.validate().is_err());
    config.runtime.context_budget_tokens = Some(32768);

    config.runtime.model_retry_limit = 11;
    assert!(config.validate().is_err());
    config.runtime.model_retry_limit = 2;

    config.runtime.approval_timeout_seconds = 0;
    assert!(config.validate().is_err());
    config.runtime.approval_timeout_seconds = 86_400;

    config.runtime.empty_reply_limit = 0;
    assert!(config.validate().is_err());
    config.runtime.empty_reply_limit = 3;
    assert!(config.validate().is_ok());
}

#[test]
fn invalid_tool_limits_and_executors_are_rejected() {
    let mut config = Config::default();

    for timeout in [0u64, 300_001] {
        config.tools.timeout_ms = timeout;
        let error = config.validate().expect_err("tool timeout must be bounded");
        assert!(error.to_string().contains("tools.timeout_ms"));
    }
    config.tools.timeout_ms = 30_000;

    config.tools.preview_bytes = 0;
    assert!(config.validate().is_err());
    config.tools.preview_bytes = 16_384;

    config.tools.max_output_bytes = 8_192;
    let error = config
        .validate()
        .expect_err("preview must fit inside the output budget");
    assert!(error.to_string().contains("tools.preview_bytes"));
    config.tools.max_output_bytes = 16 * 1024 * 1024 + 1;
    let error = config
        .validate()
        .expect_err("output budget must be bounded");
    assert!(error.to_string().contains("tools.max_output_bytes"));
    config.tools.max_output_bytes = 1_048_576;

    config.tools.max_file_bytes = 0;
    assert!(config.validate().is_err());
    config.tools.max_file_bytes = 64 * 1024 * 1024 + 1;
    let error = config.validate().expect_err("file budget must be bounded");
    assert!(error.to_string().contains("tools.max_file_bytes"));
    config.tools.max_file_bytes = 8_388_608;

    #[cfg(windows)]
    let abs_program = r"C:\Windows\System32\cmd.exe";
    #[cfg(not(windows))]
    let abs_program = "/bin/sh";

    for index in 0..65 {
        config.tools.executors.insert(
            format!("executor{index}"),
            crate::tools::ExecutorSpec {
                program: PathBuf::from(abs_program),
                env_allowlist: Vec::new(),
            },
        );
    }
    let error = config
        .validate()
        .expect_err("executor count must be bounded");
    assert!(error.to_string().contains("tools.executors"));
    config.tools.executors.clear();

    let spec = |program: PathBuf, env_allowlist: Vec<String>| crate::tools::ExecutorSpec {
        program,
        env_allowlist,
    };

    config
        .tools
        .executors
        .insert("sh".into(), spec(PathBuf::from("bin/sh"), Vec::new()));
    let error = config
        .validate()
        .expect_err("relative executor program must be rejected");
    assert!(error.to_string().contains("absolute path"));

    config
        .tools
        .executors
        .insert("sh".into(), spec(PathBuf::new(), Vec::new()));
    let error = config
        .validate()
        .expect_err("empty executor program must be rejected");
    assert!(error.to_string().contains("empty"));

    config.tools.executors.insert(
        "sh".into(),
        spec(PathBuf::from(format!("{abs_program}\u{0}")), Vec::new()),
    );
    let error = config
        .validate()
        .expect_err("NUL executor program must be rejected");
    assert!(error.to_string().contains("NUL"));

    config.tools.executors.insert(
        "sh".into(),
        spec(PathBuf::from(abs_program), vec![String::from("1PATH")]),
    );
    let error = config
        .validate()
        .expect_err("invalid environment name must be rejected");
    assert!(error.to_string().contains("env_allowlist"));
    assert!(!error.to_string().contains("1PATH"));

    config.tools.executors.insert(
        "sh".into(),
        spec(PathBuf::from(abs_program), vec![String::from("PATH")]),
    );
    assert!(config.validate().is_ok());

    config.tools.executors.insert(
        "bad/name".into(),
        spec(PathBuf::from(abs_program), Vec::new()),
    );
    let error = config
        .validate()
        .expect_err("invalid executor name must be rejected");
    assert!(error.to_string().contains("invalid name"));
}

#[test]
fn relative_executor_programs_anchor_to_the_configuration_directory() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let config_directory = directory.path().join("conf");
    fs::create_dir(&config_directory).expect("create configuration directory");
    let path = config_directory.join("config.toml");
    fs::write(
            &path,
            "data_dir = \"state\"\n\n[tools.executors.sh]\nprogram = \"bin/sh\"\nenv_allowlist = [\"PATH\"]\n",
        )
        .expect("write configuration");

    let config = Config::load(Some(path.as_path())).expect("configuration should load");
    assert_eq!(
        config.tools.executors["sh"].program,
        config_directory.join("bin").join("sh")
    );
    assert!(config.validate().is_ok());
}

#[test]
fn debug_summary_hides_provider_values_and_counts_executors() {
    let mut config = Config {
        provider: Some(crate::providers::chat::ProviderConfig {
            base_url: String::from("https://user:SECRET-URL-TOKEN@provider.example/v1"),
            model: String::from("secret-model-name"),
            api_key_env: String::from("SECRET_ENV_NAME"),
            ..crate::providers::chat::ProviderConfig::default()
        }),
        ..Config::default()
    };
    config.tools.executors.insert(
        "sh".into(),
        crate::tools::ExecutorSpec {
            program: PathBuf::from("/bin/sh"),
            env_allowlist: vec![String::from("PATH")],
        },
    );

    let debug = format!("{:?}", config);
    assert!(!debug.contains("SECRET-URL-TOKEN"));
    assert!(!debug.contains("provider.example"));
    assert!(!debug.contains("secret-model-name"));
    assert!(!debug.contains("SECRET_ENV_NAME"));
    assert!(!debug.contains("api.deepseek.com"));
    assert!(debug.contains("provider_configured"));
    assert!(debug.contains("tools_executor_count"));
    assert!(debug.contains("webui"));
    assert!(debug.contains("<opaque: not displayed>"));
}

#[test]
fn validation_does_not_read_the_environment_or_the_filesystem() {
    let missing_variable = "PA_CONFIG_TEST_PROVIDER_KEY_MISSING_9F3";
    assert!(std::env::var_os(missing_variable).is_none());

    let mut config = Config {
        provider: Some(crate::providers::chat::ProviderConfig {
            api_key_env: String::from(missing_variable),
            ..crate::providers::chat::ProviderConfig::default()
        }),
        ..Config::default()
    };
    // A missing variable is not an error: validate only checks syntax and
    // never reads the value the name refers to.
    assert!(config.validate().is_ok());

    // A nonexistent absolute program is also accepted; the ToolHost checks
    // the real filesystem when it starts.
    #[cfg(windows)]
    let missing_program = PathBuf::from(r"C:\definitely\not\present\pa-executor.exe");
    #[cfg(not(windows))]
    let missing_program = PathBuf::from("/definitely/not/present/pa-executor");
    config.tools.executors.insert(
        "missing".into(),
        crate::tools::ExecutorSpec {
            program: missing_program,
            env_allowlist: Vec::new(),
        },
    );
    assert!(config.validate().is_ok());

    // Provider errors are static and never echo the configured URL.
    config.provider = Some(crate::providers::chat::ProviderConfig {
        base_url: String::from("not-a-url-SECRET-PROVIDER-VALUE"),
        ..crate::providers::chat::ProviderConfig::default()
    });
    let error = config
        .validate()
        .expect_err("invalid provider URL must be rejected");
    let message = error.to_string();
    assert!(message.contains("provider"));
    assert!(!message.contains("SECRET-PROVIDER-VALUE"));
    assert!(!message.contains("not-a-url"));
}

#[cfg(unix)]
#[test]
fn shipped_example_configuration_remains_valid_without_a_provider() {
    let text = include_str!("../../../config/example.toml");
    let mut config = from_toml(text).expect("example configuration should parse");
    assert!(
        config.provider.is_none(),
        "the shipped example must stay in M0 mode"
    );
    // Anchor exactly as Config::load does for config/example.toml.
    config.anchor(Path::new("/srv/progressive-agent-config"));
    assert!(config.validate().is_ok());
    assert_eq!(
        config.tools.executors["sh"].program,
        PathBuf::from("/bin/sh")
    );
    assert_eq!(
        config.tools.executors["python3"].program,
        PathBuf::from("/usr/bin/python3")
    );
    assert_eq!(
        config.tools.executors["python3"].env_allowlist,
        vec!["PATH"]
    );
    // The shipped example opts in explicitly; the built-in default does not.
    assert!(crate::tools::ToolSettings::default().executors.is_empty());
}

#[cfg(unix)]
#[test]
fn shipped_default_configuration_remains_valid_without_a_provider() {
    let text = include_str!("../../../config/default.toml");
    let mut config = from_toml(text).expect("default configuration should parse");
    assert!(
        config.provider.is_none(),
        "the shipped default must stay in M0 mode"
    );
    config.anchor(Path::new("/srv/progressive-agent/config"));
    assert!(config.validate().is_ok());

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("default.toml");
    std::fs::write(&cfg_path, text).unwrap();
    let (_, origin) = Config::load_tracking_startup(Some(&cfg_path), |_| None).unwrap();
    assert!(
        !origin.explicit_data_dir,
        "shipped config/default.toml should leave data_dir unset so startup uses ~/.progressive-agent"
    );
    assert!(!origin.explicit_workspace);
}

#[test]
fn load_tracking_startup_distinguishes_explicit_data_dir_sources() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.toml");
    std::fs::write(&plain, "max_clients = 4\n").unwrap();
    let (_, origin) = Config::load_tracking_startup(Some(&plain), |_| None).unwrap();
    assert!(!origin.explicit_data_dir);
    assert!(!origin.explicit_workspace);

    let (_, env_origin) = Config::load_tracking_startup(Some(&plain), |name| {
        (name == "PA_DATA_DIR").then(|| dir.path().join("override").into_os_string())
    })
    .unwrap();
    assert!(env_origin.explicit_data_dir);

    let explicit = dir.path().join("explicit.toml");
    std::fs::write(&explicit, "data_dir = \"../custom\"\n").unwrap();
    let (_, explicit_origin) = Config::load_tracking_startup(Some(&explicit), |_| None).unwrap();
    assert!(explicit_origin.explicit_data_dir);

    let ws = dir.path().join("ws.toml");
    let ws_dir = dir.path().join("ws-state");
    let allowed = dir.path().join("allowed");
    std::fs::write(
        &ws,
        format!(
            "[workspaces]\ndata_dir = '{}'\nallowed_roots = ['{}']\n",
            ws_dir.display(),
            allowed.display()
        ),
    )
    .unwrap();
    let (_, ws_origin) = Config::load_tracking_startup(Some(&ws), |_| None).unwrap();
    assert!(ws_origin.explicit_data_dir);
}

#[test]
fn compaction_l2_enabled_defaults_true_and_parses_explicit_false() {
    let old = parse("[runtime.compaction]\nenabled = true\nl1_enabled = true");
    assert!(old.runtime.compaction.l2_enabled);
    let disabled = parse("[runtime.compaction]\nenabled = true\nl2_enabled = false");
    assert!(!disabled.runtime.compaction.l2_enabled);
}

#[test]
fn ingress_transport_defaults_to_stdio_and_toml_selects_known_modes() {
    assert_eq!(
        from_toml("").unwrap().ingress.transport,
        IngressTransport::Stdio
    );
    for (mode, expected) in [
        ("stdio", IngressTransport::Stdio),
        ("loopback", IngressTransport::Loopback),
    ] {
        let config = from_toml(&format!("[ingress]\ntransport = {mode:?}")).unwrap();
        config.validate().unwrap();
        assert_eq!(config.ingress.transport, expected);
    }
    assert!(from_toml("[ingress]\ntransport = \"loopback_v2\"").is_err());

    let config = Config::load_with_env(None, |name| {
        assert_ne!(name, crate::wire::loopback::ENV);
        None
    })
    .unwrap();
    assert_eq!(config.ingress.transport, IngressTransport::Stdio);
}

#[test]
fn ingress_transport_env_name_is_reserved_for_both_fields() {
    use crate::wire::loopback::ENV;

    for (toml, expected) in [
        (
            format!("[ingress]\nenv_allowlist = [{ENV:?}]"),
            "env_allowlist",
        ),
        (
            format!("[ingress.config]\ntoken_env = {ENV:?}"),
            "config.token_env",
        ),
    ] {
        let config = from_toml(&toml).unwrap();
        let error = config.ingress.validate_reserved_environment().unwrap_err();
        assert_eq!(error.field(), expected);
        assert!(config.validate().unwrap_err().to_string().contains(ENV));
    }

    let lower = ENV.to_ascii_lowercase();
    for toml in [
        format!("[ingress]\nenv_allowlist = [{lower:?}]"),
        format!("[ingress.config]\ntoken_env = {lower:?}"),
    ] {
        let config = from_toml(&toml).unwrap();
        assert_eq!(
            config.ingress.validate_reserved_environment().is_err(),
            cfg!(windows)
        );
    }
}

// ---------------------------------------------------------------------------
// Linux workspaces socket path budget and minimal context-window diagnostics.
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
#[test]
fn data_dir_length_is_bounded_by_the_linux_workspaces_socket_path() {
    // Implicit registry socket = <data_dir> + "/workspaces/workspaces.sock"
    // (+27). AF_UNIX sun_path allows 107 bytes excluding the NUL, so a data_dir
    // of 80 bytes is the largest that can bind and 81 already cannot.
    let mut config = Config {
        data_dir: PathBuf::from(format!("/{}", "a".repeat(79))),
        ..Config::default()
    };
    assert_eq!(config.data_dir.as_os_str().len(), 80);
    config
        .validate()
        .expect("80-byte data_dir must pass general validation");
    config
        .validate_workspaces_socket_paths(WorkspaceSocketPath::Implicit)
        .expect("80-byte data_dir must fit the implicit socket path");

    config.data_dir = PathBuf::from(format!("/{}", "a".repeat(80)));
    assert_eq!(config.data_dir.as_os_str().len(), 81);
    config
        .validate()
        .expect("length alone is not a general configuration error");
    let message = config
        .validate_workspaces_socket_paths(WorkspaceSocketPath::Implicit)
        .expect_err("81-byte data_dir must be rejected for the implicit socket path")
        .to_string();
    for expected in ["data_dir", "81", "80", "shorter"] {
        assert!(message.contains(expected), "{message}");
    }
    // The limit itself must be spelled out, not just the failure.
    assert!(message.contains("107"), "{message}");
}

#[cfg(target_os = "linux")]
#[test]
fn explicit_workspaces_data_dir_uses_its_own_socket_budget() {
    // [workspaces].data_dir is passed to the registry directly, so only
    // "/workspaces.sock" (+16) is appended: 91 bytes is the largest data_dir.
    let fits = format!("/{}", "b".repeat(90));
    assert_eq!(fits.len(), 91);
    let config = parse(&format!(
        "[workspaces]\ndata_dir = {fits:?}\nallowed_roots = [\"/projects\"]\n"
    ));
    config
        .validate()
        .expect("91-byte workspaces.data_dir must pass general validation");
    config
        .validate_workspaces_socket_paths(WorkspaceSocketPath::Explicit)
        .expect("91-byte workspaces.data_dir must fit the explicit socket path");

    let too_long = format!("/{}", "b".repeat(91));
    assert_eq!(too_long.len(), 92);
    let config = parse(&format!(
        "[workspaces]\ndata_dir = {too_long:?}\nallowed_roots = [\"/projects\"]\n"
    ));
    config
        .validate()
        .expect("length alone is not a general configuration error");
    let message = config
        .validate_workspaces_socket_paths(WorkspaceSocketPath::Explicit)
        .expect_err("92-byte workspaces.data_dir must be rejected for the explicit socket path")
        .to_string();
    for expected in ["workspaces.data_dir", "92", "91", "shorter"] {
        assert!(message.contains(expected), "{message}");
    }
}

#[cfg(not(target_os = "linux"))]
#[test]
fn long_data_dir_is_not_rejected_where_the_workspace_socket_is_unavailable() {
    // The workspaces service is Linux-only; other platforms keep the legacy
    // single workspace and must not inherit the AF_UNIX bound.
    let config = Config {
        data_dir: PathBuf::from(format!("/{}", "a".repeat(200))),
        ..Config::default()
    };
    config.validate().expect("general validation");
    for layout in [
        WorkspaceSocketPath::NotUsed,
        WorkspaceSocketPath::Implicit,
        WorkspaceSocketPath::Explicit,
    ] {
        config
            .validate_workspaces_socket_paths(layout)
            .expect("Linux socket budget must be a no-op off Linux");
    }
}

#[test]
fn startup_modes_select_the_workspaces_socket_layout() {
    use WorkspaceSocketPath::{Explicit, Implicit, NotUsed};
    // Default Linux Core and --headless bind <data_dir>/workspaces/workspaces.sock.
    assert_eq!(
        WorkspaceSocketPath::for_startup(false, false, false, false, true),
        Implicit
    );
    assert_eq!(
        WorkspaceSocketPath::for_startup(false, false, true, false, true),
        Implicit
    );
    // [workspaces] / --workspace-state select the explicit registry directory.
    assert_eq!(
        WorkspaceSocketPath::for_startup(false, false, false, true, true),
        Explicit
    );
    assert_eq!(
        WorkspaceSocketPath::for_startup(false, false, true, true, true),
        Explicit
    );
    // --legacy-single-workspace and workbench workers never bind it.
    assert_eq!(
        WorkspaceSocketPath::for_startup(false, true, false, false, true),
        NotUsed
    );
    assert_eq!(
        WorkspaceSocketPath::for_startup(true, false, false, true, true),
        NotUsed
    );
    // Non-Linux without [workspaces] keeps the legacy single-workspace path.
    assert_eq!(
        WorkspaceSocketPath::for_startup(false, false, false, false, false),
        NotUsed
    );
    // --check-config cannot be combined with --legacy-single-workspace,
    // --headless or --workbench-worker, so it passes the same false flags and
    // reports the mode it would start (Implicit above, or Explicit with
    // [workspaces]).
}

#[test]
fn legacy_single_workspace_is_not_rejected_for_a_long_data_dir() {
    let config = Config {
        data_dir: PathBuf::from(format!("/{}", "a".repeat(200))),
        ..Config::default()
    };
    config.validate().expect("general validation");
    let layout = WorkspaceSocketPath::for_startup(false, true, false, false, true);
    assert_eq!(layout, WorkspaceSocketPath::NotUsed);
    config
        .validate_workspaces_socket_paths(layout)
        .expect("legacy single-workspace startup binds no workspaces socket");
}

#[test]
fn context_window_diagnostics_flag_models_below_the_empty_history_envelope() {
    // The measured empty-history body (40,784 bytes) plus this fixture's
    // 1,024-token output reserve and the 256-byte estimator overhead is 42,064
    // tokens. 32K cannot reach the provider at all; 64K can.
    let config = parse(
        r#"
        [catalog]
        default = { provider_id = "a", model_id = "small" }

        [catalog.providers.a]
        name = "Mock provider"
        base_url = "https://example.invalid/v1"
        api_key_env = "PA_PROVIDER_API_KEY"

        [catalog.providers.a.models.small]
        wire_model = "small"
        context_window = 32768
        max_output_tokens = 1024

        [catalog.providers.a.models.fits]
        wire_model = "fits"
        context_window = 65536
        max_output_tokens = 1024
        "#,
    );
    config.validate().expect("catalog should validate");

    let diagnostics = config
        .context_window_diagnostics()
        .expect("diagnostics should be computable");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    let message = &diagnostics[0];
    for expected in ["a/small", "context_window=32768", "42064", "tool set"] {
        assert!(message.contains(expected), "{message}");
    }
    assert!(!diagnostics.iter().any(|item| item.contains("a/fits")));
}

#[test]
fn default_configuration_has_no_context_window_diagnostics() {
    assert!(
        Config::default()
            .context_window_diagnostics()
            .expect("diagnostics should be computable")
            .is_empty()
    );
}
