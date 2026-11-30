//! M2 provider settings contract: a real Core plus its managed webui
//! ingress, a private temporary data/workspace tree, and one loopback-only mock
//! provider. No real credential or external network is used: the only provider
//! secrets are per-test fake values injected into the Core child environment.
//!
//! Verified here: system.info capabilities, provider.settings.get/save/reset
//! shapes, strict rejection of unknown/secret fields, 0600 atomic persistence,
//! restart load, invalid-file fallback, hot swap while a turn is in flight, and
//! concurrent saves that keep the live registry and the file in agreement.
#![cfg(target_os = "linux")]

mod support;

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
    routing::post,
};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use reqwest::header::{COOKIE, SET_COOKIE};
use serde_json::{Map, Value, json};
use std::{
    fs,
    future::{Future, IntoFuture},
    io::{BufRead, BufReader},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};
use uuid::Uuid;

const IO: Duration = Duration::from_secs(10);
const CASE: Duration = Duration::from_secs(60);
// These settings tests run the full tool registry, not the context-limit gate.
const FIXTURE_CONTEXT_WINDOW: usize = 1_000_000;
const CONFIG_KEY_ENV: &str = "PA_TEST_M2_CONFIG_KEY";
const ADDED_KEY_ENV: &str = "PA_TEST_M2_ADDED_KEY";

async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(IO, future)
        .await
        .expect("M2 operation exceeded deadline")
}

async fn tick() {
    bounded(tokio::time::sleep(Duration::from_millis(20))).await;
}

// ---------------------------------------------------------------------------
// Loopback provider. It records every inference body and rejects nothing except
// malformed requests, so the same origin serves both the configured and the
// hot-swapped catalog. A configurable delay keeps one turn in flight while the
// settings RPC replaces the catalog.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MockState {
    requests: Arc<Mutex<Vec<Value>>>,
    /// Authorization header observed on each request, for credential rotation
    /// assertions. The value is a fake per-test credential.
    authorizations: Arc<Mutex<Vec<Option<String>>>>,
    delay: Arc<Mutex<Duration>>,
}

struct Mock {
    url: String,
    state: MockState,
    task: tokio::task::JoinHandle<()>,
}

impl Mock {
    async fn new() -> Self {
        let listener = bounded(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = MockState {
            requests: Arc::new(Mutex::new(Vec::new())),
            authorizations: Arc::new(Mutex::new(Vec::new())),
            delay: Arc::new(Mutex::new(Duration::ZERO)),
        };
        let router = Router::new()
            .route("/chat/completions", post(mock_chat))
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            tokio::time::timeout(CASE + IO, axum::serve(listener, router).into_future())
                .await
                .expect("mock lifetime exceeded")
                .unwrap();
        });
        Self { url, state, task }
    }

    fn count(&self) -> usize {
        self.state.requests.lock().unwrap().len()
    }

    fn requests(&self) -> Vec<Value> {
        self.state.requests.lock().unwrap().clone()
    }

    fn authorizations(&self) -> Vec<Option<String>> {
        self.state.authorizations.lock().unwrap().clone()
    }

    fn set_delay(&self, delay: Duration) {
        *self.state.delay.lock().unwrap() = delay;
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn mock_chat(
    State(state): State<MockState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.requests.lock().unwrap().push(body.clone());
    state.authorizations.lock().unwrap().push(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
    );
    let delay = *state.delay.lock().unwrap();
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let model = body["model"].as_str().unwrap_or("test").to_owned();
    let chunk = json!({
        "id": "m2-chat", "object": "chat.completion.chunk", "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": "done"}, "finish_reason": null}]
    });
    let end = json!({
        "id": "m2-chat", "object": "chat.completion.chunk", "model": model,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}
    });
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Catalog payloads. Everything here is explicit: the editable JSON must round
// trip through the durable file unchanged.
// ---------------------------------------------------------------------------

fn provider(base_url: &str, key_env: &str, wire_model: &str) -> Value {
    json!({
        "name": "Mock provider",
        "enabled": true,
        "profile": "open_ai",
        "base_url": base_url,
        "api_key_env": key_env,
        "connect_timeout_ms": 2000,
        "idle_timeout_ms": 5000,
        "total_timeout_ms": 10000,
        "headers": {"x-client": {"value_env": "PA_TEST_M2_CLIENT_HEADER"}},
        "proxy": null,
        "models": {
            "m": {
                "wire_model": wire_model,
                "label": "Mock model",
                "enabled": true,
                "context_window": FIXTURE_CONTEXT_WINDOW,
                "max_output_tokens": 1024,
                "vision": false,
                "thinking": false,
                "thinking_levels": [],
                "default_thinking_level": null,
                "thinking_level_map": {},
                "tools": true
            }
        }
    })
}

