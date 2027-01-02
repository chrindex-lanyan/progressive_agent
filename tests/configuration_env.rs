//! Configuration environment-layer contract.
//!
//! The layering rule is built-in defaults < TOML < process environment <
//! session settings, limited to the fields each layer owns. These tests use
//! the injected lookup seam instead of mutating the process environment, so
//! they are safe to run in parallel and never touch a credential value.
//!
//! No test here starts a service. The two subprocess cases run the real
//! `--check-config` path with a cleared environment and fake configuration
//! variables, and the replay-verification case proves the offline bundle path
//! still returns before any configuration/environment parsing.

use progressive_agent::config::{CONFIGURATION_ENV_NAMES, Config};
use progressive_agent::prompts::{PromptSource, resolve};
use progressive_agent::providers::chat::Profile;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn lookup<'a>(vars: &'a [(&'a str, &'a str)]) -> impl FnMut(&str) -> Option<OsString> + 'a {
    move |name| {
        for (key, value) in vars {
            if *key == name {
                return Some(OsString::from(*value));
            }
        }
        None
    }
}

fn load_env(vars: &[(&str, &str)]) -> Result<Config, String> {
    Config::load_with_env(None, lookup(vars)).map_err(|error| error.to_string())
}

fn load_env_file(path: &Path, vars: &[(&str, &str)]) -> Result<Config, String> {
    Config::load_with_env(Some(path), lookup(vars)).map_err(|error| error.to_string())
}

fn write(path: &Path, text: &str) {
    fs::write(path, text).expect("write fixture");
}

const CATALOG: &str = r#"
[catalog.providers.local]
name = "Local fixture"
profile = "open_ai"
base_url = "http://127.0.0.1:1/v1"
api_key_env = "PA_TEST_CONFIG_REFERENCE_ABSENT"

[catalog.providers.local.models.fast]
wire_model = "fixture/model"
context_window = 32768
max_output_tokens = 1024
"#;

