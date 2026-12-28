use super::*;
use crate::providers::catalog::{ModelDefinition, ProviderCatalog, ProviderDefinition};
use crate::providers::chat::{HeaderValueSource, ProxyConfig};
use crate::providers::registry::ProviderRegistry;
use crate::wire::{NOT_FOUND, NOT_READY, RpcError};
use axum::{
    Router,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const SECRET: &str = "discovery-fake-secret-must-not-leak";
const WAIT: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// Loopback management fixture. Every request is recorded so a test can prove
// the exact method/path/authentication and that no POST inference occurred.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Scripted {
    status: StatusCode,
    body: String,
    delay: Duration,
}

impl Scripted {
    fn json(status: u16, body: String) -> Self {
        Self {
            status: StatusCode::from_u16(status).unwrap(),
            body,
            delay: Duration::ZERO,
        }
    }
}

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    uri: String,
    headers: BTreeMap<String, String>,
}

#[derive(Clone, Default)]
struct MockState {
    responses: Arc<Mutex<VecDeque<Scripted>>>,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

struct Mock {
    base: String,
    state: MockState,
    task: tokio::task::JoinHandle<()>,
}

impl Mock {
    async fn new(script: Vec<Scripted>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = MockState {
            responses: Arc::new(Mutex::new(script.into())),
            requests: Arc::new(Mutex::new(Vec::new())),
        };
        let app = Router::new().fallback(mock_any).with_state(state.clone());
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base: format!("http://{address}"),
            state,
            task,
        }
    }

    fn base(&self) -> &str {
        &self.base
    }

    fn base_path(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn requests(&self) -> Vec<Recorded> {
        self.state.requests.lock().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.state.requests.lock().unwrap().len()
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn mock_any(
    State(state): State<MockState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let recorded = Recorded {
        method: method.as_str().to_owned(),
        uri: uri.to_string(),
        headers: headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_owned(), value.to_owned()))
            })
            .collect(),
    };
    state.requests.lock().unwrap().push(recorded);
    let scripted = state
        .responses
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| Scripted::json(500, "{\"error\":\"unexpected request\"}".into()));
    if !scripted.delay.is_zero() {
        tokio::time::sleep(scripted.delay).await;
    }
    (
        scripted.status,
        [(header::CONTENT_TYPE, "application/json")],
        scripted.body,
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Catalog, credential and request helpers.
// ---------------------------------------------------------------------------

fn saved_definition(base_url: &str, profile: Profile) -> ProviderDefinition {
    ProviderDefinition {
        name: "Saved provider".into(),
        profile,
        base_url: base_url.into(),
        api_key_env: "DISCOVERY_TEST_KEY".into(),
        connect_timeout_ms: 2000,
        idle_timeout_ms: 3000,
        total_timeout_ms: 5000,
        ..ProviderDefinition::default()
    }
}

#[test]
fn discovery_does_not_inherit_a_models_anthropic_empty_signature_opt_in() {
    let mut provider = saved_definition("https://example.invalid", Profile::AnthropicMessages);
    let model = ModelDefinition {
        anthropic_allow_empty_signature: true,
        ..ModelDefinition::default()
    };
    provider.models.insert("existing".into(), model);

    assert!(!provider_config(&provider).anthropic_allow_empty_signature);
    assert!(
        !draft_config(provider.profile, provider.base_url.clone()).anthropic_allow_empty_signature
    );
    assert!(provider.models["existing"].anthropic_allow_empty_signature);
}

fn catalog_with(provider: ProviderDefinition) -> ProviderCatalog {
    ProviderCatalog {
        default: None,
        providers: BTreeMap::from([("saved".into(), provider)]),
    }
}

fn plain_registry(catalog: ProviderCatalog) -> ProviderRegistry {
    ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some(SECRET.into()))).unwrap()
}

fn counting_registry(catalog: ProviderCatalog) -> (ProviderRegistry, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let registry = ProviderRegistry::with_test_lookup(
        catalog,
        Arc::new(move |name| {
            if name == "SAVED_HEADER_ENV" {
                return Some("saved-only".into());
            }
            // Count credential reads separately from transport materialization.
            seen.fetch_add(1, Ordering::SeqCst);
            Some(SECRET.into())
        }),
    )
    .unwrap();
    (registry, calls)
}

fn saved(provider_id: &str) -> DiscoverModelsParams {
    DiscoverModelsParams {
        provider_id: provider_id.into(),
        plugin: None,
        profile: None,
        base_url: None,
        api_key: None,
    }
}

fn draft(
    provider_id: &str,
    profile: Profile,
    base_url: &str,
    key: Option<&str>,
) -> DiscoverModelsParams {
    DiscoverModelsParams {
        provider_id: provider_id.into(),
        plugin: None,
        profile: Some(profile),
        base_url: Some(base_url.into()),
        api_key: key.map(str::to_owned),
    }
}

async fn run(
    registry: &ProviderRegistry,
    params: DiscoverModelsParams,
) -> Result<DiscoveryReport, RpcError> {
    tokio::time::timeout(WAIT, registry.discover(params, CancellationToken::new()))
        .await
        .expect("discovery exceeded the test deadline")
}

fn code(error: &RpcError) -> &str {
    error.data.as_ref().unwrap()["code"].as_str().unwrap()
}

fn openai_page(ids: &[&str]) -> Scripted {
    let data: Vec<Value> = ids.iter().map(|id| json!({ "id": id })).collect();
    Scripted::json(200, json!({ "object": "list", "data": data }).to_string())
}

fn anthropic_page(entries: &[(&str, &str)], has_more: bool, last_id: Option<&str>) -> Scripted {
    let data: Vec<Value> = entries
        .iter()
        .map(|(id, display)| json!({ "id": id, "display_name": display, "type": "model" }))
        .collect();
    let mut body = json!({ "data": data, "has_more": has_more });
    if let Some(last_id) = last_id {
        body["last_id"] = json!(last_id);
    }
    Scripted::json(200, body.to_string())
}

fn anthropic_page_owned(ids: &[String], has_more: bool, last_id: Option<&str>) -> Scripted {
    let data: Vec<Value> = ids
        .iter()
        .map(|id| json!({ "id": id, "display_name": id }))
        .collect();
    let mut body = json!({ "data": data, "has_more": has_more });
    if let Some(last_id) = last_id {
        body["last_id"] = json!(last_id);
    }
    Scripted::json(200, body.to_string())
}