#[tokio::test]
async fn standalone_rejects_unprotected_credential_reference_in_config_or_overlay() {
    const OFFLINE: &str = "http://127.0.0.1:9/v1";
    for overlay in [false, true] {
        let f = Harness::new(OFFLINE);
        let path = f.dir("workspace/pending-inert-fixture");
        if overlay {
            let data = f.dir("data");
            fs::create_dir(&data).unwrap();
            fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
            let catalog = catalog(
                ("configured", "m"),
                vec![(
                    "configured",
                    provider_with_file(OFFLINE, &path, "wire-overlay"),
                )],
            );
            let typed = serde_json::from_value(catalog).unwrap();
            progressive_agent::provider_settings::ProviderSettings::new(data, Default::default())
                .save_revision(&typed)
                .unwrap();
        } else {
            f.write_file_credential_config(OFFLINE, "wire-config", &path);
        }
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_progressive-agent"));
        command
            .args(["--legacy-single-workspace", "--config"])
            .arg(f.dir("core.toml"))
            .current_dir(f.root.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let output = bounded(command.output()).await.unwrap();
        assert!(!output.status.success());
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        let expected = if overlay {
            "provider credential reference cannot be protected"
        } else {
            "credential_reference_overlaps_exposed_path"
        };
        assert!(diagnostic.contains(expected), "{diagnostic}");
        assert!(!path.exists());
    }
}

/// Same provider shape, but the credential comes from a private key file and
/// the environment reference is deliberately empty.
fn provider_with_file(base_url: &str, key_file: &Path, wire_model: &str) -> Value {
    let mut value = provider(base_url, "", wire_model);
    value["api_key_file"] = json!(key_file.to_str().unwrap());
    value
}

fn catalog(default: (&str, &str), entries: Vec<(&str, Value)>) -> Value {
    let mut providers = Map::new();
    for (id, value) in entries {
        providers.insert(id.to_owned(), value);
    }
    json!({
        "default": {"provider_id": default.0, "model_id": default.1},
        "providers": providers,
    })
}

// ---------------------------------------------------------------------------
// Owned Core process. Same lifecycle pattern as the other M2/M1 real-process
// tests: SIGTERM first, bounded wait, hard kill only on a wedged process.
// ---------------------------------------------------------------------------

struct Process {
    child: Child,
    logs: Arc<Mutex<String>>,
    done: mpsc::Receiver<()>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Process {
    fn stop(&mut self) -> bool {
        let mut graceful = true;
        if self.child.try_wait().unwrap().is_none() {
            let _ = kill(Pid::from_raw(self.child.id() as i32), Signal::SIGTERM);
            let end = Instant::now() + Duration::from_secs(10);
            while self.child.try_wait().unwrap().is_none() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
            if self.child.try_wait().unwrap().is_none() {
                graceful = false;
                let _ = self.child.kill();
            }
        }
        let status = self.child.wait().expect("reap owned Core");
        if self.reader.is_some() && self.done.recv_timeout(Duration::from_secs(2)).is_ok() {
            self.reader.take().unwrap().join().expect("stderr reader");
        }
        graceful && status.success()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Harness {
    process: Option<Process>,
    root: tempfile::TempDir,
    token: String,
    keys: Vec<String>,
    http: reqwest::Client,
    endpoint: String,
    cookie: String,
    provider_url: String,
}

impl Harness {
    fn new(provider_url: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(root.path().join("workspace")).unwrap();
        fs::set_permissions(
            root.path().join("workspace"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let harness = Self {
            process: None,
            root,
            token: format!("m2-ui-{}", Uuid::new_v4()),
            keys: vec![
                format!("m2-config-key-{}", Uuid::new_v4()),
                format!("m2-added-key-{}", Uuid::new_v4()),
            ],
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(IO)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            endpoint: String::new(),
            cookie: String::new(),
            provider_url: provider_url.to_owned(),
        };
        harness.write_config(&harness.provider_url, "wire-config", CONFIG_KEY_ENV);
        harness
    }

    fn write_config(&self, base_url: &str, wire_model: &str, key_env: &str) {
        self.write_config_with_credential(
            base_url,
            wire_model,
            &format!("api_key_env = \"{key_env}\""),
        );
    }

    /// TOML configuration whose provider reads its credential from a private
    /// file instead of an environment variable.
    fn write_file_credential_config(&self, base_url: &str, wire_model: &str, key_file: &Path) {
        let path = serde_json::to_string(key_file.to_str().unwrap()).unwrap();
        self.write_config_with_credential(
            base_url,
            wire_model,
            &format!("api_key_env = \"\"\napi_key_file = {path}"),
        );
    }

    fn write_config_with_credential(&self, base_url: &str, wire_model: &str, credential: &str) {
        let binary = serde_json::to_string(&support::ingress::executable()).unwrap();
        let base_url = serde_json::to_string(base_url).unwrap();
        let config = format!(
            r#"data_dir = "data"
workspace_dir = "workspace"
log_level = "info"
max_clients = 4

[ingress]
command = {binary}
restart_attempts = 0
startup_timeout_ms = 10000
shutdown_timeout_ms = 2000
env_allowlist = ["PATH", "PA_DEBUG_UI_TOKEN"]

[ingress.config]
bind = "127.0.0.1"
port = 0
token_env = "PA_DEBUG_UI_TOKEN"

[runtime]
max_turn_seconds = 30
approval_timeout_seconds = 30

[catalog]
default = {{ provider_id = "configured", model_id = "m" }}

[catalog.providers.configured]
name = "Configured provider"
enabled = true
profile = "open_ai"
base_url = {base_url}
{credential}
connect_timeout_ms = 2000
idle_timeout_ms = 5000
total_timeout_ms = 10000

[catalog.providers.configured.models.m]
wire_model = "{wire_model}"
label = "Configured model"
enabled = true
context_window = {FIXTURE_CONTEXT_WINDOW}
max_output_tokens = 1024
tools = true
"#
        );
        fs::write(self.root.path().join("core.toml"), config).unwrap();
    }

    fn dir(&self, relative: &str) -> PathBuf {
        self.root.path().join(relative)
    }

    fn settings_path(&self) -> PathBuf {
        self.dir("data").join("provider-catalog.json")
    }

    async fn start(&mut self) {
        assert!(self.process.is_none());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_progressive-agent"));
        cmd.arg("--legacy-single-workspace")
            .arg("--config")
            .arg(self.root.path().join("core.toml"))
            .current_dir(self.root.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("PA_DEBUG_UI_TOKEN", &self.token)
            .env(CONFIG_KEY_ENV, &self.keys[0])
            .env(ADDED_KEY_ENV, &self.keys[1])
            .env("PA_TEST_M2_CLIENT_HEADER", "editable-non-secret")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn real Core binary");
        let stderr = child.stderr.take().unwrap();
        let logs = Arc::new(Mutex::new(String::new()));
        let captured = logs.clone();
        let (ready_tx, ready) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if let Some(rest) = line.split("endpoint=").nth(1) {
                    let endpoint = rest.split(';').next().unwrap().trim();
                    if endpoint
                        .strip_prefix("http://127.0.0.1:")
                        .and_then(|port| port.parse::<u16>().ok())
                        .is_some_and(|port| port != 0)
                    {
                        let _ = ready_tx.send(endpoint.to_owned());
                    }
                }
                if let Ok(mut log) = captured.lock()
                    && log.len() < 1024 * 1024
                {
                    log.extend(line.chars().take(4096));
                    log.push('\n');
                }
            }
            let _ = done_tx.send(());
        });
        self.process = Some(Process {
            child,
            logs,
            done,
            reader: Some(reader),
        });
        self.endpoint = ready.recv_timeout(IO).unwrap_or_else(|_| {
            panic!(
                "Core readiness timeout: {}",
                self.process.as_ref().unwrap().logs.lock().unwrap()
            )
        });
        assert_eq!(
            fs::metadata(self.dir("data")).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let response = bounded(
            self.http
                .post(format!("{}/api/login", self.endpoint))
                .json(&json!({"token": self.token}))
                .send(),
        )
        .await
        .unwrap();
        assert!(response.status().is_success(), "webui login failed");
        self.cookie = response.headers()[SET_COOKIE]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        bounded(response.bytes()).await.unwrap();
    }

    fn stop(&mut self) {
        let mut process = self.process.take().expect("running Core");
        let graceful = process.stop();
        let logs = process.logs.lock().unwrap().clone();
        self.assert_hidden(&logs);
        let log_dir = self.dir("data/logs");
        if log_dir.is_dir() {
            for entry in fs::read_dir(log_dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_file() {
                    self.assert_hidden(&fs::read_to_string(path).unwrap());
                }
            }
        }
        assert!(graceful, "Core did not exit successfully after SIGTERM");
    }

    fn assert_hidden(&self, text: &str) {
        assert!(!text.contains(&self.token), "debug UI token leaked");
        for key in &self.keys {
            assert!(!text.contains(key), "provider key leaked");
        }
    }

    async fn raw(&self, method: &str, params: Value) -> Value {
        let id = Uuid::new_v4().to_string();
        let response = bounded(
            self.http
                .post(format!("{}/rpc", self.endpoint))
                .header(COOKIE, &self.cookie)
                .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
                .send(),
        )
        .await
        .unwrap();
        assert!(response.status().is_success(), "HTTP RPC {method}");
        let value: Value = bounded(response.json()).await.unwrap();
        assert_eq!(value["id"], id);
        value
    }

    async fn rpc(&self, method: &str, params: Value) -> Value {
        let value = self.raw(method, params).await;
        assert!(value.get("error").is_none(), "{method}: {value}");
        self.assert_hidden(&value.to_string());
        value["result"].clone()
    }

    async fn error(&self, method: &str, params: Value) -> Value {
        let value = self.raw(method, params).await;
        self.assert_hidden(&value.to_string());
        value["error"].clone()
    }

    async fn get_settings(&self) -> Value {
        self.rpc("provider.settings.get", json!({})).await
    }

    async fn save(&self, catalog: &Value) -> Value {
        self.save_expected(catalog, None).await
    }

    async fn save_expected(&self, catalog: &Value, expected: Option<&str>) -> Value {
        let mut params = json!({"catalog": catalog});
        if let Some(expected) = expected {
            params["expected_revision"] = json!(expected);
        }
        self.rpc("provider.settings.save", params).await
    }

    async fn reset_expected(&self, expected: Option<&str>) -> Value {
        let mut params = json!({});
        if let Some(expected) = expected {
            params["expected_revision"] = json!(expected);
        }
        self.rpc("provider.settings.reset", params).await
    }

    async fn create(&self) -> Value {
        self.rpc(
            "session.create",
            json!({"operation_id": Uuid::new_v4(), "title": "M2 settings"}),
        )
        .await["id"]
            .clone()
    }

    async fn state(&self, id: &Value) -> Value {
        self.rpc("session.state", json!({"session_id": id})).await
    }

    async fn wait_state(&self, id: &Value, predicate: impl Fn(&Value) -> bool) -> Value {
        bounded(async {
            loop {
                let state = self.state(id).await;
                if predicate(&state) {
                    return state;
                }
                tick().await;
            }
        })
        .await
    }

    fn read_settings_file(&self) -> Value {
        let path = self.settings_path();
        let metadata = fs::metadata(&path).expect("settings file exists");
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            0o600,
            "settings file must be private"
        );
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap()
    }
}

fn ended(state: &Value, status: &str, count: usize) -> bool {
    let runs = state["runs"].as_array().unwrap();
    state["active_run_id"].is_null()
        && runs.len() == count
        && runs.iter().any(|run| run["status"] == status)
}

fn capabilities(info: &Value) -> Vec<&str> {
    info["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect()
}

// ---------------------------------------------------------------------------
// Persistence across restart, reset, and editable/sanitized response shapes.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_settings_persist_restart_and_reset_through_real_rpc() {
    tokio::time::timeout(CASE, async {
        let mock = Mock::new().await;
        let mut h = Harness::new(&mock.url);
        h.start().await;

        let info = h.rpc("system.info", json!({})).await;
        let capabilities = capabilities(&info);
        for capability in [
            "provider.settings.get",
            "provider.settings.save",
            "provider.settings.reset",
            "provider.settings.credentials",
            "tool.executors.discover",
            "ingress.info",
        ] {
            assert!(capabilities.contains(&capability), "missing {capability}");
        }
        let ingress = h.rpc("ingress.info", json!({})).await;
        assert_eq!(ingress["name"], "webui");
        assert!(ingress.get("args").is_none());
        assert!(ingress.get("env").is_none());
        assert_eq!(ingress["args_count"], 0);
        assert_eq!(ingress["restart_required"], true);
        assert_eq!(ingress["source"], "config");
        let executors = h.rpc("tool.executors.discover", json!({})).await;
        let executors = executors["executors"].as_array().unwrap();
        assert!(!executors.is_empty());
        assert!(executors.iter().any(|executor| executor["name"] == "sh"));
        assert!(
            executors.iter().all(
                |executor| executor["source"] == "detected" || executor["source"] == "explicit"
            )
        );

        let initial = h.get_settings().await;
        assert_eq!(initial["credentials_supported"], true);
        assert_eq!(initial["source"], "config");
        assert_eq!(initial["settings_file"], "provider-catalog.json");
        let initial_revision = initial["revision"].as_str().unwrap().to_owned();
        assert!(initial_revision.starts_with("config:"));
        assert_eq!(initial_revision.len(), "config:".len() + 64);
        assert_eq!(
            h.get_settings().await["revision"].as_str().unwrap(),
            initial_revision
        );
        assert_eq!(initial["warnings"], json!([]));
        assert_eq!(
            initial["limits"],
            json!({
                "max_providers": 128,
                "max_models": 1024,
                "max_id_bytes": 128,
                "max_label_bytes": 512,
                "max_base_url_bytes": 4096,
                "max_api_key_file_bytes": 4096,
                "max_timeout_ms": 86400000,
                "max_tokens": 16777216,
                "default_output_tokens": 131072,
                "max_levels": 32,
            })
        );
        assert_eq!(initial["defaults"]["provider"]["api_key_file"], "");
        assert_eq!(initial["defaults"]["provider"]["enabled"], true);
        assert_eq!(initial["defaults"]["model"]["context_window"], 1000000);
        assert_eq!(initial["defaults"]["model"]["max_output_tokens"], 128000);
        assert!(!initial["defaults"].to_string().contains("sk-"));
        assert_eq!(initial["credential_state"]["configured"], "configured");
        assert_eq!(
            initial["catalog"]["providers"]["configured"]["base_url"],
            json!(h.provider_url)
        );
        assert!(!h.settings_path().exists());

        // Save a catalog that keeps an editable non-secret header but moves the
        // default to a new provider; the response is the sanitized projection.
        let next = catalog(
            ("added", "m"),
            vec![("added", provider(&mock.url, ADDED_KEY_ENV, "wire-added"))],
        );
        let saved = h.save_expected(&next, Some(&initial_revision)).await;
        assert_eq!(saved["source"], "settings");
        let saved_revision = saved["revision"].as_str().unwrap().to_owned();
        assert_eq!(saved_revision.len(), 64);
        assert_ne!(saved_revision, initial_revision);
        assert_eq!(
            h.get_settings().await["revision"].as_str().unwrap(),
            saved_revision
        );
        assert_eq!(
            saved["catalog"]["providers"]["added"]["base_url"],
            "[redacted; use configured endpoint]"
        );
        let get = h.get_settings().await;
        assert_eq!(get["source"], "settings");
        assert_eq!(get["warnings"], json!([]));
        assert_eq!(get["credential_state"]["added"], "configured");
        // The durable file is exactly the editable catalog served by get: it is
        // the same ProviderCatalog JSON, including defaulted model fields.
        assert_eq!(
            h.read_settings_file(),
            get["catalog"],
            "durable file must be the editable catalog"
        );
        assert_eq!(
            get["catalog"]["providers"]["added"]["base_url"],
            json!(h.provider_url)
        );
        assert_eq!(
            get["catalog"]["providers"]["added"]["headers"]["x-client"]["value_env"],
            "PA_TEST_M2_CLIENT_HEADER"
        );
        let text = get.to_string();
        assert!(
            text.contains(ADDED_KEY_ENV),
            "api_key_env must stay visible"
        );
        assert!(!text.contains("\"api_key\"") && !text.contains("\"token\""));

        // The live catalog hot-swapped without a restart.
        let live = h.rpc("provider.catalog", json!({})).await;
        assert_eq!(live["providers"]["added"]["name"], "Mock provider");
        assert!(live["providers"].get("configured").is_none());

        // A stale two-client save cannot overwrite the newer catalog.
        let file_before = std::fs::read(h.settings_path()).unwrap();
        let stale = h
            .error(
                "provider.settings.save",
                json!({"catalog": next, "expected_revision": initial_revision}),
            )
            .await;
        assert_eq!(stale["code"], -32020);
        assert_eq!(stale["data"]["code"], "provider_settings_revision_mismatch");
        assert_eq!(stale["data"]["current_revision"], json!(saved_revision));
        assert_eq!(std::fs::read(h.settings_path()).unwrap(), file_before);
        assert_eq!(
            h.get_settings().await["revision"].as_str().unwrap(),
            saved_revision
        );

        // Restart: the durable overlay loads before the TOML catalog.
        h.stop();
        h.start().await;
        let restarted = h.get_settings().await;
        assert_eq!(restarted["source"], "settings");
        assert_eq!(restarted["catalog"], get["catalog"]);
        assert_eq!(restarted["revision"].as_str().unwrap(), saved_revision);
        // A fresh session uses the persisted default and actually runs.
        let session = h.create().await;
        h.rpc(
            "session.submit",
            json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"persisted"}),
        )
        .await;
        h.wait_state(&session, |state| ended(state, "completed", 1))
            .await;
        assert_eq!(mock.count(), 1);
        assert_eq!(mock.requests()[0]["model"], "wire-added");

        // Reset is CAS-guarded too, then drops the overlay and restores the
        // configured catalog with its baseline revision.
        let reset_conflict = h
            .error(
                "provider.settings.reset",
                json!({"expected_revision": initial_revision}),
            )
            .await;
        assert_eq!(reset_conflict["code"], -32020);
        assert_eq!(
            reset_conflict["data"]["current_revision"],
            json!(saved_revision)
        );
        assert!(h.settings_path().exists());
        let reset = h.reset_expected(Some(&saved_revision)).await;
        assert_eq!(reset["source"], "config");
        assert_eq!(reset["revision"].as_str().unwrap(), initial_revision);
        assert!(!h.settings_path().exists());
        let restored = h.get_settings().await;
        assert_eq!(restored["source"], "config");
        assert_eq!(restored["revision"].as_str().unwrap(), initial_revision);
        assert_eq!(
            restored["catalog"]["providers"]["configured"]["name"],
            "Configured provider"
        );
        let live = h.rpc("provider.catalog", json!({})).await;
        assert!(live["providers"].get("configured").is_some());
        assert!(live["providers"].get("added").is_none());

        h.stop();
        h.start().await;
        let final_get = h.get_settings().await;
        assert_eq!(final_get["source"], "config");
        assert_eq!(final_get["revision"].as_str().unwrap(), initial_revision);
        h.stop();
    })
    .await
    .expect("M2 persist/restart/reset deadline");
}

// ---------------------------------------------------------------------------
// Strict rejection: unknown/secret fields, invalid catalogs, and a bad file at
// startup all fall back to the configured catalog without publishing anything.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_invalid_or_secret_catalog_never_persists_and_bad_file_falls_back() {
    tokio::time::timeout(CASE, async {
        let mock = Mock::new().await;
        let mut h = Harness::new(&mock.url);
        h.start().await;
        let initial = h.get_settings().await;

        // Unknown secret-like provider field: strict deserialization rejects it.
        let mut with_secret = provider(&mock.url, ADDED_KEY_ENV, "wire-added");
        with_secret["api_key"] = json!("never-a-real-secret");
        let error = h
            .error(
                "provider.settings.save",
                json!({"catalog": catalog(("added", "m"), vec![("added", with_secret)])}),
            )
            .await;
        assert_eq!(error["code"], -32602);
        let mut with_secret_params =
            catalog(("added", "m"), vec![("added", provider(&mock.url, ADDED_KEY_ENV, "wire-added"))]);
        with_secret_params["token"] = json!("never-a-real-secret");
        let error = h
            .error("provider.settings.save", json!({"catalog": with_secret_params}))
            .await;
        assert_eq!(error["code"], -32602);
        let error = h
            .error(
                "provider.settings.save",
                json!({"catalog": catalog(("added", "m"), vec![("added", provider(&mock.url, ADDED_KEY_ENV, "wire-added"))]), "extra": true}),
            )
            .await;
        assert_eq!(error["code"], -32602);

        // Every custom header is ENV-only, regardless of its harmless-looking name.
        let mut static_header = provider(&mock.url, ADDED_KEY_ENV, "wire-added");
        static_header["headers"] = json!({"X-Tenant":{"value":"never-a-real-secret"}});
        let static_catalog = catalog(("added", "m"), vec![("added", static_header)]);
        let error = h.error("provider.settings.save", json!({"catalog":static_catalog})).await;
        assert_eq!(error["code"], -32602);
        assert!(!error.to_string().contains("never-a-real-secret"));
        assert!(!h.settings_path().exists());
        assert_eq!(h.get_settings().await, initial);

        // Semantically invalid catalog: rejected by validation before writing.
        let invalid = catalog(
            ("added", "m"),
            vec![("added", provider("file:///etc/passwd", ADDED_KEY_ENV, "wire-added"))],
        );
        let error = h
            .error("provider.settings.save", json!({"catalog": invalid}))
            .await;
        assert_eq!(error["code"], -32020);
        assert!(!h.settings_path().exists());
        assert_eq!(h.get_settings().await, initial);

        // A default that points at a disabled model/provider is not saveable;
        // an unknown default is rejected by catalog validation as before.
        let mut disabled_default = catalog(
            ("added", "m"),
            vec![("added", provider(&mock.url, ADDED_KEY_ENV, "wire-added"))],
        );
        disabled_default["providers"]["added"]["enabled"] = json!(false);
        let error = h
            .error(
                "provider.settings.save",
                json!({"catalog": disabled_default}),
            )
            .await;
        assert_eq!(error["code"], -32020);
        assert_eq!(error["data"]["code"], "selection_disabled");
        assert!(!h.settings_path().exists());
        let unknown_default = catalog(
            ("absent", "m"),
            vec![("added", provider(&mock.url, ADDED_KEY_ENV, "wire-added"))],
        );
        let error = h
            .error(
                "provider.settings.save",
                json!({"catalog": unknown_default}),
            )
            .await;
        assert_eq!(error["code"], -32020);
        assert_eq!(error["data"]["code"], "unknown_provider");
        assert!(!h.settings_path().exists());

        // No default is allowed even when every provider is disabled or the
        // catalog is empty; only an unusable declared default is rejected.
        let empty = json!({"default": null, "providers": {}});
        let saved = h.save(&empty).await;
        assert_eq!(saved["source"], "settings");
        assert!(
            h.get_settings().await["catalog"]["providers"]
                .as_object()
                .unwrap()
                .is_empty()
        );
        let mut all_disabled = catalog(
            ("added", "m"),
            vec![("added", provider(&mock.url, ADDED_KEY_ENV, "wire-added"))],
        );
        all_disabled["default"] = json!(null);
        all_disabled["providers"]["added"]["enabled"] = json!(false);
        assert_eq!(h.save(&all_disabled).await["source"], "settings");
        assert!(h.get_settings().await["catalog"]["default"].is_null());
        h.reset_expected(None).await;
        assert_eq!(h.get_settings().await["source"], "config");

        // A hand-edited, unreadable overlay is ignored at startup, with a static
        // warning and no effect on the configured catalog.
        h.stop();
        fs::write(h.settings_path(), b"{not json").unwrap();
        fs::set_permissions(h.settings_path(), fs::Permissions::from_mode(0o600)).unwrap();
        h.start().await;
        let fallback = h.get_settings().await;
        assert_eq!(fallback["source"], "config");
        assert_eq!(fallback["catalog"], initial["catalog"]);
        assert_eq!(
            fallback["warnings"],
            json!(["provider_settings_file_invalid"])
        );
        assert_eq!(
            fallback["credential_state"]["configured"],
            "configured"
        );
        assert_eq!(
            fallback["warnings"],
            json!(["provider_settings_file_invalid"])
        );
        assert_eq!(
            fallback["credential_state"]["configured"],
            "configured"
        );
        assert!(h.settings_path().is_file(), "rejected file is not destroyed");
        h.stop();
        // Syntactically valid JSON with the removed static-header format follows
        // the same warning/fallback boundary, without migrating or deleting it.
        let bytes = serde_json::to_vec(&static_catalog).unwrap();
        fs::write(h.settings_path(), &bytes).unwrap();
        h.start().await;
        let fallback = h.get_settings().await;
        assert_eq!(fallback["source"], "config");
        assert_eq!(fallback["catalog"], initial["catalog"]);
        assert_eq!(fallback["warnings"], json!(["provider_settings_file_invalid"]));
        assert_eq!(fs::read(h.settings_path()).unwrap(), bytes);
        h.stop();
    })
    .await
    .expect("M2 rejection/fallback deadline");
}

// ---------------------------------------------------------------------------
// An executing turn keeps its frozen model while the catalog is replaced, and
// further use of the removed selection fails closed. Concurrent saves keep the
// durable file and the live registry in agreement.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_hot_swap_keeps_active_turn_and_concurrent_saves_stay_consistent() {
    tokio::time::timeout(CASE, async {
        let mock = Mock::new().await;
        mock.set_delay(Duration::from_millis(1500));
        let mut h = Harness::new(&mock.url);
        h.start().await;
        let session = h.create().await;
        h.rpc(
            "session.submit",
            json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"delayed turn"}),
        )
        .await;
        // Wait until the model request is in flight: the step's model binding is
        // frozen at that point and must not be rewritten by a catalog swap.
        bounded(async {
            while mock.count() == 0 {
                tick().await;
            }
        })
        .await;
        let replacement = catalog(
            ("added", "m"),
            vec![("added", provider(&mock.url, ADDED_KEY_ENV, "wire-added"))],
        );
        let saved = h.save(&replacement).await;
        assert_eq!(saved["source"], "settings");
        let swapped = h.get_settings().await;
        assert_eq!(
            swapped["catalog"]["providers"]["added"]["base_url"],
            json!(mock.url)
        );
        assert_eq!(swapped["catalog"]["default"]["provider_id"], "added");

        let state = h
            .wait_state(&session, |state| ended(state, "completed", 1))
            .await;
        assert_eq!(mock.count(), 1);
        assert_eq!(mock.requests()[0]["model"], "wire-config");
        assert_eq!(state["configuration"]["available"], false);
        assert_eq!(state["configuration"]["declared"], false);

        // The removed selection is no longer usable for new input.
        let error = h
            .error(
                "session.submit",
                json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"must not run"}),
            )
            .await;
        assert_eq!(error["code"], -32020);
        assert_eq!(mock.count(), 1);

        // Concurrent saves are serialized: the final file equals the live
        // catalog exposed by the next read.
        let mut catalogs = Vec::new();
        for index in 0..6u32 {
            catalogs.push(catalog(
                ("added", "m"),
                vec![(
                    "added",
                    provider(
                        &format!("http://127.0.0.1:{}/v1", 2000 + index),
                        ADDED_KEY_ENV,
                        "wire-added",
                    ),
                )],
            ));
        }
        let saves: Vec<_> = catalogs.iter().map(|catalog| h.save(catalog)).collect();
        for save in futures_util::future::join_all(saves).await {
            assert_eq!(save["source"], "settings");
        }
        let live = h.get_settings().await;
        assert_eq!(live["source"], "settings");
        assert_eq!(h.read_settings_file(), live["catalog"]);

        // Sixteen clients that loaded the same revision race one save each: the
        // revision CAS lets exactly one win and rejects the other fifteen without
        // touching the file or the registry.
        let current = live["revision"].as_str().unwrap().to_owned();
        let mut cas_catalogs = Vec::new();
        for index in 0..16u32 {
            let id = format!("cas{index}");
            let endpoint = format!("http://127.0.0.1:{}/v1", 3000 + index);
            cas_catalogs.push((
                id.clone(),
                catalog(
                    (&id, "m"),
                    vec![(&id, provider(&endpoint, ADDED_KEY_ENV, "wire-cas"))],
                ),
            ));
        }
        let requests: Vec<_> = cas_catalogs
            .iter()
            .map(|(_, catalog)| {
                h.raw(
                    "provider.settings.save",
                    json!({"catalog": catalog, "expected_revision": &current}),
                )
            })
            .collect();
        let mut winners = Vec::new();
        let mut conflicts = 0usize;
        for value in futures_util::future::join_all(requests).await {
            if value.get("error").is_some() {
                let error = &value["error"];
                assert_eq!(error["code"], -32020);
                assert_eq!(error["data"]["code"], "provider_settings_revision_mismatch");
                conflicts += 1;
            } else {
                winners.push(value["result"].clone());
            }
        }
        assert_eq!(winners.len(), 1);
        assert_eq!(conflicts, 15);
        let live = h.get_settings().await;
        assert_eq!(live["revision"], winners[0]["revision"]);
        assert_eq!(h.read_settings_file(), live["catalog"]);
        assert_eq!(live["catalog"]["providers"].as_object().unwrap().len(), 1);
        h.stop();
    })
    .await
    .expect("M2 hot swap/concurrency deadline");
}