#[test]
fn durable_config_downgrades_legacy_search_allow_only_in_memory() {
    use sha2::{Digest, Sha256};
    let legacy_hash = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(
                "pa-search-trust-v1",
                "search",
                Profile::DeepSeek,
                "https://search.example/v1/tools/search"
            ))
            .unwrap()
        )
    );
    let text = format!(
        r#"
[catalog.providers.search]
profile = "deep_seek"
web_search = true
base_url = "https://search.example/v1/"
web_search_policy = {{ mode = "allow", binding_sha256 = "{legacy_hash}" }}
proxy = {{ url_env = "PA_UNRESOLVED_PROXY" }}
headers = {{ X-Scope = {{ value_env = "PA_UNRESOLVED_HEADER" }} }}
"#
    );
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("core.toml");
    write(&path, &text);
    // Plain decoding/new catalog validation stays strict; only durable load
    // recognizes the precise legacy identity and downgrades it to Ask.
    let raw: Config = toml::from_str(&text).unwrap();
    assert!(raw.validate().is_err());
    let loaded = Config::load_with_env(Some(&path), |name| {
        assert!(CONFIGURATION_ENV_NAMES.contains(&name));
        None
    })
    .unwrap();
    loaded.validate().unwrap();
    assert!(
        loaded.catalog.providers["search"]
            .web_search_policy
            .is_none()
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
    for invalid in [
        text.replace(&legacy_hash, &"0".repeat(64)),
        text.replace("web_search = true", "web_search = false"),
        text.replace("web_search = true", "web_search = true\nenabled = false"),
        text.replace("PA_UNRESOLVED_HEADER", "INVALID-ENV"),
    ] {
        write(&path, &invalid);
        let config = load_env_file(&path, &[]).unwrap();
        assert!(config.validate().is_err());
        assert!(
            config.catalog.providers["search"]
                .web_search_policy
                .is_some()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
    }
    let invalid = text.replace("value_env", "value");
    write(&path, &invalid);
    assert!(load_env_file(&path, &[]).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
}

#[test]
fn environment_overrides_toml_after_one_shared_anchor() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let configuration_directory = temporary.path().join("conf");
    fs::create_dir(&configuration_directory).expect("configuration directory");
    let path = configuration_directory.join("core.toml");
    write(
        &path,
        r#"
data_dir = "file-data"
workspace_dir = "../file-workspace"
max_clients = 2
log_level = "warn"

[runtime]
empty_reply_limit = 10
context_budget_tokens = 4096

[prompts]
global = "file-global"
"#,
    );

    let config = load_env_file(
        &path,
        &[
            ("PA_DATA_DIR", "env-data"),
            ("PA_WORKSPACE_DIR", "../env-workspace"),
            ("PA_MAX_CLIENTS", "7"),
            ("PA_LOG_LEVEL", "debug"),
            ("PA_RUNTIME_CONTEXT_BUDGET_TOKENS", "8192"),
            ("PA_RUNTIME_APPROVAL_TIMEOUT_SECONDS", "120"),
            ("PA_PROMPT_GLOBAL", ""),
        ],
    )
    .expect("configuration should load");

    assert_eq!(config.data_dir, configuration_directory.join("env-data"));
    assert_eq!(config.workspace_dir, temporary.path().join("env-workspace"));
    assert_eq!(config.max_clients, 7);
    assert_eq!(config.log_level, "debug");
    assert_eq!(config.runtime.empty_reply_limit, 10);
    assert_eq!(config.runtime.context_budget_tokens, Some(8192));
    assert_eq!(config.runtime.approval_timeout_seconds, 120);
    assert_eq!(config.prompts.global.as_deref(), Some(""));
    assert_eq!(config.prompts.workspace, None);

    let resolved = resolve(&config.prompts, None).expect("prompt resolves");
    assert_eq!(resolved.source, PromptSource::Global);
    assert_eq!(resolved.content, "");

    config.validate().expect("configuration should validate");
}

#[test]
fn absent_environment_keeps_the_toml_values() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let configuration_directory = temporary.path().join("conf");
    fs::create_dir(&configuration_directory).expect("configuration directory");
    let path = configuration_directory.join("core.toml");
    write(
        &path,
        r#"
data_dir = "state"
workspace_dir = "../workspace"
max_clients = 3
log_level = "error"

[runtime]
empty_reply_limit = 9

[prompts]
workspace = "workspace prompt"
"#,
    );

    let config = load_env_file(&path, &[]).expect("configuration should load");
    assert_eq!(config.data_dir, configuration_directory.join("state"));
    assert_eq!(config.workspace_dir, temporary.path().join("workspace"));
    assert_eq!(config.max_clients, 3);
    assert_eq!(config.log_level, "error");
    assert_eq!(config.runtime.empty_reply_limit, 9);
    assert_eq!(config.prompts.global, None);
    assert_eq!(
        config.prompts.workspace.as_deref(),
        Some("workspace prompt")
    );
    config.validate().expect("configuration should validate");
}

#[test]
fn environment_paths_without_a_file_anchor_to_the_current_directory() {
    let current = std::env::current_dir().expect("current directory");
    let config = load_env(&[
        ("PA_DATA_DIR", "env-state"),
        ("PA_WORKSPACE_DIR", "env-workspace"),
    ])
    .expect("configuration should load");

    assert_eq!(config.data_dir, current.join("env-state"));
    assert_eq!(config.workspace_dir, current.join("env-workspace"));
    assert!(!config.data_dir.exists());
    assert!(!config.workspace_dir.exists());
    config.validate().expect("configuration should validate");
}

