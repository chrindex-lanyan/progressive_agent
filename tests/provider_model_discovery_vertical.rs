#![cfg(target_os = "linux")]
//! Real Core RPC vertical for provider.models.discover.
//!
//! The test wires an in-process Core with a durable provider settings overlay
//! and a loopback-only mock origin. It uses fake per-test credentials, never a
//! real provider or external network. Verified here:
//! - the independent capability and strict RPC shape;
//! - GET /models only, never inference POST;
//! - saved/draft target credential and transport rules;
//! - zero-model provider support without a resolve(selection);
//! - catalog JSON bytes, revision and managed credential files are unchanged;
//! - a secret never appears in an RPC result or diagnostic.
//!
//! Explicit candidate add and provider.settings.save remain the only mutation;
//! this file never calls them after setup and asserts the catalogs stay equal.

use axum::{
    Router,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use progressive_agent::{
    core::Core,
    prompts::PromptSettings,
    provider_settings::{CatalogSource, ProviderSettings},
    providers::catalog::ProviderCatalog,
    runtime::RuntimeSettings,
    storage::Storage,
    tools::{ToolHost, ToolSettings},
    wire::{self, RpcError},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

const MANAGED_KEY: &str = "vertical-managed-key-must-not-leak";
const EMPTY_KEY: &str = "vertical-empty-key-must-not-leak";
const ONE_TIME_KEY: &str = "vertical-one-time-key-must-not-leak";
const EXPLICIT_KEY: &str = "vertical-explicit-key-must-not-leak";
const NEW_KEY: &str = "vertical-new-key-must-not-leak";
const NEAR_KEY: &str = "vertical-near-limit-key-must-not-leak";
const NEAR_MODEL_COUNT: usize = 858;

/// Exactly `bytes` bytes with half quotes and a unique base-26 prefix. The
/// escaped second half makes the provider response large enough to exercise
/// the report budget without exceeding the independent response budget.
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

fn near_limit_models() -> Vec<Value> {
    (0..NEAR_MODEL_COUNT)
        .map(|index| {
            json!({
                "id": quote_heavy(index, 256),
                "display_name": quote_heavy(index, 512),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Loopback management/inference fixture.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    uri: String,
    headers: BTreeMap<String, String>,
}

#[derive(Clone, Default)]
struct MockState {
    requests: Arc<Mutex<Vec<Recorded>>>,
    inference: Arc<Mutex<usize>>,
}

struct Mock {
    base: String,
    state: MockState,
    task: tokio::task::JoinHandle<()>,
}

impl Mock {
    async fn new() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = MockState::default();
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

    fn requests(&self) -> Vec<Recorded> {
        self.state.requests.lock().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.state.requests.lock().unwrap().len()
    }

    fn inference(&self) -> usize {
        *self.state.inference.lock().unwrap()
    }

    fn last_for(&self, uri: &str) -> Recorded {
        self.requests()
            .into_iter()
            .rev()
            .find(|request| request.uri == uri)
            .unwrap_or_else(|| panic!("no request for {uri}"))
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
    let path = uri.path().to_owned();
    state.requests.lock().unwrap().push(Recorded {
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
    });
    if method == Method::GET && path.ends_with("/models") {
        let body = if path.starts_with("/v1/") {
            json!({
                "object": "list",
                "data": [
                    { "id": "saved-wire", "display_name": "Saved Wire" },
                    { "id": "shared-wire" }
                ]
            })
        } else if path.starts_with("/v2/") {
            json!({
                "object": "list",
                "data": [{ "id": "changed-wire", "display_name": "Changed Wire" }]
            })
        } else if path.starts_with("/near/") {
            json!({ "object": "list", "data": near_limit_models() })
        } else {
            json!({ "object": "list", "data": [] })
        };
        return (
            [(header::CONTENT_TYPE, "application/json")],
            body.to_string(),
        )
            .into_response();
    }
    // Any POST (or unexpected GET) is inference; discovery must never do this.
    *state.inference.lock().unwrap() += 1;
    (StatusCode::INTERNAL_SERVER_ERROR, "inference is forbidden").into_response()
}

// ---------------------------------------------------------------------------
// In-process Core RPC fixture.
// ---------------------------------------------------------------------------

struct Fixture {
    core: Arc<Core>,
    instance: Uuid,
    client: Uuid,
    settings: ProviderSettings,
    mock: Mock,
    _temp: tempfile::TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.core.shutdown();
    }
}

fn model(base_url: &str) -> Value {
    json!({
        "name": "provider",
        "enabled": true,
        "profile": "open_ai",
        "base_url": base_url,
        "api_key_env": "",
        "api_key_file": "",
        "connect_timeout_ms": 2000,
        "idle_timeout_ms": 3000,
        "total_timeout_ms": 5000,
        "headers": {},
        "proxy": null,
        "models": {}
    })
}

async fn fixture() -> Fixture {
    let mock = Mock::new().await;
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    let tools = Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap());
    let mut saved = model(&format!("{}/v1", mock.base()));
    saved["name"] = json!("Saved provider");
    saved["headers"] =
        json!({ "x-saved-header": { "value_env": "PA_TEST_DISCOVERY_SAVED_HEADER" } });
    saved["models"] = json!({
        "small": {
            "wire_model": "saved-wire",
            "label": "Small",
            "enabled": true,
            "context_window": 32768,
            "max_output_tokens": 1024,
            "vision": false,
            "thinking": false,
            "thinking_levels": [],
            "default_thinking_level": null,
            "thinking_level_map": {},
            "tools": true
        }
    });
    let mut empty = model(&format!("{}/v3", mock.base()));
    empty["name"] = json!("Zero model provider");
    let catalog: ProviderCatalog = serde_json::from_value(json!({
        "default": { "provider_id": "saved", "model_id": "small" },
        "providers": { "saved": saved, "empty": empty }
    }))
    .unwrap();
    let settings = ProviderSettings::new(&data, catalog.clone());
    let core = Core::new(storage, 4);
    core.configure_catalog_runtime_with_provider_settings(
        tools,
        catalog,
        Some(settings.clone()),
        CatalogSource::Config,
        PromptSettings::default(),
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let client = core
        .handle(
            instance,
            "client.open",
            json!({ "key": "discovery-vertical" }),
        )
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    Fixture {
        core,
        instance,
        client,
        settings,
        mock,
        _temp: temp,
    }
}

async fn rpc(fixture: &Fixture, method: &str, params: Value) -> Result<Value, RpcError> {
    let forwarded = fixture
        .core
        .handle(
            fixture.instance,
            "rpc.dispatch",
            json!({
                "client_ref": fixture.client,
                "request": wire::request("discovery-vertical", method, params),
            }),
        )
        .await?;
    let response = forwarded["response"].clone();
    if let Some(error) = response.get("error") {
        return Err(serde_json::from_value(error.clone()).unwrap());
    }
    Ok(response["result"].clone())
}

fn capabilities(info: &Value) -> Vec<&str> {
    info["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect()
}

fn key_directory(fixture: &Fixture) -> PathBuf {
    fixture
        .settings
        .managed_key_path("saved")
        .parent()
        .unwrap()
        .to_path_buf()
}

fn directory_listing(path: &PathBuf) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

// ---------------------------------------------------------------------------
// Vertical.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn provider_model_discovery_vertical_is_read_only_and_secret_safe() {
    // Isolate synthetic transport ENV; never mutate it with Tokio threads alive.
    if std::env::var("PA_TEST_DISCOVERY_SAVED_HEADER").as_deref() != Ok("saved-only") {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "provider_model_discovery_vertical_is_read_only_and_secret_safe",
            ])
            .env("PA_TEST_DISCOVERY_SAVED_HEADER", "saved-only")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let fixture = fixture().await;
    let mut reports: Vec<Value> = Vec::new();

    // The capability is advertised independently of the provider settings
    // capability group, while provider.test/settings remain available.
    let info = rpc(&fixture, "system.info", json!({})).await.unwrap();
    let capabilities = capabilities(&info);
    for capability in [
        "provider.models.discover",
        "provider.test",
        "provider.settings.get",
        "provider.settings.save",
        "provider.settings.reset",
    ] {
        assert!(
            capabilities.contains(&capability),
            "missing capability {capability}"
        );
    }
    reports.push(info);

    // Persist a catalog plus managed credentials through the real settings RPC.
    // This is the only mutation in this test.
    let initial = rpc(&fixture, "provider.settings.get", json!({}))
        .await
        .unwrap();
    let revision = initial["revision"].as_str().unwrap().to_owned();
    let saved = rpc(
        &fixture,
        "provider.settings.save",
        json!({
            "catalog": initial["catalog"],
            "expected_revision": revision,
            "credentials": { "saved": MANAGED_KEY, "empty": EMPTY_KEY }
        }),
    )
    .await
    .unwrap();
    let revision = saved["revision"].as_str().unwrap().to_owned();

    let settings_path = fixture.settings.path();
    let saved_key_path = PathBuf::from(
        fixture.settings.load().unwrap().unwrap().providers["saved"]
            .api_key_file
            .clone(),
    );
    let empty_key_path = PathBuf::from(
        fixture.settings.load().unwrap().unwrap().providers["empty"]
            .api_key_file
            .clone(),
    );
    let catalog_bytes = fs::read(&settings_path).unwrap();
    let saved_key_bytes = fs::read(&saved_key_path).unwrap();
    let empty_key_bytes = fs::read(&empty_key_path).unwrap();
    let saved_key_modified = fs::metadata(&saved_key_path).unwrap().modified().unwrap();
    let keys_before = directory_listing(&key_directory(&fixture));
    assert_eq!(keys_before.len(), 2);
    assert!(!String::from_utf8_lossy(&catalog_bytes).contains(MANAGED_KEY));

    let before = rpc(&fixture, "provider.settings.get", json!({}))
        .await
        .unwrap();
    assert_eq!(before["revision"], revision);

    // 1. Saved target: normalize through the live registry, reuse the managed
    // credential and the saved transport, and return exact candidate metadata.
    let result = rpc(
        &fixture,
        "provider.models.discover",
        json!({ "provider_id": "saved" }),
    )
    .await
    .unwrap();
    assert_eq!(result["provider_id"], "saved");
    assert_eq!(result["profile"], "open_ai");
    assert_eq!(result["truncated"], false);
    assert_eq!(result["pages"], 1);
    let models = result["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0]["wire_model"], "saved-wire");
    assert_eq!(models[0]["display_name"], "Saved Wire");
    assert_eq!(models[0]["suggested_id"], "saved-wire");
    assert_eq!(models[1]["wire_model"], "shared-wire");
    assert_eq!(models[1]["display_name"], "shared-wire");
    assert_eq!(models[1]["suggested_id"], "shared-wire");
    assert_eq!(models[0].as_object().unwrap().len(), 3);
    let saved_request = fixture.mock.last_for("/v1/models");
    assert_eq!(saved_request.method, "GET");
    assert_eq!(
        saved_request.headers["authorization"],
        format!("Bearer {MANAGED_KEY}")
    );
    assert_eq!(saved_request.headers["x-saved-header"], "saved-only");
    reports.push(result);

    // No catalog, revision or credential file changed and nothing was inferred.
    assert_eq!(fs::read(&settings_path).unwrap(), catalog_bytes);
    assert_eq!(fs::read(&saved_key_path).unwrap(), saved_key_bytes);
    assert_eq!(fs::read(&empty_key_path).unwrap(), empty_key_bytes);
    assert_eq!(
        fs::metadata(&saved_key_path).unwrap().modified().unwrap(),
        saved_key_modified
    );
    assert_eq!(directory_listing(&key_directory(&fixture)), keys_before);
    let after_saved = rpc(&fixture, "provider.settings.get", json!({}))
        .await
        .unwrap();
    assert_eq!(after_saved, before);
    reports.push(after_saved);

    // 2. Changed draft target: one-time key only, default transport. The saved
    // header, proxy and timeouts must not be inherited.
    let changed = rpc(
        &fixture,
        "provider.models.discover",
        json!({
            "provider_id": "saved",
            "profile": "open_ai",
            "base_url": format!("{}/v2", fixture.mock.base()),
            "api_key": ONE_TIME_KEY
        }),
    )
    .await
    .unwrap();
    assert_eq!(changed["provider_id"], "saved");
    assert_eq!(changed["models"][0]["wire_model"], "changed-wire");
    let changed_request = fixture.mock.last_for("/v2/models");
    assert_eq!(changed_request.method, "GET");
    assert_eq!(
        changed_request.headers["authorization"],
        format!("Bearer {ONE_TIME_KEY}")
    );
    assert!(!changed_request.headers.contains_key("x-saved-header"));
    reports.push(changed);

    // 3. Exact saved target through draft fields with an explicit key: the key
    // is request-only, and the saved transport still applies.
    let explicit = rpc(
        &fixture,
        "provider.models.discover",
        json!({
            "provider_id": "saved",
            "profile": "open_ai",
            "base_url": format!("{}/v1/", fixture.mock.base()),
            "api_key": EXPLICIT_KEY
        }),
    )
    .await
    .unwrap();
    assert_eq!(explicit["models"][0]["wire_model"], "saved-wire");
    let explicit_request = fixture.mock.last_for("/v1/models");
    assert_eq!(
        explicit_request.headers["authorization"],
        format!("Bearer {EXPLICIT_KEY}")
    );
    assert_eq!(explicit_request.headers["x-saved-header"], "saved-only");
    reports.push(explicit);

    // The explicit key never overwrote the managed credential.
    let managed_again = rpc(
        &fixture,
        "provider.models.discover",
        json!({ "provider_id": "saved" }),
    )
    .await
    .unwrap();
    assert_eq!(
        fixture.mock.last_for("/v1/models").headers["authorization"],
        format!("Bearer {MANAGED_KEY}")
    );
    reports.push(managed_again);

    // 4. A changed target without a key fails before any request.
    let count = fixture.mock.count();
    let error = rpc(
        &fixture,
        "provider.models.discover",
        json!({
            "provider_id": "saved",
            "profile": "open_ai",
            "base_url": format!("{}/v2", fixture.mock.base())
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, -32602);
    assert_eq!(
        error.data.as_ref().unwrap()["code"],
        "discovery_key_required"
    );
    assert_eq!(fixture.mock.count(), count);
    let error_text = serde_json::to_string(&error).unwrap();
    for secret in [MANAGED_KEY, ONE_TIME_KEY, EXPLICIT_KEY, EMPTY_KEY, NEW_KEY] {
        assert!(!error_text.contains(secret));
    }

    // 5. A saved provider with zero models works without resolve(selection).
    let zero = rpc(
        &fixture,
        "provider.models.discover",
        json!({ "provider_id": "empty" }),
    )
    .await
    .unwrap();
    assert_eq!(zero["provider_id"], "empty");
    assert_eq!(zero["models"], json!([]));
    assert_eq!(zero["pages"], 1);
    assert_eq!(zero["truncated"], false);
    assert_eq!(
        fixture.mock.last_for("/v3/models").headers["authorization"],
        format!("Bearer {EMPTY_KEY}")
    );
    reports.push(zero);

    // 6. A new, not-yet-saved provider works from a draft target and is never
    // persisted by discovery.
    let new_provider = rpc(
        &fixture,
        "provider.models.discover",
        json!({
            "provider_id": "brand-new",
            "profile": "open_ai",
            "base_url": format!("{}/v2", fixture.mock.base()),
            "api_key": NEW_KEY
        }),
    )
    .await
    .unwrap();
    assert_eq!(new_provider["provider_id"], "brand-new");
    assert_eq!(new_provider["models"][0]["wire_model"], "changed-wire");
    assert_eq!(
        fixture.mock.last_for("/v2/models").headers["authorization"],
        format!("Bearer {NEW_KEY}")
    );
    reports.push(new_provider);

    // 7. Strict RPC shape: unknown/env/file/header/proxy draft fields and a key
    // on saved-target mode are rejected without a request.
    let count = fixture.mock.count();
    for params in [
        json!({ "provider_id": "saved", "api_key_env": "X" }),
        json!({ "provider_id": "saved", "api_key_file": "/tmp/x" }),
        json!({ "provider_id": "saved", "headers": {} }),
        json!({ "provider_id": "saved", "proxy": {} }),
        json!({ "provider_id": "saved", "api_key": "key-without-target" }),
    ] {
        let error = rpc(&fixture, "provider.models.discover", params)
            .await
            .unwrap_err();
        assert_eq!(error.code, -32602);
        let text = serde_json::to_string(&error).unwrap();
        for secret in [MANAGED_KEY, ONE_TIME_KEY, EXPLICIT_KEY, EMPTY_KEY, NEW_KEY] {
            assert!(!text.contains(secret));
        }
    }
    assert_eq!(fixture.mock.count(), count);

    // provider.test remains its own explicit GET diagnostic and is not used as
    // a discovery fallback.
    let probe = rpc(
        &fixture,
        "provider.test",
        json!({ "provider_id": "saved", "model_id": "small" }),
    )
    .await
    .unwrap();
    assert_eq!(probe["inference_called"], false);
    assert_eq!(probe["model_endpoint"], "supported");
    assert_eq!(probe["model_ids"], json!(["saved-wire", "shared-wire"]));
    reports.push(probe);

    // Final read-only proof: no catalog/revision/credential change, no inference
    // and no secret in any result.
    let after = rpc(&fixture, "provider.settings.get", json!({}))
        .await
        .unwrap();
    assert_eq!(after, before);
    assert_eq!(fs::read(&settings_path).unwrap(), catalog_bytes);
    assert_eq!(fs::read(&saved_key_path).unwrap(), saved_key_bytes);
    assert_eq!(fs::read(&empty_key_path).unwrap(), empty_key_bytes);
    assert_eq!(
        fs::metadata(&saved_key_path).unwrap().modified().unwrap(),
        saved_key_modified
    );
    assert_eq!(directory_listing(&key_directory(&fixture)), keys_before);
    assert_eq!(fixture.mock.inference(), 0);
    for request in fixture.mock.requests() {
        assert_eq!(request.method, "GET");
        assert!(
            request.uri.ends_with("/models"),
            "unexpected discovery path {}",
            request.uri
        );
    }
    for report in reports {
        let text = serde_json::to_string(&report).unwrap();
        for secret in [MANAGED_KEY, ONE_TIME_KEY, EXPLICIT_KEY, EMPTY_KEY, NEW_KEY] {
            assert!(!text.contains(secret), "secret leaked into an RPC report");
        }
    }
}

#[tokio::test]
async fn near_limit_discovery_is_readable_frame_safe_and_connection_stays_usable() {
    let fixture = fixture().await;

    // Persist a normal catalog plus managed credentials first. The near-limit
    // discovery below is a draft target with a one-time key, so every byte of
    // this state must remain unchanged.
    let initial = rpc(&fixture, "provider.settings.get", json!({}))
        .await
        .unwrap();
    let revision = initial["revision"].as_str().unwrap().to_owned();
    rpc(
        &fixture,
        "provider.settings.save",
        json!({
            "catalog": initial["catalog"],
            "expected_revision": revision,
            "credentials": { "saved": MANAGED_KEY, "empty": EMPTY_KEY }
        }),
    )
    .await
    .unwrap();
    let before = rpc(&fixture, "provider.settings.get", json!({}))
        .await
        .unwrap();
    let settings_path = fixture.settings.path();
    let saved_key_path = PathBuf::from(
        fixture.settings.load().unwrap().unwrap().providers["saved"]
            .api_key_file
            .clone(),
    );
    let empty_key_path = PathBuf::from(
        fixture.settings.load().unwrap().unwrap().providers["empty"]
            .api_key_file
            .clone(),
    );
    let catalog_bytes = fs::read(&settings_path).unwrap();
    let saved_key_bytes = fs::read(&saved_key_path).unwrap();
    let empty_key_bytes = fs::read(&empty_key_path).unwrap();
    let keys_before = directory_listing(&key_directory(&fixture));

    let forwarded = fixture
        .core
        .handle(
            fixture.instance,
            "rpc.dispatch",
            json!({
                "client_ref": fixture.client,
                "request": wire::request(
                    "vertical-near-limit",
                    "provider.models.discover",
                    json!({
                        "provider_id": "near",
                        "profile": "open_ai",
                        "base_url": format!("{}/near", fixture.mock.base()),
                        "api_key": NEAR_KEY
                    }),
                ),
            }),
        )
        .await
        .unwrap();
    assert!(
        forwarded["response"].get("error").is_none(),
        "near-limit discovery returned an error"
    );
    let frame = serde_json::to_vec(&forwarded).unwrap();
    assert!(
        frame.len() <= wire::MAX_FRAME_BYTES,
        "complete rpc.dispatch forwarded envelope {} exceeds {}",
        frame.len(),
        wire::MAX_FRAME_BYTES
    );
    let host = wire::success(json!("p:vertical-near-limit"), forwarded.clone());
    let host_frame = serde_json::to_vec(&host).unwrap();
    assert!(
        host_frame.len() <= wire::MAX_FRAME_BYTES,
        "final host response frame {} exceeds {}",
        host_frame.len(),
        wire::MAX_FRAME_BYTES
    );
    let result = &forwarded["response"]["result"];
    assert_eq!(result["provider_id"], "near");
    assert_eq!(result["profile"], "open_ai");
    assert_eq!(result["pages"], 1);
    assert_eq!(result["truncated"], true);
    let models = result["models"].as_array().unwrap();
    assert!(
        !models.is_empty(),
        "near-limit report lost its whole prefix"
    );
    assert!(
        models.len() < NEAR_MODEL_COUNT,
        "near-limit report was not trimmed"
    );
    assert_eq!(models[0]["wire_model"], quote_heavy(0, 256));
    assert_eq!(models[0]["display_name"], quote_heavy(0, 512));

    let mut suggested = std::collections::HashSet::new();
    for model in models {
        let wire = model["wire_model"].as_str().unwrap();
        let display = model["display_name"].as_str().unwrap();
        let suggested_id = model["suggested_id"].as_str().unwrap();
        assert!(!wire.is_empty() && wire.len() <= 256);
        assert!(!display.is_empty() && display.len() <= 512);
        assert!(!suggested_id.is_empty() && suggested_id.len() <= 128);
        assert!(
            suggested.insert(suggested_id.to_owned()),
            "duplicate suggested id in near-limit report"
        );
    }
    let text = serde_json::to_string(&forwarded).unwrap();
    assert!(!text.contains(NEAR_KEY), "near-limit key leaked");

    // The same Core/client remains usable after the large result and no
    // catalog, revision or credential bytes changed.
    let after = rpc(&fixture, "provider.settings.get", json!({}))
        .await
        .unwrap();
    assert_eq!(after, before);
    let info = rpc(&fixture, "system.info", json!({})).await.unwrap();
    assert!(capabilities(&info).contains(&"provider.models.discover"));
    assert_eq!(fs::read(&settings_path).unwrap(), catalog_bytes);
    assert_eq!(fs::read(&saved_key_path).unwrap(), saved_key_bytes);
    assert_eq!(fs::read(&empty_key_path).unwrap(), empty_key_bytes);
    assert_eq!(directory_listing(&key_directory(&fixture)), keys_before);
    assert_eq!(fixture.mock.count(), 1);
    assert_eq!(fixture.mock.inference(), 0);
    let request = fixture.mock.last_for("/near/models");
    assert_eq!(request.method, "GET");
}
