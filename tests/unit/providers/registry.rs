use super::super::catalog::{ModelDefinition, ProviderDefinition};
use super::super::chat::{HeaderValueSource, Profile, ProxyConfig, models_endpoint};
use super::*;
use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::Path;
use std::sync::Barrier;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const SECRET: &str = "registry-fake-secret-must-not-leak";

fn selection(provider: &str, model: &str) -> ModelSelection {
    ModelSelection {
        provider_id: provider.into(),
        model_id: model.into(),
    }
}

fn catalog() -> ProviderCatalog {
    let provider = ProviderDefinition {
        base_url: "http://127.0.0.1:9/v1/".into(),
        api_key_env: "REGISTRY_FIRST_KEY".into(),
        models: BTreeMap::from([
            ("small".into(), ModelDefinition::default()),
            (
                "large".into(),
                ModelDefinition {
                    wire_model: "vendor/large".into(),
                    ..ModelDefinition::default()
                },
            ),
        ]),
        ..ProviderDefinition::default()
    };
    let mut second = provider.clone();
    second.api_key_env = "REGISTRY_SECOND_KEY".into();
    ProviderCatalog {
        default: Some(selection("first", "small")),
        providers: BTreeMap::from([("first".into(), provider), ("second".into(), second)]),
    }
}

fn recording_registry(catalog: ProviderCatalog) -> (ProviderRegistry, Arc<Mutex<Vec<String>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let registry = ProviderRegistry::with_test_lookup(
        catalog,
        Arc::new(move |name| {
            seen.lock().unwrap().push(name.to_owned());
            Some(SECRET.into())
        }),
    )
    .unwrap();
    (registry, calls)
}

fn v2_provider() -> ProviderDefinition {
    ProviderDefinition {
        profile: Profile::OpenAi,
        base_url: "https://example.org/private".into(),
        plugin: Some("fixture".into()),
        provider_version: Some(2),
        account_ref: Some("demo".into()),
        models: BTreeMap::from([("small".into(), ModelDefinition::default())]),
        ..Default::default()
    }
}

#[test]
fn account_requires_an_explicit_semantic_route_and_cannot_enable_key_only_tools() {
    for invalid in [
        ProviderDefinition {
            provider_version: None,
            ..v2_provider()
        },
        ProviderDefinition {
            provider_version: Some(9),
            ..v2_provider()
        },
        ProviderDefinition {
            plugin: None,
            ..v2_provider()
        },
        ProviderDefinition {
            profile: Profile::DeepSeek,
            plugin: Some("deepseek".into()),
            ..v2_provider()
        },
        ProviderDefinition {
            account_ref: Some("bad alias".into()),
            ..v2_provider()
        },
        ProviderDefinition {
            api_key_file: std::env::temp_dir().join("test").display().to_string(),
            ..v2_provider()
        },
        ProviderDefinition {
            web_search: true,
            ..v2_provider()
        },
    ] {
        let mut catalog = catalog();
        catalog.providers.insert("first".into(), invalid);
        assert!(catalog.validate().is_err());
    }
}

