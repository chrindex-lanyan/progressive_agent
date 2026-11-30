//! Actual offline preflight CLI; all records and archives are temporary fixtures.
#![cfg(target_os = "linux")]
use progressive_agent::{
    bundle,
    storage::{ControlFlag, SessionAction, Storage},
};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    process::{Command, Output},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[test]
fn session_retention_cli_valid_backup_does_not_release_external_references() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("project");
    fs::create_dir(&workspace).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let source = storage.create_session(Uuid::new_v4(), "source").unwrap().id;
    let consumer = storage
        .create_session(Uuid::new_v4(), "consumer")
        .unwrap()
        .id;
    storage
        .enqueue_input(
            consumer,
            Uuid::new_v4(),
            &format!("do-not-print-content session-{source}.json"),
        )
        .unwrap();
    storage
        .set_control(source, ControlFlag::UserStopped, true)
        .unwrap();
    storage
        .apply_session_action(source, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    drop(storage);
    let copy = root.path().join("backup");
    let output = Command::new("python3")
        .arg("-B")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
        .args(["backup", "--data-dir"])
        .arg(&data)
        .arg("--output")
        .arg(&copy)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = ok(cli(
        &data,
        source,
        &["--full-backup", copy.to_str().unwrap()],
    ));
    assert_eq!(result["backup"]["current_data_verified"], true);
    assert_eq!(result["checks_passed"], false);
    assert!(
        result["blockers"]
            .as_array()
            .unwrap()
            .contains(&json!("external_database_mentions_require_review"))
    );
    assert_eq!(result["dependencies"]["release_authority"], false);
    assert_eq!(result["source_mutated"], false);
    assert!(!result.to_string().contains("do-not-print-content"));
    assert_eq!(
        result,
        ok(cli(
            &data,
            source,
            &["--full-backup", copy.to_str().unwrap()]
        ))
    );
    assert!(!data.join("maintenance").exists());
    assert!(!data.join("logs").exists());
}

fn cli(data: &Path, id: Uuid, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_progressive-agent"))
        .arg("--session-retention")
        .arg(data)
        .arg("--session-id")
        .arg(id.to_string())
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
#[test]
fn session_retention_cli_verifies_current_record_without_loading_config_or_mutating_source() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("project");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("keep.txt"), b"project").unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "preserved")
        .unwrap()
        .id;
    storage
        .set_control(session, ControlFlag::UserStopped, true)
        .unwrap();
    storage
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    let events = serde_json::to_value(storage.events(session, 0, 100).unwrap()).unwrap();
    let archive = root.path().join("record.zip");
    let built = bundle::build_export(
        &storage,
        session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&archive)
        .unwrap();
    file.write_all(&built.bytes).unwrap();
    file.sync_all().unwrap();
    drop(file);
    assert!(!cli(&data, session, &[]).status.success());
    drop(storage);
    // Missing original project path does not require rebinding or service startup.
    let moved = root.path().join("moved");
    fs::rename(&workspace, &moved).unwrap();
    let report = ok(cli(
        &data,
        session,
        &["--record-archive", archive.to_str().unwrap()],
    ));
    assert_eq!(report["session_id"], json!(session));
    assert_eq!(report["checks_passed"], true);
    assert_eq!(report["archive"]["full_record_verified"], true);
    assert_eq!(report["source_mutated"], false);
    assert_eq!(report["purge_available"], false);
    assert_eq!(report["deletion_authority"], false);
    assert_eq!(
        report,
        ok(cli(
            &data,
            session,
            &["--record-archive", archive.to_str().unwrap()]
        ))
    );
    let missing = ok(cli(&data, session, &[]));
    assert_eq!(missing["checks_passed"], false);
    assert!(
        missing["blockers"]
            .as_array()
            .unwrap()
            .contains(&json!("preservation_evidence_required"))
    );
    assert!(!data.join("maintenance").exists());
    assert!(!data.join("logs").exists());
    assert!(!workspace.exists());
    assert_eq!(fs::read(moved.join("keep.txt")).unwrap(), b"project");
    fs::rename(moved, &workspace).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        serde_json::to_value(storage.events(session, 0, 100).unwrap()).unwrap(),
        events
    );
    assert_eq!(
        bundle::verify_bundle(&built.bytes).unwrap()["verified"],
        true
    );
    assert_eq!(fs::read(archive).unwrap(), built.bytes);
}