/// Minimal raw HTTP responder for cases an HTTP framework cannot express:
/// headers without a body, a stalled stream, or a delayed response.
async fn raw_once(
    response: Vec<u8>,
    delay: Duration,
    hold: Duration,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let Ok(Ok(count)) =
                tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buffer)).await
            else {
                return;
            };
            if count == 0 || request.len() > 16384 {
                return;
            }
            request.extend_from_slice(&buffer[..count]);
        }
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if stream.write_all(&response).await.is_err() {
            return;
        }
        let _ = stream.flush().await;
        if !hold.is_zero() {
            tokio::time::sleep(hold).await;
        }
    });
    (format!("http://{address}"), task)
}

fn json_headers(status: &str, length: usize) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

// ---------------------------------------------------------------------------
// Saved and draft target rules.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn saved_target_reuses_credential_transport_and_zero_model_provider() {
    let mock = Mock::new(vec![openai_page(&["vendor/model"])]).await;
    let mut provider = saved_definition(&mock.base_path("/v1"), Profile::OpenAi);
    provider.headers.insert(
        "x-saved-header".into(),
        HeaderValueSource {
            value_env: Some("SAVED_HEADER_ENV".into()),
        },
    );
    // Deliberately zero models: discovery must not resolve a selection.
    assert!(provider.models.is_empty());
    let catalog = catalog_with(provider);
    let before = serde_json::to_value(&catalog).unwrap();
    let (registry, calls) = counting_registry(catalog);

    let report = run(&registry, saved("saved")).await.unwrap();
    assert_eq!(report.provider_id, "saved");
    assert_eq!(report.profile, Profile::OpenAi);
    assert_eq!(report.models.len(), 1);
    assert_eq!(report.models[0].wire_model, "vendor/model");
    assert_eq!(report.models[0].display_name, "vendor/model");
    assert_eq!(report.models[0].suggested_id, "vendor-model");
    assert!(!report.truncated);
    assert_eq!(report.pages, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].uri, "/v1/models");
    assert_eq!(
        requests[0].headers["authorization"],
        format!("Bearer {SECRET}")
    );
    assert_eq!(requests[0].headers["x-saved-header"], "saved-only");
    assert!(!requests[0].headers.contains_key("x-api-key"));
    // Read-only: the live catalog is byte-for-byte the same value.
    assert_eq!(serde_json::to_value(registry.catalog()).unwrap(), before);
}

#[tokio::test]
async fn legacy_saved_target_uses_preconstructed_client_without_environment_lookup() {
    let mock = Mock::new(vec![openai_page(&["legacy-wire"])]).await;
    let config = ProviderConfig {
        profile: Profile::OpenAi,
        base_url: mock.base_path("/v1"),
        model: "legacy-model".into(),
        ..ProviderConfig::default()
    };
    let client = Arc::new(ChatClient::new(config.clone(), SECRET.into()).unwrap());
    let registry = ProviderRegistry::from_legacy(Some(config.clone()), Some(client));

    let report = run(&registry, saved("legacy")).await.unwrap();
    assert_eq!(report.provider_id, "legacy");
    assert_eq!(report.models[0].wire_model, "legacy-wire");
    assert_eq!(report.pages, 1);
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].uri, "/v1/models");
    assert_eq!(
        requests[0].headers["authorization"],
        format!("Bearer {SECRET}")
    );

    // Legacy has no environment lookup. A missing preconstructed client must
    // fail closed before another request rather than inventing a credential.
    let missing = ProviderRegistry::from_legacy(Some(config), None);
    let error = run(&missing, saved("legacy")).await.unwrap_err();
    assert_eq!(error.code, NOT_READY);
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn draft_rules_require_a_key_and_never_inherit_saved_transport_or_credential() {
    let mock = Mock::new(vec![openai_page(&["changed-model"])]).await;
    let mut provider = saved_definition(&mock.base_path("/v1"), Profile::OpenAi);
    provider.api_key_env.clear();
    provider.api_key_file.clear();
    provider.headers.insert(
        "x-saved-header".into(),
        HeaderValueSource {
            value_env: Some("SAVED_HEADER_ENV".into()),
        },
    );
    provider.proxy = Some(ProxyConfig {
        url: Some("http://127.0.0.1:9".into()),
        url_env: None,
    });
    // If a changed target inherited these saved timeouts it could not complete.
    provider.connect_timeout_ms = 1;
    provider.idle_timeout_ms = 1;
    provider.total_timeout_ms = 1;
    let catalog = catalog_with(provider);
    let before = serde_json::to_value(&catalog).unwrap();
    let (registry, calls) = counting_registry(catalog);

    // New provider, same origin but a different path: default transport only.
    let changed = draft(
        "brand-new",
        Profile::OpenAi,
        &mock.base_path("/v2"),
        Some("one-time-key"),
    );
    let report = run(&registry, changed).await.unwrap();
    assert_eq!(report.provider_id, "brand-new");
    assert_eq!(report.models[0].wire_model, "changed-model");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].uri, "/v2/models");
    assert_eq!(requests[0].headers["authorization"], "Bearer one-time-key");
    assert!(!requests[0].headers.contains_key("x-saved-header"));
    assert_eq!(serde_json::to_value(registry.catalog()).unwrap(), before);

    // A changed target without a key fails before any credential or network.
    let error = run(
        &registry,
        draft("saved", Profile::OpenAi, &mock.base_path("/v2"), None),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&error), "discovery_key_required");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(mock.count(), 1);
    assert!(!serde_json::to_string(&error).unwrap().contains(SECRET));

    // A profile change is a different target even at the same URL.
    let error = run(
        &registry,
        draft("saved", Profile::DeepSeek, &mock.base_path("/v2"), None),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&error), "discovery_key_required");
    assert_eq!(mock.count(), 1);

    // Saved-target mode is exactly provider_id; an extra key is rejected.
    let mut params = saved("saved");
    params.api_key = Some("not-a-draft-target".into());
    let error = run(&registry, params).await.unwrap_err();
    assert_eq!(code(&error), "unexpected_api_key");

    // Both draft target fields are required together.
    let mut params = draft("saved", Profile::OpenAi, &mock.base_path("/v2"), Some("k"));
    params.base_url = None;
    let error = run(&registry, params).await.unwrap_err();
    assert_eq!(code(&error), "target_fields_required");
    assert_eq!(mock.count(), 1);

    // Saved mode with no configured credential is static NOT_READY.
    let error = run(&registry, saved("saved")).await.unwrap_err();
    assert_eq!(error.code, NOT_READY);
    assert_eq!(mock.count(), 1);

    // Unknown saved provider, invalid provider id and invalid base URL are
    // static and never echo a secret.
    let error = run(&registry, saved("absent")).await.unwrap_err();
    assert_eq!(error.code, NOT_FOUND);
    let error = run(&registry, saved("bad provider id")).await.unwrap_err();
    assert_eq!(code(&error), "invalid_provider_id");
    let error = run(
        &registry,
        draft(
            "new",
            Profile::OpenAi,
            "http://user:secret@host/v1",
            Some("k"),
        ),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&error), "invalid_base_url");
    let text = serde_json::to_string(&error).unwrap();
    assert!(!text.contains(SECRET));
    assert!(!text.contains("secret@host"));
}

