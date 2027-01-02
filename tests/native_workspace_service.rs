//! Exercise Core-owned workspace state with real workers and no GUI.
#![cfg(target_os = "linux")]

use axum::{
    Json, Router,
    extract::State,
    http::header,
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use progressive_agent::{
    config::Config,
    journal::{AppendOutcome, EventDraft},
    provider_settings::{ProviderSettings, SETTINGS_FILE},
    storage::{Storage, StorageSettings},
    wire,
    workspaces::{self, DefaultWorkspace, Options},
};
#[path = "support/live_tool.rs"]
mod live_tool;
use live_tool::tool_arguments;
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    net::{
        UnixListener, UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{Notify, oneshot},
    task::JoinHandle,
    time::timeout,
};
use tokio_util::{
    codec::{FramedRead, FramedWrite, LinesCodec},
    sync::CancellationToken,
};
use uuid::Uuid;

const DEADLINE: Duration = Duration::from_secs(20);
struct Fixture {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    config: PathBuf,
    allowed: PathBuf,
    a: PathBuf,
    b: PathBuf,
    state: PathBuf,
}
fn mode(path: &Path, value: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(value)).unwrap();
}
fn metadata(path: &Path) -> fs::Metadata {
    fs::symlink_metadata(path).unwrap()
}
impl Fixture {
    fn new(url: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let allowed = base.join("p");
        let a = allowed.join("a");
        let b = allowed.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("marker.txt"), "native-a-file").unwrap();
        fs::write(b.join("marker.txt"), "native-b-file").unwrap();
        let config = base.join("config/base.toml");
        fs::create_dir(config.parent().unwrap()).unwrap();
        let key = config.with_extension("key");
        fs::write(&key, "synthetic-only\n").unwrap();
        mode(&key, 0o600);
        let key = key.display();
        fs::write(
            &config,
            format!(
                r#"max_clients = 2
[ingress]
command = '/never-launch-a-gui'
[catalog]
default = {{ provider_id = 'local', model_id = 'test' }}
[catalog.providers.local]
name = 'Loopback'
enabled = true
profile = 'open_ai'
base_url = '{url}'
api_key_file = '{key}'
[catalog.providers.local.models.test]
wire_model = 'loopback'
enabled = true
# Allow for conservative request-size estimates of the full tool registry.
context_window = 131072
max_output_tokens = 4096
"#
            ),
        )
        .unwrap();
        mode(&config, 0o600);
        let state = base.join("state");
        Self {
            _tmp: tmp,
            base,
            config,
            allowed,
            a,
            b,
            state,
        }
    }
    fn options(&self) -> Options {
        Options {
            core: PathBuf::from(env!("CARGO_BIN_EXE_progressive-agent")),
            config: Some(self.config.clone()),
            data: self.state.clone(),
            default_workspace: None,
            team_enabled_by_default: false,
            blackboard_enabled_by_default: true,
            provider_data: None,
            provider_credential_paths: vec![self.config.with_extension("key")],
            roots: vec![self.allowed.clone()],
            protected_paths: vec![
                self.allowed.join("not/yet/private"),
                self.base.join("old/data"),
            ],
            remove_env: vec!["PA_DEBUG_UI_TOKEN".into()],
            base_config: None,
            ingress_startup: None,
        }
    }
    async fn start(&self) -> Service {
        Self::start_options(self.options()).await
    }
    async fn start_options(options: Options) -> Service {
        let state = options.data.clone();
        let stop = CancellationToken::new();
        let (ready, path) = oneshot::channel();
        let task = tokio::spawn(workspaces::run(options, stop.clone(), ready));
        let path = match timeout(DEADLINE, path).await.unwrap() {
            Ok(path) => path,
            Err(_) => panic!("startup failed: {:?}", task.await.unwrap()),
        };
        assert_eq!(path, state.join("workspaces.sock"));
        assert_eq!(metadata(&state).mode() & 0o777, 0o700);
        assert_eq!(metadata(&path).mode() & 0o777, 0o600);
        assert!(metadata(&path).file_type().is_socket());
        Service { stop, task, path }
    }
}
struct Service {
    stop: CancellationToken,
    task: JoinHandle<anyhow::Result<()>>,
    path: PathBuf,
}
impl Service {
    async fn close(self) {
        self.stop.cancel();
        timeout(DEADLINE, self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!self.path.exists(), "socket entry should be removed");
    }
}