#[test]
fn lookup_is_called_only_for_allowlisted_configuration_names() {
    let mut observed = Vec::new();
    let config = Config::load_with_env(None, |name| -> Option<OsString> {
        observed.push(name.to_owned());
        None
    })
    .expect("configuration should load");

    let expected: Vec<String> = CONFIGURATION_ENV_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    assert_eq!(observed, expected);
    for removed in ["PA_RUNTIME_AI_APPROVAL", "PA_RUNTIME_AUTO_APPROVAL"] {
        assert!(!observed.iter().any(|name| name == removed));
    }
    for credential in ["PA_PROVIDER_API_KEY", "PA_DEBUG_UI_TOKEN"] {
        assert!(
            !observed.iter().any(|name| name == credential),
            "the credential variable {credential} must never be queried"
        );
    }
    assert!(config.provider.is_none());
}

#[test]
fn invalid_environment_values_are_static_and_never_echoed() {
    const MARKER: &str = "CONFIG-VALUE-MUST-NOT-APPEAR";
    let check = |vars: &[(&str, &str)], name: &str| {
        let error = load_env(vars).expect_err("invalid environment must be rejected");
        assert!(error.contains(name), "expected {name} in: {error}");
        assert!(!error.contains(MARKER), "value leaked in: {error}");
    };

    check(&[("PA_MAX_CLIENTS", MARKER)], "PA_MAX_CLIENTS");
    check(&[("PA_DATA_DIR", "")], "PA_DATA_DIR");
    check(&[("PA_WORKSPACE_DIR", "")], "PA_WORKSPACE_DIR");
    check(
        &[("PA_RUNTIME_CONTEXT_BUDGET_TOKENS", MARKER)],
        "PA_RUNTIME_CONTEXT_BUDGET_TOKENS",
    );
    check(&[("PA_PROVIDER_PROFILE", MARKER)], "PA_PROVIDER_PROFILE");
    check(
        &[("PA_PROVIDER_API_KEY_ENV", "not-a-name")],
        "PA_PROVIDER_API_KEY_ENV",
    );
    check(
        &[("PA_INGRESS_CONFIG_JSON", "not-json")],
        "PA_INGRESS_CONFIG_JSON",
    );
    check(
        &[("PA_INGRESS_CONFIG_JSON", "[1,2,3]")],
        "PA_INGRESS_CONFIG_JSON",
    );
}

#[test]
fn retired_runtime_environment_names_are_ignored() {
    let config = load_env(&[
        ("PA_RUNTIME_MAX_STEPS", "not-a-number"),
        ("PA_RUNTIME_MAX_TOOL_CALLS", "not-a-number"),
        ("PA_RUNTIME_MAX_MODEL_REQUESTS", "not-a-number"),
        ("PA_RUNTIME_MAX_TURN_SECONDS", "not-a-number"),
    ])
    .expect("retired names are not parsed");
    assert_eq!(config.runtime.max_steps, 0);
    assert_eq!(config.runtime.max_tool_calls, 0);
    assert_eq!(config.runtime.max_requests, 0);
    assert_eq!(config.runtime.max_turn_seconds, 0);
}

#[test]
fn oversized_strings_are_rejected_by_name() {
    let prompt = "x".repeat(128 * 1024 + 1);
    let error = Config::load_with_env(None, |name| {
        (name == "PA_PROMPT_GLOBAL").then(|| OsString::from(prompt.as_str()))
    })
    .expect_err("oversized prompt must be rejected")
    .to_string();
    assert!(error.contains("PA_PROMPT_GLOBAL"));
    assert!(!error.contains("xxxx"));

    let json = format!("{{\"padding\":\"{}\"}}", "y".repeat(64 * 1024));
    let error = Config::load_with_env(None, |name| {
        (name == "PA_INGRESS_CONFIG_JSON").then(|| OsString::from(json.as_str()))
    })
    .expect_err("oversized ingress configuration must be rejected")
    .to_string();
    assert!(error.contains("PA_INGRESS_CONFIG_JSON"));
    assert!(!error.contains("yyyy"));
}