#[tokio::test]
async fn v2_account_lives_on_the_plugin_route_and_skips_http_management() {
    let mut plugin: PluginProviderDeclaration = serde_json::from_value(json!({
        "id":"fixture","protocol":"open_ai"
    }))
    .unwrap();
    plugin.program = Some(crate::plugin_registry::ProviderProgram {
        auth_dir: None,
        id: "fixture".into(),
        directory: Default::default(),
        command: "never_launched".into(),
        args: vec![],
    });
    let mut saved = catalog();
    saved.providers.insert("first".into(), v2_provider());
    let selected = selection("first", "small");
    let (registry, calls) = recording_registry(saved.clone());
    assert!(registry.resolve(&selected).is_err());
    registry.set_provider_plugins(std::slice::from_ref(&plugin));
    let described = &registry.describe()["providers"]["first"];
    assert_eq!(described["provider_version"], 2);
    assert_eq!(described["api_key_env"], "");
    assert!(described.get("account_ref").is_none());
    let active = registry.resolve(&selected).unwrap();
    let alias = active.config.provider_v2.as_ref().unwrap();
    assert_eq!(alias.account_ref.as_deref(), Some("demo"));
    assert!(alias.key_ref_sha256.is_none());
    assert!(active.config.api_key_env.is_empty());
    assert!(active.client.plugin_transport.get("api_key").is_none());
    assert_eq!(active.client.plugin_transport["account_ref"], "demo");
    assert_eq!(active.client.endpoint.path(), "/private");
    assert_eq!(
        registry.compatible_selections(&active.config).as_slice(),
        std::slice::from_ref(&selected)
    );
    let mut other = active.config.clone();
    other.provider_v2.as_mut().unwrap().account_ref = Some("replacement".into());
    assert!(registry.compatible_selections(&other).is_empty());
    assert!(
        registry
            .probe(&selected, CancellationToken::new())
            .await
            .is_err()
    );
    let params = DiscoverModelsParams {
        provider_id: "first".into(),
        plugin: None,
        profile: None,
        base_url: None,
        api_key: None,
    };
    assert!(
        registry
            .discover(params, CancellationToken::new())
            .await
            .is_err()
    );
    assert!(calls.lock().unwrap().is_empty());

    saved.providers.get_mut("first").unwrap().account_ref = None;
    let (api, calls) = recording_registry(saved.clone());
    api.set_provider_plugins(&[plugin]);
    let keyed = api.resolve(&selected).unwrap();
    assert_eq!(calls.lock().unwrap().len(), 1);
    assert_eq!(keyed.client.plugin_transport["api_key"], SECRET);
    assert!(keyed.client.plugin_transport.get("account_ref").is_none());
    assert!(api.compatible_selections(&active.config).is_empty());
    let route = keyed.config.provider_v2.as_ref().unwrap();
    assert_eq!(route.key_ref_sha256.as_ref().unwrap().len(), 64);
    assert!(
        !serde_json::to_string(&keyed.config)
            .unwrap()
            .contains(SECRET)
    );
    let old_env = saved.providers["first"].api_key_env.clone();
    for file in [
        None,
        Some(std::env::temp_dir().join("ref-test").display().to_string()),
    ] {
        let mut changed = saved.clone();
        let provider = changed.providers.get_mut("first").unwrap();
        if let Some(path) = file {
            provider.api_key_file = path;
        } else {
            provider.api_key_env = format!("{old_env}_NEW");
        }
        let (changed, calls) = recording_registry(changed);
        assert!(changed.compatible_selections(&keyed.config).is_empty());
        assert!(calls.lock().unwrap().is_empty());
    }
}

#[test]
fn construction_description_and_compatibility_are_pure() {
    let (registry, calls) = recording_registry(catalog());
    assert!(ProviderRegistry::new(catalog()).is_ok());
    assert_eq!(
        registry.default_selection(),
        Some(selection("first", "small"))
    );
    assert_eq!(registry.describe(), registry.catalog().sanitized());
    let mut previous = registry
        .catalog()
        .resolve(&selection("first", "small"))
        .unwrap()
        .config;
    previous.base_url = "http://127.0.0.1:9/v1/chat/completions/".into();
    previous.api_key_env = "DIFFERENT_IDENTITY_IS_NOT_PERMISSION".into();
    assert_eq!(
        registry.compatible_selections(&previous),
        vec![selection("first", "small"), selection("second", "small"),]
    );
    assert!(calls.lock().unwrap().is_empty());
    assert!(registry.clients.lock().unwrap().is_empty());
    for url in [
        "garbage",
        "file:///tmp/provider",
        "http://user:secret@host/v1",
        "http://@host/v1",
        "https://host/v1?secret=x",
        "https://host/v1#secret",
    ] {
        previous.base_url = url.into();
        assert!(registry.compatible_selections(&previous).is_empty());
    }
    assert!(calls.lock().unwrap().is_empty());
    let mut invalid = catalog();
    invalid.providers.get_mut("first").unwrap().base_url = "invalid".into();
    assert_eq!(ProviderRegistry::new(invalid).unwrap_err().code, CONFLICT);
}

#[test]
fn only_selected_key_is_read_and_each_pair_has_its_own_cached_arc() {
    let (registry, calls) = recording_registry(catalog());
    let first = registry.resolve(&selection("first", "small")).unwrap();
    let again = registry.resolve(&selection("first", "small")).unwrap();
    assert!(Arc::ptr_eq(&first.client, &again.client));
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["REGISTRY_FIRST_KEY", "REGISTRY_FIRST_KEY"]
    );
    let large = registry.resolve(&selection("first", "large")).unwrap();
    let second = registry.resolve(&selection("second", "small")).unwrap();
    assert!(!Arc::ptr_eq(&first.client, &large.client));
    assert!(!Arc::ptr_eq(&first.client, &second.client));
    assert!(!Arc::ptr_eq(&large.client, &second.client));
    // Every resolve consults the configured environment reference so a changed
    // source is observed; the cache still avoids rebuilding an unchanged client.
    assert_eq!(
        *calls.lock().unwrap(),
        vec![
            "REGISTRY_FIRST_KEY",
            "REGISTRY_FIRST_KEY",
            "REGISTRY_FIRST_KEY",
            "REGISTRY_SECOND_KEY",
        ]
    );
    assert_eq!(large.config.model, "vendor/large");
}