#[tokio::test]
async fn exact_saved_target_reuses_credential_and_transport_but_explicit_key_wins() {
    let mock = Mock::new(vec![
        openai_page(&["m1"]),
        openai_page(&["m2"]),
        openai_page(&["m3"]),
        openai_page(&["m4"]),
    ])
    .await;
    let mut provider = saved_definition(&mock.base_path("/v1"), Profile::OpenAi);
    provider.headers.insert(
        "x-saved-header".into(),
        HeaderValueSource {
            value_env: Some("SAVED_HEADER_ENV".into()),
        },
    );
    let catalog = catalog_with(provider);
    let before = serde_json::to_value(&catalog).unwrap();
    let (registry, calls) = counting_registry(catalog);

    // Saved mode reads the saved env credential through the registry.
    let report = run(&registry, saved("saved")).await.unwrap();
    assert_eq!(report.models[0].wire_model, "m1");

    // A draft with an explicit inference suffix normalizes to the exact saved
    // target, so the saved credential may still be reused without a key.
    let report = run(
        &registry,
        draft(
            "saved",
            Profile::OpenAi,
            &format!("{}/v1/chat/completions/", mock.base()),
            None,
        ),
    )
    .await
    .unwrap();
    assert_eq!(report.models[0].wire_model, "m2");

    // An explicit key is request-only; the saved target's transport still
    // applies because the target is unchanged.
    let report = run(
        &registry,
        draft(
            "saved",
            Profile::OpenAi,
            &format!("{}/v1/", mock.base()),
            Some("one-time-key"),
        ),
    )
    .await
    .unwrap();
    assert_eq!(report.models[0].wire_model, "m3");

    // The saved credential remains authoritative for the next saved call.
    let report = run(&registry, saved("saved")).await.unwrap();
    assert_eq!(report.models[0].wire_model, "m4");
    // Saved mode, exact draft reuse, explicit-key draft, saved mode again: the
    // explicit key never became a lookup or a stored credential.
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    for request in &requests {
        assert_eq!(request.uri, "/v1/models");
        assert_eq!(request.headers["x-saved-header"], "saved-only");
    }
    assert_eq!(
        requests[0].headers["authorization"],
        format!("Bearer {SECRET}")
    );
    assert_eq!(
        requests[1].headers["authorization"],
        format!("Bearer {SECRET}")
    );
    assert_eq!(requests[2].headers["authorization"], "Bearer one-time-key");
    assert_eq!(
        requests[3].headers["authorization"],
        format!("Bearer {SECRET}")
    );
    // Nothing in this file can write a catalog or credential.
    assert_eq!(serde_json::to_value(registry.catalog()).unwrap(), before);
    let text = serde_json::to_string(registry.catalog()).unwrap();
    assert!(!text.contains(SECRET));
    assert!(!text.contains("one-time-key"));
}

// ---------------------------------------------------------------------------
// OpenAI-compatible one-page parsing.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_page_is_strict_bounded_and_deduplicated_in_order() {
    let body = json!({
        "object": "list",
        "data": [
            { "id": "vendor/model", "owned_by": "ignored", "display_name": "Vendor Model" },
            { "id": "vendor:model", "display_name": "Vendor Model Two" },
            { "id": "vendor/model", "display_name": "Duplicate is ignored" },
            { "id": "plain" },
            { "id": "模型" }
        ]
    });
    let mock = Mock::new(vec![Scripted::json(200, body.to_string())]).await;
    let registry = plain_registry(catalog_with(saved_definition(
        &mock.base_path("/v1"),
        Profile::OpenAi,
    )));
    let report = run(&registry, saved("saved")).await.unwrap();
    let rows: Vec<(&str, &str, &str)> = report
        .models
        .iter()
        .map(|model| {
            (
                model.wire_model.as_str(),
                model.display_name.as_str(),
                model.suggested_id.as_str(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            ("vendor/model", "Vendor Model", "vendor-model"),
            ("vendor:model", "Vendor Model Two", "vendor-model-2"),
            ("plain", "plain", "plain"),
            ("模型", "模型", "model"),
        ]
    );
    assert!(!report.truncated);
    assert_eq!(report.pages, 1);
    let value = serde_json::to_value(&report).unwrap();
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        ["models", "pages", "profile", "provider_id", "truncated"]
    );
    for model in value["models"].as_array().unwrap() {
        let mut keys: Vec<&str> = model
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort();
        assert_eq!(keys, ["display_name", "suggested_id", "wire_model"]);
    }
    assert_eq!(mock.count(), 1);
    assert_eq!(mock.requests()[0].method, "GET");
}

#[tokio::test]
async fn new_draft_provider_works_with_an_empty_catalog() {
    let mock = Mock::new(vec![openai_page(&["fresh-model"])]).await;
    let (registry, calls) = counting_registry(ProviderCatalog::default());
    let report = run(
        &registry,
        draft(
            "fresh",
            Profile::OpenAi,
            &mock.base_path("/v1"),
            Some("fresh-key"),
        ),
    )
    .await
    .unwrap();
    assert_eq!(report.provider_id, "fresh");
    assert_eq!(report.models[0].wire_model, "fresh-model");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(registry.catalog().providers.is_empty());
    assert_eq!(
        mock.requests()[0].headers["authorization"],
        "Bearer fresh-key"
    );
    let error = run(
        &registry,
        draft("fresh", Profile::OpenAi, &mock.base_path("/v1"), None),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&error), "discovery_key_required");
    assert_eq!(mock.count(), 1);
}