#[cfg(unix)]
#[test]
fn non_utf8_environment_is_rejected_by_name() {
    use std::os::unix::ffi::OsStringExt;

    let error = Config::load_with_env(None, |name| {
        (name == "PA_DATA_DIR").then(|| OsString::from_vec(vec![0xff, 0xfe]))
    })
    .expect_err("non-UTF-8 must be rejected")
    .to_string();
    assert!(error.contains("PA_DATA_DIR"));
    assert!(error.contains("UTF-8"));
}

#[test]
fn legacy_provider_environment_uses_a_reference_name_not_a_key_value() {
    let mut observed = Vec::new();
    let config = Config::load_with_env(None, |name| {
        observed.push(name.to_owned());
        match name {
            "PA_PROVIDER_PROFILE" => Some(OsString::from("open_ai")),
            // Loopback-only fixture origin; no request is ever made.
            "PA_PROVIDER_BASE_URL" => Some(OsString::from("http://127.0.0.1:1/v1")),
            "PA_PROVIDER_MODEL" => Some(OsString::from("env-model")),
            "PA_PROVIDER_API_KEY_ENV" => Some(OsString::from("PA_TEST_CONFIG_REFERENCE_ABSENT")),
            "PA_PROVIDER_CONNECT_TIMEOUT_MS" => Some(OsString::from("1234")),
            "PA_PROVIDER_IDLE_TIMEOUT_MS" => Some(OsString::from("2345")),
            "PA_PROVIDER_TOTAL_TIMEOUT_MS" => Some(OsString::from("3456")),
            _ => None,
        }
    })
    .expect("configuration should load");

    let provider = config.provider.as_ref().expect("provider from environment");
    assert_eq!(provider.profile, Profile::OpenAi);
    assert_eq!(provider.base_url, "http://127.0.0.1:1/v1");
    assert_eq!(provider.model, "env-model");
    assert_eq!(provider.api_key_env, "PA_TEST_CONFIG_REFERENCE_ABSENT");
    assert_eq!(provider.connect_timeout_ms, 1234);
    assert_eq!(provider.idle_timeout_ms, 2345);
    assert_eq!(provider.total_timeout_ms, 3456);
    config.validate().expect("configuration should validate");
    assert!(
        !observed.iter().any(|name| name == "PA_PROVIDER_API_KEY"),
        "a key value must never be a configuration input"
    );
}

#[test]
fn responses_profile_environment_value_is_accepted_and_profile_bound_is_32_bytes() {
    let config = load_env(&[
        ("PA_PROVIDER_PROFILE", "open_ai_responses"),
        ("PA_PROVIDER_BASE_URL", "http://127.0.0.1:1/v1"),
        ("PA_PROVIDER_MODEL", "env-responses-model"),
    ])
    .expect("responses profile should load");
    let provider = config.provider.as_ref().expect("provider from environment");
    assert_eq!(provider.profile, Profile::OpenAiResponses);
    assert_eq!(provider.model, "env-responses-model");
    provider
        .validate()
        .expect("responses profile should validate");
    // The raised bound accepts the 17-byte value; an over-bound value is
    // rejected by name without echoing the configured text.
    assert_eq!("open_ai_responses".len(), 17);
    let over = "x".repeat(33);
    let error = load_env(&[("PA_PROVIDER_PROFILE", over.as_str())])
        .expect_err("over-bound profile must be rejected");
    assert!(error.contains("PA_PROVIDER_PROFILE"));
    assert!(!error.contains(&over));

    // Unknown profiles still fail closed and old values keep their meaning.
    let error = load_env(&[("PA_PROVIDER_PROFILE", "open_ai_responses_v2")])
        .expect_err("unknown profile must be rejected");
    assert!(error.contains("PA_PROVIDER_PROFILE"));
    for (value, expected) in [
        ("open_ai", Profile::OpenAi),
        ("deep_seek", Profile::DeepSeek),
    ] {
        let config = load_env(&[
            ("PA_PROVIDER_PROFILE", value),
            ("PA_PROVIDER_BASE_URL", "http://127.0.0.1:1"),
        ])
        .expect("old profile values keep loading");
        assert_eq!(config.provider.unwrap().profile, expected);
    }
}