#[test]
fn disabled_unknown_and_unsupported_selections_never_lookup_even_when_cached() {
    let mut catalog = catalog();
    catalog.providers.get_mut("second").unwrap().enabled = false;
    let first = catalog.providers.get_mut("first").unwrap();
    first.models.get_mut("large").unwrap().enabled = false;
    first.models.insert(
        "vision".into(),
        ModelDefinition {
            vision: true,
            vision_enabled: true,
            ..ModelDefinition::default()
        },
    );
    let (registry, calls) = recording_registry(catalog);
    let client = Arc::new(ChatClient::new(ProviderConfig::default(), SECRET.into()).unwrap());
    for selected in [
        selection("missing", "small"),
        selection("first", "missing"),
        selection("second", "small"),
        selection("first", "large"),
        selection("first", "vision"),
    ] {
        registry.clients.lock().unwrap().insert(
            cache_key(&selected, CredentialFingerprint::Environment),
            client.clone(),
        );
        assert_eq!(registry.resolve(&selected).unwrap_err().code, CONFLICT);
    }
    let previous = ProviderConfig {
        base_url: "http://127.0.0.1:9/v1".into(),
        ..ProviderConfig::default()
    };
    assert_eq!(
        registry.compatible_selections(&previous),
        vec![selection("first", "small")]
    );
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn missing_or_invalid_credentials_are_static_and_fail_without_caching() {
    for key in [
        None,
        Some(String::new()),
        Some("  ".into()),
        Some(format!("{SECRET}\n")),
    ] {
        let registry =
            ProviderRegistry::with_test_lookup(catalog(), Arc::new(move |_| key.clone())).unwrap();
        let error = registry.resolve(&selection("first", "small")).unwrap_err();
        assert!(matches!(error.code, NOT_READY | CONFLICT));
        let text = serde_json::to_string(&error).unwrap();
        assert!(!text.contains(SECRET));
        assert!(!text.contains("REGISTRY_FIRST_KEY"));
        assert!(registry.clients.lock().unwrap().is_empty());
    }
}

#[test]
fn legacy_never_reactivates_without_a_supplied_client() {
    let config = ProviderConfig::default();
    let mut unavailable = ProviderRegistry::from_legacy(Some(config.clone()), None);
    unavailable.key_lookup = Arc::new(|_| panic!("legacy must not consult credentials"));
    assert_eq!(
        unavailable
            .resolve(&selection("legacy", "default"))
            .unwrap_err()
            .code,
        NOT_READY
    );
    assert_eq!(
        unavailable.default_selection(),
        Some(selection("legacy", "default"))
    );
    let client = Arc::new(ChatClient::new(config.clone(), SECRET.into()).unwrap());
    let available = ProviderRegistry::from_legacy(Some(config), Some(client.clone()));
    assert!(Arc::ptr_eq(
        &client,
        &available
            .resolve(&selection("legacy", "default"))
            .unwrap()
            .client
    ));
    let absent = ProviderRegistry::from_legacy(None, Some(client));
    assert!(absent.default_selection().is_none());
    assert!(absent.catalog().providers.is_empty());
    assert!(absent.clients.lock().unwrap().is_empty());
}

#[test]
fn poisoned_cache_fails_closed_without_lookup() {
    let (registry, calls) = recording_registry(catalog());
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = registry.clients.lock().unwrap();
        panic!("poison test");
    }));
    assert_eq!(
        registry
            .resolve(&selection("first", "small"))
            .unwrap_err()
            .code,
        NOT_READY
    );
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(registry.describe(), registry.catalog().sanitized());
}

#[test]
fn racing_constructors_use_the_winner_without_locking_lookup() {
    let barrier = Arc::new(Barrier::new(2));
    let registry = Arc::new(
        ProviderRegistry::with_test_lookup(
            catalog(),
            Arc::new(move |_| {
                barrier.wait();
                Some(SECRET.into())
            }),
        )
        .unwrap(),
    );
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let registry = registry.clone();
            std::thread::spawn(move || {
                registry
                    .resolve(&selection("first", "small"))
                    .unwrap()
                    .client
            })
        })
        .collect();
    let mut clients = handles.into_iter().map(|handle| handle.join().unwrap());
    let first = clients.next().unwrap();
    assert!(Arc::ptr_eq(&first, &clients.next().unwrap()));
    assert_eq!(registry.clients.lock().unwrap().len(), 1);
}

