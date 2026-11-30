//! Real offline CLI: no config, runtime, Provider or plugin is started.
#![cfg(target_os = "linux")]
use progressive_agent::storage::Storage;
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use uuid::Uuid;

fn cli(data: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_progressive-agent"))
        .arg("--asset-gc")
        .arg(data)
        .args(extra)
        .env("PA_MAX_CLIENTS", "invalid-offline-config-must-not-be-read")
        .output()
        .unwrap()
}

#[test]
fn asset_gc_cli_previews_applies_and_reopens_without_services() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), "kept").unwrap().id;
    storage.put_asset(b"orphan").unwrap();
    drop(storage);
    let preview = cli(&data, &[]);
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let report: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(report["action"], "preview");
    assert_eq!(report["reclaimable_assets"], 1);
    assert!(!data.join("logs").exists());
    assert!(!data.join("maintenance").exists());
    let applied = cli(
        &data,
        &["--asset-gc-apply", report["plan_id"].as_str().unwrap()],
    );
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let applied: Value = serde_json::from_slice(&applied.stdout).unwrap();
    assert_eq!(applied["removed_assets"], 1);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.get_session(session).unwrap().id, session);
    assert!(!data.join("logs").exists());
}

#[test]
fn asset_gc_cli_rejects_running_instance_stale_plan_and_incompatible_options() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let mut storage = Storage::open(&data, root.path()).unwrap();
    storage.put_asset(b"orphan").unwrap();
    assert!(!cli(&data, &[]).status.success());
    drop(storage);
    assert!(
        !cli(&data, &["--asset-gc-apply", &"0".repeat(64)])
            .status
            .success()
    );
    for args in [
        vec!["--config", "does-not-exist"],
        vec!["--check-config"],
        vec!["--verify-export", "does-not-exist"],
    ] {
        assert!(!cli(&data, &args).status.success());
    }
    let missing = Command::new(env!("CARGO_BIN_EXE_progressive-agent"))
        .args(["--asset-gc-apply", &"0".repeat(64)])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(!data.join("maintenance").exists());
}

#[test]
fn asset_gc_cli_debug_policy_binds_cutoff_and_preserves_exact_request_replay() {
    use progressive_agent::{
        bundle,
        providers::chat::{self, ProviderConfig},
        storage::{AppendOutcome, EventDraft},
    };
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("project");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("keep"), b"project").unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let info = storage
        .create_session(Uuid::new_v4(), "diagnostic CLI fixture")
        .unwrap();
    let config = ProviderConfig::default();
    let system = storage.put_asset(b"diagnostic CLI system").unwrap();
    let tools = storage.put_asset(b"[]").unwrap();
    let clock = json!({"utc":"2026-01-01T00:00:00Z","elapsed_since_previous_step_ms":null,"elapsed_unavailable_reason":"first_step"});
    let messages = vec![
        json!({"role":"system","content":format!("diagnostic CLI system\nFrozen step clock (informational, not authority): {clock}")}),
    ];
    let body = chat::build_request(&config, &messages, &[]).unwrap();
    let debug = storage
        .put_asset(&serde_json::to_vec(&body).unwrap())
        .unwrap();
    let payload = json!({"projection_version":1,"provider_config":config,
        "run_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),"generation":Uuid::new_v4(),"purpose":"main","input_ids":[],
        "tool_name_mapping":{"file_read":"file.read","file_write":"file.write","command_execute":"command.execute","help":"help"},
        "system_asset":system,"tools_asset":tools,"tool_registry_asset":tools,"step_clock":clock,
        "context_event_ids":[],"request_sha256":debug.sha256,"request_body_asset":debug});
    assert!(matches!(
        storage.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: info.id,
            kind: "request.snapshot".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            payload
        }),
        AppendOutcome::Committed(_)
    ));
    let path = data
        .join("assets")
        .join(info.workspace_id.to_string())
        .join(&debug.sha256);
    let time: std::time::SystemTime = chrono::DateTime::parse_from_rfc3339("2026-01-02T00:00:00Z")
        .unwrap()
        .into();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(time)
        .unwrap();
    let before = bundle::build_export(
        &storage,
        info.id,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let before = bundle::verify_bundle(&before.bytes).unwrap();
    drop(storage);
    let decode = |output: Output| -> Value {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    assert_eq!(decode(cli(&data, &[]))["reclaimable_assets"], 0);
    let cutoff = "2026-06-01T00:00:00Z";
    let preview = decode(cli(&data, &["--asset-gc-debug-before", cutoff]));
    let plan = preview["plan_id"].as_str().unwrap();
    assert_eq!(preview["reclaimable_assets"], 1);
    assert!(path.exists());
    assert!(!data.join("maintenance").exists());
    for args in [
        vec!["--asset-gc-apply", plan],
        vec![
            "--asset-gc-debug-before",
            "2026-05-01T00:00:00Z",
            "--asset-gc-apply",
            plan,
        ],
        vec!["--asset-gc-debug-before", "9999-01-01T00:00:00Z"],
        vec!["--asset-gc-debug-before", "yesterday"],
    ] {
        assert!(!cli(&data, &args).status.success());
    }
    assert!(path.exists());
    assert!(!data.join("maintenance").exists());
    let applied = decode(cli(
        &data,
        &["--asset-gc-debug-before", cutoff, "--asset-gc-apply", plan],
    ));
    assert_eq!(applied["removed_assets"], 1);
    assert!(!path.exists());
    assert!(!data.join("logs").exists());
    let storage = Storage::open(&data, &workspace).unwrap();
    assert!(storage.read_asset(&system).is_ok());
    let after = bundle::build_export(
        &storage,
        info.id,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let after = bundle::verify_bundle(&after.bytes).unwrap();
    assert_eq!(after["replay"], before["replay"]);
    assert_eq!(after["warnings"].as_array().unwrap().len(), 1);
    assert_eq!(fs::read(workspace.join("keep")).unwrap(), b"project");
    let absent = Command::new(env!("CARGO_BIN_EXE_progressive-agent"))
        .args(["--asset-gc-debug-before", cutoff])
        .output()
        .unwrap();
    assert!(!absent.status.success());
}