#[test]
fn anthropic_messages_profile_environment_value_is_accepted_and_unknown_values_fail_closed() {
    let config = load_env(&[
        ("PA_PROVIDER_PROFILE", "anthropic_messages"),
        ("PA_PROVIDER_BASE_URL", "http://127.0.0.1:1/v1"),
        ("PA_PROVIDER_MODEL", "claude-env-model"),
    ])
    .expect("anthropic_messages profile should load");
    let provider = config.provider.as_ref().expect("provider from environment");
    assert_eq!(provider.profile, Profile::AnthropicMessages);
    assert_eq!(provider.model, "claude-env-model");
    provider
        .validate()
        .expect("anthropic_messages profile should validate");
    assert_eq!("anthropic_messages".len(), 18);

    // Unknown values still fail closed and existing values keep their meaning.
    let error = load_env(&[("PA_PROVIDER_PROFILE", "anthropic_messages_v2")])
        .expect_err("unknown profile must be rejected");
    assert!(error.contains("PA_PROVIDER_PROFILE"));
    assert!(!error.contains("anthropic_messages_v2"));
    for (value, expected) in [
        ("open_ai", Profile::OpenAi),
        ("deep_seek", Profile::DeepSeek),
        ("open_ai_responses", Profile::OpenAiResponses),
    ] {
        let config = load_env(&[
            ("PA_PROVIDER_PROFILE", value),
            ("PA_PROVIDER_BASE_URL", "http://127.0.0.1:1"),
        ])
        .expect("known profile values keep loading");
        assert_eq!(config.provider.unwrap().profile, expected);
    }
}

#[test]
fn catalog_pair_selects_only_declared_models_and_requires_both_variables() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let path = temporary.path().join("core.toml");
    write(&path, CATALOG);

    let error = load_env_file(&path, &[("PA_MODEL_PROVIDER", "local")])
        .expect_err("a lone provider id must be rejected");
    assert!(error.contains("PA_MODEL_PROVIDER"));
    assert!(error.contains("PA_MODEL_ID"));

    let config = load_env_file(
        &path,
        &[("PA_MODEL_PROVIDER", "local"), ("PA_MODEL_ID", "fast")],
    )
    .expect("configuration should load");
    let selection = config
        .catalog
        .default
        .as_ref()
        .expect("environment selection");
    assert_eq!(selection.provider_id, "local");
    assert_eq!(selection.model_id, "fast");
    config.validate().expect("configuration should validate");
    let catalog = config.effective_catalog().expect("effective catalog");
    assert!(catalog.resolve(selection).is_ok());

    let unknown = load_env_file(
        &path,
        &[
            ("PA_MODEL_PROVIDER", "local"),
            ("PA_MODEL_ID", "missing-model"),
        ],
    )
    .expect("the pair is syntactically applied");
    let error = unknown
        .validate()
        .expect_err("an undeclared model must not validate")
        .to_string();
    assert!(error.contains("catalog"));
    assert!(!error.contains("missing-model"));
}