#[test]
fn debug_and_description_do_not_expose_config_or_transport_values() {
    let mut catalog = catalog();
    let first = catalog.providers.get_mut("first").unwrap();
    first.base_url = format!("http://127.0.0.1:9/{SECRET}");
    first.headers.insert(
        "x-registry-test".into(),
        HeaderValueSource {
            value_env: Some("REGISTRY_HEADER_ENV".into()),
        },
    );
    first.proxy = Some(ProxyConfig {
        url: Some(format!("http://{SECRET}.invalid:8080")),
        url_env: None,
    });
    let (registry, _) = recording_registry(catalog);
    let active = registry.resolve(&selection("first", "small")).unwrap();
    for text in [
        format!("{registry:?}"),
        format!("{active:?}"),
        registry.describe().to_string(),
    ] {
        assert!(!text.contains(SECRET));
    }
    let debug = format!("{active:?}");
    assert!(debug.contains("first"));
    assert!(debug.contains("context_window"));
    assert!(!debug.contains("REGISTRY_FIRST_KEY"));
    assert!(!debug.contains("base_url"));
}

async fn probe_response(status: u16, body: &str) -> Value {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let response = format!(
        "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let mut buffer = [0; 1024];
            let count = stream.read(&mut buffer).await.unwrap();
            assert!(count > 0 && request.len() < 16384);
            request.extend_from_slice(&buffer[..count]);
        }
        stream.write_all(response.as_bytes()).await.unwrap();
        String::from_utf8(request).unwrap()
    });
    let mut catalog = catalog();
    catalog.providers.get_mut("first").unwrap().base_url =
        format!("http://{address}/v1/chat/completions/");
    let (registry, calls) = recording_registry(catalog);
    // No request occurs until this explicit probe call.
    let report = tokio::time::timeout(
        Duration::from_secs(5),
        registry.probe(&selection("first", "small"), CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
    let request = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    assert!(request.starts_with("GET /v1/models HTTP/1.1\r\n"));
    assert!(!request.contains("POST "));
    assert!(!request.contains("chat/completions"));
    assert_eq!(report["inference_called"], false);
    assert_eq!(report["http_status"], status);
    assert!(!report.to_string().contains(SECRET));
    assert_eq!(*calls.lock().unwrap(), vec!["REGISTRY_FIRST_KEY"]);
    report
}

#[tokio::test]
async fn live_proxy_follows_existing_models_and_replaced_catalogs() {
    let mut definition = catalog();
    definition.providers.get_mut("first").unwrap().base_url = "http://api.example/v1".into();
    let (registry, _) = recording_registry(definition.clone());
    let model = selection("first", "small");
    let client = registry.resolve(&model).unwrap().client;
    let (replacement, _) = recording_registry(definition);
    replacement.inherit_services(&registry);
    let next = replacement.resolve(&model).unwrap().client;
    assert!(client.plugin_params().unwrap()["proxy"].is_null());
    for status in [502, 503] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        replacement.network().set(Some(url.clone()));
        assert_eq!(client.plugin_params().unwrap()["proxy"], url);
        assert_eq!(next.plugin_params().unwrap()["proxy"], url);
        let proxy = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            use tokio::io::AsyncBufReadExt;
            tokio::io::BufReader::new(&mut socket)
                .read_line(&mut line)
                .await
                .unwrap();
            assert_eq!(line, "GET http://api.example/v1/models HTTP/1.1\r\n");
            socket
                .write_all(
                    format!("HTTP/1.1 {status} Test\r\nContent-Length: 0\r\n\r\n").as_bytes(),
                )
                .await
                .unwrap();
        });
        let report = tokio::time::timeout(
            Duration::from_secs(4),
            client.probe(CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        proxy.await.unwrap();
        assert_eq!(report.http_status, status);
        assert!(!registry.describe().to_string().contains(&url));
    }
    let mut routes = replacement.network().snapshot();
    routes.exceptions("example");
    replacement.network().publish(routes);
    assert!(client.plugin_params().unwrap()["proxy"].is_null());
    assert!(next.plugin_params().unwrap()["proxy"].is_null());
    let public = reqwest::Url::parse("https://api.example.org/v1").unwrap();
    assert!(
        replacement
            .network()
            .route(&public, None)
            .resolve()
            .unwrap()
            .is_some()
    );
    replacement.network().set(None);
    assert!(client.plugin_params().unwrap()["proxy"].is_null());
    assert!(next.plugin_params().unwrap()["proxy"].is_null());
}