// ---------------------------------------------------------------------------
// Private key files: a real turn authorizes from a 0600 file, the editable
// catalog exposes the path while the sanitized projection only reports the
// flag, and a rewritten file invalidates the cached client for the next turn.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_private_key_file_authorizes_turns_and_rotation_invalidates_cache() {
    tokio::time::timeout(CASE, async {
        let mock = Mock::new().await;
        let mut h = Harness::new(&mock.url);
        let key_path = h.dir("provider.key");
        let write_key = |contents: &str, mode: u32| {
            fs::write(&key_path, contents).unwrap();
            fs::set_permissions(&key_path, fs::Permissions::from_mode(mode)).unwrap();
        };
        write_key("file-credential-one", 0o600);
        h.write_file_credential_config(&mock.url, "wire-config", &key_path);
        h.start().await;

        // Editable catalog carries the path; sanitized catalog carries only the
        // flag and never the path or the secret.
        let get = h.get_settings().await;
        assert_eq!(get["source"], "config");
        assert_eq!(
            get["catalog"]["providers"]["configured"]["api_key_file"],
            json!(key_path.to_str().unwrap())
        );
        assert_eq!(get["catalog"]["providers"]["configured"]["api_key_env"], "");
        let sanitized = h.rpc("provider.catalog", json!({})).await;
        assert_eq!(
            sanitized["providers"]["configured"]["api_key_file_configured"],
            true
        );
        let sanitized_text = sanitized.to_string();
        assert!(!sanitized_text.contains(key_path.to_str().unwrap()));
        assert!(!sanitized_text.contains("file-credential-one"));

        // A real turn authorizes with the file content.
        let session = h.create().await;
        h.rpc(
            "session.submit",
            json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"file key turn"}),
        )
        .await;
        h.wait_state(&session, |state| ended(state, "completed", 1))
            .await;
        assert_eq!(mock.count(), 1);
        assert_eq!(
            mock.authorizations()[0].as_deref(),
            Some("Bearer file-credential-one")
        );

        // Rotate the same private file: the next resolve misses the old cache
        // identity and the turn authorizes with the new content.
        write_key("file-credential-two-rotated", 0o600);
        h.rpc(
            "session.submit",
            json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"rotated key turn"}),
        )
        .await;
        h.wait_state(&session, |state| ended(state, "completed", 2))
            .await;
        assert_eq!(mock.count(), 2);
        assert_eq!(
            mock.authorizations()[1].as_deref(),
            Some("Bearer file-credential-two-rotated")
        );

        // Settings save persists the reference (path only, never the value).
        let next = catalog(
            ("configured", "m"),
            vec![(
                "configured",
                provider_with_file(&mock.url, &key_path, "wire-config"),
            )],
        );
        assert_eq!(h.save(&next).await["source"], "settings");
        let settings_text = fs::read_to_string(h.settings_path()).unwrap();
        assert!(settings_text.contains(key_path.to_str().unwrap()));
        assert!(!settings_text.contains("file-credential-two-rotated"));
        assert_eq!(
            h.get_settings().await["catalog"]["providers"]["configured"]["api_key_file"],
            json!(key_path.to_str().unwrap())
        );

        // Wider permissions fail closed before any request, with one static
        // error that reveals neither the path nor the content.
        let before = mock.count();
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
        let error = h
            .error(
                "session.submit",
                json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"must not run"}),
            )
            .await;
        assert_eq!(error["code"], -32012);
        assert_eq!(error["message"], "provider credential unavailable");
        let rendered = error.to_string();
        assert!(!rendered.contains(key_path.to_str().unwrap()));
        assert!(!rendered.contains("file-credential"));
        assert_eq!(mock.count(), before);

        // Empty and control-character contents are equally static at resolve time.
        for contents in ["", "   \n", "control\u{1}secret"] {
            write_key(contents, 0o600);
            let error = h
                .error(
                    "session.submit",
                    json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"must not run"}),
                )
                .await;
            assert_eq!(error["code"], -32012);
            assert_eq!(error["message"], "provider credential unavailable");
            assert_eq!(mock.count(), before);
        }

        // Restoring a valid 0600 file resumes execution with the new key.
        write_key("file-credential-three", 0o600);
        h.rpc(
            "session.submit",
            json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"restored key turn"}),
        )
        .await;
        h.wait_state(&session, |state| ended(state, "completed", 3))
            .await;
        assert_eq!(mock.count(), 3);
        assert_eq!(
            mock.authorizations()[2].as_deref(),
            Some("Bearer file-credential-three")
        );

        // A relative path is structurally rejected by save before publication.
        let mut invalid = provider_with_file(&mock.url, &key_path, "wire-config");
        invalid["api_key_file"] = json!("relative/provider.key");
        let error = h
            .error(
                "provider.settings.save",
                json!({"catalog": catalog(("configured", "m"), vec![("configured", invalid)])}),
            )
            .await;
        assert_eq!(error["code"], -32020);
        assert!(
            !h.get_settings()
                .await
                .to_string()
                .contains("relative/provider.key")
        );

        h.stop();
    })
    .await
    .expect("M2 private key file deadline");
}