#[tokio::test]
async fn changed_target_never_reads_the_saved_credential_file() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("missing.key");
    let mock = Mock::new(vec![openai_page(&["changed-wire"])]).await;
    let mut provider = saved_definition(&mock.base_path("/v1"), Profile::OpenAi);
    provider.api_key_env.clear();
    provider.api_key_file = missing.to_str().unwrap().to_owned();
    let catalog = catalog_with(provider);
    let before = serde_json::to_value(&catalog).unwrap();
    let (registry, calls) = counting_registry(catalog);

    // Saved target needs the configured file and fails without a request.
    let error = run(&registry, saved("saved")).await.unwrap_err();
    assert_eq!(error.code, NOT_READY);
    assert_eq!(mock.count(), 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // A changed target with a request-only key must not inspect that path.
    let report = run(
        &registry,
        draft(
            "saved",
            Profile::OpenAi,
            &mock.base_path("/v2"),
            Some("request-only"),
        ),
    )
    .await
    .unwrap();
    assert_eq!(report.models[0].wire_model, "changed-wire");
    assert_eq!(mock.count(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(serde_json::to_value(registry.catalog()).unwrap(), before);
    assert!(!missing.exists());
}

#[tokio::test]
async fn openai_deepseek_and_responses_profiles_use_one_bearer_page() {
    for profile in [Profile::OpenAi, Profile::DeepSeek, Profile::OpenAiResponses] {
        let mock = Mock::new(vec![openai_page(&["wire-model"])]).await;
        let registry = plain_registry(catalog_with(saved_definition(
            &mock.base_path("/v1"),
            profile,
        )));
        let report = run(&registry, saved("saved")).await.unwrap();
        assert_eq!(report.profile, profile);
        assert_eq!(report.models[0].wire_model, "wire-model");
        assert!(!report.truncated);
        assert_eq!(report.pages, 1);
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].uri, "/v1/models");
        assert_eq!(
            requests[0].headers["authorization"],
            format!("Bearer {SECRET}")
        );
        assert!(!requests[0].headers.contains_key("x-api-key"));
    }
}

#[tokio::test]
async fn openai_empty_page_is_a_valid_zero_model_result() {
    let mock = Mock::new(vec![Scripted::json(
        200,
        json!({ "object": "list", "data": [] }).to_string(),
    )])
    .await;
    let registry = plain_registry(catalog_with(saved_definition(
        &mock.base_path("/v1"),
        Profile::OpenAi,
    )));
    let report = run(&registry, saved("saved")).await.unwrap();
    assert!(report.models.is_empty());
    assert!(!report.truncated);
    assert_eq!(report.pages, 1);
    assert_eq!(mock.count(), 1);
}

// ---------------------------------------------------------------------------
// Anthropic pagination.
// ---------------------------------------------------------------------------

fn plans_plugin() -> crate::plugin_registry::PluginProviderDeclaration {
    let manifest: Value =
        serde_json::from_str(include_str!("../../../plugins/coding-plans/plugin.json")).unwrap();
    let mut plugin: crate::plugin_registry::PluginProviderDeclaration =
        serde_json::from_value(manifest["provides"]["providers"][0].clone()).unwrap();
    plugin.program = Some(crate::plugin_registry::ProviderProgram {
        auth_dir: None,
        id: plugin.id.clone(),
        directory: Default::default(),
        command: "never_launched".into(),
        args: vec![],
    });
    plugin
}

#[tokio::test]
async fn openai_plan_discovery_uses_subscription_host_and_bearer() {
    for (id, path, expected) in [
        ("kimi-code", "/coding/v1", "/coding/v1/models"),
        (
            "qianwen-token-plan",
            "/apps/anthropic/v1",
            "/compatible-mode/v1/models",
        ),
    ] {
        let mock = Mock::new(vec![Scripted::json(
            200,
            json!({"data":[
                {"id":"model","context_length":262144,"supports_image_in":true}
            ]})
            .to_string(),
        )])
        .await;
        let mut plugin = plans_plugin();
        let plan = plugin.plans.iter_mut().find(|p| p.id == id).unwrap();
        assert!(plan.base_url.ends_with(path));
        plan.base_url = mock.base_path(path);
        let mut params = draft("new", Profile::OpenAi, &plan.base_url, Some(SECRET));
        params.plugin = Some(plugin.id.clone());
        let registry = plain_registry(ProviderCatalog::default());
        registry.set_provider_plugins(&[plugin]);
        let result = run(&registry, params).await.unwrap();
        assert_eq!(result.models[0].context_window, Some(262144));
        assert_eq!(result.models[0].supports_image_input, Some(true));
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].uri, expected);
        assert_eq!(
            requests[0].headers["authorization"],
            format!("Bearer {SECRET}")
        );
        assert!(!requests[0].headers.contains_key("x-api-key"));
    }
}

#[tokio::test]
async fn go_public_catalog_only_imports_matching_messages_routes_without_credentials() {
    let mut plugin = plans_plugin();
    let plan = plugin
        .plans
        .iter_mut()
        .find(|p| p.id == "opencode-go")
        .unwrap();
    assert_eq!(plan.model, "minimax-m4");
    assert_eq!(plan.context_window, 1_000_000);
    let mock = Mock::new(vec![]).await;
    let url = mock.base_path("/inference/go/anthropic/v1");
    plan.base_url = url.clone();
    let body = json!({"data":[
        {"id":"kimi-k3","api":{"chat-completions":{}}},
        {"id":"wrong","api":{"messages":{"base_url":"https://example.invalid"}}},
        {"id":"minimax-m4","name":"MiniMax M4","recommended_api":"chat-completions",
        "api":{"messages":{"base_url":url},"chat-completions":{}},
        "limit":{"context":1000000},"modalities":{"input":["text","image/png"]}}
    ]});
    mock.state
        .responses
        .lock()
        .unwrap()
        .extend((0..2).map(|_| Scripted::json(200, body.to_string())));
    let mut provider = saved_definition(&url, Profile::OpenAi);
    provider.provider_version = Some(2);
    provider.plugin = Some(plugin.id.clone());
    let (registry, reads) = counting_registry(catalog_with(provider));
    registry.set_provider_plugins(std::slice::from_ref(&plugin));
    let mut params = draft("new", Profile::OpenAi, &url, None);
    params.plugin = Some(plugin.id);
    for target in [params, saved("saved")] {
        let result = run(&registry, target).await.unwrap();
        assert_eq!(result.models.len(), 1);
        let model = &result.models[0];
        assert_eq!(model.wire_model, "minimax-m4");
        assert_eq!(model.display_name, "MiniMax M4");
        assert_eq!(model.context_window, Some(1000000));
        assert_eq!(model.supports_image_input, Some(true));
    }
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    for request in mock.requests() {
        assert_eq!(request.method, "GET");
        assert_eq!(request.uri, "/inference/go/v1/models");
        assert!(
            !request.headers.contains_key("x-api-key")
                && !request.headers.contains_key("authorization")
        );
    }
}