#[tokio::test]
async fn explicit_probe_only_gets_models_and_retains_sanitized_diagnostics() {
    let good = probe_response(
        200,
        &format!(r#"{{"data":[{{"id":"vendor/model","ignored":"{SECRET}"}}]}}"#),
    )
    .await;
    assert_eq!(good["model_ids"], json!(["vendor/model"]));
    assert_eq!(good["model_endpoint"], "supported");
    let bad = probe_response(200, SECRET).await;
    assert_eq!(bad["diagnostic"], "invalid_models_json");
    assert_eq!(bad["model_endpoint"], "unknown");
    let unauthorized = probe_response(401, SECRET).await;
    assert_eq!(unauthorized["authentication"], "failed");
    assert_eq!(unauthorized["diagnostic"], "authentication_failed");
    let missing = probe_response(404, SECRET).await;
    assert_eq!(missing["model_endpoint"], "unsupported");
    assert_eq!(
        missing["diagnostic"],
        "models_endpoint_unsupported_chat_not_tested"
    );
}

#[tokio::test]
async fn probe_cancellation_preserves_static_error_kind_without_request() {
    let (registry, _) = recording_registry(catalog());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = registry
        .probe(&selection("first", "small"), cancel)
        .await
        .unwrap_err();
    assert_eq!(error.code, NOT_READY);
    assert_eq!(error.data.as_ref().unwrap()["kind"], "cancelled");
    assert!(!serde_json::to_string(&error).unwrap().contains(SECRET));
}

#[test]
fn compatibility_requires_matching_profile_model_and_endpoint() {
    let (registry, calls) = recording_registry(catalog());
    let mut previous = registry
        .catalog()
        .resolve(&selection("first", "small"))
        .unwrap()
        .config;
    previous.profile = Profile::OpenAi;
    assert!(registry.compatible_selections(&previous).is_empty());
    previous.profile = Profile::DeepSeek;
    previous.model = "unknown-model".into();
    assert!(registry.compatible_selections(&previous).is_empty());
    previous.model = "deepseek-flash".into();
    previous.base_url = "http://127.0.0.1:9/v2".into();
    assert!(registry.compatible_selections(&previous).is_empty());
    assert!(calls.lock().unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// File credentials: a private 0600 key file participates in the cache identity
// through its mtime/length fingerprint, and every failure stays a single static
// NOT_READY without revealing the path or the secret.
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn private(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
fn write_key_file(path: &Path, contents: &[u8]) {
    std::fs::write(path, contents).unwrap();
    private(path, 0o600);
}

#[cfg(unix)]
fn file_catalog(path: &Path, api_key_env: &str) -> ProviderCatalog {
    let provider = ProviderDefinition {
        base_url: "http://127.0.0.1:9/v1/".into(),
        api_key_env: api_key_env.into(),
        api_key_file: path.to_str().unwrap().into(),
        models: BTreeMap::from([("m".into(), ModelDefinition::default())]),
        ..ProviderDefinition::default()
    };
    ProviderCatalog {
        default: Some(selection("file", "m")),
        providers: BTreeMap::from([("file".into(), provider)]),
    }
}

#[cfg(unix)]
#[test]
fn rewritten_key_file_rebuilds_the_cached_client_and_sanitized_output_hides_it() {
    let dir = tempfile::tempdir().unwrap();
    private(dir.path(), 0o700);
    let path = dir.path().join("provider.key");
    write_key_file(&path, b"first-file-secret");
    let registry =
        ProviderRegistry::with_test_lookup(file_catalog(&path, ""), Arc::new(|_| None)).unwrap();

    let first = registry.resolve(&selection("file", "m")).unwrap();
    let cached = registry.resolve(&selection("file", "m")).unwrap();
    assert!(Arc::ptr_eq(&first.client, &cached.client));
    assert_eq!(registry.clients.lock().unwrap().len(), 1);

    // A rewrite changes the identity: the next resolve builds a new client.
    write_key_file(&path, b"second-file-secret-longer");
    let rewritten = registry.resolve(&selection("file", "m")).unwrap();
    assert!(!Arc::ptr_eq(&first.client, &rewritten.client));
    let stable = registry.resolve(&selection("file", "m")).unwrap();
    assert!(Arc::ptr_eq(&rewritten.client, &stable.client));
    // The old fingerprint entry was evicted for this selection.
    assert_eq!(registry.clients.lock().unwrap().len(), 1);

    let describe = registry.describe().to_string();
    assert!(describe.contains("api_key_file_configured"));
    assert!(!describe.contains(path.to_str().unwrap()));
    assert!(!describe.contains("file-secret"));
}

#[cfg(unix)]
#[test]
fn invalid_key_files_fail_closed_and_are_never_cached() {
    let dir = tempfile::tempdir().unwrap();
    private(dir.path(), 0o700);
    let path = dir.path().join("provider.key");
    write_key_file(&path, b"file-secret");
    let registry =
        ProviderRegistry::with_test_lookup(file_catalog(&path, ""), Arc::new(|_| None)).unwrap();
    assert!(registry.resolve(&selection("file", "m")).is_ok());
    assert_eq!(registry.clients.lock().unwrap().len(), 1);

    for mode in [0o644, 0o640, 0o400, 0o700] {
        private(&path, mode);
        let error = registry.resolve(&selection("file", "m")).unwrap_err();
        assert_eq!(error.code, NOT_READY, "mode {mode:o} must be refused");
        assert_eq!(error.message, "provider credential unavailable");
        assert!(error.data.is_none());
        let rendered = format!("{error:?} {error}");
        assert!(!rendered.contains("provider.key"));
        assert!(!rendered.contains("file-secret"));
    }

    private(&path, 0o600);
    for contents in [
        b"".as_slice(),
        b"   \n\t".as_slice(),
        b"control\x01secret".as_slice(),
    ] {
        write_key_file(&path, contents);
        let error = registry.resolve(&selection("file", "m")).unwrap_err();
        assert_eq!(error.code, NOT_READY);
        assert_eq!(error.message, "provider credential unavailable");
    }
    write_key_file(&path, &vec![b'a'; 8193]);
    assert!(registry.resolve(&selection("file", "m")).is_err());
    write_key_file(&path, b"file-secret");

    let link = dir.path().join("provider.link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    let linked =
        ProviderRegistry::with_test_lookup(file_catalog(&link, ""), Arc::new(|_| None)).unwrap();
    let error = linked.resolve(&selection("file", "m")).unwrap_err();
    assert_eq!(error.code, NOT_READY);
    assert_eq!(error.message, "provider credential unavailable");
}

#[cfg(unix)]
#[test]
fn environment_reference_wins_over_an_unusable_file_and_blank_falls_back() {
    let dir = tempfile::tempdir().unwrap();
    // A directory would fail every file check, proving the file is not touched
    // while the environment reference resolves.
    let catalog = file_catalog(dir.path(), "REGISTRY_FILE_FALLBACK_KEY");
    let registry = ProviderRegistry::with_test_lookup(
        catalog.clone(),
        Arc::new(|name| {
            (name == "REGISTRY_FILE_FALLBACK_KEY").then(|| "env-priority-secret".to_owned())
        }),
    )
    .unwrap();
    assert!(registry.resolve(&selection("file", "m")).is_ok());

    let blank =
        ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some("   ".to_owned()))).unwrap();
    let error = blank.resolve(&selection("file", "m")).unwrap_err();
    assert_eq!(error.code, NOT_READY);
    assert_eq!(error.message, "provider credential unavailable");
}

#[test]
fn responses_migration_matches_only_the_same_profile_and_normalized_endpoint() {
    let provider = ProviderDefinition {
        name: "Responses".into(),
        profile: Profile::OpenAiResponses,
        base_url: "http://127.0.0.1:9/v1/responses/".into(),
        api_key_env: "REGISTRY_RESPONSES_KEY".into(),
        models: BTreeMap::from([("small".into(), ModelDefinition::default())]),
        ..ProviderDefinition::default()
    };
    let catalog = ProviderCatalog {
        default: Some(selection("responses", "small")),
        providers: BTreeMap::from([("responses".into(), provider)]),
    };
    let registry = ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| None)).unwrap();
    let previous = ProviderConfig {
        profile: Profile::OpenAiResponses,
        base_url: "http://127.0.0.1:9/v1/responses".into(),
        model: ModelDefinition::default().wire_model,
        ..ProviderConfig::default()
    };
    assert_eq!(
        registry.compatible_selections(&previous),
        vec![selection("responses", "small")]
    );
    // The identical endpoint under the Chat profile is a different protocol
    // identity and must never be selected silently.
    let chat_previous = ProviderConfig {
        profile: Profile::OpenAi,
        ..previous.clone()
    };
    assert!(registry.compatible_selections(&chat_previous).is_empty());

    // A Chat catalog endpoint still normalizes exactly as before.
    let chat_catalog = ProviderCatalog {
        default: Some(selection("chat", "small")),
        providers: BTreeMap::from([(
            "chat".into(),
            ProviderDefinition {
                name: "Chat".into(),
                profile: Profile::OpenAi,
                base_url: "http://127.0.0.1:9/v1/chat/completions".into(),
                api_key_env: "REGISTRY_CHAT_KEY".into(),
                models: BTreeMap::from([("small".into(), ModelDefinition::default())]),
                ..ProviderDefinition::default()
            },
        )]),
    };
    let chat_registry =
        ProviderRegistry::with_test_lookup(chat_catalog, Arc::new(|_| None)).unwrap();
    let chat_previous = ProviderConfig {
        profile: Profile::OpenAi,
        base_url: "http://127.0.0.1:9/v1".into(),
        model: ModelDefinition::default().wire_model,
        ..ProviderConfig::default()
    };
    assert_eq!(
        chat_registry.compatible_selections(&chat_previous),
        vec![selection("chat", "small")]
    );
}

#[test]
fn anthropic_migration_matches_only_the_same_profile_and_normalized_endpoint() {
    let provider = ProviderDefinition {
        name: "Anthropic".into(),
        profile: Profile::AnthropicMessages,
        base_url: "http://127.0.0.1:9/v1/messages/".into(),
        api_key_env: "REGISTRY_ANTHROPIC_KEY".into(),
        models: BTreeMap::from([("small".into(), ModelDefinition::default())]),
        ..ProviderDefinition::default()
    };
    let catalog = ProviderCatalog {
        default: Some(selection("anthropic", "small")),
        providers: BTreeMap::from([("anthropic".into(), provider)]),
    };
    let registry = ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| None)).unwrap();
    // Base and already-suffixed endpoints normalize to the same /messages URL.
    for base in [
        "http://127.0.0.1:9",
        "http://127.0.0.1:9/",
        "http://127.0.0.1:9/v1",
        "http://127.0.0.1:9/v1/",
        "http://127.0.0.1:9/v1/messages",
        "http://127.0.0.1:9/v1/messages/",
    ] {
        let previous = ProviderConfig {
            profile: Profile::AnthropicMessages,
            base_url: base.into(),
            model: ModelDefinition::default().wire_model,
            ..ProviderConfig::default()
        };
        assert_eq!(
            registry.compatible_selections(&previous),
            vec![selection("anthropic", "small")],
            "{base}"
        );
    }
    // The identical URL under any other protocol is a different identity.
    for profile in [Profile::OpenAi, Profile::DeepSeek, Profile::OpenAiResponses] {
        let previous = ProviderConfig {
            profile,
            base_url: "http://127.0.0.1:9/v1".into(),
            model: ModelDefinition::default().wire_model,
            ..ProviderConfig::default()
        };
        assert!(
            registry.compatible_selections(&previous).is_empty(),
            "{profile:?}"
        );
    }
}

