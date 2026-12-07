//! The supervisor/worker protocol with real Core processes, never real credentials.
#![cfg(target_os = "linux")]

use axum::{Json, Router, extract::State, http::header, routing::post};
use futures_util::{SinkExt, StreamExt};
use progressive_agent::{
    config::Config, provider_settings::ProviderSettings, storage::Storage, wire,
    workbench_worker::Binding, workspace_settings::WorkspaceSettings,
};
#[path = "support/live_tool.rs"]
mod live_tool;
use live_tool::tool_arguments;
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};
use tokio_util::codec::{FramedRead, FramedWrite, LinesCodec};
use uuid::Uuid;

const DEADLINE: Duration = Duration::from_secs(15);

struct Fixture {
    _tmp: tempfile::TempDir,
    state: PathBuf,
    legacy_data: PathBuf,
    legacy_root: PathBuf,
    cfg: PathBuf,
    data_a: PathBuf,
    data_b: PathBuf,
    root_a: PathBuf,
    root_b: PathBuf,
}

fn private(path: &Path) {
    fs::create_dir(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

impl Fixture {
    fn new(url: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let state = base.join("host-private");
        private(&state);
        private(&state.join("workers"));
        let data_a = state.join("workers/a");
        let data_b = state.join("workers/b");
        private(&data_a);
        private(&data_b);
        let root_a = base.join("project-a");
        let root_b = base.join("project-b");
        let legacy_data = base.join("legacy-data-that-must-not-be-created");
        let legacy_root = base.join("wrong-project");
        for (root, tag) in [
            (&root_a, "worker-a-marker"),
            (&root_b, "worker-b-marker"),
            (&legacy_root, "must-not-read"),
        ] {
            fs::create_dir(root).unwrap();
            fs::write(root.join("marker.txt"), tag).unwrap();
        }
        let cfg = base.join("base.toml");
        fs::write(
            &cfg,
            format!(
                r#"data_dir = '{}'
workspace_dir = '{}'
max_clients = 2
[ingress]
command = '/must-not-execute-ingress'
[provider]
profile = 'open_ai'
base_url = '{}'
model = 'loopback'
api_key_env = 'PA_WORKER_TEST_KEY'
"#,
                legacy_data.display(),
                legacy_root.display(),
                url
            ),
        )
        .unwrap();
        // A valid standalone directory overlay would choose B if it were used.
        WorkspaceSettings::new(data_a.clone(), root_a.clone())
            .save(root_b.to_str().unwrap(), None)
            .unwrap();
        Self {
            _tmp: tmp,
            state,
            legacy_data,
            legacy_root,
            cfg,
            data_a,
            data_b,
            root_a,
            root_b,
        }
    }

    fn command(&self, data: &Path, root: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_progressive-agent"));
        cmd.current_dir(&self.state)
            .env_clear()
            .env("PA_DATA_DIR", &self.legacy_data)
            .env("PA_WORKSPACE_DIR", &self.legacy_root)
            .env("PA_INGRESS_CONFIG_JSON", "intentionally-not-json")
            .env("PA_WORKER_TEST_KEY", "fake-synthetic-key")
            .args(["--config"])
            .arg(&self.cfg)
            .args(["--workbench-worker"])
            .arg(data)
            .args(["--worker-workspace"])
            .arg(root)
            .args(["--worker-protect"])
            .arg(&self.state)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }
}

#[tokio::test]
async fn managed_startup_rejects_unprotected_reference_in_its_effective_overlay() {
    let f = Fixture::new("http://127.0.0.1:9");
    let base = Config::load_with_env(Some(&f.cfg), |_| None)
        .unwrap()
        .effective_catalog()
        .unwrap();
    // Establish a legitimate private store before staging an invalid overlay.
    Worker::start(&f, &f.data_a, &f.root_a).await.close().await;
    let owner = ProviderSettings::new(f.data_a.clone(), base.clone());
    for (root, expected) in [
        (&f.root_a, "workspace overlaps a configured credential"),
        (
            &f.root_b,
            "external credential files must be reserved at workbench startup",
        ),
    ] {
        let mut candidate = base.clone();
        let path = root.join("pending-inert-fixture");
        candidate
            .providers
            .values_mut()
            .next()
            .unwrap()
            .api_key_file = path.to_str().unwrap().into();
        owner.save_revision(&candidate).unwrap();
        let output = timeout(DEADLINE, f.command(&f.data_a, &f.root_a).output())
            .await
            .unwrap()
            .unwrap();
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{diagnostic}");
        assert!(diagnostic.contains(expected), "{diagnostic}");
        assert!(output.stdout.is_empty());
        assert!(!path.exists());
    }
}

struct Worker {
    child: Child,
    input: Option<FramedWrite<ChildStdin, LinesCodec>>,
    output: FramedRead<ChildStdout, LinesCodec>,
    next: u64,
    events: Vec<Value>,
    ready: Value,
}
impl Worker {
    async fn start(f: &Fixture, data: &Path, path: &Path) -> Self {
        Self::start_command(f.command(data, path), path).await
    }

    async fn start_command(mut command: Command, path: &Path) -> Self {
        let mut child = command.spawn().unwrap();
        let input = Some(FramedWrite::new(
            child.stdin.take().unwrap(),
            LinesCodec::new(),
        ));
        let output = FramedRead::new(
            child.stdout.take().unwrap(),
            LinesCodec::new_with_max_length(wire::MAX_FRAME_BYTES),
        );
        let mut worker = Self {
            child,
            input,
            output,
            next: 0,
            events: Vec::new(),
            ready: Value::Null,
        };
        let first = worker.frame().await;
        assert_eq!(first["jsonrpc"], "2.0");
        assert_eq!(first["method"], "workbench.ready");
        assert!(first.get("id").is_none());
        let binding = fs::metadata(path).unwrap();
        let ready = first["params"].clone();
        assert_eq!(ready["workspace_path"], json!(path));
        assert_eq!(ready["device"], binding.dev());
        assert_eq!(ready["inode"], binding.ino());
        assert_eq!(ready["max_clients"], 2);
        Uuid::parse_str(ready["workspace_id"].as_str().unwrap()).unwrap();
        worker.ready = ready;
        worker
    }
    async fn frame(&mut self) -> Value {
        match timeout(DEADLINE, self.output.next())
            .await
            .expect("worker frame deadline")
        {
            Some(line) => {
                serde_json::from_str(&line.unwrap()).expect("stdout must contain only frames")
            }
            None => {
                self.input.take();
                let mut text = String::new();
                use tokio::io::AsyncReadExt;
                let _ = self
                    .child
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut text)
                    .await;
                panic!("worker unexpectedly closed: {text}");
            }
        }
    }
    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        timeout(
            DEADLINE,
            self.input
                .as_mut()
                .unwrap()
                .send(wire::request(id, method, params).to_string()),
        )
        .await
        .unwrap()
        .unwrap();
        loop {
            let frame = self.frame().await;
            if frame["id"] == id {
                return frame;
            }
            assert_eq!(frame["method"], "workbench.event");
            self.events.push(frame);
        }
    }
    async fn open(&mut self) -> Value {
        let result = self.call("workbench.client.open", json!({})).await;
        let reference = result["result"]["client_ref"].clone();
        Uuid::parse_str(reference.as_str().unwrap()).unwrap();
        reference
    }
    async fn forward(&mut self, client: &Value, method: &str, params: Value) -> Value {
        self.call(
            "workbench.forward",
            json!({
                "client_ref":client,
                "request":wire::request("business",method,params),
                "team_enabled_by_default":false,
            }),
        )
        .await
    }
    async fn result(&mut self, client: &Value, method: &str, params: Value) -> Value {
        let reply = self.forward(client, method, params).await;
        assert_eq!(reply["result"]["id"], "business", "{reply}");
        reply["result"]
            .get("result")
            .unwrap_or_else(|| panic!("{reply}"))
            .clone()
    }
    async fn close(mut self) {
        self.input.take();
        assert!(
            timeout(DEADLINE, self.child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
}

#[tokio::test]
async fn managed_hot_catalog_cannot_reference_a_sibling_workers_project() {
    let f = Fixture::new("http://127.0.0.1:9");
    let mut a = Worker::start(&f, &f.data_a, &f.root_a).await;
    let mut b = Worker::start(&f, &f.data_b, &f.root_b).await;
    let ca = a.open().await;
    let cb = b.open().await;
    let prior_a = a.result(&ca, "provider.settings.get", json!({})).await;
    let prior_b = b.result(&cb, "provider.settings.get", json!({})).await;
    let path = f.root_b.join("ordinary-fixture");
    fs::write(&path, "ordinary fixture").unwrap();
    let mut catalog = prior_a["catalog"].clone();
    catalog["providers"]
        .as_object_mut()
        .unwrap()
        .values_mut()
        .next()
        .unwrap()["api_key_file"] = json!(path);
    let reply = a
        .forward(
            &ca,
            "provider.settings.save",
            json!({
                "catalog": catalog, "expected_revision": prior_a["revision"],
            }),
        )
        .await;
    assert_eq!(
        reply["result"]["error"]["data"]["code"], "credential_reference_requires_workbench_startup",
        "{reply}"
    );
    assert!(!f.data_a.join("provider-catalog.json").exists());
    assert_eq!(
        a.result(&ca, "provider.settings.get", json!({})).await,
        prior_a
    );
    assert_eq!(
        b.result(&cb, "provider.settings.get", json!({})).await,
        prior_b
    );
    a.close().await;
    b.close().await;
}

async fn mock_chat(
    State(requests): State<Arc<Mutex<Vec<Value>>>>,
    Json(body): Json<Value>,
) -> ([(header::HeaderName, &'static str); 1], String) {
    let id = {
        let mut requests = requests.lock().unwrap();
        requests.push(body.clone());
        requests.len()
    };
    let already_has_tool = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["role"] == "tool");
    let delta = if already_has_tool {
        json!({"role":"assistant","content":"synthetic loopback done"})
    } else {
        json!({"role":"assistant","tool_calls":[{"index":0,"id":format!("read-{id}"),"type":"function",
        "function":{"name":"file_read","arguments":tool_arguments("file_read", json!({"path":"marker.txt"}))}}]})
    };
    let finish = if already_has_tool {
        "stop"
    } else {
        "tool_calls"
    };
    let chunk = json!({"id":"worker-loopback","object":"chat.completion.chunk","model":"loopback","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
    let end = json!({"id":"worker-loopback","object":"chat.completion.chunk","model":"loopback","choices":[{"index":0,"delta":{},"finish_reason":finish}],"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6}});
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
    )
}

#[tokio::test]
async fn two_real_workers_route_isolated_sessions_files_and_events() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let mock = Router::new()
        .route("/chat/completions", post(mock_chat))
        .with_state(Arc::clone(&requests));
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let f = Fixture::new(&url);
    let mut a = Worker::start(&f, &f.data_a, &f.root_a).await;
    let mut b = Worker::start(&f, &f.data_b, &f.root_b).await;
    assert_ne!(a.ready["workspace_id"], b.ready["workspace_id"]);
    let ca = a.open().await;
    let ca_closed = a.open().await;
    assert_eq!(
        a.call("workbench.client.close", json!({"client_ref":ca_closed}))
            .await["result"],
        json!({})
    );
    let rejected = a.forward(&ca_closed, "system.info", json!({})).await;
    assert_eq!(rejected["error"]["code"], wire::CLIENT_CLOSED);
    let info = a.result(&ca, "system.info", json!({})).await;
    for disabled in [
        "workspace.settings.get",
        "workspace.settings.save",
        "ingress.settings.get",
        "plugin.restart",
    ] {
        assert!(
            !info["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(disabled))
        );
    }
    let changed = a
        .forward(
            &ca,
            "workspace.settings.save",
            json!({"workspace_dir":f.root_b}),
        )
        .await;
    assert!(changed["result"]["error"].is_object());
    let cb = b.open().await;
    assert_eq!(
        a.result(&ca, "workspace.get", json!({})).await["workspace"]["workspace_dir"],
        json!(f.root_a)
    );
    assert_eq!(
        b.result(&cb, "workspace.get", json!({})).await["workspace"]["workspace_dir"],
        json!(f.root_b)
    );
    let sid = a
        .result(
            &ca,
            "session.create",
            json!({"operation_id":Uuid::new_v4(),"title":"A synthetic"}),
        )
        .await["id"]
        .clone();
    assert_eq!(
        b.result(&cb, "session.list", json!({})).await["sessions"],
        json!([])
    );
    let foreign = b
        .forward(&cb, "session.state", json!({"session_id":sid}))
        .await;
    assert!(foreign["result"]["error"].is_object(), "{foreign}");
    let wrong_client = b.forward(&ca, "session.list", json!({})).await;
    assert_eq!(wrong_client["error"]["code"], wire::CLIENT_CLOSED);
    a.result(
        &ca,
        "session.submit",
        json!({"session_id":sid,"operation_id":Uuid::new_v4(),"text":"Synthetic read"}),
    )
    .await;
    timeout(DEADLINE, async {
        loop {
            let state = a
                .result(&ca, "session.state", json!({"session_id":sid}))
                .await;
            if let Some(run) = state["runs"].as_array().unwrap().last()
                && matches!(run["status"].as_str(), Some("completed" | "failed"))
            {
                assert_eq!(run["status"], "completed", "{state}");
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        a.events
            .iter()
            .any(|e| e["params"]["event"]["method"] == "session.event")
    );
    assert!(a.events.iter().all(|e| e["params"]["client_ref"] == ca));
    assert!(
        b.events
            .iter()
            .all(|e| e["params"]["event"]["params"]["session_id"] != sid)
    );
    let bodies = requests.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[1].to_string().contains("worker-a-marker"));
    assert!(!bodies[1].to_string().contains("worker-b-marker"));
    assert!(!f.legacy_data.exists());
    let a_uuid = a.ready["workspace_id"].clone();
    a.close().await;
    b.close().await;
    expect_no_ready(f.command(&f.data_a, &f.root_b)).await;
    let mut a = Worker::start(&f, &f.data_a, &f.root_a).await;
    assert_eq!(a.ready["workspace_id"], a_uuid);
    let ca = a.open().await;
    assert_eq!(
        a.result(&ca, "session.list", json!({})).await["sessions"][0]["id"],
        sid
    );
    a.close().await;
    server.abort();
}

async fn expect_no_ready(mut command: Command) {
    let output = timeout(DEADLINE, command.output()).await.unwrap().unwrap();
    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "worker published readiness on invalid binding"
    );
}

#[tokio::test]
async fn invalid_worker_bindings_never_publish_ready() {
    let f = Fixture::new("http://127.0.0.1:9");
    let aliased = f.root_a.with_extension("alias");
    symlink(&f.root_a, &aliased).unwrap();
    for (data, root) in [
        (&f.data_a, &aliased),
        (&f.data_a, &f.state),
        (&f.data_b, &f.data_b),
        (&f.data_a, &f.root_a.join("missing")),
    ] {
        expect_no_ready(f.command(data, root)).await;
    }
    fs::set_permissions(&f.data_b, fs::Permissions::from_mode(0o755)).unwrap();
    expect_no_ready(f.command(&f.data_b, &f.root_b)).await;
}

#[tokio::test]
async fn worker_cannot_adopt_standalone_data_or_replaced_directory() {
    let f = Fixture::new("http://127.0.0.1:9");
    let standalone = f.state.join("standalone-data");
    private(&standalone);
    let storage = progressive_agent::storage::Storage::open(&standalone, &f.root_a).unwrap();
    drop(storage);
    expect_no_ready(f.command(&standalone, &f.root_a)).await;
    assert!(!standalone.join("workbench-binding.json").exists());
    let worker = Worker::start(&f, &f.data_a, &f.root_a).await;
    worker.close().await;
    fs::rename(&f.root_a, f.root_a.with_extension("moved")).unwrap();
    fs::create_dir(&f.root_a).unwrap();
    expect_no_ready(f.command(&f.data_a, &f.root_a)).await;
}

fn default_command(
    data: &Path,
    root: &Path,
    registry: &Path,
    config: Option<&Path>,
    id: Uuid,
) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_progressive-agent"));
    command
        .current_dir(root)
        .env_clear()
        .env("PA_MAX_CLIENTS", "2")
        .arg("--workbench-worker")
        .arg(data)
        .arg("--worker-workspace")
        .arg(root)
        .arg("--worker-protect")
        .arg(registry)
        .arg("--worker-default-store")
        .args(["--worker-workspace-id", &id.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(config) = config {
        command.arg("--config").arg(config);
    }
    command
}

#[tokio::test]
async fn default_worker_keeps_legacy_store_sessions_and_rejects_wrong_id_before_pinning() {
    let f = Fixture::new("http://127.0.0.1:9");
    let data = f.root_a.join("old-store");
    private(&data);
    let config = data.join("base.toml");
    fs::write(&config, "max_clients = 2\n").unwrap();
    let mut storage = Storage::open(&data, &f.root_a).unwrap();
    let legacy = storage
        .create_session(Uuid::new_v4(), "existing standalone session")
        .unwrap();
    let old_id = legacy.workspace_id;
    drop(storage);
    let registry = data.join("workspaces");
    private(&registry);
    let marker = data.join("workbench-binding.json");
    expect_no_ready(default_command(
        &data,
        &f.root_a,
        &registry,
        Some(&config),
        Uuid::new_v4(),
    ))
    .await;
    assert!(
        !marker.exists(),
        "a rejected legacy adoption must not publish a binding"
    );
    for config in [Some(config.as_path()), None] {
        let mut worker = Worker::start_command(
            default_command(&data, &f.root_a, &registry, config, old_id),
            &f.root_a,
        )
        .await;
        assert_eq!(worker.ready["workspace_id"], json!(old_id));
        let client = worker.open().await;
        let sessions = worker.result(&client, "session.list", json!({})).await;
        assert_eq!(sessions["sessions"][0]["id"], json!(legacy.id));
        worker.close().await;
    }
    assert!(marker.is_file());
}

#[tokio::test]
async fn fresh_default_worker_without_config_pins_root_and_accepts_its_assigned_uuid() {
    let f = Fixture::new("http://127.0.0.1:9");
    let data = f.state.join("default-store");
    private(&data);
    let registry = data.join("workspaces");
    private(&registry);
    let id = Uuid::new_v4();
    let worker = Worker::start_command(
        default_command(&data, &f.root_a, &registry, None, id),
        &f.root_a,
    )
    .await;
    assert_eq!(worker.ready["workspace_id"], json!(id));
    worker.close().await;
    fs::rename(&f.root_a, f.root_a.with_extension("original")).unwrap();
    fs::create_dir(&f.root_a).unwrap();
    expect_no_ready(default_command(&data, &f.root_a, &registry, None, id)).await;
}

#[test]
fn only_default_worker_can_protect_its_own_in_tree_private_registry() {
    let f = Fixture::new("http://127.0.0.1:9");
    let data = f.root_a.join("private-store");
    private(&data);
    let registry = data.join("workspaces");
    private(&registry);
    let valid = std::slice::from_ref(&registry);
    assert!(Binding::new(&f.root_a, &data, valid, None, true).is_ok());
    assert!(Binding::new(&f.root_a, &data, valid, None, false).is_err());
    assert!(Binding::new(&f.root_a, &data, &[], None, true).is_err());
    assert!(Binding::new(&f.root_a, &data, std::slice::from_ref(&f.state), None, true).is_err());
    assert!(Binding::new(&data, &data, valid, None, true).is_err());
    let inner = data.join("nested-root");
    private(&inner);
    assert!(Binding::new(&inner, &data, valid, None, true).is_err());
    let alias = data.join("alias");
    symlink(&registry, &alias).unwrap();
    assert!(Binding::new(&f.root_a, &data, &[alias], None, true).is_err());
    fs::set_permissions(&registry, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(Binding::new(&f.root_a, &data, valid, None, true).is_err());
    // A config-less Core can still open a non-default worker under the same
    // strict disjoint-root rules as a TOML-backed normal worker.
    assert!(
        Binding::new(
            &f.root_a,
            &f.data_a,
            std::slice::from_ref(&f.state),
            None,
            false
        )
        .is_ok()
    );
}

#[tokio::test]
async fn default_worker_starts_with_managed_provider_reference_under_its_store() {
    let f = Fixture::new("http://127.0.0.1:9");
    let data = f.root_a.join(".progressive-agent");
    private(&data);
    let registry = data.join("workspaces");
    private(&registry);
    let key_dir = data.join("provider-keys");
    private(&key_dir);
    let key = key_dir.join("fixture-managed.key");
    let config = f.root_a.join("local.toml");
    fs::write(&config, "max_clients = 2\n").unwrap();
    let mut catalog = Config::load_with_env(Some(&f.cfg), |_| None)
        .unwrap()
        .effective_catalog()
        .unwrap();
    let provider = catalog.providers.values_mut().next().unwrap();
    provider.api_key_env.clear();
    provider.api_key_file = key.display().to_string();
    ProviderSettings::new(&data, catalog.clone())
        .save(&catalog)
        .unwrap();
    // No key bytes are needed to start; registration and validation must not
    // attempt to open or create the key, which is provisioned separately.
    let id = Uuid::new_v4();
    let mut cmd = default_command(&data, &f.root_a, &registry, Some(&config), id);
    cmd.arg("--worker-provider-data").arg(&data);
    let mut worker = Worker::start_command(cmd, &f.root_a).await;
    let client = worker.open().await;
    assert_eq!(
        worker
            .result(&client, "provider.settings.get", json!({}))
            .await["source"],
        "settings"
    );
    assert!(!key.exists());
    worker.close().await;
}

#[test]
fn only_the_default_workers_own_private_data_grants_a_credential_path_exception() {
    let f = Fixture::new("http://127.0.0.1:9");
    let data = f.root_a.join(".progressive-agent");
    private(&data);
    let registry = data.join("workspaces");
    private(&registry);
    let keys = data.join("provider-keys");
    private(&keys);
    let key = keys.join("managed.key");
    fs::File::create(&key).unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let default = || {
        Binding::new(
            &f.root_a,
            &data,
            std::slice::from_ref(&registry),
            None,
            true,
        )
        .unwrap()
    };
    let bound = default().with_provider_data(Some(&data)).unwrap();
    assert_eq!(bound.provider_data(), Some(data.as_path()));
    assert!(bound.private_paths().any(|path| path == data));
    assert!(bound.check_credential(&key).is_ok());
    assert!(
        bound
            .check_credential(&keys.join("pending/new.key"))
            .is_ok()
    );
    assert!(bound.check_credential(&data).is_err());
    assert!(bound.check_credential(&f.root_a).is_err());
    assert!(
        bound
            .check_credential(&f.root_a.join("unprotected.key"))
            .is_err()
    );
    assert!(
        bound
            .check_credential(&keys.join("../../escaped.key"))
            .is_err()
    );
    // Reach both paths from the worker's cwd without changing process-global cwd.
    let mut relative_base = PathBuf::new();
    for _ in std::env::current_dir()
        .unwrap()
        .strip_prefix("/")
        .unwrap()
        .components()
    {
        relative_base.push("..");
    }
    let relative = |absolute: &Path| relative_base.join(absolute.strip_prefix("/").unwrap());
    assert!(
        bound
            .check_credential(&relative(&f.root_b.join("marker.txt")))
            .is_ok()
    );
    assert!(
        bound
            .check_credential(&relative(&f.root_a.join("marker.txt")))
            .is_err()
    );
    assert!(bound.check_credential(&relative(&key)).is_ok());
    let escape = keys.join("alias");
    symlink(&f.root_b, &escape).unwrap();
    assert!(bound.check_credential(&escape.join("marker.txt")).is_err());
    assert!(bound.check_credential(&escape.join("missing.key")).is_err());
    let dangling = keys.join("dangling");
    symlink(f.root_a.join("pending-outside-data"), &dangling).unwrap();
    assert!(bound.check_credential(&dangling.join("key")).is_err());
    assert!(default().with_provider_data(Some(&f.state)).is_err());

    let normal = |root: &Path| {
        Binding::new(root, &f.data_a, std::slice::from_ref(&f.state), None, false).unwrap()
    };
    assert!(normal(&f.root_a).check_credential(&key).is_err());
    assert!(normal(&f.root_a).with_provider_data(Some(&data)).is_err());
    assert!(
        normal(&f.root_b)
            .with_provider_data(Some(&f.root_a))
            .is_err()
    );
    let sibling = normal(&f.root_b).with_provider_data(Some(&data)).unwrap();
    assert_eq!(sibling.provider_data(), Some(data.as_path()));
    assert!(sibling.private_paths().any(|path| path == data));
    assert!(sibling.check_credential(&key).is_ok());
    fs::rename(&data, data.with_extension("moved")).unwrap();
    private(&data);
    assert!(sibling.recheck().is_err());
}

#[tokio::test]
async fn worker_harness_data_and_reload_control_update_live_runtime() {
    use progressive_agent::harness_settings::{
        EditableSettings, HarnessSettings, HarnessSettingsFile, SETTINGS_VERSION,
    };

    let f = Fixture::new("http://127.0.0.1:9");
    let shared = f.state.clone();
    let cfg = Config::load_with_env(Some(&f.cfg), |_| None).unwrap();
    let base_catalog = cfg.effective_catalog().unwrap();
    let base_editable = EditableSettings {
        runtime: cfg.runtime.clone(),
        prompts: cfg.prompts.clone(),
        tools: cfg.tools.clone(),
    };
    let provider_owner = ProviderSettings::new(&shared, base_catalog.clone());
    let harness_owner = HarnessSettings::new(&shared, base_editable.clone());

    let mut cmd = f.command(&f.data_a, &f.root_a);
    cmd.arg("--worker-provider-data")
        .arg(&shared)
        .arg("--worker-harness-data")
        .arg(&shared);
    let mut worker = Worker::start_command(cmd, &f.root_a).await;
    let client = worker.open().await;

    // Worker still does NOT advertise ingress.settings.get / plugin.restart.
    let info = worker.result(&client, "system.info", json!({})).await;
    for disabled in ["ingress.settings.get", "plugin.restart"] {
        assert!(
            !info["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(disabled))
        );
    }

    let sid = worker
        .result(
            &client,
            "session.create",
            json!({"operation_id": Uuid::new_v4(), "title": "Reload test"}),
        )
        .await["id"]
        .clone();

    // Publish updated provider catalog (with a new managed key) & harness overlay on disk.
    let mut next_catalog = base_catalog.clone();
    let provider_id = next_catalog.providers.keys().next().unwrap().clone();
    let key_path = provider_owner.new_managed_key_path(&provider_id);
    provider_owner
        .write_managed_key(&provider_id, &key_path, "synthetic-reloaded-key")
        .unwrap();
    let p = next_catalog.providers.get_mut(&provider_id).unwrap();
    p.api_key_env.clear();
    p.api_key_file = key_path.to_str().unwrap().to_owned();
    let mut cloned_model = p.models.values().next().unwrap().clone();
    cloned_model.wire_model = "reloaded-wire-model".to_owned();
    p.models.insert("reloaded".to_owned(), cloned_model);
    next_catalog.default = Some(progressive_agent::journal::ModelSelection {
        provider_id: provider_id.clone(),
        model_id: "reloaded".to_owned(),
    });
    provider_owner.save_revision(&next_catalog).unwrap();

    let mut next_editable = base_editable.clone();
    next_editable.runtime.max_steps = 55;
    next_editable.prompts.global = Some("RELOADED_WORKER_PROMPT".to_owned());
    harness_owner
        .save(&HarnessSettingsFile {
            version: SETTINGS_VERSION,
            revision: 1,
            runtime: next_editable.runtime,
            prompts: next_editable.prompts,
            tools: next_editable.tools,
        })
        .unwrap();

    // Trigger internal private control reload on the already-running worker.
    let reloaded = worker
        .call(
            "workbench.worker.reload_settings",
            json!({"provider": true, "harness": true}),
        )
        .await;
    assert_eq!(reloaded["result"], json!({}), "{reloaded}");

    let catalog_info = worker.result(&client, "provider.catalog", json!({})).await;
    assert_eq!(
        catalog_info["default"],
        json!({"provider_id": provider_id, "model_id": "reloaded"}),
        "{catalog_info}"
    );
    let session_cfg = worker
        .result(&client, "session.configuration", json!({"session_id": sid}))
        .await;
    assert_eq!(session_cfg["settings"]["max_steps"], 55, "{session_cfg}");

    // Reset files on disk and reload back to baseline.
    provider_owner.reset().unwrap();
    harness_owner.reset().unwrap();
    let reset_reload = worker
        .call(
            "workbench.worker.reload_settings",
            json!({"provider": true, "harness": true}),
        )
        .await;
    assert_eq!(reset_reload["result"], json!({}), "{reset_reload}");
    let session_cfg_reset = worker
        .result(&client, "session.configuration", json!({"session_id": sid}))
        .await;
    assert_eq!(
        session_cfg_reset["settings"]["max_steps"], 0,
        "{session_cfg_reset}"
    );
    worker.close().await;
}

#[tokio::test]
async fn worker_eof_preserves_confirmed_claim_but_drops_blocked_batch() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let f = Fixture::new(&format!("http://{}", listener.local_addr().unwrap()));
    let (sent, mut requests) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let mock = Router::new().route(
        "/chat/completions",
        post(move |Json(request): Json<Value>| {
            sent.send(request).unwrap();
            // No response headers until the real worker has been stopped.
            std::future::pending::<axum::http::StatusCode>()
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let mut worker = Worker::start(&f, &f.data_a, &f.root_a).await;
    let workspace = worker.ready["workspace_id"].as_str().unwrap().to_owned();
    let client = worker.open().await;
    let session = worker
        .result(
            &client,
            "session.create",
            json!({"operation_id":Uuid::new_v4(),"title":"worker EOF"}),
        )
        .await["id"]
        .clone();
    let mut members = Vec::new();
    for name in ["confirmed owner", "invoked member", "idle claimant"] {
        members.push(
            worker
                .result(
                    &client,
                    "team.member.create",
                    json!({"session_id":session,"name":name}),
                )
                .await["id"]
                .clone(),
        );
    }
    let [confirmed_owner, invoked, idle]: [Value; 3] = members.try_into().unwrap();
    let first = worker
        .result(
            &client,
            "team.task.save",
            json!({"session_id":session,"subject":"already confirmed"}),
        )
        .await;
    let confirmed = worker
        .result(
            &client,
            "team.task.claim_next",
            json!({"session_id":session,"member_id":confirmed_owner}),
        )
        .await;
    assert_eq!(confirmed["id"], first["id"]);
    assert_eq!(confirmed["owner_member_id"], confirmed_owner);
    assert_eq!(confirmed["status"], "in_progress");
    let pending = worker
        .result(
            &client,
            "team.task.save",
            json!({"session_id":session,"subject":"next unclaimed task"}),
        )
        .await;
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["assignment_mode"], "manual");
    assert_eq!(pending["owner_member_id"], Value::Null);

    let prompt = "hold the worker batch at its first request";
    let request = {
        let call = worker.call(
            "workbench.forward",
            json!({"client_ref":client,"team_enabled_by_default":false,"request":[
                wire::request(1, "team.member.invoke", json!({
                    "session_id":session,"member_id":invoked,"input":prompt
                })),
                wire::request(2, "team.task.claim_next", json!({
                    "session_id":session,"member_id":idle
                })),
            ]}),
        );
        tokio::pin!(call);
        tokio::select! {
            reply = &mut call => panic!("the blocked batch returned before EOF: {reply}"),
            arrived = timeout(DEADLINE, requests.recv()) => arrived.unwrap().unwrap(),
        }
    };
    assert_eq!(
        request["messages"].as_array().unwrap().last().unwrap()["content"],
        prompt
    );

    let session_id = session.as_str().unwrap();
    let preflight = |backup: Option<&Path>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_progressive-agent"));
        command
            .env_clear()
            .current_dir(&f.state)
            .kill_on_drop(true)
            .arg("--session-retention")
            .arg(&f.data_a)
            .arg("--session-id")
            .arg(session_id);
        if let Some(backup) = backup {
            command.arg("--full-backup").arg(backup);
        }
        command
    };
    let live = timeout(DEADLINE, preflight(None).output())
        .await
        .unwrap()
        .unwrap();
    assert!(!live.status.success() && live.stdout.is_empty(), "{live:?}");
    assert!(
        String::from_utf8_lossy(&live.stderr).contains("instance lock is held"),
        "{live:?}"
    );

    let open = |data: &Path| {
        rusqlite::Connection::open_with_flags(
            data.join("storage.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap()
    };
    let db = open(&f.data_a);
    let team = confirmed["team_id"].as_str().unwrap();
    let task = |db: &rusqlite::Connection, id: &Value| {
        db.query_row(
            "SELECT t.status,t.assignment_mode,t.owner_member_id,t.revision,t.updated_at,
                    c.team_id,c.member_id,c.claimed_at,
                    (SELECT count(*) FROM team_task_dispatches WHERE task_id=t.id),
                    (SELECT count(*) FROM team_member_runs WHERE task_id=t.id),
                    (SELECT count(*) FROM team_completions WHERE task_id=t.id)
             FROM team_tasks t JOIN teams g ON g.id=t.team_id
             JOIN sessions s ON s.id=g.root_session_id
             LEFT JOIN team_task_claims c ON c.task_id=t.id
             WHERE t.id=?1 AND t.team_id=?2 AND s.id=?3 AND s.workspace_id=?4",
            rusqlite::params![id.as_str().unwrap(), team, session.as_str().unwrap(), workspace],
            |r| Ok(json!({
                "status": r.get::<_, String>(0)?, "assignment_mode": r.get::<_, String>(1)?,
                "owner_member_id": r.get::<_, Option<String>>(2)?, "revision": r.get::<_, u64>(3)?,
                "updated_at": r.get::<_, String>(4)?, "marker_team": r.get::<_, Option<String>>(5)?,
                "marker_owner": r.get::<_, Option<String>>(6)?, "claimed_at": r.get::<_, Option<String>>(7)?,
                "history": [r.get::<_, i64>(8)?, r.get::<_, i64>(9)?, r.get::<_, i64>(10)?],
            })),
        )
        .unwrap()
    };
    let confirmed_before = task(&db, &confirmed["id"]);
    let pending_before = task(&db, &pending["id"]);
    for (before, receipt) in [(&confirmed_before, &confirmed), (&pending_before, &pending)] {
        for key in [
            "status",
            "owner_member_id",
            "assignment_mode",
            "revision",
            "updated_at",
        ] {
            assert_eq!(before[key], receipt[key]);
        }
        assert_eq!(before["history"], json!([0, 0, 0]));
    }
    assert_eq!(confirmed_before["marker_team"], json!(team));
    assert_eq!(confirmed_before["marker_owner"], confirmed_owner);
    assert!(confirmed_before["claimed_at"].is_string());
    assert!(pending_before["marker_owner"].is_null());

    let run = |db: &rusqlite::Connection| -> (String, String, Option<String>, Option<String>, i64) {
        db.query_row(
            "SELECT r.id,r.status,r.task_id,r.output,
                    (SELECT count(*) FROM team_completions WHERE run_id=r.id)
             FROM team_member_runs r JOIN teams t ON t.id=r.team_id
             JOIN sessions s ON s.id=t.root_session_id
             WHERE r.team_id=?1 AND r.member_id=?2 AND r.input=?3 AND s.id=?4 AND s.workspace_id=?5",
            rusqlite::params![team, invoked.as_str().unwrap(), prompt, session_id, workspace],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap()
    };
    let started = run(&db);
    assert_eq!(
        (&*started.1, &started.2, &started.3, started.4),
        ("running", &None, &None, 0)
    );
    drop(db);

    // Same graceful boundary as the supervisor: close the owned input pipe,
    // keep reading output, and require a clean exit without a batch reply.
    drop(worker.input.take());
    let status = timeout(DEADLINE, async {
        while let Some(line) = worker.output.next().await {
            let frame: Value = serde_json::from_str(&line.unwrap()).unwrap();
            assert_eq!(
                frame["method"], "workbench.event",
                "unexpected reply: {frame}"
            );
        }
        worker.child.wait().await.unwrap()
    })
    .await
    .expect("worker should exit after EOF without the model reply");
    assert!(status.success(), "{status}");

    // The stopped source now allows inspection; proving what the backup holds
    // must not change or settle any of the old work.
    let session_log = f
        .data_a
        .join("sessions")
        .join(session_id)
        .join("events.jsonl");
    let persisted = || {
        (
            fs::read(f.data_a.join("storage.sqlite3")).unwrap(),
            fs::read(&session_log).unwrap(),
        )
    };
    let before = persisted();
    let backup = f.state.join("pending-run-backup");
    let restored = f.state.join("pending-run-restored");
    offline_backup::copy_stopped_data(&f.data_a, &backup, &restored);
    let checked = timeout(DEADLINE, preflight(Some(&backup)).output())
        .await
        .unwrap()
        .unwrap();
    assert!(checked.status.success(), "{checked:?}");
    let report: Value = serde_json::from_slice(&checked.stdout).unwrap();
    assert_eq!(report["action"], "inspect");
    assert_eq!(report["workspace_id"], json!(workspace));
    assert_eq!(report["session_id"], session);
    assert_eq!(report["backup"]["full_database_backup"], true);
    // The CLI verifies data equivalence. Its source inventory fingerprint
    // also binds filesystem identity and is not the backup's database digest.
    assert_eq!(report["backup"]["current_data_verified"], true);
    assert_eq!(report["business_state"]["active_members"], 1);
    for key in ["active_runs", "active_jobs", "active_dispatches"] {
        assert_eq!(report["business_state"][key], 0, "{report}");
    }
    assert!(
        report["blockers"]
            .as_array()
            .unwrap()
            .contains(&json!("persisted_execution_requires_recovery")),
        "{report}"
    );
    assert_eq!(report["checks_passed"], false);
    assert_eq!(report["source_mutated"], false);
    assert_eq!(report["deletion_authority"], false);
    assert_eq!(persisted(), before);

    // Neither the archive nor the restored copy enters normal startup.
    for store in [&f.data_a, &restored] {
        let db = open(store);
        assert_eq!(task(&db, &confirmed["id"]), confirmed_before);
        assert_eq!(task(&db, &pending["id"]), pending_before);
        assert_eq!(run(&db), started);
    }
    assert!(
        requests.try_recv().is_err(),
        "unexpected second model request"
    );
    server.abort();
}

#[path = "support/offline_backup.rs"]
mod offline_backup;

#[tokio::test]
async fn worker_cold_copy_keeps_completed_member_notice_pending_until_resume() {
    const MEMBER_OUTPUT: &str = "synthetic worker member result";
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let f = Fixture::new(&format!("http://{}", listener.local_addr().unwrap()));
    let (release_member, gate) = tokio::sync::oneshot::channel::<()>();
    let gate = Arc::new(Mutex::new(Some(gate)));
    let (sent, mut requests) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let mock = Router::new().route(
        "/chat/completions",
        post(
            move |headers: axum::http::HeaderMap, Json(request): Json<Value>| {
                assert_eq!(headers[header::AUTHORIZATION], "Bearer fake-synthetic-key");
                let first = gate.lock().unwrap().take();
                sent.send(request).unwrap();
                async move {
                    let text = if let Some(first) = first {
                        first.await.unwrap();
                        MEMBER_OUTPUT
                    } else {
                        "synthetic leader noticed the result"
                    };
                    let end = json!({"id":"worker-notice","model":"loopback","choices":[{"index":0,
                    "delta":{"role":"assistant","content":text},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}});
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        format!("data: {end}\n\ndata: [DONE]\n\n"),
                    )
                }
            },
        ),
    );
    let server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let mut source = Worker::start(&f, &f.data_a, &f.root_a).await;
    let workspace = source.ready["workspace_id"].clone();
    let client = source.open().await;
    let session = source
        .result(
            &client,
            "session.create",
            json!({
                "operation_id":Uuid::new_v4(),"title":"worker completion notice fixture",
            }),
        )
        .await["id"]
        .clone();
    source
        .result(
            &client,
            "team.mode.set",
            json!({"session_id":session,"enabled":true}),
        )
        .await;
    let member = source
        .result(
            &client,
            "team.member.create",
            json!({
                "session_id":session,"name":"fixture member",
            }),
        )
        .await;
    let leader = source
        .result(&client, "team.member.list", json!({"session_id":session}))
        .await
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["role"] == "leader")
        .unwrap()["id"]
        .clone();
    let prompt = "settle this no-task member delivery";
    let trigger = Uuid::new_v4();
    let accepted = source
        .result(
            &client,
            "team.message.send",
            json!({
                "session_id":session,"sender_member_id":leader,"recipient_member_id":member["id"],
                "operation_id":trigger,"content":prompt,
            }),
        )
        .await;
    assert_eq!(accepted["id"], json!(trigger));
    let member_request = timeout(DEADLINE, requests.recv()).await.unwrap().unwrap();
    let has_content = |request: &Value, id: &str, text: &str| {
        request["messages"].as_array().unwrap().iter().any(|m| {
            let content = m["content"].to_string();
            content.contains(id) && content.contains(text)
        })
    };
    assert!(
        has_content(&member_request, &trigger.to_string(), prompt),
        "{member_request}"
    );
    // The sole member request is already admitted. Stop only the main session,
    // then let the real member response and finalizer produce the notice.
    source
        .result(
            &client,
            "session.stop",
            json!({"session_id":session,"mode":"immediate"}),
        )
        .await;
    release_member.send(()).unwrap();
    let session_arg = json!({"session_id":session});
    let completion = timeout(DEADLINE, async {
        loop {
            let rows = source
                .result(&client, "team.completion.list", session_arg.clone())
                .await;
            if let [completion] = rows.as_array().unwrap().as_slice() {
                return completion.clone();
            }
            assert_eq!(rows, json!([]));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("member completion did not settle");
    assert_eq!(completion["status"], "completed");
    assert_eq!(completion["summary"], MEMBER_OUTPUT);
    assert_eq!(completion["member_id"], member["id"]);
    assert!(completion["task_id"].is_null());
    let notice_id = &completion["id"];
    assert_eq!(&completion["notice_input_id"], notice_id);
    let notice_args = json!({"session_id":session,"member_id":leader});
    let notice = source
        .result(&client, "team.message.list", notice_args.clone())
        .await;
    let [notice_row] = notice.as_array().unwrap().as_slice() else {
        panic!("{notice}")
    };
    assert_eq!(&notice_row["id"], notice_id);
    assert!(notice_row.get("consumed_by").is_none());
    source.close().await;

    let snapshot = |data: &Path| -> Value {
        let db = rusqlite::Connection::open_with_flags(
            data.join("storage.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let evidence: String = db.query_row(
            "SELECT json_object('run_status',r.status,'run_output',r.output,'run_finished_at',r.finished_at,
                     'member_requests',r.requests_used,'member_tools',r.tools_used,'injected_at',d.injected_at,
                     'input_content',i.content,'origin',i.origin,'consumed_by',i.consumed_by,
                     'revision',g.revision,'stopped',g.user_stopped,
                     'member_runs',(SELECT count(*) FROM team_member_runs WHERE team_id=t.id),
                     'completions',(SELECT count(*) FROM team_completions WHERE team_id=t.id),
                     'inputs',(SELECT count(*) FROM inputs WHERE session_id=s.id),
                     'wake_markers',(SELECT count(*) FROM team_leader_message_wakes WHERE message_id=i.id),
                     'leader_runs',(SELECT count(*) FROM runs WHERE session_id=s.id),
                     'completed_leader_request',(SELECT count(*) FROM runs WHERE session_id=s.id AND status='completed' AND requests=1))
             FROM sessions s JOIN teams t ON t.root_session_id=s.id
             JOIN team_member_runs r ON r.team_id=t.id AND r.task_id IS NULL AND r.dispatch_id IS NULL
             JOIN team_member_deliveries d ON d.run_id=r.id
             JOIN team_messages original ON original.id=d.message_id AND original.team_id=t.id
                 AND original.sender_member_id=t.leader_member_id AND original.recipient_member_id=r.member_id
             JOIN team_completions c ON c.run_id=r.id AND c.team_id=t.id AND c.member_id=r.member_id AND c.status=r.status
             JOIN team_messages n ON n.id=c.id AND n.team_id=t.id AND n.sender_member_id=r.member_id
                 AND n.recipient_member_id=t.leader_member_id AND n.created_at=c.created_at
             JOIN inputs i ON i.id=n.id AND i.operation_id=n.id AND i.session_id=s.id
                 AND i.content=n.content AND i.created_at=n.created_at
             JOIN session_controls g ON g.session_id=s.id
             WHERE s.workspace_id=?1 AND s.id=?2 AND t.id=?3 AND r.member_id=?4
                 AND original.id=?5 AND r.id=?6 AND n.id=?7",
            rusqlite::params![workspace.as_str().unwrap(),session.as_str().unwrap(),member["team_id"].as_str().unwrap(),
                member["id"].as_str().unwrap(),trigger.to_string(),completion["run_id"].as_str().unwrap(),notice_id.as_str().unwrap()],
            |r| r.get(0),
        ).unwrap();
        serde_json::from_str(&evidence).unwrap()
    };
    let journal = |data: &Path| -> Vec<Value> {
        fs::read_to_string(
            data.join("sessions")
                .join(session.as_str().unwrap())
                .join("events.jsonl"),
        )
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|e| {
            matches!(
                e["type"].as_str(),
                Some("control.stop" | "control.resume" | "request.snapshot")
            )
        })
        .collect()
    };
    let baseline = snapshot(&f.data_a);
    assert_eq!(baseline["run_status"], "completed");
    assert_eq!(baseline["run_output"], MEMBER_OUTPUT);
    assert!(baseline["run_finished_at"].is_string() && baseline["injected_at"].is_string());
    assert_eq!(baseline["input_content"], notice_row["content"]);
    let content: Value = serde_json::from_str(baseline["input_content"].as_str().unwrap()).unwrap();
    assert_eq!(content["kind"], "member_message_completion");
    assert_eq!(content["run_id"], completion["run_id"]);
    assert_eq!(content["untrusted_summary"], MEMBER_OUTPUT);
    assert_eq!(baseline["origin"], "team_message");
    assert!(baseline["consumed_by"].is_null());
    for key in [
        "stopped",
        "member_requests",
        "member_runs",
        "completions",
        "inputs",
    ] {
        assert_eq!(baseline[key], 1, "{key}: {baseline}");
    }
    for key in [
        "member_tools",
        "wake_markers",
        "leader_runs",
        "completed_leader_request",
    ] {
        assert_eq!(baseline[key], 0, "{key}: {baseline}");
    }
    let before_log = journal(&f.data_a);
    let [stop] = before_log.as_slice() else {
        panic!("{before_log:?}")
    };
    assert_eq!(stop["type"], "control.stop");
    assert_eq!(stop["payload"]["source"], "session.stop");
    assert_eq!(stop["payload"]["revision"], baseline["revision"]);

    let backup = f.state.join("notice-backup");
    let restored = f.state.join("workers/notice-restored");
    offline_backup::copy_stopped_data(&f.data_a, &backup, &restored);
    for copy in [&backup, &restored] {
        assert_eq!(snapshot(copy), baseline);
        assert_eq!(journal(copy), before_log);
    }
    let mut worker = Worker::start(&f, &restored, &f.root_a).await;
    assert_eq!(worker.ready["workspace_id"], workspace);
    let client = worker.open().await;
    assert_eq!(
        worker
            .result(&client, "team.completion.list", session_arg.clone())
            .await,
        json!([completion])
    );
    assert_eq!(
        worker
            .result(&client, "team.message.list", notice_args.clone())
            .await,
        notice
    );
    assert_eq!(snapshot(&restored), baseline);
    assert_eq!(journal(&restored), before_log);
    assert_eq!(
        requests.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    );

    // A new operator resume in this isolated fixture is not a re-send of either
    // the member delivery or the notice. The leader has never made a request.
    worker.result(&client, "session.resume", session_arg).await;
    let leader_request = timeout(DEADLINE, requests.recv()).await.unwrap().unwrap();
    assert!(
        has_content(&leader_request, notice_id.as_str().unwrap(), MEMBER_OUTPUT),
        "{leader_request}"
    );
    assert!(!leader_request["messages"].to_string().contains(prompt));
    let consumed = timeout(DEADLINE, async {
        loop {
            let state = snapshot(&restored);
            if state["completed_leader_request"] == 1 {
                return state["consumed_by"].clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("leader request did not settle");
    assert!(consumed.is_string());
    let mut expected_notice = notice_row.clone();
    expected_notice["consumed_by"] = consumed.clone();
    assert_eq!(
        worker
            .result(&client, "team.message.list", notice_args)
            .await,
        json!([expected_notice])
    );
    worker.close().await;
    assert_eq!(
        requests.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    );
    server.abort();

    let after_log = journal(&restored);
    let [original_stop, resume, request] = after_log.as_slice() else {
        panic!("{after_log:?}")
    };
    assert_eq!(original_stop, stop);
    let revision = baseline["revision"].as_u64().unwrap() + 1;
    assert_eq!(resume["type"], "control.resume");
    assert_eq!(resume["payload"]["revision"], revision);
    assert!(resume["payload"].get("team_message_id").is_none());
    assert_eq!(request["type"], "request.snapshot");
    assert_eq!(request["payload"]["input_ids"], json!([notice_id]));
    assert_eq!(request["event_id"], consumed);
    for untouched in [&f.data_a, &backup] {
        assert_eq!(snapshot(untouched), baseline);
        assert_eq!(journal(untouched), before_log);
    }
    let mut expected = baseline;
    expected["revision"] = json!(revision);
    expected["stopped"] = json!(0);
    expected["consumed_by"] = consumed;
    expected["leader_runs"] = json!(1);
    expected["completed_leader_request"] = json!(1);
    assert_eq!(snapshot(&restored), expected);
}