#[test]
fn catalog_pair_and_legacy_provider_are_rejected_instead_of_silently_mixed() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let path = temporary.path().join("core.toml");

    let error = load_env(&[("PA_MODEL_PROVIDER", "local"), ("PA_MODEL_ID", "fast")])
        .expect_err("an empty catalog cannot satisfy a pair");
    assert!(error.contains("[catalog]"));

    write(
        &path,
        r#"
[provider]
profile = "open_ai"
base_url = "http://127.0.0.1:1/v1"
model = "fixture-model"
api_key_env = "PA_TEST_CONFIG_REFERENCE_ABSENT"
"#,
    );
    let error = load_env_file(
        &path,
        &[("PA_MODEL_PROVIDER", "local"), ("PA_MODEL_ID", "fast")],
    )
    .expect_err("pair plus legacy [provider] must be rejected");
    assert!(error.contains("legacy [provider]"));

    let error = load_env_file(&path, &[("PA_MODEL_PROVIDER", "local")])
        .expect_err("an incomplete pair must be rejected");
    assert!(error.contains("PA_MODEL_ID"));

    write(&path, CATALOG);
    let error = load_env_file(&path, &[("PA_PROVIDER_MODEL", "env-model")])
        .expect_err("legacy override plus catalog must be rejected");
    assert!(error.contains("[catalog]"));

    let error = load_env(&[
        ("PA_PROVIDER_MODEL", "env-model"),
        ("PA_MODEL_PROVIDER", "local"),
        ("PA_MODEL_ID", "fast"),
    ])
    .expect_err("the two override families must not be mixed");
    assert!(error.contains("PA_PROVIDER_*"));
}

#[test]
fn ingress_json_environment_replaces_the_opaque_object_verbatim() {
    let config = load_env(&[(
        "PA_INGRESS_CONFIG_JSON",
        r#"{"bind":"127.0.0.1","port":9001,"token_env":"SOME_REFERENCE","unknown":{"a":[1,2]}}"#,
    )])
    .expect("configuration should load");

    assert_eq!(config.ingress.config["bind"], "127.0.0.1");
    assert_eq!(config.ingress.config["port"], 9001);
    assert_eq!(config.ingress.config["token_env"], "SOME_REFERENCE");
    assert_eq!(config.ingress.config["unknown"]["a"][1], 2);
    assert!(
        config.ingress.config.get("idle_timeout_seconds").is_none(),
        "the environment object replaces, rather than merges with, the default"
    );
    config.validate().expect("configuration should validate");
}

#[test]
fn export_ttl_environment_is_applied() {
    let config =
        load_env(&[("PA_EXPORTS_TTL_SECONDS", "7200")]).expect("configuration should load");
    assert_eq!(config.exports.ttl_seconds, 7200);
    config.validate().expect("configuration should validate");
}

#[test]
fn journal_cache_budget_defaults_toml_and_environment_precedence() {
    const ENV: &str = "PA_STORAGE_JOURNAL_CACHE_MAX_BYTES";
    assert_eq!(
        load_env(&[]).unwrap().storage.journal_cache_max_bytes,
        64 * 1024 * 1024
    );
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("core.toml");
    write(&path, "[storage]\njournal_cache_max_bytes = 8192\n");
    assert_eq!(
        load_env_file(&path, &[])
            .unwrap()
            .storage
            .journal_cache_max_bytes,
        8192
    );
    assert_eq!(
        load_env_file(&path, &[(ENV, "4096")])
            .unwrap()
            .storage
            .journal_cache_max_bytes,
        4096
    );
    let disabled = load_env_file(&path, &[(ENV, "0")]).unwrap();
    assert_eq!(disabled.storage.journal_cache_max_bytes, 0);
    disabled.validate().unwrap();
    // Match the existing shared unsigned parser, which accepts a leading +.
    assert_eq!(
        load_env(&[(ENV, "+1")])
            .unwrap()
            .storage
            .journal_cache_max_bytes,
        1
    );
}