/// PC-001: the catalog and the legacy snapshot both use the documented bare
/// Anthropic host. Migration must find exactly one candidate, not zero.
#[test]
fn anthropic_bare_origin_catalog_matches_a_bare_origin_legacy_session() {
    let provider = ProviderDefinition {
        name: "Anthropic".into(),
        profile: Profile::AnthropicMessages,
        base_url: "https://api.anthropic.com".into(),
        api_key_env: "REGISTRY_ANTHROPIC_KEY".into(),
        models: BTreeMap::from([("small".into(), ModelDefinition::default())]),
        ..ProviderDefinition::default()
    };
    let catalog = ProviderCatalog {
        default: Some(selection("anthropic", "small")),
        providers: BTreeMap::from([("anthropic".into(), provider)]),
    };
    let registry = ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| None)).unwrap();
    // The bare origin and every documented spelling of the same wire endpoint
    // normalize to exactly /v1/messages, so all of them claim the same model.
    for base in [
        "https://api.anthropic.com",
        "https://api.anthropic.com/",
        "https://api.anthropic.com/v1",
        "https://api.anthropic.com/v1/",
        "https://api.anthropic.com/v1/messages",
        "https://api.anthropic.com/v1/messages/",
    ] {
        let previous = ProviderConfig {
            profile: Profile::AnthropicMessages,
            base_url: base.into(),
            model: ModelDefinition::default().wire_model,
            ..ProviderConfig::default()
        };
        assert_eq!(
            registry.compatible_selections(&previous),
            vec![selection("anthropic", "small")],
            "{base}"
        );
    }
    // A different wire endpoint (a gateway prefix that is NOT /v1) must still
    // remain a distinct identity and never be claimed silently.
    let previous = ProviderConfig {
        profile: Profile::AnthropicMessages,
        base_url: "https://api.anthropic.com/messages".into(),
        model: ModelDefinition::default().wire_model,
        ..ProviderConfig::default()
    };
    assert!(registry.compatible_selections(&previous).is_empty());
}