struct Client {
    input: FramedWrite<OwnedWriteHalf, LinesCodec>,
    output: FramedRead<OwnedReadHalf, LinesCodec>,
    next: u64,
    events: Vec<Value>,
}
impl Client {
    async fn connect(service: &Service) -> Self {
        let (read, write) = UnixStream::connect(&service.path)
            .await
            .unwrap()
            .into_split();
        Self {
            input: FramedWrite::new(write, LinesCodec::new()),
            output: FramedRead::new(read, LinesCodec::new_with_max_length(wire::MAX_FRAME_BYTES)),
            next: 0,
            events: vec![],
        }
    }
    async fn next(&mut self) -> Value {
        serde_json::from_str(
            &timeout(DEADLINE, self.output.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap()
    }
    async fn envelope(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.input
            .send(wire::request(id, method, params).to_string())
            .await
            .unwrap();
        loop {
            let frame = self.next().await;
            if frame["id"] == id {
                return frame;
            }
            assert_eq!(frame["method"], "workbench.event", "{frame}");
            self.events.push(frame);
        }
    }
    async fn call(&mut self, scope: Option<&Value>, method: &str, params: Value) -> Value {
        let mut args = json!({"request": wire::request("inner", method, params)});
        if let Some(workspace_id) = scope {
            args["workspace_id"] = workspace_id.clone();
        }
        let frame = self.envelope("workbench.request", args).await;
        assert!(frame.get("error").is_none(), "{frame}");
        assert_eq!(frame["result"]["id"], "inner", "{frame}");
        frame["result"].clone()
    }
    async fn success(&mut self, scope: Option<&Value>, method: &str, params: Value) -> Value {
        let response = self.call(scope, method, params).await;
        assert!(response.get("error").is_none(), "{response}");
        response["result"].clone()
    }
    async fn subscribe(&mut self, workspace: &Value) {
        let frame = self
            .envelope("workbench.subscribe", json!({"workspace_id": workspace}))
            .await;
        assert_eq!(frame["result"], json!({}), "{frame}");
    }
}

#[tokio::test]
async fn coding_plan_presets_and_managed_keys_round_trip_through_a_workspace() {
    let f = Fixture::new("http://127.0.0.1:9");
    let plugins = progressive_agent::plugin_registry::PluginRegistry::new(f.state.clone());
    let bundled = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins");
    assert!(plugins.ensure_preset_plugins(Some(&bundled)).is_empty());
    let service = f.start().await;
    let mut client = Client::connect(&service).await;
    let initial = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    let plans = initial["adapter_capabilities"]["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == "coding-plans")
        .unwrap()["plans"]
        .as_array()
        .unwrap();
    assert_eq!(plans.len(), 4);
    // A draft without a key exercises manifest routing without an external request.
    let draft = json!({
        "provider_id":"draft", "plugin":"coding-plans", "profile":"open_ai",
        "base_url":plans.iter().find(|p| p["id"] == "minimax-m-plan").unwrap()["base_url"]
    });
    let discover = "workbench.provider.models.discover";
    let first = client.call(None, discover, draft.clone()).await;
    assert_eq!(first["error"]["data"]["code"], "discovery_key_required");
    let mut catalog = initial["catalog"].clone();
    let mut credentials = json!({});
    for plan in plans {
        let id = plan["id"].as_str().unwrap();
        let model = plan["model"].as_str().unwrap();
        catalog["providers"][id] = json!({
            "name":plan["name"],"profile":"open_ai","plugin":"coding-plans","provider_version":2,
            "base_url":plan["base_url"],"api_key_env":"",
            "models":{(model):{"wire_model":model,"context_window":plan["context_window"],
                "vision":plan["vision"],"thinking":!plan["thinking_levels"].as_array().unwrap().is_empty(),
                "thinking_levels":plan["thinking_levels"]}}
        });
        credentials[id] = format!("synthetic-key-{id}").into();
    }
    catalog["default"] = json!({"provider_id":"minimax-m-plan","model_id":"MiniMax-M4"});
    let missing = client
        .call(
            None,
            "workbench.provider.settings.save",
            json!({"catalog":catalog,"expected_revision":initial["revision"]}),
        )
        .await;
    assert_eq!(missing["error"]["data"]["code"], "missing_plan_key");
    client
        .success(
            None,
            "workbench.provider.settings.save",
            json!({
                "catalog":catalog,"expected_revision":initial["revision"],"credentials":credentials
            }),
        )
        .await;
    let workspace = client
        .success(None, "workbench.add", json!({"directory":f.a}))
        .await["workspace"]["id"]
        .clone();
    let saved = client
        .success(Some(&workspace), "provider.settings.get", json!({}))
        .await;
    assert!(!saved.to_string().contains("synthetic-key-"));
    assert_eq!(saved["catalog"]["default"], catalog["default"]);
    let cleared = client
        .call(
            None,
            "workbench.provider.settings.save",
            json!({"catalog":saved["catalog"],"expected_revision":saved["revision"],
                "clear_credentials":["minimax-m-plan"]}),
        )
        .await;
    assert_eq!(cleared["error"]["data"]["code"], "missing_plan_key");
    assert_eq!(
        saved["catalog"]["providers"]["local"],
        initial["catalog"]["providers"]["local"]
    );
    for plan in plans {
        let id = plan["id"].as_str().unwrap();
        assert_eq!(saved["credential_state"][id], "configured");
        assert_eq!(
            saved["catalog"]["providers"][id]["base_url"],
            plan["base_url"]
        );
    }
    for (change, expected) in [
        (None, "discovery_key_required"),
        (
            Some("workbench.plugin.disable"),
            "plugin_discovery_unavailable",
        ),
        (Some("workbench.plugin.enable"), "discovery_key_required"),
    ] {
        if let Some(method) = change {
            client
                .success(None, method, json!({"id":"coding-plans"}))
                .await;
        }
        let response = client
            .call(Some(&workspace), "provider.models.discover", draft.clone())
            .await;
        assert_eq!(response["error"]["data"]["code"], expected, "{response}");
    }
    service.close().await;
}

#[tokio::test]
async fn subscription_quota_rejects_route_overrides_and_skips_plain_api_requests() {
    let endpoint = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    endpoint.set_nonblocking(true).unwrap();
    let url = format!("http://{}", endpoint.local_addr().unwrap());
    let f = Fixture::new(&url);
    let service = f.start().await;
    let mut client = Client::connect(&service).await;
    let workspace = client
        .success(None, "workbench.add", json!({"directory":f.a}))
        .await["workspace"]["id"]
        .clone();

    for (scope, method) in [
        (None, "workbench.provider.quota"),
        (Some(&workspace), "provider.quota"),
    ] {
        let selection = json!({"provider_id":"local","model_id":"test"});
        let mut refresh = selection.clone();
        refresh["refresh"] = json!(true);
        for params in [selection.clone(), refresh] {
            let result = client.success(scope, method, params).await;
            assert_eq!(result["provider_id"], "local", "{result}");
            assert_eq!(result["model_id"], "test", "{result}");
            assert_eq!(result["error"], "unsupported", "{result}");
            assert_eq!(result["windows"], json!([]), "{result}");
        }

        for (field, value) in [
            ("base_url", json!(url)),
            ("account_ref", json!("test-account")),
            ("api_key", json!("synthetic-only")),
            ("refresh", json!("true")),
        ] {
            let mut params = selection.clone();
            params[field] = value;
            let response = client.call(scope, method, params).await;
            assert_eq!(
                response["error"]["code"], -32602,
                "{method} {field}: {response}"
            );
        }
    }
    assert_eq!(
        endpoint.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    service.close().await;
}

#[tokio::test]
#[ignore = "build pa-provider-openai-oauth first"]
async fn oauth_account_is_shared_by_host_and_workspace_without_changing_api_settings() {
    let f = Fixture::new("http://127.0.0.1:9");
    let plugins = progressive_agent::plugin_registry::PluginRegistry::new(f.state.clone());
    let bundled = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins");
    assert!(plugins.ensure_preset_plugins(Some(&bundled)).is_empty());
    let service = f.start().await;
    let mut client = Client::connect(&service).await;
    let status = json!({"plugin":"openai-oauth","action":"status"});
    let disconnected = json!({"state":"disconnected"});
    assert_eq!(
        client
            .success(None, "workbench.provider.auth", status.clone())
            .await,
        disconnected
    );
    let workspace = client
        .success(None, "workbench.add", json!({"directory":f.a}))
        .await["workspace"]["id"]
        .clone();
    let scope = Some(&workspace);
    assert_eq!(
        client.success(scope, "provider.auth", status).await,
        disconnected
    );
    let initial = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    let mut catalog = initial["catalog"].clone();
    let account = format!("oa-{}", "a".repeat(32));
    catalog["providers"]["subscription"] = json!({
        "profile":"open_ai", "plugin":"openai-oauth", "provider_version":2,
        "base_url":"https://chatgpt.com/backend-api/codex", "account_ref":account,
        "api_key_env":"", "models":{"test":{"wire_model":"test"}}
    });
    client
        .success(
            None,
            "workbench.provider.settings.save",
            json!({
                "catalog":catalog,"expected_revision":initial["revision"]
            }),
        )
        .await;
    let saved = client
        .success(scope, "provider.settings.get", json!({}))
        .await;
    assert_eq!(
        saved["catalog"]["providers"]["local"],
        initial["catalog"]["providers"]["local"]
    );
    assert_eq!(
        saved["catalog"]["providers"]["subscription"]["account_ref"],
        account
    );
    assert_eq!(saved["credential_state"]["subscription"], "plugin_account");
    service.close().await;
}

#[tokio::test]
async fn shared_workers_use_the_supervisors_initial_credential_reservations() {
    let f = Fixture::new("http://127.0.0.1:9");
    let shared = f.base.join("shared-provider-data");
    fs::create_dir(&shared).unwrap();
    mode(&shared, 0o700);
    let base = Config::load_with_env(Some(&f.config), |_| None)
        .unwrap()
        .effective_catalog()
        .unwrap();
    let owner = ProviderSettings::new(&shared, base.clone());
    let original_root = f.base.join("original-root");
    let registered_root = f.base.join("registered-root");
    for root in [&original_root, &registered_root] {
        fs::create_dir(root).unwrap();
    }
    let reserved = original_root.join("startup-reference");
    let registered = registered_root.join("ordinary-fixture");
    fs::write(&registered, []).unwrap();
    symlink(&registered, &reserved).unwrap();
    let late = f.base.join("late-reference");
    let mut startup = base;
    startup.providers.get_mut("local").unwrap().api_key_file = reserved.to_str().unwrap().into();
    owner.save_revision(&startup).unwrap();

    let registry = shared.join("workspaces");
    let options = |reference| {
        let mut options = f.options();
        options.data = registry.clone();
        options.provider_data = Some(shared.clone());
        options.protected_paths.push(shared.clone());
        options.provider_credential_paths.push(reference);
        options
    };
    let service = Fixture::start_options(options(reserved.clone())).await;
    let mut client = Client::connect(&service).await;
    let a = client
        .success(None, "workbench.add", json!({"directory":f.a}))
        .await["workspace"]["id"]
        .clone();
    let initial = client
        .success(Some(&a), "provider.settings.get", json!({}))
        .await;
    assert_eq!(
        initial["catalog"]["providers"]["local"]["api_key_file"],
        json!(reserved)
    );
    let mut catalog = initial["catalog"].clone();
    catalog["providers"]["local"]["api_key_file"] = json!("");
    catalog["providers"]["local"]["api_key_env"] = json!("PA_TEST_ONLY_SHARED_ENV");
    client
        .success(
            Some(&a),
            "provider.settings.save",
            json!({
                "catalog":catalog, "expected_revision":initial["revision"]
            }),
        )
        .await;
    let env_only = owner.load().unwrap().unwrap();
    assert_eq!(
        env_only.providers["local"].api_key_env,
        "PA_TEST_ONLY_SHARED_ENV"
    );

    // These two shapes resolve, but neither could be loaded by a new parent.
    fs::create_dir(shared.join("subdir")).unwrap();
    let current = client
        .success(Some(&a), "provider.settings.get", json!({}))
        .await;
    let revision = owner.revision().unwrap();
    for (path, expected) in [
        (
            shared.join("subdir/../ordinary-fixture"),
            "invalid_workbench_credential_reference",
        ),
        (
            registry.join("ordinary-fixture"),
            "credential_reference_overlaps_workbench_state",
        ),
    ] {
        let mut catalog = current["catalog"].clone();
        catalog["providers"]["local"]["api_key_file"] = json!(path);
        let denied = client
            .call(
                Some(&a),
                "provider.settings.save",
                json!({
                    "catalog":catalog, "expected_revision":current["revision"]
                }),
            )
            .await;
        assert_eq!(denied["error"]["data"]["code"], expected, "{denied}");
        assert_eq!(owner.revision().unwrap(), revision);
        assert!(!path.exists());
    }
    assert_eq!(
        client
            .success(Some(&a), "provider.settings.get", json!({}))
            .await,
        current
    );

    // Simulate a manual configuration replacement after supervisor startup.
    // Both fixture paths are outside the projects, and neither is opened.
    let mut unreserved = env_only.clone();
    unreserved.providers.get_mut("local").unwrap().api_key_file = late.to_str().unwrap().into();
    owner.save_revision(&unreserved).unwrap();
    let rejected = client
        .call(None, "workbench.add", json!({"directory":f.b}))
        .await;
    assert_eq!(
        rejected["error"]["message"], "workspace worker failed startup validation",
        "{rejected}"
    );
    owner.save_revision(&env_only).unwrap();

    let b = client
        .success(None, "workbench.add", json!({"directory":f.b}))
        .await["workspace"]["id"]
        .clone();
    let current = client
        .success(Some(&b), "provider.settings.get", json!({}))
        .await;
    // B can reuse the original reference because the parent still reserves both names.
    let mut catalog = current["catalog"].clone();
    catalog["providers"]["local"]["api_key_file"] = json!(reserved);
    let saved = client
        .success(
            Some(&b),
            "provider.settings.save",
            json!({
                "catalog":catalog, "expected_revision":current["revision"]
            }),
        )
        .await;
    assert_eq!(
        owner.load().unwrap().unwrap().providers["local"].api_key_file,
        reserved.to_str().unwrap()
    );
    let managed = client
        .success(
            Some(&b),
            "provider.settings.save",
            json!({
                "catalog":catalog, "expected_revision":saved["revision"],
                "credentials":{"local":"synthetic-shared-key"}
            }),
        )
        .await;
    assert_eq!(managed["credential_state"]["local"], "configured");
    let persisted = owner.load().unwrap().unwrap();
    let key = Path::new(&persisted.providers["local"].api_key_file);
    assert!(key.starts_with(shared.join("provider-keys")));
    assert_eq!(metadata(key).mode() & 0o777, 0o600);
    fs::remove_file(&reserved).unwrap();
    assert!(!late.exists());
    service.close().await;

    let restarted = Fixture::start_options(options(key.to_path_buf())).await;
    let mut client = Client::connect(&restarted).await;
    client
        .success(None, "workbench.open", json!({"workspace_id":b}))
        .await;
    let reopened = client
        .success(Some(&b), "provider.settings.get", json!({}))
        .await;
    assert_eq!(reopened["credential_state"]["local"], "configured");
    restarted.close().await;
}

#[derive(Default)]
struct Model {
    started: Notify,
    release: Notify,
    file: std::sync::Mutex<Option<Value>>,
}
async fn chat(
    State(model): State<Arc<Model>>,
    Json(body): Json<Value>,
) -> ([(header::HeaderName, &'static str); 1], String) {
    let tool = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool");
    let (delta, finish) = if let Some(tool) = tool {
        *model.file.lock().unwrap() = Some(tool.clone());
        (
            json!({"role":"assistant","content":"synthetic loopback done"}),
            "stop",
        )
    } else {
        model.started.notify_one();
        model.release.notified().await;
        (
            json!({"role":"assistant","tool_calls":[{"index":0,"id":"read-1","type":"function","function":{"name":"file_read","arguments":tool_arguments("file_read", json!({"path":"marker.txt"}))}}]}),
            "tool_calls",
        )
    };
    chat_reply(delta, finish)
}

fn chat_reply(delta: Value, finish: &str) -> ([(header::HeaderName, &'static str); 1], String) {
    let first = json!({"id":"synthetic","object":"chat.completion.chunk","model":"loopback","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
    let last = json!({"id":"synthetic","object":"chat.completion.chunk","model":"loopback","choices":[{"index":0,"delta":{},"finish_reason":finish}],"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6}});
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n"),
    )
}

async fn create_session(client: &mut Client, scope: &Value, operation: Uuid) -> Value {
    client
        .success(
            Some(scope),
            "session.create",
            json!({"operation_id":operation}),
        )
        .await["id"]
        .clone()
}

async fn team_mode(client: &mut Client, scope: &Value, session: &Value) -> bool {
    client
        .success(Some(scope), "team.get", json!({"session_id":session}))
        .await["enabled"]
        .as_bool()
        .unwrap()
}

#[tokio::test]
async fn global_team_default_initializes_only_new_sessions_in_every_workspace() {
    let f = Fixture::new("http://127.0.0.1:9");
    let native = f.start().await;
    let mut cli = Client::connect(&native).await;
    let mut second = Client::connect(&native).await;
    let mut expected = cli.success(None, "workbench.settings.get", json!({})).await;
    assert_eq!(expected["revision"], 0);
    assert_eq!(expected["team_enabled_by_default"], false);
    let a = cli
        .success(None, "workbench.add", json!({"directory":f.a}))
        .await["workspace"]["id"]
        .clone();
    let b = second
        .success(None, "workbench.add", json!({"directory":f.b}))
        .await["workspace"]["id"]
        .clone();
    let old_op = Uuid::new_v4();
    let old_a = create_session(&mut cli, &a, old_op).await;
    let old_b = create_session(&mut second, &b, Uuid::new_v4()).await;
    assert!(!team_mode(&mut cli, &a, &old_a).await);
    assert!(!team_mode(&mut second, &b, &old_b).await);

    let save = json!({"expected_revision":0,"team_enabled_by_default":true});
    let (left, right) = tokio::join!(
        cli.call(None, "workbench.settings.save", save.clone()),
        second.call(None, "workbench.settings.save", save),
    );
    let (saved, rejected) = if left.get("result").is_some() {
        (left, right)
    } else {
        (right, left)
    };
    expected["revision"] = json!(1);
    expected["team_enabled_by_default"] = json!(true);
    assert_eq!(saved["result"], expected);
    assert_eq!(rejected["error"]["code"], wire::CONFLICT);
    assert_eq!(
        rejected["error"]["data"]["code"],
        "settings_revision_mismatch"
    );
    assert_eq!(rejected["error"]["data"]["current_revision"], 1);
    let scoped = cli
        .call(
            Some(&a),
            "workbench.settings.save",
            json!({"expected_revision":1,"team_enabled_by_default":false}),
        )
        .await;
    assert!(scoped.get("error").is_some(), "{scoped}");
    let public_override = cli
        .call(
            Some(&a),
            "session.create",
            json!({"operation_id":Uuid::new_v4(),"team_enabled_by_default":false}),
        )
        .await;
    assert_eq!(public_override["error"]["code"], -32602);

    let a_new = create_session(&mut cli, &a, Uuid::new_v4()).await;
    let new_op = Uuid::new_v4();
    let b_new = create_session(&mut second, &b, new_op).await;
    assert!(team_mode(&mut cli, &a, &a_new).await);
    assert!(team_mode(&mut second, &b, &b_new).await);
    assert_eq!(create_session(&mut cli, &a, old_op).await, old_a);
    assert!(!team_mode(&mut cli, &a, &old_a).await);
    assert!(!team_mode(&mut second, &b, &old_b).await);
    second
        .success(
            Some(&b),
            "team.mode.set",
            json!({"session_id":b_new,"enabled":false}),
        )
        .await;
    assert_eq!(create_session(&mut second, &b, new_op).await, b_new);
    assert!(!team_mode(&mut second, &b, &b_new).await);

    let c_dir = f.allowed.join("c");
    fs::create_dir(&c_dir).unwrap();
    let c = cli
        .success(None, "workbench.add", json!({"directory":c_dir}))
        .await["workspace"]["id"]
        .clone();
    let c_new = create_session(&mut cli, &c, Uuid::new_v4()).await;
    assert!(team_mode(&mut cli, &c, &c_new).await);

    expected["revision"] = json!(2);
    expected["team_enabled_by_default"] = json!(false);
    assert_eq!(
        second
            .success(
                None,
                "workbench.settings.save",
                json!({"expected_revision":1,"team_enabled_by_default":false}),
            )
            .await,
        expected,
    );
    let a_off = create_session(&mut cli, &a, Uuid::new_v4()).await;
    let b_off = create_session(&mut second, &b, Uuid::new_v4()).await;
    assert!(!team_mode(&mut cli, &a, &a_off).await);
    assert!(!team_mode(&mut second, &b, &b_off).await);
    assert!(team_mode(&mut cli, &a, &a_new).await);
    assert_eq!(
        metadata(&f.state.join("global-settings.json")).mode() & 0o777,
        0o600
    );
    drop((cli, second));
    native.close().await;

    // A persisted false setting overrides even a true startup baseline.
    let mut options = f.options();
    options.team_enabled_by_default = true;
    let native = Fixture::start_options(options).await;
    let mut cli = Client::connect(&native).await;
    assert_eq!(
        cli.success(None, "workbench.settings.get", json!({})).await,
        expected,
    );
    cli.success(None, "workbench.open", json!({"workspace_id":a}))
        .await;
    let a_after_restart = create_session(&mut cli, &a, Uuid::new_v4()).await;
    assert!(!team_mode(&mut cli, &a, &a_after_restart).await);
    assert!(team_mode(&mut cli, &a, &a_new).await);
    drop(cli);
    native.close().await;
}

// Only inspect children of this fixture. A Tokio worker thread may own the child.
fn observation_worker_proc(store_dir: &Path) -> PathBuf {
    for thread in fs::read_dir("/proc/self/task").unwrap().flatten() {
        let Ok(children) = fs::read_to_string(thread.path().join("children")) else {
            continue;
        };
        for pid in children.split_whitespace() {
            let proc = Path::new("/proc").join(pid);
            if let Ok(args) = fs::read(proc.join("cmdline"))
                && args
                    .split(|&byte| byte == 0)
                    .any(|arg| arg == store_dir.as_os_str().as_encoded_bytes())
            {
                return proc;
            }
        }
    }
    panic!(
        "could not locate the child worker for {}",
        store_dir.display()
    );
}

#[tokio::test]
async fn new_workers_keep_both_history_budgets_until_host_restart() {
    let f = Fixture::new("http://127.0.0.1:9");
    let native = f.start().await;
    let mut cli = Client::connect(&native).await;
    let active = cli.success(None, "workbench.settings.get", json!({})).await;
    let config = fs::read_to_string(&f.config).unwrap();
    fs::write(&f.config, format!("{config}\n[storage]\njournal_cache_max_bytes=33554432\njournal_map_max_bytes=536870912\n")).unwrap();
    let workspace = cli
        .success(None, "workbench.add", json!({"directory":f.a}))
        .await["workspace"]["id"]
        .clone();
    create_session(&mut cli, &workspace, Uuid::new_v4()).await;
    let dir = f.state.join("workers").join(workspace.as_str().unwrap());
    let process = observation_worker_proc(&dir);
    let env = fs::read(process.join("environ")).unwrap();
    for (name, key) in [
        (
            "PA_STORAGE_JOURNAL_CACHE_MAX_BYTES",
            "journal_cache_active_bytes",
        ),
        (
            "PA_STORAGE_JOURNAL_MAP_MAX_BYTES",
            "journal_map_active_bytes",
        ),
    ] {
        let expected = format!("{name}={}", active[key]);
        assert!(
            env.split(|b| *b == 0)
                .any(|pair| pair == expected.as_bytes()),
            "{name}"
        );
    }
    drop(cli);
    native.close().await;
}

// Measure the same three reads made by an idle WebUI. "cold" below is the
// first RPC of each kind after worker startup, not a dropped OS page cache.
#[tokio::test]
#[ignore = "manual Linux worker memory and latency measurements with a synthetic journal"]
async fn benchmark_idle_session_observations() {
    const NOTE_BYTES: usize = 256 * 1024;
    let memory_notes = std::env::var("PA_BENCH_WINDOW_NOTES")
        .ok()
        .map(|n| n.parse::<usize>().expect("positive PA_BENCH_WINDOW_NOTES"));
    let notes = memory_notes.unwrap_or(48);
    assert!(
        notes >= 3,
        "memory fixture needs three notes for forward paging"
    );
    let f = Fixture::new("http://127.0.0.1:9");
    let service = f.start().await;
    let mut client = Client::connect(&service).await;
    let workspace = client
        .success(None, "workbench.add", json!({"directory":f.a}))
        .await["workspace"]["id"]
        .clone();
    let session = create_session(&mut client, &workspace, Uuid::new_v4()).await;
    drop(client);
    service.close().await;

    // Only the test's own worker store is opened, while its process is stopped.
    // Use normal appends so all receipts, checksums and the committed chain agree.
    let workspace_id: Uuid = serde_json::from_value(workspace.clone()).unwrap();
    let session_id: Uuid = serde_json::from_value(session.clone()).unwrap();
    let store_dir = f.state.join("workers").join(workspace_id.to_string());
    // Keep fixture generation out of the worker measurement. The measured
    // worker reopens with its own ordinary storage-cache configuration.
    let mut store = Storage::open_fixed_workspace_with_settings(
        &store_dir,
        &f.a,
        workspace_id,
        StorageSettings {
            journal_cache_max_bytes: 128 * 1024 * 1024,
            ..Default::default()
        },
    )
    .unwrap();
    let note = "n".repeat(NOTE_BYTES);
    let created_at = chrono::Utc::now().to_rfc3339();
    let mut head = String::new();
    for index in 0..notes {
        match store.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id,
            kind: "audit.note".into(),
            created_at: created_at.clone(),
            payload: json!({"index":index,"text":note}),
        }) {
            AppendOutcome::Committed(event) => head = event.seq,
            other => panic!("synthetic audit note not committed: {other:?}"),
        }
    }
    drop(store);
    let journal_bytes = metadata(
        &store_dir
            .join("sessions")
            .join(session_id.to_string())
            .join("events.jsonl"),
    )
    .len();
    assert!(journal_bytes >= (notes * NOTE_BYTES) as u64);
    println!("idle observation benchmark: {journal_bytes}B, committed seq {head}");

    if memory_notes.is_some() {
        // Let the Linux one-second file-generation guard expire before measuring
        // stable cold and warm reads, independently of fixture generation speed.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let mut options = f.options();
    if let Some(path) = std::env::var_os("PA_BENCH_CORE") {
        options.core = fs::canonicalize(path).expect("PA_BENCH_CORE executable");
    }
    let service = Fixture::start_options(options).await;
    let mut client = Client::connect(&service).await;
    let opening = Instant::now();
    client
        .success(None, "workbench.open", json!({"workspace_id":workspace}))
        .await;
    let open_elapsed = opening.elapsed();
    if memory_notes.is_some() {
        let worker = observation_worker_proc(&store_dir);
        let status = || fs::read_to_string(worker.join("status")).unwrap();
        let counter = |text: &str, key: &str| -> u64 {
            text.lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .parse()
                .unwrap()
        };
        let read_bytes = || counter(&fs::read_to_string(worker.join("io")).unwrap(), "rchar:");
        let baseline = status();
        let io = fs::read_to_string(worker.join("io")).unwrap();
        // Fields 14 and 15 follow the parenthesized Linux process name.
        let stat = fs::read_to_string(worker.join("stat")).unwrap();
        let cpu_ticks: u64 = stat
            .rsplit_once(") ")
            .unwrap()
            .1
            .split_whitespace()
            .skip(11)
            .take(2)
            .map(|field| field.parse::<u64>().unwrap())
            .sum();
        println!(
            "worker ready: rss_kib={} startup_hwm_kib={} open_ms={:.2} rchar_bytes={} physical_read_bytes={} cpu_ticks={cpu_ticks}",
            counter(&baseline, "VmRSS:"),
            counter(&baseline, "VmHWM:"),
            open_elapsed.as_secs_f64() * 1000.0,
            counter(&io, "rchar:"),
            counter(&io, "read_bytes:")
        );
        for (phase, after, expected_seq) in [
            ("tail", None, notes + 1),
            ("first", Some("1"), 2),
            ("repeat", Some("1"), 2),
            ("next", Some("2"), 3),
        ] {
            let mut params = json!({"session_id":session,"limit":32});
            if let Some(cursor) = after {
                params["after_seq"] = json!(cursor);
                params["window"] = json!(true);
            } else {
                params["tail"] = json!(true);
            }
            // Linux clear_refs=5 resets only this worker's RSS high-water mark.
            fs::write(worker.join("clear_refs"), "5").unwrap();
            let before = counter(&status(), "VmRSS:");
            let bytes = read_bytes();
            let start = Instant::now();
            let page = client
                .success(Some(&workspace), "session.events", params)
                .await;
            let elapsed = start.elapsed();
            let end = status();
            println!(
                "{phase}: before_kib={before} peak_kib={} end_kib={} rchar_bytes={} elapsed_ms={:.2}",
                counter(&end, "VmHWM:"),
                counter(&end, "VmRSS:"),
                read_bytes() - bytes,
                elapsed.as_secs_f64() * 1000.0
            );
            // Two 256 KiB notes exceed the 512 KiB page once framed.
            let page_events = page["events"].as_array().unwrap();
            assert_eq!(page_events.len(), 1);
            assert_eq!(page_events[0]["payload"]["index"], expected_seq - 2);
            assert_eq!(
                page_events[0]["payload"]["text"].as_str(),
                Some(note.as_str())
            );
            assert_eq!(page["next_seq"], expected_seq.to_string());
        }
        drop(client);
        service.close().await;
        return;
    }
    for round in 0..=3 {
        let phase = if round == 0 { "cold" } else { "warm" };
        let start = Instant::now();
        let state = client
            .success(
                Some(&workspace),
                "session.state",
                json!({"session_id":session,"window":true}),
            )
            .await;
        println!(
            "{phase} {round}: session.state      {:8.3} ms",
            start.elapsed().as_secs_f64() * 1_000.0
        );
        assert_eq!(state["session"]["id"], session);
        assert!(state["window"].is_object());
        assert!(state["active_run_id"].is_null());
        assert_eq!(state["runs"], json!([]));

        let start = Instant::now();
        let events = client
            .success(
                Some(&workspace),
                "session.events",
                json!({"session_id":session,"window":true,"after_seq":head,"limit":100}),
            )
            .await;
        println!(
            "{phase} {round}: session.events     {:8.3} ms",
            start.elapsed().as_secs_f64() * 1_000.0
        );
        assert_eq!(events["events"], json!([]));
        assert_eq!(events["next_seq"], head);
        assert_eq!(events["has_more"], false);

        let start = Instant::now();
        let transcript = client
            .success(
                Some(&workspace),
                "session.transcript",
                json!({"session_id":session,"after_seq":head,"limit":100}),
            )
            .await;
        println!(
            "{phase} {round}: session.transcript {:8.3} ms",
            start.elapsed().as_secs_f64() * 1_000.0
        );
        assert_eq!(transcript["session_id"], session);
        assert_eq!(transcript["next_seq"], head);
        assert_eq!(transcript["messages"], json!([]));
        assert_eq!(transcript["late_messages"], json!([]));
        assert_eq!(transcript["has_more"], false);
    }
    drop(client);
    service.close().await;
}

#[tokio::test]
async fn cold_session_summary_pages_do_not_open_worker_or_read_journals() {
    let f = Fixture::new("http://127.0.0.1:9");
    let service = f.start().await;
    let mut client = Client::connect(&service).await;
    let workspace = client
        .success(None, "workbench.add", json!({"directory":f.a}))
        .await["workspace"]["id"]
        .clone();
    let mut ids = Vec::new();
    for title in ["创建原标题", "未打开的会话", "归档会话", "尚未确认的创建"]
    {
        let session = client
            .success(
                Some(&workspace),
                "session.create",
                json!({"operation_id":Uuid::new_v4(),"title":title}),
            )
            .await;
        ids.push(session["id"].clone());
    }
    let [selected, unopened, archived, prepared] = ids.as_slice() else {
        unreachable!("four fixture sessions");
    };
    client
        .success(
            Some(&workspace),
            "session.title.set",
            json!({"session_id":selected,"operation_id":Uuid::new_v4(),
                "expected_title":"创建原标题","title":"重命名后的标题"}),
        )
        .await;
    client
        .success(
            Some(&workspace),
            "session.archive",
            json!({"session_id":archived,"operation_id":Uuid::new_v4()}),
        )
        .await;
    drop(client);
    service.close().await;

    let store = f.state.join("workers").join(workspace.as_str().unwrap());
    // Simulate creation interrupted between its journal and final SQL receipt.
    // The directory must not expose the prepared session before recovery.
    let set_create_state = |state: &str| {
        let db = rusqlite::Connection::open(store.join("storage.sqlite3")).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE operations SET state=?1 WHERE session_id=?2",
                [state, prepared.as_str().unwrap()]
            )
            .unwrap(),
            1
        );
    };
    set_create_state("prepared");

    // Detach a completed but unopened session's log in this temporary store.
    // Recovery must detect the missing acknowledged history; listing must not
    // depend on it or silently start the worker to compute the summary.
    let journal = store
        .join("sessions")
        .join(unopened.as_str().unwrap())
        .join("events.jsonl");
    let detached = journal.with_extension("detached");
    fs::rename(&journal, &detached).unwrap();

    let service = f.start().await;
    let mut client = Client::connect(&service).await;
    let mut cursor = None;
    let mut listed = Vec::new();
    for has_more in [true, false] {
        let mut params = json!({"workspace_id":workspace,"limit":1});
        if let Some(cursor) = &cursor {
            params["cursor"] = json!(cursor);
        }
        let page = client
            .success(None, "workbench.sessions.page", params)
            .await;
        assert_eq!(page["workspace"]["id"], workspace);
        assert_eq!(page["workspace"]["status"], "stopped");
        assert_eq!(page["has_more"], has_more);
        assert!(page.get("metadata").is_none(), "{page}");
        let [row] = page["sessions"].as_array().unwrap().as_slice() else {
            panic!("expected one session: {page}");
        };
        assert!(row["status"].is_string(), "{row}");
        for detail in ["metadata", "events", "messages", "inputs", "runs"] {
            assert!(row.get(detail).is_none(), "unexpected {detail} in {row}");
        }
        listed.push((row["id"].clone(), row["title"].clone()));
        if has_more {
            let next = page["next_cursor"].as_str().unwrap();
            assert!(!next.is_empty());
            cursor = Some(next.to_owned());
            let changed_filter = client
                .call(
                    None,
                    "workbench.sessions.page",
                    json!({
                        "workspace_id":workspace,"lifecycle":"archived","cursor":next
                    }),
                )
                .await;
            assert_eq!(changed_filter["error"]["code"], -32602, "{changed_filter}");
            // The newest creation can commit after the first page. It must
            // not extend the existing cursor's upper bound.
            set_create_state("completed");
        } else {
            assert_eq!(page.get("next_cursor"), Some(&Value::Null));
        }
    }
    assert!(listed.contains(&(selected.clone(), json!("重命名后的标题"))));
    assert!(listed.contains(&(unopened.clone(), json!("未打开的会话"))));
    let fresh = client
        .success(
            None,
            "workbench.sessions.page",
            json!({"workspace_id":workspace}),
        )
        .await;
    let fresh_rows = fresh["sessions"].as_array().unwrap();
    assert_eq!(fresh_rows.len(), 3);
    assert_eq!(&fresh_rows.last().unwrap()["id"], prepared);
    // Keep the existing explicit-open recovery check below.
    set_create_state("prepared");

    let page = client
        .success(
            None,
            "workbench.sessions.page",
            json!({"workspace_id":workspace,"lifecycle":"archived"}),
        )
        .await;
    let [row] = page["sessions"].as_array().unwrap().as_slice() else {
        panic!("expected one archived session: {page}");
    };
    assert_eq!(&row["id"], archived);
    assert_eq!(row["title"], "归档会话");
    let registry = client.success(None, "workbench.list", json!({})).await;
    assert_eq!(registry["workspaces"][0]["id"], workspace);
    assert_eq!(registry["workspaces"][0]["status"], "stopped");
    assert_eq!(
        client
            .call(
                Some(&workspace),
                "session.get",
                json!({"session_id":selected})
            )
            .await["error"]["code"],
        wire::NOT_READY
    );
    let rejected = client
        .call(None, "workbench.open", json!({"workspace_id":workspace}))
        .await;
    assert!(rejected.get("error").is_some(), "{rejected}");
    assert!(
        !journal.exists(),
        "opening must not recreate an acknowledged log"
    );

    fs::rename(&detached, &journal).unwrap();
    let opened = client
        .success(None, "workbench.open", json!({"workspace_id":workspace}))
        .await;
    assert_eq!(opened["workspace"]["status"], "ready");
    let details = client
        .success(
            Some(&workspace),
            "session.state",
            json!({"session_id":selected,"window":true}),
        )
        .await;
    assert_eq!(&details["session"]["id"], selected);
    assert_eq!(details["session"]["title"], "重命名后的标题");
    assert!(details["metadata"].is_object(), "{details}");
    drop(client);
    service.close().await;
}

#[tokio::test]
async fn cold_session_catalog_requires_open_for_wal_recovery() {
    use nix::{
        fcntl::{FcntlArg, fcntl},
        libc,
    };
    use rusqlite::{Connection, config::DbConfig};

    if nix::unistd::geteuid().is_root() {
        eprintln!("read-only WAL index fixture requires an unprivileged user");
        return;
    }
    let f = Fixture::new("http://127.0.0.1:9");
    let service = f.start().await;
    let mut client = Client::connect(&service).await;
    let workspace = client
        .success(None, "workbench.add", json!({"directory":f.a}))
        .await["workspace"]["id"]
        .clone();
    let session = create_session(&mut client, &workspace, Uuid::new_v4()).await;
    service.close().await;

    let store = f.state.join("workers").join(workspace.as_str().unwrap());
    let db_path = store.join("storage.sqlite3");
    let wal = store.join("storage.sqlite3-wal");
    let shm = store.join("storage.sqlite3-shm");
    let db = Connection::open(&db_path).unwrap();
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    db.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    // Keep a committed SQLite marker only in the WAL, without changing a
    // session, its receipts, or its log.
    const WAL_MARKER: i32 = 314;
    db.pragma_update(None, "application_id", WAL_MARKER)
        .unwrap();
    drop(db);
    let pending_wal = fs::read(&wal).unwrap();
    assert!(!pending_wal.is_empty());
    fs::File::create(&shm).unwrap(); // the WAL index was not initialized
    mode(&shm, 0o400);
    let held = fs::File::open(&shm).unwrap();
    // Simulate an existing reader: SQLite's unix VFS takes the shared DMS
    // lock at byte 128. An OFD lock is separate from SQLite's POSIX locks.
    fcntl(
        &held,
        FcntlArg::F_OFD_SETLK(&libc::flock {
            l_type: libc::F_RDLCK as _,
            l_whence: libc::SEEK_SET as _,
            l_start: 128,
            l_len: 1,
            l_pid: 0,
        }),
    )
    .unwrap();

    let service = f.start().await;
    let mut client = Client::connect(&service).await;
    let params = json!({"workspace_id":workspace});
    // Non-private storage is still an error, not a recovery hint.
    mode(&shm, 0o644);
    let unsafe_index = client
        .call(None, "workbench.sessions.page", params.clone())
        .await;
    assert_eq!(unsafe_index["error"]["code"], wire::STORAGE_ERROR);
    mode(&shm, 0o400);
    // Let the catalog perform the first SQLite read of this index.
    let needs_open = client
        .call(None, "workbench.sessions.page", params.clone())
        .await;
    assert_eq!(needs_open["error"]["code"], wire::NOT_READY, "{needs_open}");
    assert_eq!(
        needs_open["error"]["data"]["reason"],
        "session_catalog_requires_open"
    );
    let directory = client.success(None, "workbench.list", json!({})).await;
    assert_eq!(directory["workspaces"][0]["status"], "stopped");
    assert!(fs::read(&wal).unwrap() == pending_wal);
    assert_eq!(metadata(&shm).len(), 0);

    // Recovery is performed by the ordinary open, not by the catalog read.
    drop(held);
    mode(&shm, 0o600);
    let opened = client.success(None, "workbench.open", params.clone()).await;
    assert_eq!(opened["workspace"]["status"], "ready");
    let page = client
        .success(None, "workbench.sessions.page", params)
        .await;
    assert_eq!(page["sessions"][0]["id"], session);
    service.close().await;
    let db = Connection::open(&db_path).unwrap();
    let marker = db
        .pragma_query_value(None, "application_id", |row| row.get::<_, i32>(0))
        .unwrap();
    assert_eq!(marker, WAL_MARKER);
}

#[tokio::test]
async fn real_workers_keep_running_after_a_native_client_disconnects_and_restart_with_same_ids() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let model = Arc::new(Model::default());
    let router = Router::new()
        .route("/chat/completions", post(chat))
        .with_state(model.clone());
    let model_service = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let fixture = Fixture::new(&url);
    let native = fixture.start().await;
    let mut initiator = Client::connect(&native).await;
    assert_eq!(
        initiator.success(None, "workbench.list", json!({})).await["workspaces"],
        json!([])
    );
    assert!(
        initiator
            .call(None, "session.create", json!({"title":"cannot route"}))
            .await["error"]
            .is_object()
    );
    let null_scope = initiator.envelope("workbench.request", json!({"workspace_id":null,"request":wire::request("inner","workbench.list",json!({}))})).await;
    assert_eq!(null_scope["error"]["code"], -32602);
    let a = initiator
        .success(None, "workbench.add", json!({"directory":fixture.a}))
        .await["workspace"]["id"]
        .clone();
    let b = initiator
        .success(None, "workbench.add", json!({"directory":fixture.b}))
        .await["workspace"]["id"]
        .clone();
    assert_ne!(a, b);
    for (id, path) in [(&a, &fixture.a), (&b, &fixture.b)] {
        let row = initiator
            .success(Some(id), "workspace.get", json!({}))
            .await["workspace"]
            .clone();
        assert_eq!(
            row["workspace_id"], *id,
            "new rows have exactly one authoritative workspace ID"
        );
        assert_eq!(row["workspace_dir"], json!(path));
        assert_eq!(
            initiator.success(Some(id), "session.list", json!({})).await["sessions"],
            json!([])
        );
    }
    let mut observer = Client::connect(&native).await;
    observer.subscribe(&a).await;
    observer.subscribe(&a).await;
    observer.subscribe(&b).await;
    let session = initiator
        .success(
            Some(&a),
            "session.create",
            json!({"title":"A native", "operation_id":Uuid::new_v4()}),
        )
        .await["id"]
        .clone();
    let session_b = initiator
        .success(
            Some(&b),
            "session.create",
            json!({"title":"B native", "operation_id":Uuid::new_v4()}),
        )
        .await["id"]
        .clone();
    assert_ne!(session, session_b);
    assert!(
        initiator
            .call(Some(&b), "session.state", json!({"session_id":session}))
            .await["error"]
            .is_object()
    );
    assert!(
        initiator
            .call(Some(&json!(Uuid::new_v4())), "session.list", json!({}))
            .await["error"]
            .is_object()
    );
    initiator
        .success(
            Some(&a),
            "session.submit",
            json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"Read local marker"}),
        )
        .await;
    if timeout(DEADLINE, model.started.notified()).await.is_err() {
        let state = initiator
            .success(Some(&a), "session.state", json!({"session_id":session}))
            .await;
        panic!(
            "loopback did not receive its first model request: {}",
            state["runs"]
        );
    }
    let mut newcomer = Client::connect(&native).await;
    assert_eq!(
        newcomer
            .call(Some(&a), "session.state", json!({"session_id":session}))
            .await["error"]["code"],
        wire::CAPACITY_FULL
    );
    drop(initiator);
    timeout(DEADLINE, async {
        loop {
            let reply = newcomer
                .call(Some(&a), "session.state", json!({"session_id":session}))
                .await;
            if let Some(result) = reply.get("result") {
                assert!(
                    result["active_run_id"].is_string(),
                    "expected an active run: {result}"
                );
                assert_eq!(
                    result["runs"].as_array().unwrap().last().unwrap()["status"],
                    "active"
                );
                break;
            }
            assert_eq!(reply["error"]["code"], wire::CAPACITY_FULL, "{reply}");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    model.release.notify_one();
    timeout(DEADLINE, async {
        loop {
            let state = observer
                .success(Some(&a), "session.state", json!({"session_id":session}))
                .await;
            let run = state["runs"].as_array().unwrap().last().unwrap();
            if matches!(run["status"].as_str(), Some("completed" | "failed")) {
                assert_eq!(run["status"], "completed", "{state}");
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    let model_tool = model
        .file
        .lock()
        .unwrap()
        .clone()
        .expect("file tool result")
        .to_string();
    assert!(
        model_tool.contains("native-a-file") && !model_tool.contains("native-b-file"),
        "{model_tool}"
    );
    assert!(
        observer
            .events
            .iter()
            .any(|n| n["params"]["workspace_id"] == a
                && n["params"]["event"]["method"] == "session.event")
    );
    assert!(
        observer
            .events
            .iter()
            .all(|n| n["params"]["workspace_id"] != b
                || n["params"]["event"]["params"]["session_id"] != session)
    );
    drop(newcomer);
    drop(observer);
    native.close().await;
    let native = fixture.start().await;
    let mut peer = Client::connect(&native).await;
    for (id, expected) in [(a, session), (b, session_b)] {
        assert_eq!(
            peer.success(None, "workbench.open", json!({"workspace_id":id}))
                .await["workspace"]["id"],
            id
        );
        assert_eq!(
            peer.success(Some(&id), "session.list", json!({})).await["sessions"][0]["id"],
            expected
        );
    }
    native.close().await;
    model_service.abort();
}

#[tokio::test]
async fn long_session_action_receipts_fit_workbench_frames() {
    let fixture = Fixture::new("http://127.0.0.1:9");
    let service = fixture.start().await;
    let mut client = Client::connect(&service).await;
    let scope = client
        .success(None, "workbench.add", json!({"directory":fixture.a}))
        .await["workspace"]["id"]
        .clone();
    let session = create_session(&mut client, &scope, Uuid::new_v4()).await;
    let params = json!({"session_id":session});
    let legacy = client
        .success(Some(&scope), "session.state", params.clone())
        .await;
    assert!(legacy.get("window").is_none());
    client
        .success(Some(&scope), "session.stop", params.clone())
        .await;

    // Individually valid queued inputs make the full state exceed one frame;
    // a stopped session does not send them to the model.
    let text = "x".repeat(96 * 1024);
    for _ in 0..12 {
        let input = client
            .success(
                Some(&scope),
                "session.submit",
                json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":text}),
            )
            .await;
        assert_eq!(input["queued"], true);
    }

    let mut observer = Client::connect(&service).await;
    observer.subscribe(&scope).await;
    let stopped = client
        .success(Some(&scope), "session.stop", params.clone())
        .await;
    assert_eq!(stopped["controls"]["user_stopped"], true);
    assert_eq!(stopped["background_jobs_drained"], true);
    assert_eq!(stopped["background_jobs_stop_timed_out"], false);
    assert_eq!(stopped["window"]["pending_inputs"], 12);
    assert_eq!(stopped["inputs"][0]["content"].as_str(), Some(&text[..241]));
    assert_eq!(stopped["runs"], json!([]));
    let observed = timeout(DEADLINE, async {
        loop {
            let event = observer.next().await;
            let notification = &event["params"]["event"];
            let state = &notification["params"];
            if notification["method"] == "session.state" && state["window"]["pending_inputs"] == 12
            {
                break state.clone();
            }
        }
    })
    .await
    .expect("the subscriber must receive the bounded stop state");
    assert_eq!(observed["session"]["id"], session);
    assert_eq!(observed["controls"]["user_stopped"], true);

    let archived = client
        .success(
            Some(&scope),
            "session.archive",
            json!({"session_id":session,"operation_id":Uuid::new_v4()}),
        )
        .await;
    assert_eq!(archived["metadata"]["lifecycle"], "archived");
    assert_eq!(archived["requires_resume"], true);
    assert_eq!(archived["state"]["window"]["pending_inputs"], 12);
    let readback = client
        .success(
            Some(&scope),
            "session.state",
            json!({"session_id":session,"window":true}),
        )
        .await;
    assert_eq!(readback["metadata"]["lifecycle"], "archived");
    assert_eq!(readback["window"], archived["state"]["window"]);
    service.close().await;
}

#[tokio::test]
async fn delete_archived_workspace_reaps_worker_and_preserves_project() {
    let fixture = Fixture::new("http://127.0.0.1:9");
    let service = fixture.start().await;
    let mut client = Client::connect(&service).await;
    let add = json!({"directory":fixture.a});
    let row = client.success(None, "workbench.add", add.clone()).await["workspace"].clone();
    let scope = &row["id"];
    let transition = |revision: &Value| {
        json!({
            "workspace_id":scope, "expected_revision":revision,
            "operation_id":Uuid::new_v4(), "confirm":true
        })
    };
    let mut delete =
        json!({"workspace_id":scope,"expected_revision":row["revision"],"confirm":true});
    assert!(client.call(None, "workbench.delete", delete.clone()).await["error"].is_object());
    let archived = client
        .success(
            Some(scope),
            "workspace.archive",
            transition(&row["revision"]),
        )
        .await;
    let list = client
        .success(None, "workbench.list", json!({"archived_only":true}))
        .await;
    let item = &list["workspaces"][0];
    assert_eq!(&item["id"], scope);
    assert_eq!(item["revision"], archived["workspace"]["revision"]);
    assert!(item["usage"]["bytes"].as_u64().unwrap() > 0);
    assert!(client.call(None, "workbench.delete", delete.clone()).await["error"].is_object());
    delete["expected_revision"] = item["revision"].clone();
    delete["confirm"] = json!(false);
    assert!(client.call(None, "workbench.delete", delete.clone()).await["error"].is_object());
    delete["confirm"] = json!(true);
    // A stale settings page must not stop a worker restored by another client.
    let mut peer = Client::connect(&service).await;
    let restored = peer
        .success(
            Some(scope),
            "workspace.restore",
            transition(&item["revision"]),
        )
        .await;
    assert!(client.call(None, "workbench.delete", delete.clone()).await["error"].is_object());
    assert_eq!(
        peer.success(Some(scope), "workspace.get", json!({})).await["workspace"]["lifecycle"],
        "active"
    );
    let archived = peer
        .success(
            Some(scope),
            "workspace.archive",
            transition(&restored["workspace"]["revision"]),
        )
        .await;
    assert!(client.call(None, "workbench.delete", delete.clone()).await["error"].is_object());
    delete["expected_revision"] = archived["workspace"]["revision"].clone();
    let result = client.success(None, "workbench.delete", delete).await;
    assert_eq!(result["cleaned"], true);
    assert!(
        !fixture
            .state
            .join("workers")
            .join(scope.as_str().unwrap())
            .exists()
    );
    assert_eq!(
        fs::read_to_string(fixture.a.join("marker.txt")).unwrap(),
        "native-a-file"
    );
    assert_eq!(
        client.success(None, "workbench.list", json!({})).await["workspaces"],
        json!([])
    );
    assert_ne!(
        &client.success(None, "workbench.add", add).await["workspace"]["id"],
        scope
    );
    service.close().await;
}

#[tokio::test]
async fn oversized_workbench_response_keeps_the_connection_usable() {
    let fixture = Fixture::new("http://127.0.0.1:9");
    let service = fixture.start().await;
    let mut client = Client::connect(&service).await;
    let scope = client
        .success(None, "workbench.add", json!({"directory":fixture.a}))
        .await["workspace"]["id"]
        .clone();
    let session = create_session(&mut client, &scope, Uuid::new_v4()).await;
    let prompt = "a".repeat(96 * 1024);
    client
        .success(
            Some(&scope),
            "session.prompt.set",
            json!({"session_id":session,"operation_id":Uuid::new_v4(),"prompt":prompt}),
        )
        .await;
    let params = json!({"session_id":session});
    let mut reads: Vec<_> = (0..12)
        .map(|id| wire::request(id, "session.metadata", params.clone()))
        .collect();
    let worker_overflow = client
        .envelope(
            "workbench.request",
            json!({"workspace_id":scope,"request":reads}),
        )
        .await;
    assert_eq!(worker_overflow["result"]["error"]["code"], -32041);

    // The host resolves a mixed batch one item at a time. Every response
    // fits the worker transport; only the aggregate on the final socket is too big.
    reads.push(wire::request(12, "harness.settings.get", json!({})));
    let socket_overflow = client
        .envelope(
            "workbench.request",
            json!({"workspace_id":scope,"request":reads}),
        )
        .await;
    assert_eq!(socket_overflow["error"]["code"], -32041);
    let readback = client
        .success(Some(&scope), "session.metadata", params)
        .await;
    assert_eq!(readback["system_prompt"].as_str(), Some(prompt.as_str()));
    service.close().await;
}

#[tokio::test]
async fn oversized_worker_notification_becomes_a_session_hint() {
    oversized_preview(true).await;
}

#[tokio::test]
async fn oversized_socket_notification_becomes_a_session_hint() {
    oversized_preview(false).await;
}

async fn oversized_preview(overflow_in_worker: bool) {
    let id = Uuid::nil(); // All IDs in the preview serialize to the same length.
    let empty = wire::notification(
        "workbench.event",
        json!(wire::CoreEvent {
            client_ref: id,
            event: wire::notification(
                "model.preview",
                json!({
                    "session_id":id,"run_id":id,"step_id":id,"attempt_id":id,
                    "preview":{"type":"preview","message":{
                        "role":"assistant","content":"",
                        "tool_calls":[{"id":"call-1","type":"function","function":{"name":"unknown_noop","arguments":""}}]
                    }}
                })
            ),
        }),
    );
    // Live text/reasoning previews are bounded at 256 KiB; exercise the exact
    // worker/socket MAX_FRAME_BYTES overflow fallback via a large streaming tool_calls
    // payload. At the exact worker limit, replacing client_ref with workspace_id
    // makes only the outer frame two bytes too long.
    let args = "a"
        .repeat(wire::MAX_FRAME_BYTES - empty.to_string().len() + usize::from(overflow_in_worker));
    let (headers, reply) = chat_reply(
        json!({
            "role":"assistant",
            "content":"",
            "tool_calls":[{"index":0,"id":"call-1","type":"function","function":{"name":"unknown_noop","arguments":args}}]
        }),
        "tool_calls",
    );
    let (preview, finish) = reply.split_at(reply.find("\n\n").unwrap() + 2);
    let (preview, finish) = (preview.to_owned(), finish.to_owned());
    let release = Arc::new(Notify::new());
    let finish_gate = release.clone();
    let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let model = Router::new().route(
        "/chat/completions",
        post(move || {
            let (preview, finish, finish_gate, call_count) = (
                preview.clone(),
                finish.clone(),
                finish_gate.clone(),
                call_count.clone(),
            );
            async move {
                if call_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                    let (h, ok) = chat_reply(json!({"role":"assistant","content":"ok"}), "stop");
                    return (h, axum::body::Body::from(ok));
                }
                let body = futures_util::stream::iter([Ok::<_, std::convert::Infallible>(preview)])
                    .chain(futures_util::stream::once(async move {
                        finish_gate.notified().await;
                        Ok(finish)
                    }));
                (headers, axum::body::Body::from_stream(body))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let fixture = Fixture::new(&format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(listener, model).await.unwrap() });
    let service = fixture.start().await;
    let mut client = Client::connect(&service).await;
    let scope = client
        .success(None, "workbench.add", json!({"directory":fixture.a}))
        .await["workspace"]["id"]
        .clone();
    let session = create_session(&mut client, &scope, Uuid::new_v4()).await;
    let mut observer = Client::connect(&service).await;
    observer.subscribe(&scope).await;
    client.success(Some(&scope), "session.submit", json!({
        "session_id":session,"operation_id":Uuid::new_v4(),"text":"Send a long plain-text reply"
    })).await;

    // No final model response can trigger reconciliation until the preview's
    // own hint has reached the subscriber.
    timeout(Duration::from_secs(8), async {
        loop {
            let line = observer
                .output
                .next()
                .await
                .expect("preview must not close the subscription")
                .unwrap();
            let frame: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(frame["method"], "workbench.event");
            assert_eq!(frame["params"]["workspace_id"], scope);
            let event = &frame["params"]["event"];
            if event["method"] == "session.state" && event["params"]["session_id"] == session {
                assert_eq!(event["params"], json!({"session_id":session}));
                break;
            }
            assert_ne!(event["method"], "model.preview");
        }
    })
    .await
    .expect("oversized preview must invalidate the session on the existing connection");
    release.notify_one();
    timeout(DEADLINE, async {
        loop {
            let frame = observer.next().await;
            assert_eq!(frame["params"]["workspace_id"], scope);
            let event = &frame["params"]["event"];
            if event["params"]["event"]["type"] == "model.response" {
                assert_eq!(event["method"], "session.event");
                assert_eq!(event["params"]["session_id"], session);
                break;
            }
        }
    })
    .await
    .expect("the same subscription must receive the committed response event");
    let state = observer
        .success(
            Some(&scope),
            "session.state",
            json!({"session_id":session,"window":true}),
        )
        .await;
    assert_eq!(state["session"]["id"], session);
    assert_eq!(state["window"]["rounds"], 1);
    service.close().await;
    server.abort();
}

#[tokio::test]
async fn unsafe_socket_paths_are_not_removed_and_stale_owned_socket_is_reclaimed() {
    let fixture = Fixture::new("http://127.0.0.1:9");
    fs::create_dir(&fixture.state).unwrap();
    let path = fixture.state.join("workspaces.sock");
    let target = fixture.base.join("sentinel");
    fs::write(&target, "preserve me").unwrap();
    let refuse = || async {
        let (ready, signal) = oneshot::channel();
        assert!(
            workspaces::run(fixture.options(), CancellationToken::new(), ready)
                .await
                .is_err()
        );
        assert!(signal.await.is_err());
    };
    mode(&fixture.state, 0o755);
    refuse().await;
    assert!(!path.exists());
    mode(&fixture.state, 0o700);
    symlink(&target, &path).unwrap();
    refuse().await;
    assert_eq!(fs::read_link(&path).unwrap(), target);
    fs::remove_file(&path).unwrap();
    fs::write(&path, "also preserve me").unwrap();
    refuse().await;
    assert_eq!(fs::read_to_string(&path).unwrap(), "also preserve me");
    fs::remove_file(&path).unwrap();
    let old = UnixListener::bind(&path).unwrap();
    refuse().await;
    assert!(path.exists(), "foreign healthy listener is not unlinked");
    drop(old);
    let native = fixture.start().await;
    refuse().await;
    native.close().await;
    assert_eq!(fs::read_to_string(&target).unwrap(), "preserve me");
}

#[tokio::test]
async fn old_registry_uuid_alias_and_pending_records_survive_migration() {
    let fixture = Fixture::new("http://127.0.0.1:9");
    fs::create_dir(&fixture.state).unwrap();
    mode(&fixture.state, 0o700);
    let a = Uuid::new_v4();
    let old_core_id = Uuid::new_v4();
    let b = Uuid::new_v4();
    let record = |id: Uuid, root: &Path, core_id: Option<Uuid>| {
        let meta = metadata(root);
        json!({"id": id, "path":root, "identity":{"device":meta.dev(),"inode":meta.ino()}, "core_id":core_id,"lifecycle":null})
    };
    let registry = fixture.state.join("registry.json");
    fs::write(&registry, json!({"version":1,"records":[record(a,&fixture.a,Some(old_core_id)),record(b,&fixture.b,None)]}).to_string()).unwrap();
    mode(&registry, 0o600);
    let native = fixture.start().await;
    let mut peer = Client::connect(&native).await;
    let mut ids = peer.success(None, "workbench.list", json!({})).await["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    let mut expected = vec![a.to_string(), b.to_string()];
    ids.sort_unstable();
    expected.sort_unstable();
    assert_eq!(ids, expected);
    for id in [a, b] {
        assert_eq!(
            peer.success(None, "workbench.open", json!({"workspace_id":id}))
                .await["workspace"]["id"],
            json!(id)
        );
    }
    assert_eq!(
        peer.success(Some(&json!(a)), "workspace.get", json!({}))
            .await["workspace"]["workspace_id"],
        json!(old_core_id)
    );
    let b_real = peer
        .success(Some(&json!(b)), "workspace.get", json!({}))
        .await["workspace"]["workspace_id"]
        .clone();
    assert!(Uuid::parse_str(b_real.as_str().unwrap()).is_ok());
    native.close().await;
    let native = fixture.start().await;
    let mut peer = Client::connect(&native).await;
    peer.success(None, "workbench.open", json!({"workspace_id":b}))
        .await;
    assert_eq!(
        peer.success(Some(&json!(b)), "workspace.get", json!({}))
            .await["workspace"]["workspace_id"],
        b_real
    );
    native.close().await;
}

#[tokio::test]
async fn standalone_data_directory_is_rejected_without_writes() {
    for name in ["storage.sqlite3", "instance.lock"] {
        let fixture = Fixture::new("http://127.0.0.1:9");
        fs::create_dir(&fixture.state).unwrap();
        mode(&fixture.state, 0o700);
        let legacy = fixture.state.join(name);
        fs::write(&legacy, "legacy sentinel").unwrap();
        let (ready, signal) = oneshot::channel();
        let error = workspaces::run(fixture.options(), CancellationToken::new(), ready)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("standalone Core store"),
            "{error}"
        );
        assert!(signal.await.is_err());
        assert_eq!(fs::read_to_string(&legacy).unwrap(), "legacy sentinel");
        assert_eq!(fs::read_dir(&fixture.state).unwrap().count(), 1);
    }
}

#[tokio::test]
async fn implicit_default_uses_original_store_without_a_config_and_can_add_a_sibling() {
    let fixture = Fixture::new("http://127.0.0.1:9");
    let id = Uuid::new_v4();
    let store = fixture.a.join(".progressive-agent");
    drop(Storage::open_fixed_workspace(&store, &fixture.a, id).unwrap());
    let catalog = Config::load_with_env(Some(&fixture.config), |_| None)
        .unwrap()
        .effective_catalog()
        .unwrap();
    // Only the default provider overlay contains this synthetic loopback model;
    // neither worker receives the TOML used to construct the fixture.
    ProviderSettings::new(store.clone(), Default::default())
        .save(&catalog)
        .unwrap();
    let nested = fixture.a.join("nested");
    fs::create_dir(&nested).unwrap();
    let secret = fixture.allowed.join("private");
    fs::create_dir(&secret).unwrap();
    let protected = fixture.a.join("private-config");
    fs::create_dir(&protected).unwrap();
    fs::write(protected.join("key"), "synthetic sentinel").unwrap();
    let options = || Options {
        config: None,
        data: store.join("workspaces"),
        provider_data: Some(store.clone()),
        default_workspace: Some(DefaultWorkspace {
            root: fixture.a.clone(),
            data: store.clone(),
            id,
        }),
        protected_paths: vec![secret.clone(), protected.clone()],
        ..fixture.options()
    };
    let native = Fixture::start_options(options()).await;
    let mut client = Client::connect(&native).await;
    let first = client.success(None, "workbench.list", json!({})).await;
    assert_eq!(first["workspaces"].as_array().unwrap().len(), 1);
    let row = &first["workspaces"][0];
    assert_eq!(row["id"], json!(id));
    assert_eq!(row["path"], json!(fixture.a));
    assert_eq!(row["default"], true);
    assert_eq!(
        client
            .success(None, "workbench.add", json!({"directory":fixture.a}))
            .await["workspace"]["id"],
        json!(id)
    );
    let dirs = client
        .success(None, "workbench.browse", json!({"directory":fixture.a}))
        .await;
    assert!(
        !dirs["directories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["path"] == json!(store) || d["path"] == json!(protected))
    );
    for dir in [&nested, &secret, &fixture.allowed] {
        assert!(
            client
                .call(None, "workbench.add", json!({"directory":dir}))
                .await
                .get("error")
                .is_some()
        );
    }
    let key = json!(id);
    assert_eq!(
        client.success(Some(&key), "workspace.get", json!({})).await["workspace"]["workspace_id"],
        key
    );
    let session = client
        .success(
            Some(&key),
            "session.create",
            json!({"operation_id":Uuid::new_v4(), "title":"default storage"}),
        )
        .await["id"]
        .clone();
    let sibling = client
        .success(None, "workbench.add", json!({"directory":fixture.b}))
        .await["workspace"]["id"]
        .clone();
    assert_ne!(sibling, key);
    for scope in [&key, &sibling] {
        let result = client
            .success(Some(scope), "provider.settings.get", json!({}))
            .await;
        assert_eq!(result["source"], "settings");
        assert_eq!(
            result["catalog"]["providers"]["local"]["models"]["test"]["wire_model"],
            "loopback"
        );
    }
    assert_eq!(
        client
            .success(Some(&sibling), "session.list", json!({}))
            .await["sessions"],
        json!([])
    );
    assert!(
        !store
            .join("workspaces/workers")
            .join(id.to_string())
            .exists()
    );
    let sibling_store = store
        .join("workspaces/workers")
        .join(sibling.as_str().unwrap());
    assert!(sibling_store.join("storage.sqlite3").is_file());
    let sibling_session = client
        .success(
            Some(&sibling),
            "session.create",
            json!({"operation_id":Uuid::new_v4(), "title":"sibling storage"}),
        )
        .await["id"]
        .clone();
    assert!(
        !sibling_store.join(SETTINGS_FILE).exists(),
        "model settings must not be copied into individual workspaces"
    );
    native.close().await;

    // Simulate a Linux reboot that renumbers the disk without moving either
    // project. Edit only the offline fixture's saved device fields.
    let old_device = metadata(&fixture.a).dev() ^ 0x10;
    let registry_path = store.join("workspaces/registry.json");
    let mut disk: Value = serde_json::from_slice(&fs::read(&registry_path).unwrap()).unwrap();
    for row in disk["records"].as_array_mut().unwrap() {
        row["identity"]["device"] = json!(old_device);
    }
    fs::write(&registry_path, disk.to_string()).unwrap();
    for folder in [&store, &sibling_store] {
        let marker = folder.join("workbench-binding.json");
        let mut binding: Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
        binding["workspace"]["device"] = json!(old_device);
        fs::write(&marker, binding.to_string()).unwrap();
    }

    let native = Fixture::start_options(options()).await;
    let mut client = Client::connect(&native).await;
    for (scope, retained) in [(&key, session), (&sibling, sibling_session)] {
        client
            .success(None, "workbench.open", json!({"workspace_id":scope}))
            .await;
        assert_eq!(
            client.success(Some(scope), "session.list", json!({})).await["sessions"][0]["id"],
            retained
        );
    }
    native.close().await;

    // Never replace the stored default UUID or retarget its path on startup.
    for change_root in [false, true] {
        let mut config = options();
        let default = config.default_workspace.as_mut().unwrap();
        if change_root {
            default.root = fixture.b.clone();
        } else {
            default.id = Uuid::new_v4();
        }
        let (ready, signal) = oneshot::channel();
        let err = workspaces::run(config, CancellationToken::new(), ready)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("default workspace directory or stored identity changed"),
            "{err}"
        );
        assert!(signal.await.is_err());
    }

    // Even at the old path and with the old store intact, a project
    // directory with a new inode is not the default.
    let moved = fixture.allowed.join("moved");
    fs::rename(&fixture.a, &moved).unwrap();
    fs::create_dir(&fixture.a).unwrap();
    fs::rename(moved.join(".progressive-agent"), &store).unwrap();
    let (ready, signal) = oneshot::channel();
    let err = workspaces::run(options(), CancellationToken::new(), ready)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("default workspace directory or stored identity changed"),
        "{err}"
    );
    assert!(signal.await.is_err());
}

#[tokio::test]
async fn host_global_settings_rpcs_work_with_zero_open_workspaces_and_persist_across_restart() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mock = Router::new().route(
        "/models",
        get(|| async {
            Json(json!({
                "object": "list",
                "data": [
                    {"id": "discovered-alpha", "object": "model"},
                    {"id": "discovered-beta", "object": "model"}
                ]
            }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let fixture = Fixture::new(&url);
    let native = fixture.start().await;
    let mut client = Client::connect(&native).await;

    // Zero workspaces registered or opened.
    assert_eq!(
        client.success(None, "workbench.list", json!({})).await["workspaces"],
        json!([])
    );

    // workbench.info advertises host methods before any workspace opens.
    let info = client.success(None, "workbench.info", json!({})).await;
    assert_eq!(info["ok"], true);
    assert_eq!(info["data_dir"], json!(fixture.state));
    let caps = info["capabilities"].as_array().unwrap();
    for expected in [
        "workbench.info",
        "workbench.settings.get",
        "workbench.settings.save",
        "workbench.provider.settings.get",
        "workbench.provider.settings.save",
        "workbench.provider.settings.reset",
        "workbench.provider.models.discover",
        "workbench.provider.quota",
        "workbench.harness.settings.get",
        "workbench.harness.settings.save",
        "workbench.harness.settings.reset",
        "workbench.tool.executors.discover",
        "workbench.ingress.settings.get",
        "workbench.ingress.settings.save",
        "workbench.ingress.settings.reset",
    ] {
        assert!(
            caps.contains(&json!(expected)),
            "missing {expected}: {info}"
        );
    }

    // Internal worker reload method must NEVER be callable by external clients.
    let internal_denied = client
        .call(
            None,
            "workbench.worker.reload_settings",
            json!({"provider": true, "harness": true}),
        )
        .await;
    assert_eq!(internal_denied["error"]["code"], -32601);

    // 1) Provider settings + discovery with zero workspaces open.
    let provider_initial = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    assert_eq!(provider_initial["source"], "config");
    assert_eq!(provider_initial["credentials_supported"], true);

    let discovered = client
        .success(
            None,
            "workbench.provider.models.discover",
            json!({"provider_id": "local"}),
        )
        .await;
    let discovered_ids: Vec<&str> = discovered["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["wire_model"].as_str())
        .collect();
    assert!(
        discovered_ids.contains(&"discovered-alpha") && discovered_ids.contains(&"discovered-beta"),
        "{discovered}"
    );

    let mut catalog = provider_initial["catalog"].clone();
    catalog["providers"]["extra"] = json!({
        "name": "Extra Loopback",
        "enabled": true,
        "profile": "open_ai",
        "base_url": url,
        "models": {
            "m1": {
                "wire_model": "extra-m1",
                "enabled": true,
                "context_window": 131072,
                "max_output_tokens": 4096
            }
        }
    });
    let provider_saved = client
        .success(
            None,
            "workbench.provider.settings.save",
            json!({
                "catalog": catalog,
                "expected_revision": provider_initial["revision"],
                "credentials": {"extra": "synthetic-zero-workspace-key"}
            }),
        )
        .await;
    assert_eq!(provider_saved["source"], "settings");
    assert_eq!(provider_saved["credential_state"]["extra"], "configured");
    assert!(fixture.state.join(SETTINGS_FILE).is_file());

    // CAS mismatch rejected cleanly.
    let conflict = client
        .call(
            None,
            "workbench.provider.settings.save",
            json!({
                "catalog": catalog,
                "expected_revision": provider_initial["revision"]
            }),
        )
        .await;
    assert_eq!(conflict["error"]["code"], wire::CONFLICT);
    assert_eq!(
        conflict["error"]["data"]["code"],
        "provider_settings_revision_mismatch"
    );

    // Reset restores config baseline, then save again to test restart persistence with managed key.
    let provider_reset = client
        .success(
            None,
            "workbench.provider.settings.reset",
            json!({"expected_revision": provider_saved["revision"]}),
        )
        .await;
    assert_eq!(provider_reset["source"], "config");
    assert!(!fixture.state.join(SETTINGS_FILE).exists());

    let provider_resaved = client
        .success(
            None,
            "workbench.provider.settings.save",
            json!({
                "catalog": catalog,
                "expected_revision": provider_reset["revision"],
                "credentials": {"extra": "synthetic-persisted-key"}
            }),
        )
        .await;
    assert_eq!(provider_resaved["credential_state"]["extra"], "configured");

    // 2) Harness settings + executor discovery with zero workspaces open.
    let harness_initial = client
        .success(None, "workbench.harness.settings.get", json!({}))
        .await;
    assert_eq!(harness_initial["source"], "config");
    assert_eq!(harness_initial["file"], "harness-settings.json");
    assert_eq!(harness_initial["revision"], 0);
    assert_eq!(
        harness_initial["read_only"]["data_dir"],
        json!(fixture.state)
    );
    assert_eq!(harness_initial["read_only"]["workspace_dir"], "");
    assert_eq!(harness_initial["read_only"]["max_clients"], 2);
    assert_eq!(harness_initial["read_only"]["ingress"]["name"], "webui");
    assert_eq!(harness_initial["restart_required"], json!([]));

    let executors = client
        .success(None, "workbench.tool.executors.discover", json!({}))
        .await;
    assert!(executors["executors"].is_array(), "{executors}");

    let mut editable = harness_initial["effective"].clone();
    editable["runtime"]["empty_reply_limit"] = json!(33);
    editable["prompts"]["global"] = json!("Zero workspace prompt");
    let harness_saved = client
        .success(
            None,
            "workbench.harness.settings.save",
            json!({
                "settings": editable,
                "expected_revision": harness_initial["revision"]
            }),
        )
        .await;
    assert_eq!(harness_saved["saved"], true);
    assert_eq!(harness_saved["source"], "settings");
    assert_eq!(harness_saved["revision"], 1);
    assert_eq!(
        harness_saved["effective"]["runtime"]["empty_reply_limit"],
        33
    );
    assert_eq!(harness_saved["restart_required"], json!([]));
    assert!(
        fixture
            .state
            .join(progressive_agent::harness_settings::SETTINGS_FILE)
            .is_file()
    );

    let mut tools_changed = editable.clone();
    tools_changed["tools"]["timeout_ms"] = json!(45_000);
    let harness_tools = client
        .success(
            None,
            "workbench.harness.settings.save",
            json!({
                "settings": tools_changed,
                "expected_revision": harness_saved["revision"]
            }),
        )
        .await;
    assert_eq!(harness_tools["revision"], 2);
    assert_eq!(harness_tools["restart_required"], json!(["tools"]));
    assert!(
        harness_tools["warnings"]
            .as_array()
            .unwrap()
            .contains(&json!("tools_restart_pending"))
    );

    let harness_reset = client
        .success(
            None,
            "workbench.harness.settings.reset",
            json!({"expected_revision": harness_tools["revision"]}),
        )
        .await;
    assert_eq!(harness_reset["source"], "config");
    assert_eq!(harness_reset["revision"], 0);
    assert_eq!(harness_reset["restart_required"], json!([]));

    // 3) Ingress settings with zero workspaces open.
    let ingress_initial = client
        .success(None, "workbench.ingress.settings.get", json!({}))
        .await;
    assert_eq!(ingress_initial["source"], "config");
    assert_eq!(ingress_initial["revision"], 0);
    assert_eq!(ingress_initial["restart_required"], true);
    assert_eq!(ingress_initial["current"]["name"], "webui");
    assert_eq!(ingress_initial["current"]["source"], "config");

    let mut next_ingress = ingress_initial["effective"].clone();
    next_ingress["startup_timeout_ms"] = json!(12_345);
    let ingress_saved = client
        .success(
            None,
            "workbench.ingress.settings.save",
            json!({
                "ingress": next_ingress,
                "expected_revision": ingress_initial["revision_token"]
            }),
        )
        .await;
    assert_eq!(ingress_saved["source"], "settings");
    assert_eq!(ingress_saved["revision"], 1);
    assert_eq!(ingress_saved["effective"]["startup_timeout_ms"], 12_345);
    assert_eq!(ingress_saved["restart_required"], true);
    assert!(
        fixture
            .state
            .join(progressive_agent::ingress_settings::SETTINGS_FILE)
            .is_file()
    );

    // Still zero workspaces opened!
    assert_eq!(
        client.success(None, "workbench.list", json!({})).await["workspaces"],
        json!([])
    );
    drop(client);
    native.close().await;

    // Restart in explicit `[workspaces]` mode: managed provider key & ingress overlay survive!
    let restarted = fixture.start().await;
    let mut client = Client::connect(&restarted).await;
    let provider_after = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    assert_eq!(provider_after["source"], "settings");
    assert_eq!(provider_after["credential_state"]["extra"], "configured");

    let ingress_after = client
        .success(None, "workbench.ingress.settings.get", json!({}))
        .await;
    assert_eq!(ingress_after["source"], "settings");
    assert_eq!(ingress_after["revision"], 1);
    assert_eq!(ingress_after["effective"]["startup_timeout_ms"], 12_345);
    assert_eq!(ingress_after["current"]["source"], "settings");

    let ingress_reset = client
        .success(
            None,
            "workbench.ingress.settings.reset",
            json!({"expected_revision": ingress_after["revision_token"]}),
        )
        .await;
    assert_eq!(ingress_reset["source"], "config");
    assert_eq!(ingress_reset["revision"], 0);
    assert!(
        !fixture
            .state
            .join(progressive_agent::ingress_settings::SETTINGS_FILE)
            .exists()
    );

    drop(client);
    restarted.close().await;
    server.abort();
}

#[derive(Default)]
struct HotReloadModel {
    requests: Mutex<Vec<Value>>,
}

async fn hot_reload_chat(
    State(model): State<Arc<HotReloadModel>>,
    Json(body): Json<Value>,
) -> ([(header::HeaderName, &'static str); 1], String) {
    model.requests.lock().unwrap().push(body);
    chat_reply(
        json!({"role": "assistant", "content": "hot-reload-ack"}),
        "stop",
    )
}

async fn run_one_turn(
    client: &mut Client,
    scope: &Value,
    session: &Value,
    round: usize,
    text: &str,
) {
    client
        .success(
            Some(scope),
            "session.submit",
            json!({"session_id": session, "operation_id": Uuid::new_v4(), "text": text}),
        )
        .await;
    timeout(DEADLINE, async {
        loop {
            let state = client
                .success(Some(scope), "session.state", json!({"session_id": session}))
                .await;
            if let Some(run) = state["runs"].as_array().unwrap().get(round - 1)
                && matches!(run["status"].as_str(), Some("completed" | "failed"))
            {
                assert_eq!(run["status"], "completed", "{state}");
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn provider_plugin_changes_refresh_running_workers_without_editing_the_catalog() {
    let fixture = Fixture::new("http://127.0.0.1:9/v1");
    let config = fs::read_to_string(&fixture.config).unwrap().replace(
        "profile = 'open_ai'",
        "profile = 'deep_seek'\nplugin = 'deepseek'\nweb_search = true",
    );
    fs::write(&fixture.config, config).unwrap();
    let native = fixture.start().await;
    let mut client = Client::connect(&native).await;
    let mut scopes = Vec::new();
    for directory in [&fixture.a, &fixture.b] {
        let scope = client
            .success(None, "workbench.add", json!({"directory":directory}))
            .await["workspace"]["id"]
            .clone();
        let initial = client
            .success(Some(&scope), "provider.catalog", json!({}))
            .await;
        assert_eq!(initial["providers"]["local"]["enabled"], true);
        scopes.push(scope);
    }
    let original = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    for (scope, method, enabled) in [
        (None, "workbench.plugin.disable", false),
        (Some(&scopes[0]), "plugin.enable", true),
    ] {
        client
            .success(scope, method, json!({"id":"deepseek"}))
            .await;
        let view = client
            .success(None, "workbench.provider.settings.get", json!({}))
            .await;
        assert_eq!(view["revision"], original["revision"]);
        assert_eq!(view["catalog"], original["catalog"]);
        let mut expected = original["adapter_capabilities"]["plugins"].clone();
        let plugins = expected.as_array_mut().unwrap();
        assert!(plugins.iter().any(|row| row["id"] == "deepseek"));
        if !enabled {
            plugins.retain(|row| row["id"] != "deepseek");
        }
        assert_eq!(view["adapter_capabilities"]["plugins"], expected);
        for workspace in &scopes {
            let catalog = client
                .success(Some(workspace), "provider.catalog", json!({}))
                .await;
            assert_eq!(catalog["providers"]["local"]["enabled"], enabled);
            assert_eq!(catalog["providers"]["local"]["web_search"], enabled);
            assert_eq!(catalog["default"].is_object(), enabled);
        }
    }
    drop(client);
    native.close().await;
}

#[tokio::test]
async fn image_upload_in_a_workspace_requires_activation_and_submits_original_bytes_once() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use sha2::{Digest as _, Sha256};

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let model = Arc::new(HotReloadModel::default());
    let router = Router::new()
        .route("/chat/completions", post(hot_reload_chat))
        .with_state(model.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, 1, 1);
    encoder.set_color(png::ColorType::Rgb);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&[5, 7, 9]).unwrap();
    writer.finish().unwrap();
    let data = STANDARD.encode(&png);
    for enabled in [false, true] {
        let f = Fixture::new(&url);
        let config = fs::read_to_string(&f.config).unwrap();
        fs::write(
            &f.config,
            format!("{config}\nvision = true\nvision_enabled = {enabled}\n"),
        )
        .unwrap();
        let native = f.start().await;
        let mut client = Client::connect(&native).await;
        let scope = client
            .success(None, "workbench.add", json!({"directory":f.a}))
            .await["workspace"]["id"]
            .clone();
        let scope = Some(&scope);
        let session = client
            .success(
                scope,
                "session.create",
                json!({"title":"image test","operation_id":Uuid::new_v4()}),
            )
            .await["id"]
            .clone();
        let state = client
            .success(scope, "session.state", json!({"session_id":session}))
            .await;
        assert_eq!(state["configuration"]["capabilities"]["vision"], true);
        assert_eq!(state["configuration"]["vision_enabled"], enabled);
        let upload = Uuid::new_v4();
        client.success(scope, "session.image_upload.begin", json!({
            "session_id":session,"upload_id":upload,"bytes":png.len(),"sha256":format!("{:x}", Sha256::digest(&png))
        })).await;
        client
            .success(
                scope,
                "session.image_upload.chunk",
                json!({
                    "session_id":session,"upload_id":upload,"offset":0,"data_base64":data
                }),
            )
            .await;
        let binding = json!({"session_id":session,"upload_id":upload});
        let ready = client
            .success(scope, "session.image_upload.finish", binding.clone())
            .await;
        assert_eq!(ready["state"], "ready");
        let input = json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"Describe the picture","images":[{"upload_id":upload}]});
        if enabled {
            let first = client.success(scope, "session.submit", input.clone()).await;
            let retry = client.success(scope, "session.submit", input).await;
            assert_eq!(first["input"]["id"], retry["input"]["id"]);
            timeout(DEADLINE, async {
                while model.requests.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let requests = model.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(
                requests[0]["messages"]
                    .to_string()
                    .contains(&format!("data:image/png;base64,{data}"))
            );
        } else {
            let rejected = client.call(scope, "session.submit", input).await;
            assert_eq!(
                rejected["error"]["data"]["code"],
                "image_upload_submit_rejected"
            );
            assert!(model.requests.lock().unwrap().is_empty());
            client
                .success(scope, "session.image_upload.cancel", binding)
                .await;
        }
        native.close().await;
    }
    server.abort();
}

#[tokio::test]
async fn global_proxy_routes_host_discovery_and_running_workspace_requests() {
    let fixture = Fixture::new("http://provider.invalid");
    let native = fixture.start().await;
    let mut client = Client::connect(&native).await;
    let mut session = None;
    let mut servers = Vec::new();
    for revision in 0..2 {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let model = Arc::new(HotReloadModel::default());
        let router = Router::new()
            .route(
                "/models",
                get(
                    move || async move { Json(json!({"data":[{"id":format!("via-{revision}")}]})) },
                ),
            )
            .route("/chat/completions", post(hot_reload_chat))
            .with_state(model.clone());
        servers.push(tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap()
        }));
        client
            .success(
                None,
                "workbench.settings.save",
                json!({
                    "expected_revision":revision, "web_read_proxy":url
                }),
            )
            .await;
        let models = client
            .success(
                None,
                "workbench.provider.models.discover",
                json!({"provider_id":"local"}),
            )
            .await;
        assert_eq!(models["models"][0]["wire_model"], format!("via-{revision}"));
        if session.is_none() {
            let workspace = client
                .success(None, "workbench.add", json!({"directory":fixture.a}))
                .await["workspace"]["id"]
                .clone();
            // A fixed title keeps automatic title generation out of the request count.
            let id = client
                .success(
                    Some(&workspace),
                    "session.create",
                    json!({"title":"proxy test","operation_id":Uuid::new_v4()}),
                )
                .await["id"]
                .clone();
            session = Some((workspace, id));
        }
        let (workspace, id) = session.as_ref().unwrap();
        run_one_turn(&mut client, workspace, id, revision + 1, "hello").await;
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].to_string().contains(&url));
    }
    native.close().await;
    for server in servers {
        server.abort();
    }
}

#[tokio::test]
async fn host_and_scoped_settings_saves_hot_reload_into_already_running_sibling_worker() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let model = Arc::new(HotReloadModel::default());
    let router = Router::new()
        .route("/chat/completions", post(hot_reload_chat))
        .with_state(model.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let fixture = Fixture::new(&url);
    let native = fixture.start().await;
    let mut client = Client::connect(&native).await;

    // Open BOTH Workspace A and Workspace B so both worker processes are already running.
    let a = client
        .success(None, "workbench.add", json!({"directory": fixture.a}))
        .await["workspace"]["id"]
        .clone();
    let b = client
        .success(None, "workbench.add", json!({"directory": fixture.b}))
        .await["workspace"]["id"]
        .clone();
    let session_b = create_session(&mut client, &b, Uuid::new_v4()).await;

    // Scoped harness.settings.get reports the active workspace_dir while using host_settings_dir.
    let harness_a = client
        .success(Some(&a), "harness.settings.get", json!({}))
        .await;
    let harness_b = client
        .success(Some(&b), "harness.settings.get", json!({}))
        .await;
    assert_eq!(harness_a["read_only"]["data_dir"], json!(fixture.state));
    assert_eq!(harness_a["read_only"]["workspace_dir"], json!(fixture.a));
    assert_eq!(harness_b["read_only"]["data_dir"], json!(fixture.state));
    assert_eq!(harness_b["read_only"]["workspace_dir"], json!(fixture.b));

    // Scoped workbench.* and ingress.settings.* stay blocked on workers.
    for blocked_method in ["workbench.worker.reload_settings", "ingress.settings.get"] {
        let denied = client.call(Some(&a), blocked_method, json!({})).await;
        assert_eq!(
            denied["error"]["code"], -32600,
            "{blocked_method}: {denied}"
        );
    }

    // 1) Save provider catalog on Host -> already-running Worker B hot-reloads immediately!
    let provider_get = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    let mut catalog = provider_get["catalog"].clone();
    catalog["providers"]["local"]["models"]["hot_v2"] = json!({
        "wire_model": "loopback-hot-v2",
        "enabled": true,
        "context_window": 131072,
        "max_output_tokens": 4096
    });
    catalog["default"] = json!({"provider_id": "local", "model_id": "hot_v2"});
    let saved_v2 = client
        .success(
            None,
            "workbench.provider.settings.save",
            json!({
                "catalog": catalog,
                "expected_revision": provider_get["revision"]
            }),
        )
        .await;

    // Query Worker B DIRECTLY (`provider.catalog` is not intercepted by Host!).
    let b_catalog = client
        .success(Some(&b), "provider.catalog", json!({}))
        .await;
    assert_eq!(
        b_catalog["default"],
        json!({"provider_id": "local", "model_id": "hot_v2"}),
        "{b_catalog}"
    );
    assert_eq!(
        b_catalog["providers"]["local"]["models"]["hot_v2"]["wire_model"], "loopback-hot-v2",
        "{b_catalog}"
    );

    // 2) Save harness settings on Host -> already-running Worker B hot-reloads runtime & prompt!
    let mut editable = harness_a["effective"].clone();
    editable["runtime"]["empty_reply_limit"] = json!(42);
    editable["prompts"]["global"] = json!("HOST_HOT_PROMPT_V1");
    let saved_harness_v1 = client
        .success(
            None,
            "workbench.harness.settings.save",
            json!({
                "settings": editable,
                "expected_revision": harness_a["revision"]
            }),
        )
        .await;
    let config_b = client
        .success(
            Some(&b),
            "session.configuration",
            json!({"session_id": session_b}),
        )
        .await;
    assert_eq!(config_b["settings"]["empty_reply_limit"], 42, "{config_b}");

    // Run a real turn in Workspace B (new session picks up hot-reloaded default model & prompt!).
    let session_b_v2 = create_session(&mut client, &b, Uuid::new_v4()).await;
    run_one_turn(&mut client, &b, &session_b_v2, 1, "check host hot reload").await;
    {
        let requests = model.requests.lock().unwrap();
        let req = requests
            .iter()
            .rev()
            .find(|r| {
                r["messages"][0]["content"]
                    .as_str()
                    .is_some_and(|s| !s.starts_with("Generate a concise conversation title"))
                    && r["messages"].as_array().is_some_and(|ms| {
                        ms.iter().any(|m| {
                            m["role"] == "user"
                                && m["content"]
                                    .as_str()
                                    .is_some_and(|c| c.contains("check host hot reload"))
                        })
                    })
            })
            .expect("main turn request recorded");
        assert_eq!(req["model"], "loopback-hot-v2", "{req}");
        let system = req["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("HOST_HOT_PROMPT_V1"), "{system}");
    }

    // 3) Save provider & harness settings via SCOPED Workspace A -> already-running Worker B hot-reloads!
    catalog["providers"]["local"]["models"]["hot_v3"] = json!({
        "wire_model": "loopback-hot-v3",
        "enabled": true,
        "context_window": 131072,
        "max_output_tokens": 4096
    });
    catalog["default"] = json!({"provider_id": "local", "model_id": "hot_v3"});
    let saved_v3 = client
        .success(
            Some(&a),
            "provider.settings.save",
            json!({
                "catalog": catalog,
                "expected_revision": saved_v2["revision"]
            }),
        )
        .await;
    let b_catalog_v3 = client
        .success(Some(&b), "provider.catalog", json!({}))
        .await;
    assert_eq!(
        b_catalog_v3["default"],
        json!({"provider_id": "local", "model_id": "hot_v3"}),
        "{b_catalog_v3}"
    );

    editable["runtime"]["empty_reply_limit"] = json!(77);
    editable["prompts"]["global"] = json!("SCOPED_A_HOT_PROMPT_V2");
    let saved_harness_v2 = client
        .success(
            Some(&a),
            "harness.settings.save",
            json!({
                "settings": editable,
                "expected_revision": saved_harness_v1["revision"]
            }),
        )
        .await;
    let config_b_v2 = client
        .success(
            Some(&b),
            "session.configuration",
            json!({"session_id": session_b}),
        )
        .await;
    assert_eq!(
        config_b_v2["settings"]["empty_reply_limit"], 77,
        "{config_b_v2}"
    );

    let session_b_v3 = create_session(&mut client, &b, Uuid::new_v4()).await;
    run_one_turn(
        &mut client,
        &b,
        &session_b_v3,
        1,
        "check scoped A hot reload",
    )
    .await;
    {
        let requests = model.requests.lock().unwrap();
        let req = requests
            .iter()
            .rev()
            .find(|r| {
                r["messages"][0]["content"]
                    .as_str()
                    .is_some_and(|s| !s.starts_with("Generate a concise conversation title"))
                    && r["messages"].as_array().is_some_and(|ms| {
                        ms.iter().any(|m| {
                            m["role"] == "user"
                                && m["content"]
                                    .as_str()
                                    .is_some_and(|c| c.contains("check scoped A hot reload"))
                        })
                    })
            })
            .expect("scoped main turn request recorded");
        assert_eq!(req["model"], "loopback-hot-v3", "{req}");
        let system = req["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("SCOPED_A_HOT_PROMPT_V2"), "{system}");
    }

    // No settings files were ever written into per-worker directories!
    for id in [&a, &b] {
        let worker_dir = fixture.state.join("workers").join(id.as_str().unwrap());
        assert!(!worker_dir.join(SETTINGS_FILE).exists());
        assert!(
            !worker_dir
                .join(progressive_agent::harness_settings::SETTINGS_FILE)
                .exists()
        );
    }

    // 4) Reset on Host hot-reloads baseline back into already-running Worker B!
    client
        .success(
            None,
            "workbench.provider.settings.reset",
            json!({"expected_revision": saved_v3["revision"]}),
        )
        .await;
    let b_catalog_reset = client
        .success(Some(&b), "provider.catalog", json!({}))
        .await;
    assert_eq!(
        b_catalog_reset["default"],
        json!({"provider_id": "local", "model_id": "test"}),
        "{b_catalog_reset}"
    );

    client
        .success(
            None,
            "workbench.harness.settings.reset",
            json!({"expected_revision": saved_harness_v2["revision"]}),
        )
        .await;
    let config_b_reset = client
        .success(
            Some(&b),
            "session.configuration",
            json!({"session_id": session_b}),
        )
        .await;
    assert_eq!(
        config_b_reset["settings"]["empty_reply_limit"], 5,
        "{config_b_reset}"
    );

    drop(client);
    native.close().await;
    server.abort();
}

#[tokio::test]
async fn explicit_shared_root_rejects_non_managed_state_credentials_while_allowing_managed_keys_across_restart()
 {
    let fixture = Fixture::new("http://127.0.0.1:9");
    let native = fixture.start().await;
    let mut client = Client::connect(&native).await;

    // Seed sibling host-state files inside `<state>` (shared root in explicit `[workspaces]` mode).
    let ingress_token = fixture.state.join("ingress-token");
    let ingress_settings = fixture.state.join("ingress-settings.json");
    let custom_key = fixture.state.join("custom.key");
    for path in [&ingress_token, &ingress_settings, &custom_key] {
        fs::write(path, "synthetic-host-secret\n").unwrap();
        mode(path, 0o600);
    }
    let managed_dir = fixture
        .state
        .join(progressive_agent::provider_settings::MANAGED_KEY_DIR);
    fs::create_dir_all(&managed_dir).unwrap();
    mode(&managed_dir, 0o700);
    let escaped_symlink = managed_dir.join("escape.key");
    symlink(&ingress_token, &escaped_symlink).unwrap();

    let initial = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    let base_revision = initial["revision"].clone();

    // Every path inside `<state>` that is not strictly inside `<state>/provider-keys/`
    // (including `<state>/provider-keys` itself and symlinks escaping it) MUST be rejected.
    for forbidden in [
        ingress_token.clone(),
        ingress_settings.clone(),
        custom_key.clone(),
        managed_dir.clone(),
        escaped_symlink.clone(),
        fixture.state.clone(),
        fixture.state.join("workers/nonexistent.key"),
    ] {
        let mut catalog = initial["catalog"].clone();
        catalog["providers"]["local"]["api_key_file"] = json!(forbidden);
        let denied = client
            .call(
                None,
                "workbench.provider.settings.save",
                json!({
                    "catalog": catalog,
                    "expected_revision": base_revision
                }),
            )
            .await;
        assert_eq!(
            denied["error"]["code"],
            -32602,
            "expected INVALID_PARAMS for {}: {denied}",
            forbidden.display()
        );
        assert_eq!(
            denied["error"]["data"]["code"],
            "credential_reference_overlaps_workbench_state",
            "expected overlap code for {}: {denied}",
            forbidden.display()
        );
    }
    fs::remove_file(&escaped_symlink).unwrap();

    // Direct managed credentials under `<state>/provider-keys/*` are still allowed.
    let mut catalog = initial["catalog"].clone();
    catalog["providers"]["extra"] = json!({
        "name": "Extra Managed",
        "enabled": true,
        "profile": "open_ai",
        "base_url": "http://127.0.0.1:9",
        "models": {
            "m1": {
                "wire_model": "extra-m1",
                "enabled": true,
                "context_window": 131072,
                "max_output_tokens": 4096
            }
        }
    });
    let saved = client
        .success(
            None,
            "workbench.provider.settings.save",
            json!({
                "catalog": catalog,
                "expected_revision": base_revision,
                "credentials": {"extra": "synthetic-shared-root-key"}
            }),
        )
        .await;
    assert_eq!(saved["credential_state"]["extra"], "configured");
    let after_save = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    let managed_key = PathBuf::from(
        after_save["catalog"]["providers"]["extra"]["api_key_file"]
            .as_str()
            .unwrap(),
    );
    assert!(
        managed_key != managed_dir && managed_key.starts_with(&managed_dir),
        "managed key must be strictly inside provider-keys: {}",
        managed_key.display()
    );

    drop(client);
    native.close().await;

    // Mirror startup exemption: `<state>/provider-keys/*` succeeds on restart, while
    // `<state>/provider-keys`, `<state>/ingress-token`, and `<state>/custom.key` fail startup.
    for rejected_startup_path in [&managed_dir, &ingress_token, &custom_key] {
        let mut bad_options = fixture.options();
        bad_options
            .provider_credential_paths
            .push(rejected_startup_path.clone());
        let (tx, _rx) = oneshot::channel();
        let err = workspaces::run(bad_options, CancellationToken::new(), tx)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("overlaps protected paths"),
            "expected startup overlap rejection for {}: {err}",
            rejected_startup_path.display()
        );
    }

    let mut restart_options = fixture.options();
    restart_options.provider_credential_paths.push(managed_key);
    let restarted = Fixture::start_options(restart_options).await;
    let mut client = Client::connect(&restarted).await;
    let loaded = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    assert_eq!(loaded["source"], "settings");
    assert_eq!(loaded["credential_state"]["extra"], "configured");

    drop(client);
    restarted.close().await;
}

#[tokio::test]
async fn scoped_host_intercepted_rejects_malformed_result_and_error_envelopes_without_reaching_worker()
 {
    let fixture = Fixture::new("http://127.0.0.1:9");
    let native = fixture.start().await;
    let mut client = Client::connect(&native).await;

    let a = client
        .success(None, "workbench.add", json!({"directory": fixture.a}))
        .await["workspace"]["id"]
        .clone();
    let initial = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    let mut modified = initial["catalog"].clone();
    modified["providers"]["local"]["models"]["bypass"] = json!({
        "wire_model": "bypass-wire",
        "enabled": true,
        "context_window": 131072,
        "max_output_tokens": 4096
    });
    modified["default"] = json!({"provider_id": "local", "model_id": "bypass"});

    for (extra_key, method, params) in [
        (
            "result",
            "provider.settings.save",
            json!({"catalog": modified, "expected_revision": initial["revision"]}),
        ),
        (
            "error",
            "provider.settings.save",
            json!({"catalog": modified, "expected_revision": initial["revision"]}),
        ),
        ("result", "harness.settings.get", json!({})),
    ] {
        let mut forged = wire::request("forged-1", method, params);
        forged
            .as_object_mut()
            .unwrap()
            .insert(extra_key.to_owned(), Value::Null);
        let frame = client
            .envelope(
                "workbench.request",
                json!({"workspace_id": a, "request": forged}),
            )
            .await;
        assert!(frame.get("error").is_none(), "{frame}");
        assert_eq!(
            frame["result"]["error"]["code"], -32600,
            "malformed {method} with {extra_key} must be rejected by Host: {frame}"
        );
    }

    // Confirm neither the worker nor the host applied the forged catalog save.
    let worker_catalog = client
        .success(Some(&a), "provider.catalog", json!({}))
        .await;
    assert_eq!(
        worker_catalog["default"],
        json!({"provider_id": "local", "model_id": "test"}),
        "{worker_catalog}"
    );
    let host_after = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    assert_eq!(host_after["revision"], initial["revision"]);
    assert_eq!(host_after["source"], "config");

    drop(client);
    native.close().await;
}

#[tokio::test]
async fn scoped_mixed_batch_rejects_nested_arrays() {
    let fixture = Fixture::new("http://127.0.0.1:9");
    let native = fixture.start().await;
    let mut client = Client::connect(&native).await;

    let a = client
        .success(None, "workbench.add", json!({"directory": fixture.a}))
        .await["workspace"]["id"]
        .clone();
    let initial = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    let mut modified = initial["catalog"].clone();
    modified["providers"]["local"]["models"]["nested_bypass"] = json!({
        "wire_model": "nested-bypass-wire",
        "enabled": true,
        "context_window": 131072,
        "max_output_tokens": 4096
    });
    modified["default"] = json!({"provider_id": "local", "model_id": "nested_bypass"});

    // 1) Nested array + primitive inside a mixed scoped batch must NEVER reach the worker.
    let nested_batch = json!([
        wire::request("ok-1", "provider.settings.get", json!({})),
        [
            wire::request(
                "nested-save",
                "provider.settings.save",
                json!({"catalog": modified})
            ),
            wire::request("nested-ingress", "ingress.settings.get", json!({}))
        ],
        42
    ]);
    let frame = client
        .envelope(
            "workbench.request",
            json!({"workspace_id": a, "request": nested_batch}),
        )
        .await;
    assert!(frame.get("error").is_none(), "{frame}");
    let replies = frame["result"].as_array().expect("batch reply array");
    assert_eq!(replies.len(), 3, "{frame}");
    assert_eq!(replies[0]["id"], "ok-1");
    assert!(replies[0].get("result").is_some(), "{replies:?}");
    for idx in [1, 2] {
        assert_eq!(replies[idx]["id"], Value::Null, "{replies:?}");
        assert_eq!(replies[idx]["error"]["code"], -32600, "{replies:?}");
        assert_eq!(
            replies[idx]["error"]["message"], "request must be an object",
            "{replies:?}"
        );
    }

    // Confirm nested provider.settings.save never reached Worker A or Host.
    let worker_catalog = client
        .success(Some(&a), "provider.catalog", json!({}))
        .await;
    assert_eq!(
        worker_catalog["default"],
        json!({"provider_id": "local", "model_id": "test"}),
        "{worker_catalog}"
    );
    let host_after = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    assert_eq!(host_after["revision"], initial["revision"]);

    drop(client);
    native.close().await;
}

#[tokio::test]
async fn failed_worker_reload_disconnects_fail_closed_and_skips_managed_key_pruning() {
    let fixture = Fixture::new("http://127.0.0.1:9");
    let native = fixture.start().await;
    let mut client = Client::connect(&native).await;

    let a = client
        .success(None, "workbench.add", json!({"directory": fixture.a}))
        .await["workspace"]["id"]
        .clone();
    let b = client
        .success(None, "workbench.add", json!({"directory": fixture.b}))
        .await["workspace"]["id"]
        .clone();

    // Save initial managed key K1.
    let initial = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    let mut catalog = initial["catalog"].clone();
    catalog["providers"]["extra"] = json!({
        "name": "Extra Managed",
        "enabled": true,
        "profile": "open_ai",
        "base_url": "http://127.0.0.1:9",
        "models": {
            "m1": {
                "wire_model": "extra-v1",
                "enabled": true,
                "context_window": 131072,
                "max_output_tokens": 4096
            }
        }
    });
    let saved_k1 = client
        .success(
            None,
            "workbench.provider.settings.save",
            json!({
                "catalog": catalog,
                "expected_revision": initial["revision"],
                "credentials": {"extra": "synthetic-key-v1"}
            }),
        )
        .await;
    assert_eq!(saved_k1["warnings"], json!([]), "{saved_k1}");
    let after_k1 = client
        .success(None, "workbench.provider.settings.get", json!({}))
        .await;
    let k1_path = PathBuf::from(
        after_k1["catalog"]["providers"]["extra"]["api_key_file"]
            .as_str()
            .unwrap(),
    );
    assert!(k1_path.is_file(), "K1 should exist: {}", k1_path.display());

    // Cause Worker B's `workbench.worker.reload_settings` -> `binding.recheck()` to fail
    // deterministically by temporarily loosening Worker B's private directory permissions.
    let worker_b_dir = fixture.state.join("workers").join(b.as_str().unwrap());
    mode(&worker_b_dir, 0o755);

    // Rotate to K2 on Host: Worker A reloads, Worker B fails reload -> disconnected fail-closed,
    // K1 is NOT pruned yet, and receipt["warnings"] includes "provider_key_cleanup_pending".
    catalog["providers"]["extra"]["models"]["m1"]["wire_model"] = json!("extra-v2");
    let saved_k2 = client
        .success(
            None,
            "workbench.provider.settings.save",
            json!({
                "catalog": catalog,
                "expected_revision": saved_k1["revision"],
                "credentials": {"extra": "synthetic-key-v2"}
            }),
        )
        .await;
    assert!(
        saved_k2["warnings"]
            .as_array()
            .unwrap()
            .contains(&json!("provider_key_cleanup_pending")),
        "expected cleanup pending warning on partial reload: {saved_k2}"
    );
    assert!(
        k1_path.is_file(),
        "K1 must remain on disk when a live worker failed reload"
    );

    // Worker B MUST be disconnected fail-closed rather than serving stale config.
    let stale_b = client.call(Some(&b), "provider.catalog", json!({})).await;
    assert_eq!(
        stale_b["error"]["code"],
        wire::NOT_READY,
        "Worker B must be disconnected fail-closed: {stale_b}"
    );
    // Worker A remains healthy and already has the rotated v2 catalog.
    let a_catalog = client
        .success(Some(&a), "provider.catalog", json!({}))
        .await;
    assert_eq!(
        a_catalog["providers"]["extra"]["models"]["m1"]["wire_model"],
        "extra-v2"
    );

    // Restore Worker B directory permissions and cold-reopen Worker B from latest disk config.
    mode(&worker_b_dir, 0o700);
    client
        .success(None, "workbench.open", json!({"workspace_id": b}))
        .await;
    let b_catalog = client
        .success(Some(&b), "provider.catalog", json!({}))
        .await;
    assert_eq!(
        b_catalog["providers"]["extra"]["models"]["m1"]["wire_model"],
        "extra-v2"
    );

    // Next save reloads ALL live workers cleanly -> warnings empty and stale K1 is pruned!
    catalog["providers"]["extra"]["models"]["m1"]["wire_model"] = json!("extra-v3");
    let saved_k3 = client
        .success(
            None,
            "workbench.provider.settings.save",
            json!({
                "catalog": catalog,
                "expected_revision": saved_k2["revision"],
                "credentials": {"extra": "synthetic-key-v3"}
            }),
        )
        .await;
    assert_eq!(saved_k3["warnings"], json!([]), "{saved_k3}");
    assert!(
        !k1_path.exists(),
        "stale K1 should be pruned once all live workers reload cleanly"
    );

    drop(client);
    native.close().await;
}

#[tokio::test]
async fn host_provider_models_discover_cancels_promptly_on_client_disconnect() {
    struct DropNotify(Option<oneshot::Sender<()>>);
    impl Drop for DropNotify {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    let entered = Arc::new(Notify::new());
    let (dropped_tx, dropped_rx) = oneshot::channel::<()>();
    let dropped_tx = Arc::new(Mutex::new(Some(dropped_tx)));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let entered_handler = entered.clone();
    let dropped_handler = dropped_tx.clone();
    let mock = Router::new().route(
        "/models",
        get(move || {
            let entered = entered_handler.clone();
            let dropped_tx = dropped_handler.clone();
            async move {
                let _guard = DropNotify(dropped_tx.lock().unwrap().take());
                entered.notify_one();
                std::future::pending::<()>().await;
                Json(json!({"object": "list", "data": []}))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

    let fixture = Fixture::new(&url);
    let native = fixture.start().await;
    let mut client = Client::connect(&native).await;

    // Issue discovery request without waiting for response.
    let frame = wire::request(
        1,
        "workbench.request",
        json!({
            "request": wire::request(
                "disc-1",
                "workbench.provider.models.discover",
                json!({"provider_id": "local"})
            )
        }),
    );
    client.input.send(frame.to_string()).await.unwrap();
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("mock /models handler should receive request");

    // Closing the client connection must cancel discovery immediately (not wait 155s).
    drop(client);
    timeout(Duration::from_secs(5), dropped_rx)
        .await
        .expect("discovery request should cancel promptly on client disconnect")
        .unwrap();

    native.close().await;
    server.abort();
}