#[test]
fn session_retention_cli_rejects_missing_mixed_unknown_and_apply_arguments() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let mut storage = Storage::open(&data, root.path()).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "fixture")
        .unwrap()
        .id;
    drop(storage);
    for args in [
        vec!["--check-config"],
        vec!["--config", "missing"],
        vec!["--verify-export", "missing"],
        vec!["--asset-gc", data.to_str().unwrap()],
        vec!["--workspace-relocate", data.to_str().unwrap()],
        vec!["--workspace-identities", data.to_str().unwrap()],
        vec!["--session-retention-apply", "unavailable"],
        vec!["--record-archive", "missing"],
    ] {
        assert!(!cli(&data, session, &args).status.success(), "{args:?}");
    }
    for args in [
        vec!["--session-retention", data.to_str().unwrap()],
        vec!["--session-id", &session.to_string()],
        vec!["--record-archive", "missing"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_progressive-agent"))
            .args(&args)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?}");
    }
    assert!(!cli(&data, Uuid::nil(), &[]).status.success());
    assert!(!cli(&data, Uuid::new_v4(), &[]).status.success());
    assert!(!data.join("maintenance").exists());
    assert!(!data.join("logs").exists());
}

#[test]
fn session_retention_cli_accepts_full_backup_and_rejects_stale_or_mixed_evidence() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("project");
    fs::create_dir(&workspace).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "full database")
        .unwrap()
        .id;
    storage.ensure_team(session).unwrap();
    storage
        .set_control(session, ControlFlag::UserStopped, true)
        .unwrap();
    storage
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    drop(storage);
    let copy = root.path().join("backup");
    let output = Command::new("python3")
        .arg("-B")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
        .args(["backup", "--data-dir"])
        .arg(&data)
        .arg("--output")
        .arg(&copy)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::rename(&workspace, root.path().join("moved")).unwrap();
    let report = ok(cli(
        &data,
        session,
        &["--full-backup", copy.to_str().unwrap()],
    ));
    assert_eq!(report["checks_passed"], true);
    assert_eq!(report["backup"]["full_database_backup"], true);
    assert_eq!(report["purge_available"], false);
    assert_eq!(report["source_mutated"], false);
    assert_eq!(report["deletion_authority"], false);
    assert!(
        !cli(
            &data,
            session,
            &[
                "--full-backup",
                copy.to_str().unwrap(),
                "--record-archive",
                "missing"
            ]
        )
        .status
        .success()
    );
    assert!(
        !cli(&data, session, &["--full-backup", "missing"])
            .status
            .success()
    );
    let mut extra = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(data.join("additional.json"))
        .unwrap();
    extra.write_all(b"{}").unwrap();
    drop(extra);
    assert!(
        !cli(&data, session, &["--full-backup", copy.to_str().unwrap()])
            .status
            .success()
    );
    assert_eq!(fs::read(data.join("additional.json")).unwrap(), b"{}");
    assert!(!data.join("maintenance").exists());
    assert!(!data.join("logs").exists());
    assert!(!workspace.exists());
}