/// The wire client and the migration matcher must derive exactly the same
/// endpoint from every profile/base-URL pair. This is the shared-function
/// regression net for PC-001, not just a registry-side expectation.
#[test]
fn inference_and_migration_endpoint_normalization_are_identical() {
    for (profile, base, expected) in [
        (
            Profile::OpenAi,
            "https://api.openai.com",
            "/chat/completions",
        ),
        (
            Profile::OpenAi,
            "https://api.openai.com/",
            "/chat/completions",
        ),
        (
            Profile::OpenAi,
            "https://api.openai.com/v1",
            "/v1/chat/completions",
        ),
        (
            Profile::OpenAi,
            "https://api.openai.com/v1/",
            "/v1/chat/completions",
        ),
        (
            Profile::OpenAi,
            "https://api.openai.com/v1/chat/completions",
            "/v1/chat/completions",
        ),
        (
            Profile::DeepSeek,
            "https://api.deepseek.com",
            "/chat/completions",
        ),
        (
            Profile::DeepSeek,
            "https://api.deepseek.com/v1",
            "/v1/chat/completions",
        ),
        (
            Profile::DeepSeek,
            "https://api.deepseek.com/v1/chat/completions",
            "/v1/chat/completions",
        ),
        (
            Profile::OpenAiResponses,
            "https://api.openai.com",
            "/responses",
        ),
        (
            Profile::OpenAiResponses,
            "https://api.openai.com/v1",
            "/v1/responses",
        ),
        (
            Profile::OpenAiResponses,
            "https://api.openai.com/v1/responses",
            "/v1/responses",
        ),
        // A bare Anthropic origin uses the native /v1 prefix on both sides;
        // custom gateway prefixes keep their exact configured path.
        (
            Profile::AnthropicMessages,
            "https://api.anthropic.com",
            "/v1/messages",
        ),
        (
            Profile::AnthropicMessages,
            "https://api.anthropic.com/",
            "/v1/messages",
        ),
        (
            Profile::AnthropicMessages,
            "https://api.anthropic.com/v1",
            "/v1/messages",
        ),
        (
            Profile::AnthropicMessages,
            "https://api.anthropic.com/v1/messages",
            "/v1/messages",
        ),
        (
            Profile::AnthropicMessages,
            "https://gateway.example/custom",
            "/custom/messages",
        ),
    ] {
        let config = ProviderConfig {
            profile,
            base_url: base.into(),
            ..ProviderConfig::default()
        };
        let inference = config.endpoint().unwrap();
        assert_eq!(inference.path(), expected, "{profile:?} {base}");
        let migration = normalized_endpoint(&config).unwrap();
        assert_eq!(migration, inference, "{profile:?} {base}");
    }
}