// ---------------------------------------------------------------------------
// Direct write-only API keys: the Core owns a private managed file, the
// catalog references it, the response never contains the value or path, restart
// keeps the credential usable, and clear removes only the managed file.
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_direct_api_key_is_managed_private_and_survives_restart() {
    tokio::time::timeout(CASE, async {
        let mock = Mock::new().await;
        let mut h = Harness::new(&mock.url);
        let direct_key = format!("m2-direct-key-{}", Uuid::new_v4());
        h.keys.push(direct_key.clone());
        h.start().await;

        let info = h.rpc("system.info", json!({})).await;
        assert!(capabilities(&info).contains(&"provider.settings.credentials"));
        let initial = h.get_settings().await;
        assert_eq!(initial["credentials_supported"], true);
        assert_eq!(initial["credential_state"]["configured"], "configured");
        let mut catalog = initial["catalog"].clone();
        catalog["providers"]["configured"]["api_key_env"] = json!("");
        let revision = initial["revision"].as_str().unwrap().to_owned();

        let saved = h
            .rpc(
                "provider.settings.save",
                json!({
                    "catalog": catalog,
                    "expected_revision": revision,
                    "credentials": {"configured": direct_key},
                }),
            )
            .await;
        assert_eq!(saved["source"], "settings");
        assert_eq!(saved["credentials_supported"], true);
        assert_eq!(saved["credential_state"]["configured"], "configured");
        let get = h.get_settings().await;
        let managed = std::path::PathBuf::from(
            get["catalog"]["providers"]["configured"]["api_key_file"]
                .as_str()
                .unwrap(),
        );
        assert_eq!(managed.parent().unwrap(), h.dir("data/provider-keys"));
        let saved_text = saved.to_string();
        assert!(!saved_text.contains(&direct_key));
        assert!(!saved_text.contains(managed.to_str().unwrap()));

        let metadata = fs::metadata(&managed).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&managed).unwrap(), direct_key);
        assert_eq!(
            fs::metadata(h.dir("data/provider-keys"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let persisted = fs::read_to_string(h.settings_path()).unwrap();
        assert!(persisted.contains(managed.to_str().unwrap()));
        assert!(!persisted.contains(&direct_key));

        let get = h.get_settings().await;
        assert_eq!(
            get["catalog"]["providers"]["configured"]["api_key_file"],
            json!(managed.to_str().unwrap())
        );
        assert!(!get.to_string().contains(&direct_key));

        // A stale draft loaded before the direct key carries the old
        // ENV/file. Saving it without credentials must keep the live secure
        // managed file authoritative and produce a configured state.
        let mut stale = initial["catalog"].clone();
        stale["providers"]["configured"]["api_key_file"] = json!("/tmp/stale-provider-key-missing");
        let revision = get["revision"].as_str().unwrap().to_owned();
        let stale_saved = h
            .rpc(
                "provider.settings.save",
                json!({"catalog": stale, "expected_revision": revision}),
            )
            .await;
        assert_eq!(stale_saved["credential_state"]["configured"], "configured");
        assert!(!stale_saved.to_string().contains(&direct_key));
        assert!(!stale_saved.to_string().contains(managed.to_str().unwrap()));
        let after_stale = h.get_settings().await;
        assert_eq!(
            after_stale["catalog"]["providers"]["configured"]["api_key_file"],
            json!(managed.to_str().unwrap())
        );
        assert_eq!(
            after_stale["catalog"]["providers"]["configured"]["api_key_env"],
            ""
        );
        assert_eq!(fs::read_to_string(&managed).unwrap(), direct_key);

        // A real turn uses the managed file, and a restart does not lose it.
        let session = h.create().await;
        h.rpc(
            "session.submit",
            json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"direct key turn"}),
        )
        .await;
        h.wait_state(&session, |state| ended(state, "completed", 1))
            .await;
        assert_eq!(mock.count(), 1);
        assert_eq!(
            mock.authorizations()[0].as_deref(),
            Some(format!("Bearer {direct_key}").as_str())
        );

        h.stop();
        h.start().await;
        let restarted = h.get_settings().await;
        assert_eq!(restarted["source"], "settings");
        assert_eq!(
            restarted["catalog"]["providers"]["configured"]["api_key_file"],
            json!(managed.to_str().unwrap())
        );
        let session = h.create().await;
        h.rpc(
            "session.submit",
            json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"restart key turn"}),
        )
        .await;
        h.wait_state(&session, |state| ended(state, "completed", 1))
            .await;
        assert_eq!(mock.count(), 2);
        assert_eq!(
            mock.authorizations()[1].as_deref(),
            Some(format!("Bearer {direct_key}").as_str())
        );

        // Clear deletes the managed file and clears only the reference.
        let before_clear = h.get_settings().await;
        let revision = before_clear["revision"].as_str().unwrap().to_owned();
        h.rpc(
            "provider.settings.save",
            json!({
                "catalog": before_clear["catalog"],
                "expected_revision": revision,
                "clear_credentials": ["configured"],
            }),
        )
        .await;
        assert!(!managed.exists());
        let cleared = h.get_settings().await;
        assert_eq!(
            cleared["catalog"]["providers"]["configured"]["api_key_file"],
            ""
        );
        assert_eq!(cleared["credential_state"]["configured"], "not_referenced");
        assert!(!cleared.to_string().contains(&direct_key));
        h.stop();
    })
    .await
    .expect("M2 direct managed credential deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_ingress_overlay_loads_before_run_and_save_requires_restart() {
    tokio::time::timeout(CASE, async {
        let mock = Mock::new().await;
        let mut h = Harness::new(&mock.url);
        let data = h.dir("data");
        fs::create_dir_all(&data).unwrap();
        fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).unwrap();
        let command = &support::ingress::executable();
        let overlay = json!({
            "version": 1,
            "revision": 7,
            "ingress": {
                "name": "overlay-ui",
                "command": command,
                "args": [],
                "cwd": null,
                "env_allowlist": ["PATH", "PA_DEBUG_UI_TOKEN"],
                "startup_timeout_ms": 10000,
                "shutdown_timeout_ms": 2000,
                "restart_attempts": 0,
                "config": {
                    "bind": "127.0.0.1",
                    "port": 0,
                    "token_env": "PA_DEBUG_UI_TOKEN"
                }
            }
        });
        let path = data.join("ingress-settings.json");
        fs::write(&path, serde_json::to_vec_pretty(&overlay).unwrap()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        h.start().await;

        let info = h.rpc("system.info", json!({})).await;
        assert!(capabilities(&info).contains(&"ingress.settings.get"));
        let ingress = h.rpc("ingress.info", json!({})).await;
        assert_eq!(ingress["name"], "overlay-ui");
        assert_eq!(ingress["source"], "settings");
        assert_eq!(ingress["restart_required"], true);

        let get = h.rpc("ingress.settings.get", json!({})).await;
        assert_eq!(get["source"], "settings");
        assert_eq!(get["revision"], 7);
        assert_eq!(get["effective"]["name"], "overlay-ui");
        assert_eq!(get["current"]["name"], "overlay-ui");
        assert!(get.get("env").is_none());

        let mut next = get["effective"].clone();
        next["name"] = json!("saved-ui");
        let saved = h
            .rpc(
                "ingress.settings.save",
                json!({"ingress": next, "expected_revision": 7}),
            )
            .await;
        assert_eq!(saved["source"], "settings");
        assert_eq!(saved["revision"], 8);
        assert_eq!(saved["restart_required"], true);
        assert_eq!(saved["current"]["name"], "overlay-ui");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let live = h.rpc("ingress.info", json!({})).await;
        assert_eq!(live["name"], "overlay-ui");

        let stale = h
            .error(
                "ingress.settings.save",
                json!({"ingress": get["effective"], "expected_revision": 7}),
            )
            .await;
        assert_eq!(stale["code"], -32020);
        assert_eq!(stale["data"]["code"], "ingress_settings_revision_mismatch");
        assert_eq!(stale["data"]["current_revision"], 8);

        let reset = h
            .rpc("ingress.settings.reset", json!({"expected_revision": 8}))
            .await;
        assert_eq!(reset["source"], "config");
        assert_eq!(reset["revision"], 0);
        assert_eq!(reset["restart_required"], true);
        assert_eq!(reset["current"]["name"], "overlay-ui");
        assert!(!path.exists());
        h.stop();
    })
    .await
    .expect("M2 ingress settings deadline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m2_reset_then_stale_direct_catalog_does_not_revive_managed_key() {
    tokio::time::timeout(CASE, async {
        let mock = Mock::new().await;
        let mut h = Harness::new(&mock.url);
        h.start().await;
        let key = format!("m2-reset-authority-{}", Uuid::new_v4());
        h.keys.push(key.clone());

        let initial = h.get_settings().await;
        let mut stale = initial["catalog"].clone();
        stale["providers"]["configured"]["api_key_env"] = json!("");
        let revision = initial["revision"].as_str().unwrap().to_owned();
        h.rpc(
            "provider.settings.save",
            json!({
                "catalog": stale,
                "expected_revision": revision,
                "credentials": {"configured": key},
            }),
        )
        .await;
        let stale_direct = h.get_settings().await["catalog"].clone();
        let managed = std::path::PathBuf::from(
            stale_direct["providers"]["configured"]["api_key_file"]
                .as_str()
                .unwrap(),
        );
        assert!(managed.exists());
        assert_eq!(
            stale_direct["providers"]["configured"]["api_key_file"],
            json!(managed.to_str().unwrap())
        );

        // Reset removes the overlay and prunes the now-unreferenced managed
        // file. Saving a stale direct catalog must not revive the reference.
        h.rpc("provider.settings.reset", json!({})).await;
        assert!(!managed.exists());
        h.rpc(
            "provider.settings.save",
            json!({"catalog": stale_direct.clone()}),
        )
        .await;
        let get = h.get_settings().await;
        assert_eq!(
            get["catalog"]["providers"]["configured"]["api_key_file"],
            ""
        );
        assert_ne!(get["credential_state"]["configured"], "configured");
        assert!(!managed.exists());

        // Explicit credentials can re-own; then reset+delete must not make the
        // missing path look configured.
        let second = format!("m2-reset-authority-second-{}", Uuid::new_v4());
        h.keys.push(second.clone());
        h.rpc(
            "provider.settings.save",
            json!({
                "catalog": stale_direct.clone(),
                "credentials": {"configured": second},
            }),
        )
        .await;
        assert_eq!(
            h.get_settings().await["credential_state"]["configured"],
            "configured"
        );
        let renewed = h.get_settings().await;
        let renewed = std::path::PathBuf::from(
            renewed["catalog"]["providers"]["configured"]["api_key_file"]
                .as_str()
                .unwrap(),
        );
        assert_ne!(renewed, managed);
        assert!(renewed.exists());
        h.rpc("provider.settings.reset", json!({})).await;
        assert!(!renewed.exists());
        assert!(!managed.exists());
        h.rpc("provider.settings.save", json!({"catalog": stale_direct}))
            .await;
        let missing = h.get_settings().await;
        assert_eq!(
            missing["catalog"]["providers"]["configured"]["api_key_file"],
            ""
        );
        assert_ne!(missing["credential_state"]["configured"], "configured");
        assert!(!managed.exists());
        h.stop();
    })
    .await
    .expect("M2 reset managed reference deadline");
}