#[tokio::test]
async fn plan_discovery_uses_only_declared_targets_and_keeps_keys_separate() {
    let mock = Mock::new(vec![
        anthropic_page(&[("MiniMax-M4", "M4")], false, Some("MiniMax-M4")),
        anthropic_page(&[("other", "Other")], false, Some("other")),
    ])
    .await;
    let mut plugin = plans_plugin();
    let unsupported = mock.base_path("/unsupported");
    let unsupported_plan = plugin
        .plans
        .iter_mut()
        .find(|p| p.id == "kimi-code")
        .unwrap();
    unsupported_plan.base_url = unsupported.clone();
    unsupported_plan.model_discovery = None;
    let url = mock.base_path("/anthropic/v1");
    let plan = plugin
        .plans
        .iter_mut()
        .find(|p| p.id == "minimax-m-plan")
        .unwrap();
    plan.base_url = url.clone();
    let mut provider = saved_definition(&url, Profile::OpenAi);
    provider.provider_version = Some(2);
    provider.plugin = Some(plugin.id.clone());
    let (registry, reads) = counting_registry(catalog_with(provider));
    registry.set_provider_plugins(&[]);
    assert!(run(&registry, saved("saved")).await.is_err());
    registry.set_provider_plugins(std::slice::from_ref(&plugin));
    let plan_draft = |url: &str| {
        let mut params = draft("new", Profile::OpenAi, url, Some("draft-key"));
        params.plugin = Some(plugin.id.clone());
        params
    };
    assert!(
        run(&registry, plan_draft(&mock.base_path("/other")))
            .await
            .is_err()
    );
    assert!(run(&registry, plan_draft(&unsupported)).await.is_err());
    assert!(
        run(&registry, draft("saved", Profile::OpenAi, &url, None))
            .await
            .is_err()
    );
    assert!(mock.requests().is_empty());
    let result = run(&registry, plan_draft(&url)).await.unwrap();
    assert_eq!(result.profile, Profile::OpenAi);
    assert_eq!(result.models[0].wire_model, "MiniMax-M4");
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    let saved_result = run(&registry, saved("saved")).await.unwrap();
    assert_eq!(saved_result.models[0].wire_model, "other");
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].headers["x-api-key"], "draft-key");
    assert_eq!(requests[1].headers["x-api-key"], SECRET);
    for request in requests {
        assert_eq!(request.method, "GET");
        assert_eq!(request.uri, "/anthropic/v1/models?limit=1000");
        assert!(!request.headers.contains_key("authorization"));
    }
}

#[tokio::test]
async fn anthropic_pagination_sends_limit_and_after_id_with_protocol_auth() {
    let mock = Mock::new(vec![
        anthropic_page(&[("claude-a", "Claude A")], true, Some("cursor/one")),
        anthropic_page(&[("claude-b", "Claude B")], false, None),
    ])
    .await;
    let registry = plain_registry(catalog_with(saved_definition(
        &mock.base_path("/v1"),
        Profile::AnthropicMessages,
    )));
    let report = run(&registry, saved("saved")).await.unwrap();
    assert_eq!(report.pages, 2);
    assert!(!report.truncated);
    let rows: Vec<(&str, &str)> = report
        .models
        .iter()
        .map(|model| (model.wire_model.as_str(), model.display_name.as_str()))
        .collect();
    assert_eq!(
        rows,
        vec![("claude-a", "Claude A"), ("claude-b", "Claude B")]
    );

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].uri, "/v1/models?limit=1000");
    assert_eq!(
        requests[1].uri,
        "/v1/models?limit=1000&after_id=cursor%2Fone"
    );
    for request in &requests {
        assert_eq!(request.method, "GET");
        assert_eq!(request.headers["x-api-key"], SECRET);
        assert_eq!(request.headers["anthropic-version"], "2023-06-01");
        assert!(!request.headers.contains_key("authorization"));
    }
}

#[tokio::test]
async fn anthropic_repeated_or_missing_cursor_is_a_static_protocol_error() {
    let mock = Mock::new(vec![
        anthropic_page(&[("a", "A")], true, Some("same")),
        anthropic_page(&[("b", "B")], true, Some("same")),
    ])
    .await;
    let registry = plain_registry(catalog_with(saved_definition(
        &mock.base_path("/v1"),
        Profile::AnthropicMessages,
    )));
    let error = run(&registry, saved("saved")).await.unwrap_err();
    assert_eq!(code(&error), "repeated_models_cursor");
    assert_eq!(mock.count(), 2);
    assert!(!serde_json::to_string(&error).unwrap().contains(SECRET));

    let mock = Mock::new(vec![anthropic_page(&[("a", "A")], true, None)]).await;
    let registry = plain_registry(catalog_with(saved_definition(
        &mock.base_path("/v1"),
        Profile::AnthropicMessages,
    )));
    let error = run(&registry, saved("saved")).await.unwrap_err();
    assert_eq!(code(&error), "invalid_models_cursor");
    assert_eq!(mock.count(), 1);

    let mock = Mock::new(vec![Scripted::json(
        200,
        json!({ "data": [{ "id": "a" }], "has_more": true, "last_id": 7 }).to_string(),
    )])
    .await;
    let registry = plain_registry(catalog_with(saved_definition(
        &mock.base_path("/v1"),
        Profile::AnthropicMessages,
    )));
    let error = run(&registry, saved("saved")).await.unwrap_err();
    assert_eq!(code(&error), "invalid_models_cursor");
    assert_eq!(mock.count(), 1);

    // An Anthropic page without has_more is malformed rather than assumed done.
    let mock = Mock::new(vec![Scripted::json(
        200,
        json!({ "data": [{ "id": "a" }] }).to_string(),
    )])
    .await;
    let registry = plain_registry(catalog_with(saved_definition(
        &mock.base_path("/v1"),
        Profile::AnthropicMessages,
    )));
    let error = run(&registry, saved("saved")).await.unwrap_err();
    assert_eq!(code(&error), "invalid_models_page");
}

#[tokio::test]
async fn anthropic_page_cap_and_model_cap_stop_with_explicit_truncation() {
    // Eight pages of has_more=true stop at the page budget without a ninth GET.
    let mut script = Vec::new();
    for index in 0..MAX_PAGES {
        let model = format!("m{index}");
        let cursor = format!("c{index}");
        script.push(anthropic_page(&[(&model, "M")], true, Some(&cursor)));
    }
    let mock = Mock::new(script).await;
    let registry = plain_registry(catalog_with(saved_definition(
        &mock.base_path("/v1"),
        Profile::AnthropicMessages,
    )));
    let report = run(&registry, saved("saved")).await.unwrap();
    assert_eq!(report.pages, MAX_PAGES);
    assert_eq!(report.models.len(), MAX_PAGES);
    assert!(report.truncated);
    assert_eq!(mock.count(), MAX_PAGES);

    // The unique-model cap stops mid-page and never fetches another page.
    let first: Vec<String> = (0..1000).map(|index| format!("first-{index}")).collect();
    let second: Vec<String> = (0..100).map(|index| format!("second-{index}")).collect();
    let mock = Mock::new(vec![
        anthropic_page_owned(&first, true, Some("cursor-1")),
        anthropic_page_owned(&second, false, None),
    ])
    .await;
    let registry = plain_registry(catalog_with(saved_definition(
        &mock.base_path("/v1"),
        Profile::AnthropicMessages,
    )));
    let report = run(&registry, saved("saved")).await.unwrap();
    assert_eq!(report.models.len(), MAX_MODELS);
    assert!(report.truncated);
    assert_eq!(report.pages, 2);
    assert_eq!(mock.count(), 2);
    let unique: HashSet<&str> = report
        .models
        .iter()
        .map(|model| model.suggested_id.as_str())
        .collect();
    assert_eq!(unique.len(), MAX_MODELS);
    assert!(report.models.iter().all(|model| {
        !model.suggested_id.is_empty()
            && model.suggested_id.len() <= MAX_ID_BYTES
            && model
                .suggested_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    }));
}