/// The documented bare Anthropic host also projects the management endpoint to
/// /v1/models (not /models), because discovery reuses the same normalization.
#[test]
fn bare_anthropic_origin_projects_the_v1_models_endpoint() {
    let config = ProviderConfig {
        profile: Profile::AnthropicMessages,
        base_url: "https://api.anthropic.com".into(),
        ..ProviderConfig::default()
    };
    assert_eq!(
        models_endpoint(&config.endpoint().unwrap()).unwrap().path(),
        "/v1/models"
    );
    assert_eq!(
        models_endpoint(&normalized_endpoint(&config).unwrap())
            .unwrap()
            .path(),
        "/v1/models"
    );
}

#[test]
fn resolve_with_thinking_skips_invalid_default_level_when_explicit_level_is_valid() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let catalog: ProviderCatalog = toml::from_str(
        r#"
[providers.resp]
name = "Responses"
profile = "open_ai_responses"
base_url = "https://example.invalid/v1"
api_key_env = "PA_TEST_RESPONSES_EXPLICIT_LEVEL_KEY"

[providers.resp.models.reasoning]
wire_model = "gpt-5-wire"
context_window = 128000
max_output_tokens = 4096
thinking = true
thinking_levels = ["none", "medium", "high"]
responses_dynamic_tools = true
responses_configuration_updates = true
"#,
    )
    .unwrap();
    let lookups = Arc::new(AtomicUsize::new(0));
    let lookups_clone = lookups.clone();
    let registry = ProviderRegistry::with_test_lookup(
        catalog,
        Arc::new(move |_| {
            lookups_clone.fetch_add(1, Ordering::SeqCst);
            Some("test-responses-secret".into())
        }),
    )
    .unwrap();
    let selected = ModelSelection {
        provider_id: "resp".into(),
        model_id: "reasoning".into(),
    };

    // Default level (None -> reasoning off) is rejected because dynamic tools require effort.
    let err = registry.resolve(&selected).unwrap_err();
    assert_eq!(
        err.data.unwrap()["code"],
        "responses_dynamic_tools_requires_effort"
    );

    // Explicit valid effort resolves without failing on the default level.
    let medium = registry
        .resolve_with_thinking(&selected, Some("medium"))
        .unwrap();
    assert_eq!(medium.config.reasoning_effort.as_deref(), Some("medium"));
    assert_eq!(
        medium.client.config.reasoning_effort.as_deref(),
        Some("medium")
    );
    assert!(medium.config.responses_dynamic_tools);
    assert!(medium.config.responses_configuration_updates);

    // Resolving the same explicit level reuses the cached client Arc.
    let medium_again = registry
        .resolve_with_thinking(&selected, Some("medium"))
        .unwrap();
    assert!(Arc::ptr_eq(&medium.client, &medium_again.client));

    // Resolving a different explicit effort adapts client.config without breaking transport reuse.
    let high = registry
        .resolve_with_thinking(&selected, Some("high"))
        .unwrap();
    assert_eq!(high.config.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(high.client.config.reasoning_effort.as_deref(), Some("high"));
    assert!(!Arc::ptr_eq(&medium.client, &high.client));
    assert!(lookups.load(Ordering::SeqCst) >= 1);
}
