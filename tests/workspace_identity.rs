//! Real offline identity CLI with backup restoration and Core RPC isolation.
#![cfg(target_os = "linux")]
use progressive_agent::{core::Core, storage::Storage, tools::ToolHost, wire};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;

fn cli(data: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_progressive-agent"))
        .arg("--workspace-identities")
        .arg(data)
        .args(args)
        .env("PA_MAX_CLIENTS", "offline-entry-must-not-load-config")
        .output()
        .unwrap()
}
fn ok(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
fn apply(data: &Path, args: &[&str]) -> Value {
    let preview = ok(cli(data, args));
    let mut action = args.to_vec();
    action.extend([
        "--workspace-identity-apply",
        preview["plan_id"].as_str().unwrap(),
    ]);
    ok(cli(data, &action))
}
async fn open(data: &Path, path: &Path) -> (Arc<Core>, Uuid, Uuid) {
    let core = Core::new(Storage::open(data, path).unwrap(), 4);
    core.configure_kb(
        path.to_path_buf(),
        Default::default(),
        vec![data.to_path_buf()],
    )
    .unwrap();
    let mut tools = ToolHost::new(path, Default::default()).unwrap();
    tools.protect(data).unwrap();
    core.configure_runtime(Arc::new(tools), None, None, Default::default())
        .await
        .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let client = serde_json::from_value(
        core.handle(instance, "client.open", json!({"key":"workspace-identity"}))
            .await
            .unwrap()["client_ref"]
            .clone(),
    )
    .unwrap();
    (core, instance, client)
}
async fn close(core: Arc<Core>) {
    core.drain_runtime(Duration::from_secs(5)).await;
    core.shutdown();
}
async fn call(core: &Core, instance: Uuid, client: Uuid, method: &str, params: Value) -> Value {
    core.handle(
        instance,
        "rpc.dispatch",
        json!({"client_ref":client,"request":wire::request("identity",method,params)}),
    )
    .await
    .unwrap()["response"]
        .clone()
}
async fn rpc(core: &Core, instance: Uuid, client: Uuid, method: &str, params: Value) -> Value {
    let response = call(core, instance, client, method, params).await;
    assert!(response.get("error").is_none(), "{method}: {response}");
    response["result"].clone()
}
async fn change(core: &Core, instance: Uuid, client: Uuid, archived: bool) -> Value {
    let info = rpc(core, instance, client, "workspace.get", json!({})).await["workspace"].clone();
    call(core,instance,client,if archived {"workspace.archive"}else{"workspace.restore"},
        json!({"workspace_id":info["workspace_id"],"expected_revision":info["revision"],"operation_id":Uuid::new_v4(),"confirm":true})).await
}
fn backup(data: &Path, destination: &Path, restored: &Path) {
    for args in [
        vec![
            "backup",
            "--data-dir",
            data.to_str().unwrap(),
            "--output",
            destination.to_str().unwrap(),
        ],
        vec![
            "restore",
            "--backup",
            destination.to_str().unwrap(),
            "--output",
            restored.to_str().unwrap(),
        ],
    ] {
        let result = Command::new("python3")
            .arg("-B")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[tokio::test]
async fn workspace_identity_cli_backup_new_select_conflict_and_restore_keep_original_history() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let path = root.path().join("project");
    fs::create_dir(&path).unwrap();
    fs::write(path.join("project.txt"), b"never modified").unwrap();
    let mut storage = Storage::open(&data, &path).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "original history")
        .unwrap();
    let original = session.workspace_id.to_string();
    let events = storage.events(session.id, 0, 100).unwrap();
    drop(storage);
    let (core, instance, client) = open(&data, &path).await;
    let category = rpc(
        &core,
        instance,
        client,
        "kb.category.create",
        json!({"scope":"workspace","name":"Original knowledge"}),
    )
    .await;
    let item=rpc(&core,instance,client,"kb.item.create",json!({"scope":"workspace","category_id":category["category"]["id"],
        "title":"Preserved","body":"original knowledge bytes","process":"p","structure":"s","relation_summary":"r","status":"active"})).await;
    let item_id = item["item"]["id"].clone();
    let proposal = rpc(&core,instance,client,"kb.proposal.create",json!({
        "scope":"workspace","target_item_id":item_id,"base_revision":item["item"]["revision"],
        "candidate":{"title":"Awaiting separate review"},"reason":"preserve through identity changes"
    })).await;
    let proposal_id = proposal["proposal"]["id"].clone();
    assert!(
        change(&core, instance, client, true)
            .await
            .get("error")
            .is_none()
    );
    close(core).await;
    let restored = root.path().join("restored-data");
    backup(&data, &root.path().join("backup"), &restored);
    let data = restored;
    assert!(!data.join("instance.lock").exists());
    let inventory = ok(cli(&data, &[]));
    assert_eq!(inventory["bindings"][0]["workspace_id"], original);
    assert!(data.join("instance.lock").exists());
    let fresh = apply(&data, &["--workspace-new-root", path.to_str().unwrap()])["workspace_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(fresh, original);
    let (core, instance, client) = open(&data, &path).await;
    assert_eq!(
        rpc(&core, instance, client, "workspace.get", json!({})).await["workspace"]["workspace_id"],
        fresh
    );
    assert_eq!(
        call(
            &core,
            instance,
            client,
            "session.get",
            json!({"session_id":session.id})
        )
        .await["error"]["code"],
        wire::NOT_FOUND
    );
    assert_eq!(
        call(
            &core,
            instance,
            client,
            "kb.item.get",
            json!({"scope":"workspace","id":item_id})
        )
        .await["error"]["code"],
        wire::NOT_FOUND
    );
    close(core).await;
    apply(&data, &["--workspace-select-id", &original]);
    let (core, instance, client) = open(&data, &path).await;
    let info = rpc(&core, instance, client, "workspace.get", json!({})).await;
    assert_eq!(info["workspace"]["workspace_id"], original);
    assert_eq!(info["workspace"]["lifecycle"], "archived");
    let pending = rpc(
        &core,
        instance,
        client,
        "kb.proposal.get",
        json!({"scope":"workspace","proposal_id":proposal_id}),
    )
    .await;
    assert_eq!(pending["proposal"], proposal["proposal"]);
    assert_eq!(pending["proposal"]["status"], "pending_review");
    assert_eq!(
        rpc(
            &core,
            instance,
            client,
            "session.get",
            json!({"session_id":session.id})
        )
        .await["title"],
        "original history"
    );
    assert_eq!(
        rpc(
            &core,
            instance,
            client,
            "kb.item.get",
            json!({"scope":"workspace","id":item_id})
        )
        .await["item"]["body"],
        "original knowledge bytes"
    );
    assert!(
        rpc(
            &core,
            instance,
            client,
            "session.replay",
            json!({"session_id":session.id})
        )
        .await
        .is_object()
    );
    assert_eq!(
        change(&core, instance, client, false).await["error"]["data"]["code"],
        "workspace_path_occupied"
    );
    close(core).await;
    apply(&data, &["--workspace-select-id", &fresh]);
    let (core, instance, client) = open(&data, &path).await;
    assert!(
        change(&core, instance, client, true)
            .await
            .get("error")
            .is_none()
    );
    close(core).await;
    apply(&data, &["--workspace-select-id", &original]);
    let (core, instance, client) = open(&data, &path).await;
    assert!(
        change(&core, instance, client, false)
            .await
            .get("error")
            .is_none()
    );
    let pending = rpc(
        &core,
        instance,
        client,
        "kb.proposal.get",
        json!({"scope":"workspace","proposal_id":proposal_id}),
    )
    .await;
    assert_eq!(pending["proposal"], proposal["proposal"]);
    let state = rpc(
        &core,
        instance,
        client,
        "session.state",
        json!({"session_id":session.id}),
    )
    .await;
    assert_eq!(state["controls"]["user_stopped"], true);
    assert!(state["active_run_id"].is_null());
    let all = rpc(
        &core,
        instance,
        client,
        "workspace.list",
        json!({"lifecycle":"all"}),
    )
    .await;
    assert_eq!(all["workspaces"].as_array().unwrap().len(), 2);
    close(core).await;
    let storage = Storage::open(&data, &path).unwrap();
    assert_eq!(
        serde_json::to_value(storage.events(session.id, 0, 100).unwrap()).unwrap(),
        serde_json::to_value(events).unwrap()
    );
    let bundle = progressive_agent::bundle::build_export(
        &storage,
        session.id,
        Default::default(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        progressive_agent::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
    assert_eq!(
        fs::read(path.join("project.txt")).unwrap(),
        b"never modified"
    );
    assert!(!data.join("workspace-settings.json").exists());
}

#[test]
fn workspace_identity_cli_rejects_incomplete_mixed_busy_and_stale_requests() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let path = root.path().join("project");
    fs::create_dir(&path).unwrap();
    let mut storage = Storage::open(&data, &path).unwrap();
    let id = storage
        .create_session(Uuid::new_v4(), "original")
        .unwrap()
        .workspace_id
        .to_string();
    assert!(!cli(&data, &[]).status.success());
    drop(storage);
    for args in [
        vec![
            "--workspace-new-root",
            path.to_str().unwrap(),
            "--workspace-select-id",
            &id,
        ],
        vec!["--workspace-identity-apply", &"0".repeat(64)],
        vec![
            "--workspace-select-id",
            &id,
            "--workspace-identity-apply",
            &"0".repeat(64),
        ],
        vec!["--workspace-select-id", "invalid-uuid"],
        vec!["--workspace-root", path.to_str().unwrap()],
        vec!["--workspace-id", &id],
        vec!["--workspace-relocate", data.to_str().unwrap()],
        vec!["--asset-gc", data.to_str().unwrap()],
        vec!["--check-config"],
        vec!["--config", "missing"],
        vec!["--verify-export", "missing"],
    ] {
        assert!(!cli(&data, &args).status.success(), "{args:?}");
    }
    assert_eq!(
        apply(&data, &["--workspace-select-id", &id])["action"],
        "already_selected"
    );
    let fresh_path = root.path().join("new-project");
    fs::create_dir(&fresh_path).unwrap();
    let created = apply(
        &data,
        &["--workspace-new-root", fresh_path.to_str().unwrap()],
    );
    let mut storage = Storage::open(&data, &fresh_path).unwrap();
    assert_eq!(
        json!(
            storage
                .create_session(Uuid::new_v4(), "new")
                .unwrap()
                .workspace_id
        ),
        created["workspace_id"]
    );
    drop(storage);
    let restored = Storage::open(&data, &path).unwrap();
    assert_eq!(
        restored.list_all_sessions().unwrap()[0]
            .workspace_id
            .to_string(),
        id
    );
}