#[tokio::test]
async fn anthropic_model_cap_at_page_boundary_respects_has_more() {
    let ids: Vec<String> = (0..MAX_MODELS).map(|index| format!("m{index}")).collect();
    let (first, last) = ids.split_at(PAGE_LIMIT);
    for has_more in [false, true] {
        let mock = Mock::new(vec![
            anthropic_page_owned(first, true, Some("cursor-1")),
            anthropic_page_owned(last, has_more, has_more.then_some("cursor-2")),
        ])
        .await;
        let registry = plain_registry(catalog_with(saved_definition(
            &mock.base_path("/v1"),
            Profile::AnthropicMessages,
        )));
        let report = run(&registry, saved("saved")).await.unwrap();
        assert_eq!(report.models.len(), MAX_MODELS);
        assert_eq!(
            report.models.last().unwrap().wire_model,
            ids[MAX_MODELS - 1]
        );
        assert_eq!(report.truncated, has_more, "last page has_more={has_more}");
        assert_eq!(report.pages, 2);
        assert_eq!(mock.count(), 2, "no request after filling the cap");
    }
}

/// Exactly `bytes` bytes with half quotes and a unique base-26 prefix.
/// JSON escaping makes quote-heavy provider data larger on the wire than the
/// raw model sizes alone suggest.
fn quote_heavy(index: usize, bytes: usize) -> String {
    assert_eq!(bytes % 2, 0);
    let alphabet = b"abcdefghijklmnopqrstuvwxyz";
    let mut value = "\"".repeat(bytes / 2);
    value.reserve(bytes / 2);
    let mut encoded = index;
    for position in 0..bytes / 2 {
        let letter = if position < 8 {
            let digit = encoded % alphabet.len();
            encoded /= alphabet.len();
            alphabet[digit] as char
        } else {
            alphabet[(index + position) % alphabet.len()] as char
        };
        value.push(letter);
    }
    assert_eq!(value.len(), bytes);
    value
}

#[test]
fn report_that_cannot_fit_even_without_models_is_a_static_error() {
    let report = DiscoveryReport {
        provider_id: "x".repeat(MAX_REPORT_BYTES + 1),
        profile: Profile::OpenAi,
        models: Vec::new(),
        truncated: false,
        pages: 1,
    };
    let error = bounded_report(report).unwrap_err();
    assert_eq!(error.kind(), "protocol");
    assert_eq!(error.code(), "discovery_result_too_large");
}

#[tokio::test]
async fn quote_heavy_858_models_are_bounded_to_the_report_headroom() {
    const MODEL_COUNT: usize = 858;
    const REPORT_HEADROOM: usize = 64 * 1024;
    let report_limit = crate::wire::MAX_FRAME_BYTES - REPORT_HEADROOM;

    // 256-byte wire IDs and 512-byte display names, each exactly half quotes.
    // The provider body stays below the 1 MiB response budget; the untrimmed
    // report is larger because it repeats both strings and adds a suggested id.
    let expected: Vec<DiscoveredModel> = (0..MODEL_COUNT)
        .map(|index| {
            let wire_model = quote_heavy(index, MAX_WIRE_MODEL_BYTES);
            let display_name = quote_heavy(index, MAX_DISPLAY_NAME_BYTES);
            let mut used = HashSet::new();
            let suggested_id = suggest_id(&wire_model, &mut used);
            DiscoveredModel {
                wire_model,
                display_name,
                suggested_id,
                context_window: None,
                supports_image_input: None,
            }
        })
        .collect();
    let data: Vec<Value> = expected
        .iter()
        .map(|model| {
            json!({
                "id": &model.wire_model,
                "display_name": &model.display_name,
            })
        })
        .collect();
    let body = json!({ "data": data }).to_string();
    assert!(
        body.len() < MAX_RESPONSE_BYTES,
        "provider body {} must stay below the response budget",
        body.len()
    );

    let mock = Mock::new(vec![Scripted::json(200, body)]).await;
    let registry = plain_registry(catalog_with(saved_definition(
        &mock.base_path("/v1"),
        Profile::OpenAi,
    )));
    let report = run(&registry, saved("saved")).await.unwrap();
    let compact = serde_json::to_vec(&report).unwrap();
    assert!(
        compact.len() <= report_limit,
        "compact report {} exceeds {}",
        compact.len(),
        report_limit
    );
    assert!(report.truncated);
    assert!(!report.models.is_empty());
    assert!(report.models.len() < expected.len());
    assert_eq!(report.pages, 1);
    for (actual, expected) in report.models.iter().zip(expected.iter()) {
        assert_eq!(actual.wire_model, expected.wire_model);
        assert_eq!(actual.display_name, expected.display_name);
        assert_eq!(actual.suggested_id, expected.suggested_id);
    }
    let unique: HashSet<&str> = report
        .models
        .iter()
        .map(|model| model.suggested_id.as_str())
        .collect();
    assert_eq!(unique.len(), report.models.len());

    let response = crate::wire::success(
        json!("provider-discovery-p2"),
        serde_json::to_value(&report).unwrap(),
    );
    let forwarded = json!({ "response": response });
    let frame = serde_json::to_vec(&forwarded).unwrap();
    assert!(
        frame.len() <= crate::wire::MAX_FRAME_BYTES,
        "rpc.dispatch forwarded frame {} exceeds the global frame limit",
        frame.len()
    );
    let host = crate::wire::success(json!("p:858"), forwarded);
    let host_frame = serde_json::to_vec(&host).unwrap();
    assert!(
        host_frame.len() <= crate::wire::MAX_FRAME_BYTES,
        "final host response frame {} exceeds the global frame limit",
        host_frame.len()
    );
    assert_eq!(mock.count(), 1);
}

