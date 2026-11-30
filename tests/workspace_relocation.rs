//! Real offline CLI plus Core RPC reopening, with no Provider service.
#![cfg(target_os = "linux")]
use progressive_agent::{core::Core, storage::Storage, wire};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use uuid::Uuid;

fn cli(data: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_progressive-agent"))
        .arg("--workspace-relocate")
        .arg(data)
        .args(args)
        .env("PA_MAX_CLIENTS", "invalid-offline-config-must-not-be-read")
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
async fn open_client(core: &Core, instance: Uuid) -> Uuid {
    core.handle(
        instance,
        "client.open",
        json!({"key":"workspace-relocation"}),
    )
    .await
    .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}
async fn rpc(core: &Core, instance: Uuid, client: Uuid, method: &str, params: Value) -> Value {
    let forwarded = core
        .handle(
            instance,
            "rpc.dispatch",
            json!({"client_ref":client,"request":wire::request("relocation",method,params)}),
        )
        .await
        .unwrap();
    assert!(
        forwarded["response"].get("error").is_none(),
        "{method}: {}",
        forwarded["response"]
    );
    forwarded["response"]["result"].clone()
}

#[tokio::test]
async fn workspace_relocation_cli_preserves_core_session_and_kb_at_the_new_root() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let old = root.path().join("old");
    let new = root.path().join("restored");
    fs::create_dir(&old).unwrap();
    let mut storage = Storage::open(&data, &old).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "preserved session")
        .unwrap();
    let workspace = session.workspace_id.to_string();
    let core = Core::new(storage, 4);
    core.configure_kb(old.clone(), Default::default(), vec![data.clone()])
        .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let client = open_client(&core, instance).await;
    let category = rpc(
        &core,
        instance,
        client,
        "kb.category.create",
        json!({"scope":"workspace","name":"Preserved category"}),
    )
    .await;
    let item=rpc(&core,instance,client,"kb.item.create",json!({"scope":"workspace","category_id":category["category"]["id"],"title":"Preserved knowledge","body":"original body","process":"p","structure":"s","relation_summary":"r","status":"active"})).await;
    let item_id = item["item"]["id"].clone();
    drop(core);
    let backup = root.path().join("backup");
    let restored = root.path().join("restored-data");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py");
    for args in [
        vec![
            "backup",
            "--data-dir",
            data.to_str().unwrap(),
            "--output",
            backup.to_str().unwrap(),
        ],
        vec![
            "restore",
            "--backup",
            backup.to_str().unwrap(),
            "--output",
            restored.to_str().unwrap(),
        ],
    ] {
        let output = Command::new("python3")
            .arg("-B")
            .arg(&script)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let data = restored;
    assert!(!data.join("instance.lock").exists());
    fs::rename(&old, &new).unwrap();
    let inventory = ok(cli(&data, &[]));
    assert!(data.join("instance.lock").is_file());
    assert_eq!(inventory["workspaces"][0]["workspace_id"], workspace);
    let args = [
        "--workspace-id",
        workspace.as_str(),
        "--workspace-root",
        new.to_str().unwrap(),
    ];
    let preview = ok(cli(&data, &args));
    assert_eq!(preview["changes_startup_selection"], false);
    assert!(!data.join("workspace-settings.json").exists());
    let mut apply = args.to_vec();
    apply.extend([
        "--workspace-relocate-apply",
        preview["plan_id"].as_str().unwrap(),
    ]);
    assert_eq!(ok(cli(&data, &apply))["action"], "applied");
    let storage = Storage::open(&data, &new).unwrap();
    assert_eq!(
        storage.get_session(session.id).unwrap().workspace_id,
        session.workspace_id
    );
    let core = Core::new(storage, 4);
    core.configure_kb(new.clone(), Default::default(), vec![data.clone()])
        .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let client = open_client(&core, instance).await;
    assert_eq!(
        rpc(
            &core,
            instance,
            client,
            "session.get",
            json!({"session_id":session.id})
        )
        .await["id"],
        json!(session.id)
    );
    let kept = rpc(
        &core,
        instance,
        client,
        "kb.item.get",
        json!({"scope":"workspace","id":item_id}),
    )
    .await;
    assert_eq!(kept["item"]["body"], "original body");
    assert!(!data.join("logs").exists());
    assert!(!old.exists());
}

#[test]
fn workspace_relocation_cli_rejects_busy_stale_and_incomplete_arguments() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let mut storage = Storage::open(&data, root.path()).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "fixture").unwrap();
    let workspace = session.workspace_id.to_string();
    assert!(!cli(&data, &[]).status.success());
    drop(storage);
    assert!(!cli(&data, &["--workspace-id", &workspace]).status.success());
    assert!(
        !cli(&data, &["--workspace-root", root.path().to_str().unwrap()])
            .status
            .success()
    );
    assert!(
        !cli(&data, &["--workspace-relocate-apply", &"0".repeat(64)])
            .status
            .success()
    );
    assert!(
        !cli(
            &data,
            &[
                "--workspace-id",
                &workspace,
                "--workspace-root",
                root.path().to_str().unwrap(),
                "--workspace-relocate-apply",
                &"0".repeat(64)
            ]
        )
        .status
        .success()
    );
    for args in [
        vec!["--check-config"],
        vec!["--config", "missing"],
        vec!["--verify-export", "missing"],
        vec!["--asset-gc", "missing"],
    ] {
        assert!(!cli(&data, &args).status.success());
    }
    assert!(!data.join("maintenance").exists());
}

#[test]
fn workspace_relocation_cli_reports_existing_overlay_without_overwriting_it() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let old = root.path().join("old");
    let new = root.path().join("new");
    fs::create_dir(&old).unwrap();
    fs::create_dir(&new).unwrap();
    let mut storage = Storage::open(&data, &old).unwrap();
    let workspace = storage
        .create_session(Uuid::new_v4(), "fixture")
        .unwrap()
        .workspace_id
        .to_string();
    drop(storage);
    let settings = progressive_agent::workspace_settings::WorkspaceSettings::new(&data, &old);
    settings.save(old.to_str().unwrap(), Some(0)).unwrap();
    let before = fs::read(settings.path()).unwrap();
    let args = [
        "--workspace-id",
        workspace.as_str(),
        "--workspace-root",
        new.to_str().unwrap(),
    ];
    let plan = ok(cli(&data, &args));
    assert_eq!(plan["startup_overlay"]["target_selected"], false);
    let mut apply = args.to_vec();
    apply.extend([
        "--workspace-relocate-apply",
        plan["plan_id"].as_str().unwrap(),
    ]);
    ok(cli(&data, &apply));
    assert_eq!(fs::read(settings.path()).unwrap(), before);
    // Selecting the new startup path remains an explicit existing settings operation.
    settings.save(new.to_str().unwrap(), Some(1)).unwrap();
    let storage = Storage::open(&data, &settings.startup().0).unwrap();
    assert_eq!(
        storage.list_all_sessions().unwrap()[0]
            .workspace_id
            .to_string(),
        workspace
    );
}