#[test]
fn journal_mapping_budget_defaults_and_checks_effective_bytes() {
    const ENV: &str = "PA_STORAGE_JOURNAL_MAP_MAX_BYTES";
    assert_eq!(
        load_env(&[]).unwrap().storage.journal_map_max_bytes,
        4_u64 << 30
    );
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("core.toml");
    write(&path, "[storage]\njournal_map_max_bytes = 268435456\n");
    let config = load_env_file(&path, &[]).unwrap();
    config.validate().unwrap();
    assert_eq!(config.storage.journal_map_max_bytes, 256 << 20);
    let config = load_env_file(&path, &[(ENV, "34359738368")]).unwrap();
    config.validate().unwrap();
    assert_eq!(config.storage.journal_map_max_bytes, 32_u64 << 30);
    assert_eq!(config.storage.journal_cache_max_bytes, 64 << 20);
    for invalid in ["0", "268435455", "34359738369"] {
        let config = load_env(&[(ENV, invalid)]).unwrap();
        assert!(config.validate().is_err());
        write(
            &path,
            &format!("[storage]\njournal_map_max_bytes = {invalid}\n"),
        );
        assert!(load_env_file(&path, &[]).unwrap().validate().is_err());
    }
    assert!(load_env(&[(ENV, "4GB")]).unwrap_err().contains(ENV));
}

#[test]
fn journal_cache_budget_rejects_invalid_numbers_and_unknown_settings() {
    const ENV: &str = "PA_STORAGE_JOURNAL_CACHE_MAX_BYTES";
    for value in [
        "-1",
        "1.5",
        "",
        " 1",
        "18446744073709551616",
        "secret-sentinel",
    ] {
        let error = load_env(&[(ENV, value)]).unwrap_err();
        assert!(error.contains(ENV));
        assert!(!error.contains("secret-sentinel"));
    }
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("core.toml");
    for settings in [
        "journal_cache_max_bytes = -1",
        "journal_cache_max_bytes = 1.5",
        "journal_cache_max_bytes = 18446744073709551616",
        "journal_cache_max_byte = 10",
    ] {
        write(&path, &format!("[storage]\n{settings}\n"));
        assert!(load_env_file(&path, &[]).is_err());
    }
}

fn run_agent(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_progressive-agent"));
    command.args(args).current_dir(cwd).env_clear();
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("spawn the Core binary")
}

#[test]
fn check_config_applies_environment_without_creating_files_or_starting_services() {
    const POISON: &str = "CREDENTIAL-VALUE-MUST-NOT-BE-READ";
    let temporary = tempfile::tempdir().expect("temporary directory");
    let path = temporary.path().join("core.toml");
    write(
        &path,
        "data_dir = \"data\"\nworkspace_dir = \"workspace\"\n",
    );

    let output = run_agent(
        temporary.path(),
        &[
            "--config",
            path.to_str().expect("UTF-8 fixture path"),
            "--check-config",
        ],
        &[
            ("PA_MAX_CLIENTS", "9"),
            ("PA_LOG_LEVEL", "warn"),
            ("PA_PROVIDER_API_KEY", POISON),
            ("PA_DEBUG_UI_TOKEN", POISON),
        ],
    );

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("logical client limit=9"));
    assert!(
        !stdout.contains(POISON),
        "credential value leaked to stdout"
    );
    assert!(
        !stderr.contains(POISON),
        "credential value leaked to stderr"
    );
    assert!(!temporary.path().join("data").exists());
    assert!(!temporary.path().join("workspace").exists());
    assert!(!temporary.path().join("data").join("logs").exists());
}

#[test]
fn check_config_rejects_bad_environment_without_echoing_or_creating_files() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let path = temporary.path().join("core.toml");
    write(
        &path,
        "data_dir = \"data\"\nworkspace_dir = \"workspace\"\n",
    );

    let output = run_agent(
        temporary.path(),
        &[
            "--config",
            path.to_str().expect("UTF-8 fixture path"),
            "--check-config",
        ],
        &[("PA_RUNTIME_CONTEXT_BUDGET_TOKENS", "not-a-number")],
    );

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("PA_RUNTIME_CONTEXT_BUDGET_TOKENS"),
        "stderr: {stderr}"
    );
    assert!(!stderr.contains("not-a-number"), "value leaked: {stderr}");
    assert!(!temporary.path().join("data").exists());
    assert!(!temporary.path().join("workspace").exists());
}