#[test]
fn session_retention_cli_explicit_apply_keeps_project_archive_and_assets_and_survives_restart() {
    for evidence in ["record", "backup"] {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("keep.txt"), b"keep").unwrap();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let operation = Uuid::new_v4();
        let session = storage
            .create_session(operation, "retire from CLI")
            .unwrap()
            .id;
        let unused = storage.put_asset(b"separate asset GC").unwrap();
        let workspace_id = storage.get_session(session).unwrap().workspace_id;
        storage
            .set_control(session, ControlFlag::UserStopped, true)
            .unwrap();
        storage
            .apply_session_action(session, Uuid::new_v4(), SessionAction::Delete)
            .unwrap();
        let archive = root.path().join("record.zip");
        let built = bundle::build_export(
            &storage,
            session,
            Default::default(),
            &CancellationToken::new(),
        )
        .unwrap();
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&archive)
            .unwrap();
        file.write_all(&built.bytes).unwrap();
        drop(file);
        drop(storage);
        let copy = root.path().join("backup");
        if evidence == "backup" {
            let result = Command::new("python3")
                .arg("-B")
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
                .args(["backup", "--data-dir"])
                .arg(&data)
                .arg("--output")
                .arg(&copy)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        let args = if evidence == "record" {
            vec!["--record-archive", archive.to_str().unwrap()]
        } else {
            vec!["--full-backup", copy.to_str().unwrap()]
        };
        let preview = ok(cli(&data, session, &args));
        assert_eq!(preview["retirement_available"], true);
        assert_eq!(preview["source_mutated"], false);
        let mut bad = args.clone();
        bad.extend([
            "--session-retention-apply",
            "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        ]);
        assert!(!cli(&data, session, &bad).status.success());
        assert!(!data.join("maintenance").exists());
        let mut apply = args.clone();
        apply.extend([
            "--session-retention-apply",
            preview["plan_id"].as_str().unwrap(),
        ]);
        let done = ok(cli(&data, session, &apply));
        assert_eq!(done["references_released"], true);
        assert_eq!(done["cleanup_completed"], true);
        assert!(!data.join("sessions").join(session.to_string()).exists());
        assert!(
            data.join("assets")
                .join(workspace_id.to_string())
                .join(&unused.sha256)
                .is_file()
        );
        assert_eq!(fs::read(workspace.join("keep.txt")).unwrap(), b"keep");
        assert_eq!(fs::read(&archive).unwrap(), built.bytes);
        assert_eq!(ok(cli(&data, session, &apply))["action"], "already_retired");
        assert!(!data.join("logs").exists());
        assert!(!data.join("core.sock").exists());
        let mut storage = Storage::open(&data, &workspace).unwrap();
        assert!(storage.get_session(session).is_err());
        assert!(storage.create_session(operation, "retry").is_err());
        assert_eq!(storage.read_asset(&unused).unwrap(), b"separate asset GC");
    }
}

#[test]
fn session_retention_cli_changed_external_recovery_tail_blocks_release() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("project");
    fs::create_dir(&workspace).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let source = storage.create_session(Uuid::new_v4(), "source").unwrap().id;
    let consumer = storage
        .create_session(Uuid::new_v4(), "consumer")
        .unwrap()
        .id;
    storage
        .set_control(source, ControlFlag::UserStopped, true)
        .unwrap();
    storage
        .apply_session_action(source, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    let record = root.path().join("record.zip");
    let built = bundle::build_export(
        &storage,
        source,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&record)
        .unwrap();
    file.write_all(&built.bytes).unwrap();
    file.sync_all().unwrap();
    drop(file);
    let tail = data
        .join("sessions")
        .join(consumer.to_string())
        .join(format!("events.partial-{}.bin", Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tail)
        .unwrap();
    file.write_all(b"unrelated partial evidence").unwrap();
    file.sync_all().unwrap();
    drop(file);
    drop(storage);
    let before = ok(cli(
        &data,
        source,
        &["--record-archive", record.to_str().unwrap()],
    ));
    assert_eq!(before["retirement_available"], true);
    assert_eq!(
        before["dependencies"]["external_recovery_mentions"],
        json!([])
    );
    fs::write(&tail, format!("private-partial-prefix {source}")).unwrap();
    let changed = ok(cli(
        &data,
        source,
        &["--record-archive", record.to_str().unwrap()],
    ));
    assert_eq!(changed["retirement_available"], false);
    assert!(
        changed["blockers"]
            .as_array()
            .unwrap()
            .contains(&json!("external_recovery_mentions_require_review"))
    );
    assert!(!changed.to_string().contains("private-partial-prefix"));
    for plan in [
        before["plan_id"].as_str().unwrap(),
        changed["plan_id"].as_str().unwrap(),
    ] {
        assert!(
            !cli(
                &data,
                source,
                &[
                    "--record-archive",
                    record.to_str().unwrap(),
                    "--session-retention-apply",
                    plan
                ]
            )
            .status
            .success()
        );
    }
    assert!(
        data.join("sessions")
            .join(source.to_string())
            .join("events.jsonl")
            .exists()
    );
    assert!(tail.exists());
    assert!(!data.join("maintenance").exists());
    assert!(!data.join("logs").exists());
}

struct GroupFixture {
    root: tempfile::TempDir,
    data: std::path::PathBuf,
    project: std::path::PathBuf,
    ids: Vec<(Uuid, Uuid)>,
    keep: Uuid,
}
fn group_fixture() -> GroupFixture {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let project = root.path().join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("keep"), b"project").unwrap();
    let mut storage = Storage::open(&data, &project).unwrap();
    let mut ids = Vec::new();
    for title in ["group a", "group b"] {
        let operation = Uuid::new_v4();
        ids.push((
            storage.create_session(operation, title).unwrap().id,
            operation,
        ));
    }
    let keep = storage.create_session(Uuid::new_v4(), "keep").unwrap().id;
    for (source, peer) in [(ids[0].0, ids[1].0), (ids[1].0, ids[0].0)] {
        storage
            .enqueue_input(source, Uuid::new_v4(), &format!("peer {peer}"))
            .unwrap();
        storage
            .set_control(source, ControlFlag::UserStopped, true)
            .unwrap();
        storage
            .apply_session_action(source, Uuid::new_v4(), SessionAction::Delete)
            .unwrap();
    }
    drop(storage);
    GroupFixture {
        root,
        data,
        project,
        ids,
        keep,
    }
}
fn group_backup(data: &Path, backup: &Path) {
    let output = Command::new("python3")
        .arg("-B")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
        .args(["backup", "--data-dir"])
        .arg(data)
        .arg("--output")
        .arg(backup)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
#[test]
fn session_retention_cli_group_repeated_selection_is_atomic_canonical_and_persistent() {
    let GroupFixture {
        root,
        data,
        project,
        ids,
        keep,
    } = group_fixture();
    let backup = root.path().join("backup");
    group_backup(&data, &backup);
    let (a, b) = (ids[0].0.to_string(), ids[1].0.to_string());
    let args = [
        "--session-id",
        b.as_str(),
        "--full-backup",
        backup.to_str().unwrap(),
    ];
    let single = ok(cli(
        &data,
        ids[0].0,
        &["--full-backup", backup.to_str().unwrap()],
    ));
    assert_eq!(single["retirement_available"], false);
    let preview = ok(cli(&data, ids[0].0, &args));
    assert_eq!(preview["retirement_available"], true);
    assert_eq!(preview["source_mutated"], false);
    assert_eq!(
        preview,
        ok(cli(
            &data,
            ids[1].0,
            &[
                "--session-id",
                a.as_str(),
                "--full-backup",
                backup.to_str().unwrap()
            ]
        ))
    );
    assert!(!data.join("maintenance").exists());
    let mut apply = args.to_vec();
    apply.extend([
        "--session-retention-apply",
        preview["plan_id"].as_str().unwrap(),
    ]);
    let done = ok(cli(&data, ids[0].0, &apply));
    assert_eq!(done["action"], "applied");
    assert_eq!(done["references_released"], true);
    assert_eq!(done["cleanup_completed"], true);
    assert_eq!(done["assets_collected"], 0);
    assert_eq!(done["members"].as_array().unwrap().len(), 2);
    assert_eq!(
        ok(cli(&data, ids[0].0, &apply))["action"],
        "already_retired"
    );
    assert_eq!(
        ok(cli(&data, ids[0].0, &["--session-id", b.as_str()]))["action"],
        "already_retired"
    );
    let mut storage = Storage::open(&data, &project).unwrap();
    assert!(storage.get_session(keep).is_ok());
    for (id, operation) in &ids {
        assert!(storage.get_session(*id).is_err());
        assert!(storage.create_session(*operation, "old creation").is_err());
        assert!(storage.enqueue_input(keep, *id, "old session").is_err());
        assert!(!data.join("sessions").join(id.to_string()).exists());
    }
    drop(storage);
    assert_eq!(fs::read(project.join("keep")).unwrap(), b"project");
    assert!(!data.join("logs").exists());
    assert!(!data.join("core.sock").exists());
    let verify = Command::new("python3")
        .arg("-B")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
        .args(["verify", "--backup"])
        .arg(&backup)
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "{}",
        String::from_utf8_lossy(&verify.stderr)
    );
}
#[test]
fn session_retention_cli_group_invalid_selection_and_stale_file_plan_leave_every_member() {
    let GroupFixture {
        root,
        data,
        project,
        ids,
        keep,
    } = group_fixture();
    let backup = root.path().join("backup");
    group_backup(&data, &backup);
    let (a, b, unknown, nil) = (
        ids[0].0.to_string(),
        ids[1].0.to_string(),
        Uuid::new_v4().to_string(),
        Uuid::nil().to_string(),
    );
    let base = [
        "--session-id",
        b.as_str(),
        "--full-backup",
        backup.to_str().unwrap(),
    ];
    let preview = ok(cli(&data, ids[0].0, &base));
    assert_eq!(preview["retirement_available"], true);
    for extra in [&a, &unknown, &nil] {
        assert!(
            !cli(
                &data,
                ids[0].0,
                &[
                    "--session-id",
                    extra,
                    "--full-backup",
                    backup.to_str().unwrap()
                ]
            )
            .status
            .success()
        );
    }
    let unknowns: Vec<String> = (0..16).map(|_| Uuid::new_v4().to_string()).collect();
    let mut too_many = Vec::new();
    for id in &unknowns {
        too_many.extend(["--session-id", id.as_str()]);
    }
    assert!(!cli(&data, ids[0].0, &too_many).status.success());
    let missing = ok(cli(&data, ids[0].0, &["--session-id", &b]));
    assert_eq!(missing["retirement_available"], false);
    assert!(
        !cli(
            &data,
            ids[0].0,
            &["--session-id", &b, "--record-archive", "not-a-group-backup"]
        )
        .status
        .success()
    );
    let keep_arg = keep.to_string();
    let mut active = base.to_vec();
    active.extend(["--session-id", &keep_arg]);
    assert_eq!(
        ok(cli(&data, ids[0].0, &active))["retirement_available"],
        false
    );
    let changed = data
        .join("sessions")
        .join(a)
        .join(format!("events.partial-{}.bin", Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&changed)
        .unwrap();
    file.write_all(b"new recovery evidence after preview")
        .unwrap();
    file.sync_all().unwrap();
    drop(file);
    let mut apply = base.to_vec();
    apply.extend([
        "--session-retention-apply",
        preview["plan_id"].as_str().unwrap(),
    ]);
    assert!(!cli(&data, ids[0].0, &apply).status.success());
    assert!(!data.join("maintenance").exists());
    assert!(!data.join("logs").exists());
    let storage = Storage::open(&data, &project).unwrap();
    for (id, _) in &ids {
        assert!(storage.get_session(*id).is_ok());
        assert!(
            data.join("sessions")
                .join(id.to_string())
                .join("events.jsonl")
                .exists()
        );
    }
    assert!(changed.exists());
    assert!(storage.get_session(keep).is_ok());
}