#[tokio::test]
async fn openai_model_cap_only_truncates_for_an_omitted_unique_model() {
    let ids: Vec<String> = (0..MAX_MODELS).map(|index| format!("m{index}")).collect();
    let overflow = format!("m{MAX_MODELS}");
    for (extra, truncated) in [
        (None, false),
        (Some("m0"), false),
        (Some(overflow.as_str()), true),
    ] {
        let page: Vec<&str> = ids.iter().map(String::as_str).chain(extra).collect();
        let mock = Mock::new(vec![openai_page(&page)]).await;
        let registry = plain_registry(catalog_with(saved_definition(
            &mock.base_path("/v1"),
            Profile::OpenAi,
        )));
        let report = run(&registry, saved("saved")).await.unwrap();
        assert_eq!(report.models.len(), MAX_MODELS);
        assert_eq!(
            report.models.last().unwrap().wire_model,
            page[MAX_MODELS - 1]
        );
        assert_eq!(report.truncated, truncated, "extra id {extra:?}");
        assert_eq!(report.pages, 1);
        assert_eq!(mock.count(), 1);
    }
}

// ---------------------------------------------------------------------------
// Strict strings, malformed pages, suggested ids and response bounds.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn malformed_pages_and_invalid_strings_are_static_protocol_errors() {
    let oversized_wire = format!("x{}", "y".repeat(MAX_WIRE_MODEL_BYTES));
    let oversized_display = "z".repeat(MAX_DISPLAY_NAME_BYTES + 1);
    let cases: Vec<(String, &str)> = vec![
        ("not-json".into(), "invalid_models_json"),
        (
            json!({ "data": {} }).to_string(),
            "invalid_models_structure",
        ),
        (
            json!({ "data": [1] }).to_string(),
            "invalid_models_structure",
        ),
        (
            json!({ "data": [{ "display_name": "x" }] }).to_string(),
            "invalid_model_id",
        ),
        (
            json!({ "data": [{ "id": "" }] }).to_string(),
            "invalid_model_id",
        ),
        (
            json!({ "data": [{ "id": "bad\u{1}" }] }).to_string(),
            "invalid_model_id",
        ),
        (
            json!({ "data": [{ "id": oversized_wire }] }).to_string(),
            "invalid_model_id",
        ),
        (
            json!({ "data": [{ "id": "ok", "display_name": 5 }] }).to_string(),
            "invalid_model_display_name",
        ),
        (
            json!({ "data": [{ "id": "ok", "display_name": "bad\u{7}" }] }).to_string(),
            "invalid_model_display_name",
        ),
        (
            json!({ "data": [{ "id": "ok", "display_name": oversized_display }] }).to_string(),
            "invalid_model_display_name",
        ),
    ];
    for (body, expected) in cases {
        let mock = Mock::new(vec![Scripted::json(200, body)]).await;
        let registry = plain_registry(catalog_with(saved_definition(
            &mock.base_path("/v1"),
            Profile::OpenAi,
        )));
        let error = run(&registry, saved("saved")).await.unwrap_err();
        assert_eq!(code(&error), expected);
        assert!(!serde_json::to_string(&error).unwrap().contains(SECRET));
        assert_eq!(mock.count(), 1);
    }

    // Wrong item/service shape is rejected instead of silently skipped.
    let mock = Mock::new(vec![Scripted::json(
        200,
        json!({ "models": [] }).to_string(),
    )])
    .await;
    let registry = plain_registry(catalog_with(saved_definition(
        &mock.base_path("/v1"),
        Profile::OpenAi,
    )));
    let error = run(&registry, saved("saved")).await.unwrap_err();
    assert_eq!(code(&error), "invalid_models_structure");
}

#[tokio::test]
async fn suggested_ids_are_bounded_charset_safe_collision_stable_and_deterministic() {
    let long_a = format!("{}{}", "a".repeat(MAX_ID_BYTES), "x".repeat(18));
    let long_b = format!("{}{}", "a".repeat(MAX_ID_BYTES), "y".repeat(18));
    let body = json!({
        "data": [
            { "id": long_a },
            { "id": long_b },
            { "id": "a/b" },
            { "id": "a:b" }
        ]
    })
    .to_string();
    let mock = Mock::new(vec![
        Scripted::json(200, body.clone()),
        Scripted::json(200, body),
    ])
    .await;
    let registry = plain_registry(catalog_with(saved_definition(
        &mock.base_path("/v1"),
        Profile::OpenAi,
    )));
    let first = run(&registry, saved("saved")).await.unwrap();
    let second = run(&registry, saved("saved")).await.unwrap();
    let ids: Vec<&str> = first
        .models
        .iter()
        .map(|model| model.suggested_id.as_str())
        .collect();
    assert_eq!(ids.len(), 4);
    assert!(ids.iter().all(|id| {
        !id.is_empty()
            && id.len() <= MAX_ID_BYTES
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
    }));
    assert_eq!(ids[0].len(), MAX_ID_BYTES);
    assert_eq!(ids[1], format!("{}-2", "a".repeat(MAX_ID_BYTES - 2)));
    assert_eq!(ids[2], "a-b");
    assert_eq!(ids[3], "a-b-2");
    let again: Vec<&str> = second
        .models
        .iter()
        .map(|model| model.suggested_id.as_str())
        .collect();
    assert_eq!(ids, again);
}

#[tokio::test]
async fn response_content_length_and_stream_are_bounded() {
    // Advertised length exceeds the aggregate budget.
    let (base, server) = raw_once(
        json_headers("200 OK", MAX_RESPONSE_BYTES + 1),
        Duration::ZERO,
        Duration::from_secs(2),
    )
    .await;
    let registry = plain_registry(catalog_with(saved_definition(
        &format!("{base}/v1"),
        Profile::OpenAi,
    )));
    let error = run(&registry, saved("saved")).await.unwrap_err();
    assert_eq!(code(&error), "discovery_response_too_large");
    server.abort();

    // A streamed body without a length is capped while reading, before parse.
    let mut response =
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n".to_vec();
    response.extend(std::iter::repeat_n(b'x', MAX_RESPONSE_BYTES + 16));
    let (base, server) = raw_once(response, Duration::ZERO, Duration::ZERO).await;
    let registry = plain_registry(catalog_with(saved_definition(
        &format!("{base}/v1"),
        Profile::OpenAi,
    )));
    let error = run(&registry, saved("saved")).await.unwrap_err();
    assert_eq!(code(&error), "discovery_response_too_large");
    server.abort();

    // The aggregate budget is shared: a second page that would exceed the
    // remaining bytes fails before parsing it.
    let padding = "p".repeat(600 * 1024);
    let page = |has_more: bool, last_id: &str| {
        Scripted::json(
            200,
            json!({
                "data": [{ "id": last_id }],
                "has_more": has_more,
                "last_id": last_id,
                "padding": padding,
            })
            .to_string(),
        )
    };
    let mock = Mock::new(vec![page(true, "cursor-1"), page(false, "cursor-2")]).await;
    let registry = plain_registry(catalog_with(saved_definition(
        &format!("{}/v1", mock.base()),
        Profile::AnthropicMessages,
    )));
    let error = run(&registry, saved("saved")).await.unwrap_err();
    assert_eq!(code(&error), "discovery_response_too_large");
    assert_eq!(mock.count(), 2);
}