#[test]
fn check_config_applies_bounds_validation_to_environment_numbers() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let path = temporary.path().join("core.toml");
    write(&path, "");

    let output = run_agent(
        temporary.path(),
        &[
            "--config",
            path.to_str().expect("UTF-8 fixture path"),
            "--check-config",
        ],
        &[("PA_RUNTIME_CONTEXT_BUDGET_TOKENS", "0")],
    );

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("runtime settings are invalid"),
        "stderr: {stderr}"
    );
}

#[test]
fn verify_export_returns_before_any_configuration_environment_parsing() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let missing = temporary.path().join("missing-data-dir");

    let output = run_agent(
        temporary.path(),
        &["--asset-gc", missing.to_str().expect("UTF-8 fixture path")],
        &[("PA_MAX_CLIENTS", "not-a-number")],
    );

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.is_empty(),
        "stderr should report missing data directory: {stderr}"
    );
    assert!(
        !stderr.contains("PA_MAX_CLIENTS"),
        "configuration environment was parsed before the offline path: {stderr}"
    );
}

#[test]
fn shipped_example_passes_check_config_with_python3_and_sh_executors() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    // run_agent clears HOME. Give the example its normal account directory
    // so a deep checkout does not consume the Linux socket path budget.
    #[cfg(target_os = "linux")]
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let output = run_agent(
        root,
        &["--config", "config/example.toml", "--check-config"],
        &[
            #[cfg(target_os = "linux")]
            ("HOME", home.path().to_str().unwrap()),
        ],
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Core configuration valid"));
}

#[test]
fn pa_data_dir_overrides_workspaces_data_dir_after_anchoring() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("allowed");
    let toml_ws = dir.path().join("toml-ws");
    let env_abs = dir.path().join("env-abs");
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "[workspaces]\ndata_dir = '{}'\nallowed_roots = ['{}']\n",
            toml_ws.display(),
            root.display()
        ),
    )
    .expect("write config");

    let cfg_abs = load_env_file(&cfg_path, &[("PA_DATA_DIR", env_abs.to_str().unwrap())])
        .expect("absolute PA_DATA_DIR should load");
    assert_eq!(cfg_abs.data_dir, env_abs);
    assert_eq!(cfg_abs.workspaces.as_ref().unwrap().data_dir, env_abs);
    cfg_abs.validate().expect("absolute override must validate");

    let cfg_rel = load_env_file(&cfg_path, &[("PA_DATA_DIR", "env-rel")])
        .expect("relative PA_DATA_DIR should load");
    let expected_rel = dir.path().join("env-rel");
    assert_eq!(cfg_rel.data_dir, expected_rel);
    assert_eq!(cfg_rel.workspaces.as_ref().unwrap().data_dir, expected_rel);
    cfg_rel
        .validate()
        .expect("anchored relative override must validate");
}

#[test]
fn no_config_argument_loads_config_default_toml_when_present() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let config_dir = temporary.path().join("config");
    std::fs::create_dir_all(&config_dir).expect("create config directory");
    std::fs::write(config_dir.join("default.toml"), "max_clients = 7\n")
        .expect("write default config");

    let output = run_agent(temporary.path(), &["--check-config"], &[]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("logical client limit=7"),
        "stdout: {stdout}"
    );

    let explicit = temporary.path().join("explicit.toml");
    std::fs::write(&explicit, "max_clients = 5\n").expect("write explicit config");
    let output = run_agent(
        temporary.path(),
        &[
            "--config",
            explicit.to_str().expect("UTF-8 fixture path"),
            "--check-config",
        ],
        &[],
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("logical client limit=5"),
        "stdout: {stdout}"
    );
}

#[test]
fn missing_config_default_toml_keeps_builtin_defaults() {
    let temporary = tempfile::tempdir().expect("temporary directory");
    let output = run_agent(temporary.path(), &["--check-config"], &[]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("logical client limit=4"),
        "stdout: {stdout}"
    );
}