// ---------------------------------------------------------------------------
// HTTP status, redirects and cancellation.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn http_errors_are_static_and_never_read_the_body() {
    let (base, server) = raw_once(
        json_headers("401 Unauthorized", 1_000_000),
        Duration::ZERO,
        Duration::from_secs(2),
    )
    .await;
    let mut provider = saved_definition(&format!("{base}/v1"), Profile::OpenAi);
    // A body read would stall here for the server's hold duration.
    provider.idle_timeout_ms = 30_000;
    provider.total_timeout_ms = 30_000;
    let registry = plain_registry(catalog_with(provider));
    let started = std::time::Instant::now();
    let error = tokio::time::timeout(
        WAIT,
        registry.discover(saved("saved"), CancellationToken::new()),
    )
    .await
    .expect("an HTTP error body must not be awaited")
    .unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "HTTP error body was read instead of returning immediately"
    );
    assert_eq!(error.code, NOT_READY);
    let data = error.data.as_ref().unwrap();
    assert_eq!(data["kind"], "http");
    assert_eq!(data["http_status"], 401);
    let text = serde_json::to_string(&error).unwrap();
    assert!(!text.contains(SECRET));
    server.abort();

    // A redirect is never followed; the second origin receives no request.
    let target = Mock::new(vec![]).await;
    let location = format!("{}/v1/models", target.base());
    let response = format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .into_bytes();
    let (base, server) = raw_once(response, Duration::ZERO, Duration::ZERO).await;
    let registry = plain_registry(catalog_with(saved_definition(
        &format!("{base}/v1"),
        Profile::OpenAi,
    )));
    let error = run(&registry, saved("saved")).await.unwrap_err();
    assert_eq!(error.code, NOT_READY);
    assert_eq!(error.data.as_ref().unwrap()["http_status"], 302);
    assert_eq!(target.count(), 0);
    server.abort();

    // A server error is a single attempt: neither discovery nor the client
    // retries it.
    let mock = Mock::new(vec![
        Scripted::json(500, "{\"error\":\"server\"}".into()),
        openai_page(&["must-not-be-fetched"]),
    ])
    .await;
    let registry = plain_registry(catalog_with(saved_definition(
        &mock.base_path("/v1"),
        Profile::OpenAi,
    )));
    let error = run(&registry, saved("saved")).await.unwrap_err();
    assert_eq!(error.data.as_ref().unwrap()["http_status"], 500);
    assert_eq!(mock.count(), 1);
}

#[tokio::test]
async fn cancelled_and_timed_out_discovery_are_static() {
    // Already cancelled: no socket is ever contacted.
    let mock = Mock::new(vec![openai_page(&["never"])]).await;
    let registry = plain_registry(catalog_with(saved_definition(
        &mock.base_path("/v1"),
        Profile::OpenAi,
    )));
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = registry.discover(saved("saved"), cancel).await.unwrap_err();
    assert_eq!(error.code, NOT_READY);
    assert_eq!(error.data.as_ref().unwrap()["kind"], "cancelled");
    assert_eq!(mock.count(), 0);

    // Cancellation while the body is stalled wins over the idle bound.
    let (base, server) = raw_once(
        json_headers("200 OK", 100),
        Duration::ZERO,
        Duration::from_secs(2),
    )
    .await;
    let mut provider = saved_definition(&format!("{base}/v1"), Profile::OpenAi);
    provider.idle_timeout_ms = 5000;
    provider.total_timeout_ms = 5000;
    let registry = Arc::new(plain_registry(catalog_with(provider)));
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let error = tokio::time::timeout(WAIT, registry.discover(saved("saved"), cancel))
        .await
        .expect("cancellation must wake discovery")
        .unwrap_err();
    assert_eq!(error.data.as_ref().unwrap()["kind"], "cancelled");
    server.abort();

    // Idle timeout while the body stalls.
    let (base, server) = raw_once(
        json_headers("200 OK", 100),
        Duration::ZERO,
        Duration::from_secs(2),
    )
    .await;
    let mut provider = saved_definition(&format!("{base}/v1"), Profile::OpenAi);
    provider.idle_timeout_ms = 100;
    provider.total_timeout_ms = 5000;
    let registry = plain_registry(catalog_with(provider));
    let error = run(&registry, saved("saved")).await.unwrap_err();
    assert_eq!(error.data.as_ref().unwrap()["kind"], "timeout");
    assert_eq!(error.data.as_ref().unwrap()["code"], "stream_idle");
    server.abort();

    // Total deadline while waiting for response headers.
    let (base, server) = raw_once(
        json_headers("200 OK", 2),
        Duration::from_millis(500),
        Duration::ZERO,
    )
    .await;
    let mut provider = saved_definition(&format!("{base}/v1"), Profile::OpenAi);
    provider.idle_timeout_ms = 5000;
    provider.total_timeout_ms = 100;
    let registry = plain_registry(catalog_with(provider));
    let error = run(&registry, saved("saved")).await.unwrap_err();
    assert_eq!(error.data.as_ref().unwrap()["kind"], "timeout");
    assert_eq!(error.data.as_ref().unwrap()["code"], "total_deadline");
    server.abort();
}

// ---------------------------------------------------------------------------
// Strict request shape.
// ---------------------------------------------------------------------------

#[test]
fn discovery_params_reject_unknown_or_secret_reference_fields() {
    for value in [
        json!({ "provider_id": "p", "api_key_env": "X" }),
        json!({ "provider_id": "p", "api_key_file": "/tmp/x" }),
        json!({ "provider_id": "p", "headers": {} }),
        json!({ "provider_id": "p", "proxy": {} }),
        json!({ "provider_id": "p", "model": "m" }),
    ] {
        assert!(
            serde_json::from_value::<DiscoverModelsParams>(value).is_err(),
            "unknown discovery field must be rejected"
        );
    }
    let parsed: DiscoverModelsParams =
        serde_json::from_value(json!({ "provider_id": "p" })).unwrap();
    assert!(parsed.profile.is_none() && parsed.base_url.is_none() && parsed.api_key.is_none());
    let parsed: DiscoverModelsParams =
        serde_json::from_value(json!({ "provider_id": "p", "profile": "open_ai" })).unwrap();
    assert_eq!(parsed.profile, Some(Profile::OpenAi));
}
