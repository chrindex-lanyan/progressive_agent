use super::*;
use std::os::unix::fs::symlink;
use std::process::Command;

struct Fixture {
    root: tempfile::TempDir,
    data: PathBuf,
    workspace: PathBuf,
    store: Option<Storage>,
    ids: Vec<Uuid>,
    keep: Uuid,
    creations: BTreeMap<Uuid, (Uuid, String)>,
    shared: AssetRef,
    task: Uuid,
    expected_ids: BTreeSet<Uuid>,
    workspaces: BTreeMap<Uuid, Uuid>,
}
fn ready(store: &mut Storage, id: Uuid) {
    store
        .set_control(id, ControlFlag::UserStopped, true)
        .unwrap();
    store
        .apply_session_action(id, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
}
fn note(store: &mut Storage, id: Uuid, payload: Value) {
    assert!(matches!(
        store.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: id,
            kind: "audit.note".into(),
            created_at: now_timestamp(),
            payload
        }),
        AppendOutcome::Committed(_)
    ));
}
fn partial(store: &Storage, id: Uuid, bytes: &[u8]) {
    let path = store
        .journal_path(id)
        .parent()
        .unwrap()
        .join(format!("events.partial-{}.bin", Uuid::new_v4()));
    let mut file = private_file(&path).unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
}
fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("project");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("keep"), b"project").unwrap();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let mut ids = Vec::new();
    let mut creations = BTreeMap::new();
    let mut workspaces = BTreeMap::new();
    for title in ["source-a", "source-b"] {
        let operation = Uuid::new_v4();
        let info = store.create_session(operation, title).unwrap();
        ids.push(info.id);
        creations.insert(info.id, (operation, title.to_owned()));
        workspaces.insert(info.id, info.workspace_id);
    }
    let (a, b) = (ids[0], ids[1]);
    let keep = store
        .create_session(Uuid::new_v4(), "unselected")
        .unwrap()
        .id;
    let shared = store.put_asset(b"group shared evidence").unwrap();
    store
        .enqueue_input(a, Uuid::new_v4(), &format!("peer {b}"))
        .unwrap();
    store
        .enqueue_input(b, Uuid::new_v4(), &format!("peer {a}"))
        .unwrap();
    note(
        &mut store,
        a,
        json!({"action":"group_fixture","peer":b,"asset":shared}),
    );
    note(
        &mut store,
        b,
        json!({"action":"group_fixture","peer":a,"asset":shared}),
    );
    partial(&store, a, format!("recovered peer {b}").as_bytes());
    let source_team = store.ensure_team(a).unwrap().id;
    let consumer_team = store.ensure_team(b).unwrap().id;
    let task = Uuid::new_v4();
    let consumer_task = Uuid::new_v4();
    for (id, team) in [(task, source_team), (consumer_task, consumer_team)] {
        store.db.execute("INSERT INTO team_tasks(id,team_id,subject,status,created_at,updated_at) VALUES(?1,?2,'group fixture','pending',?3,?3)",
            params![id.to_string(),team.to_string(),now_timestamp()]).unwrap();
    }
    store
        .db
        .execute(
            "INSERT INTO team_task_dependencies VALUES(?1,?2)",
            params![consumer_task.to_string(), task.to_string()],
        )
        .unwrap();
    for id in &ids {
        ready(&mut store, *id);
    }
    let mut expected_ids = BTreeSet::new();
    for id in &ids {
        expected_ids.extend(scope(&store, *id).unwrap().ids);
    }
    ids.sort();
    Fixture {
        root,
        data,
        workspace,
        store: Some(store),
        ids,
        keep,
        creations,
        shared,
        task,
        expected_ids,
        workspaces,
    }
}
fn script(args: &[&str]) {
    let output = Command::new("python3")
        .arg("-B")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
impl Fixture {
    fn backup(&mut self, name: &str) -> PathBuf {
        drop(self.store.take());
        let copy = self.root.path().join(name);
        script(&[
            "backup",
            "--data-dir",
            self.data.to_str().unwrap(),
            "--output",
            copy.to_str().unwrap(),
        ]);
        copy
    }
    fn plan(&self, copy: &Path) -> String {
        let report = run(&self.data, &self.ids, Some(copy), None).unwrap();
        assert_eq!(report["retirement_available"], true, "{report}");
        report["plan_id"].as_str().unwrap().to_owned()
    }
    fn apply(&self, copy: &Path, plan: &str) -> Value {
        run(&self.data, &self.ids, Some(copy), Some(plan)).unwrap()
    }
}
fn file_state(data: &Path, ids: &[Uuid]) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for id in ids {
        let path = data.join("sessions").join(id.to_string());
        if !path.exists() {
            continue;
        }
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            files.insert(
                format!("{id}/{}", entry.file_name().to_str().unwrap()),
                fs::read(entry.path()).unwrap(),
            );
        }
    }
    files
}
fn all_released(store: &Storage, ids: &[Uuid]) {
    for id in ids {
        assert!(store.find_session(*id).unwrap().is_none());
        assert!(receipt(store, *id).unwrap().is_some());
    }
}

#[test]
fn session_retirement_group_atomic_cycle_reserves_overlaps_and_leaves_independent_gc() {
    let mut f = fixture();
    let copy = f.backup("backup");
    for id in &f.ids {
        let report = crate::storage::retire_session(&f.data, *id, None, Some(&copy), None).unwrap();
        assert_eq!(report["checks_passed"], false);
    }
    let plan = f.plan(&copy);
    let mut reversed = f.ids.clone();
    reversed.reverse();
    assert_eq!(
        run(&f.data, &reversed, Some(&copy), None).unwrap()["plan_id"],
        plan
    );
    assert!(!f.data.join("maintenance").exists());
    let done = f.apply(&copy, &plan);
    assert_eq!(done["cleanup_completed"], true);
    assert_eq!(done["assets_collected"], 0);
    assert!(file_state(&f.data, &f.ids).is_empty());
    assert_eq!(fs::read(f.workspace.join("keep")).unwrap(), b"project");
    let mut store = Storage::open(&f.data, &f.workspace).unwrap();
    all_released(&store, &f.ids);
    assert!(store.get_session(f.keep).is_ok());
    assert!(store.read_asset(&f.shared).is_ok());
    let reserved: BTreeSet<Uuid> = store
        .db
        .prepare("SELECT id FROM retired_operation_ids ORDER BY id")
        .unwrap()
        .query_map([], |r| uuid_column(r, 0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(reserved, f.expected_ids);
    for (id, (operation, title)) in &f.creations {
        assert!(store.create_session(*operation, title).is_err());
        assert!(store.enqueue_input(f.keep, *id, "reused session").is_err());
    }
    assert!(store.enqueue_input(f.keep, f.task, "reused task").is_err());
    drop(store);
    assert_eq!(
        run(&f.data, &f.ids, None, None).unwrap()["action"],
        "already_retired"
    );
    for id in &f.ids {
        assert_eq!(
            crate::storage::retire_session(&f.data, *id, None, None, None).unwrap()["action"],
            "already_retired"
        );
    }
    let gc = retention::run(&f.data, None).unwrap();
    assert_eq!(gc["reclaimable_assets"], 1);
    retention::run(&f.data, gc["plan_id"].as_str()).unwrap();
    script(&["verify", "--backup", copy.to_str().unwrap()]);
}

#[test]
fn session_retirement_group_arguments_missing_evidence_and_ineligible_members_never_write() {
    let mut f = fixture();
    let copy = f.backup("backup");
    let mut oversized = f.ids.clone();
    oversized.extend((0..15).map(|_| Uuid::new_v4()));
    for ids in [
        Vec::new(),
        vec![f.ids[0]],
        vec![f.ids[0], f.ids[0]],
        vec![f.ids[0], Uuid::nil()],
        vec![f.ids[0], Uuid::new_v4()],
        oversized,
    ] {
        assert!(run(&f.data, &ids, Some(&copy), None).is_err());
    }
    assert!(
        crate::storage::retire_sessions(
            &f.data,
            &f.ids,
            Some(&f.root.path().join("record.zip")),
            None,
            None
        )
        .is_err()
    );
    assert_eq!(
        run(&f.data, &f.ids, None, None).unwrap()["retirement_available"],
        false
    );
    assert!(run(&f.data, &f.ids, Some(&copy), Some(&"0".repeat(64))).is_err());
    assert!(!f.data.join("maintenance").exists());
    let mut selected = f.ids.clone();
    selected.push(f.keep);
    let active = run(&f.data, &selected, Some(&copy), None).unwrap();
    assert_eq!(active["retirement_available"], false);
    assert!(run(&f.data, &selected, Some(&copy), active["plan_id"].as_str()).is_err());
    let store = Storage::open(&f.data, &f.workspace).unwrap();
    store
        .db
        .execute_batch("ALTER TABLE inputs ADD COLUMN extension TEXT")
        .unwrap();
    drop(store);
    let changed = f.backup("changed-backup");
    let unsupported = run(&f.data, &f.ids, Some(&changed), None).unwrap();
    assert_eq!(unsupported["retirement_available"], false);
    assert!(
        run(
            &f.data,
            &f.ids,
            Some(&changed),
            unsupported["plan_id"].as_str()
        )
        .is_err()
    );
    assert!(!f.data.join("maintenance").exists());
}

#[test]
fn session_retirement_group_precommit_failure_rolls_back_all_members_and_needs_fresh_backup() {
    for staging in [true, false] {
        let mut f = fixture();
        let copy = f.backup("backup");
        let plan = f.plan(&copy);
        let files = file_state(&f.data, &f.ids);
        let hook = if staging {
            Interrupt {
                after_staged: Some(1),
                ..Default::default()
            }
        } else {
            Interrupt {
                before_commit: true,
                ..Default::default()
            }
        };
        assert!(run_inner(&f.data, &f.ids, Some(&copy), Some(&plan), hook).is_err());
        let store = Storage::open(&f.data, &f.workspace).unwrap();
        for id in &f.ids {
            assert!(store.find_session(*id).unwrap().is_some());
            assert!(receipt(&store, *id).unwrap().is_none());
        }
        assert_eq!(
            store
                .db
                .query_row("SELECT count(*) FROM retired_operation_ids", [], |r| r
                    .get::<_, u64>(0))
                .unwrap(),
            0
        );
        drop(store);
        assert_eq!(file_state(&f.data, &f.ids), files);
        assert!(run(&f.data, &f.ids, Some(&copy), None).is_err());
        let fresh = f.backup("fresh-backup");
        let plan = f.plan(&fresh);
        f.apply(&fresh, &plan);
        assert!(file_state(&f.data, &f.ids).is_empty());
    }
}

#[test]
fn session_retirement_group_committed_interruptions_never_auto_cleanup_and_resume_explicitly() {
    for phase in [
        "after_commit",
        "between_members",
        "after_file",
        "before_completion",
    ] {
        let mut f = fixture();
        let copy = f.backup("backup");
        let plan = f.plan(&copy);
        let first = f.ids[0];
        let hook = match phase {
            "after_commit" => Interrupt {
                after_members: Some(0),
                ..Default::default()
            },
            "between_members" => Interrupt {
                after_members: Some(1),
                ..Default::default()
            },
            "after_file" => Interrupt {
                after_file: Some((first, 1)),
                ..Default::default()
            },
            "before_completion" => Interrupt {
                before_completion_commit: Some(first),
                ..Default::default()
            },
            _ => unreachable!(),
        };
        assert!(run_inner(&f.data, &f.ids, Some(&copy), Some(&plan), hook).is_err());
        let remaining = file_state(&f.data, &f.ids);
        let store = Storage::open(&f.data, &f.workspace).unwrap();
        all_released(&store, &f.ids);
        drop(store);
        assert_eq!(file_state(&f.data, &f.ids), remaining);
        assert!(retention::run(&f.data, None).is_err());
        assert!(run(&f.data, &f.ids, Some(&copy), Some(&plan)).is_err());
        let fresh = f.plan(&copy);
        let done = f.apply(&copy, &fresh);
        assert_eq!(done["cleanup_completed"], true);
        assert!(file_state(&f.data, &f.ids).is_empty());
        assert!(retention::run(&f.data, None).is_ok());
    }
}

#[test]
fn session_retirement_group_single_member_resume_keeps_original_group_membership() {
    let mut f = fixture();
    let copy = f.backup("backup");
    let plan = f.plan(&copy);
    assert!(
        run_inner(
            &f.data,
            &f.ids,
            Some(&copy),
            Some(&plan),
            Interrupt {
                after_members: Some(0),
                ..Default::default()
            }
        )
        .is_err()
    );
    let moved = f.root.path().join("moved-original");
    fs::rename(&copy, &moved).unwrap();
    let first = f.ids[0];
    let single = crate::storage::retire_session(&f.data, first, None, Some(&moved), None).unwrap();
    crate::storage::retire_session(
        &f.data,
        first,
        None,
        Some(&moved),
        single["plan_id"].as_str(),
    )
    .unwrap();
    assert!(run(&f.data, &[first, f.keep], Some(&moved), None).is_err());
    let resumed = run(&f.data, &f.ids, Some(&moved), None).unwrap();
    assert_eq!(
        resumed["members"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["action"] == "already_retired")
            .count(),
        1
    );
    f.apply(&moved, resumed["plan_id"].as_str().unwrap());
    assert_eq!(
        run(&f.data, &f.ids, None, None).unwrap()["cleanup_completed"],
        true
    );
}

#[test]
fn session_retirement_group_other_member_corruption_blocks_single_and_group_cleanup() {
    for variant in ["reservation", "intent", "membership"] {
        let mut f = fixture();
        let copy = f.backup("backup");
        let plan = f.plan(&copy);
        assert!(
            run_inner(
                &f.data,
                &f.ids,
                Some(&copy),
                Some(&plan),
                Interrupt {
                    after_members: Some(0),
                    ..Default::default()
                }
            )
            .is_err()
        );
        let files = file_state(&f.data, &f.ids);
        let first = f.ids[0];
        let other = f.ids[1];
        let store = Storage::open(&f.data, &f.workspace).unwrap();
        let other_receipt = receipt(&store, other).unwrap().unwrap();
        let audit = audit_path(&store, other_receipt.operation_id).unwrap();
        match variant {
            "reservation" => {
                store.db.execute("DELETE FROM retired_operation_ids WHERE id=(SELECT id FROM retired_operation_ids WHERE session_id=?1 LIMIT 1)",[other.to_string()]).unwrap();
            }
            "intent" => {
                fs::write(audit.join("intent.json"), b"corrupt").unwrap();
            }
            "membership" => {
                let (mut intent, _): (Intent, String) =
                    read_json(&audit.join("intent.json")).unwrap();
                let mut swapped = vec![other, f.keep];
                swapped.sort();
                intent.assessment["retirement_group"]["session_ids"] = json!(swapped);
                let mut bytes =
                    serde_json::to_vec_pretty(&serde_json::to_value(&intent).unwrap()).unwrap();
                bytes.push(b'\n');
                fs::write(audit.join("intent.json"), bytes).unwrap();
                store
                    .db
                    .execute(
                        "UPDATE session_retirements SET audit_sha256=?2 WHERE session_id=?1",
                        params![other.to_string(), audit_digest(&intent).unwrap()],
                    )
                    .unwrap();
            }
            _ => unreachable!(),
        }
        drop(store);
        assert!(
            crate::storage::retire_session(&f.data, first, None, Some(&copy), None).is_err(),
            "{variant}"
        );
        assert!(
            run(&f.data, &f.ids, Some(&copy), None).is_err(),
            "{variant}"
        );
        assert_eq!(file_state(&f.data, &f.ids), files);
    }
}

#[test]
fn session_retirement_group_pending_and_completed_backup_restores_do_not_resurrect_history() {
    let mut f = fixture();
    let original = f.backup("original");
    let plan = f.plan(&original);
    assert!(
        run_inner(
            &f.data,
            &f.ids,
            Some(&original),
            Some(&plan),
            Interrupt {
                after_members: Some(1),
                ..Default::default()
            }
        )
        .is_err()
    );
    let pending = f.backup("pending");
    let restored = f.root.path().join("restored");
    script(&[
        "restore",
        "--backup",
        pending.to_str().unwrap(),
        "--output",
        restored.to_str().unwrap(),
    ]);
    let store = Storage::open(&restored, &f.workspace).unwrap();
    all_released(&store, &f.ids);
    drop(store);
    let next = run(&restored, &f.ids, Some(&original), None).unwrap();
    assert_ne!(next["plan_id"], plan);
    run(&restored, &f.ids, Some(&original), next["plan_id"].as_str()).unwrap();
    let completed = f.root.path().join("completed");
    script(&[
        "backup",
        "--data-dir",
        restored.to_str().unwrap(),
        "--output",
        completed.to_str().unwrap(),
    ]);
    let again = f.root.path().join("again");
    script(&[
        "restore",
        "--backup",
        completed.to_str().unwrap(),
        "--output",
        again.to_str().unwrap(),
    ]);
    let store = Storage::open(&again, &f.workspace).unwrap();
    all_released(&store, &f.ids);
    drop(store);
    assert_eq!(
        run(&again, &f.ids, None, None).unwrap()["action"],
        "already_retired"
    );
    assert!(file_state(&again, &f.ids).is_empty());
}

#[test]
fn session_retirement_group_external_owners_still_block_even_with_complete_backup() {
    let mut f = fixture();
    let source = f.ids[0];
    let keep = f.keep;
    let store = f.store.as_mut().unwrap();
    store
        .enqueue_input(keep, Uuid::new_v4(), &format!("outside source {source}"))
        .unwrap();
    note(
        store,
        keep,
        json!({"action":"outside_fixture","source":source}),
    );
    partial(store, keep, format!("outside recovery {source}").as_bytes());
    let copy = f.backup("backup");
    let files = file_state(&f.data, &f.ids);
    let preview = run(&f.data, &f.ids, Some(&copy), None).unwrap();
    assert_eq!(preview["backup"]["current_data_verified"], true);
    assert_eq!(preview["retirement_available"], false);
    let source = preview["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["session_id"] == json!(source))
        .unwrap();
    for field in [
        "external_database_mentions",
        "external_journal_mentions",
        "external_recovery_mentions",
    ] {
        assert!(
            !source["dependencies"][field].as_array().unwrap().is_empty(),
            "{field}"
        );
    }
    assert!(run(&f.data, &f.ids, Some(&copy), preview["plan_id"].as_str()).is_err());
    assert_eq!(file_state(&f.data, &f.ids), files);
    assert!(!f.data.join("maintenance").exists());
}

#[test]
fn session_retirement_group_cross_workspace_receipts_keep_each_workspace_identity() {
    let mut f = fixture();
    drop(f.store.take());
    let other = f.root.path().join("other-project");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("keep"), b"other").unwrap();
    let mut store = Storage::open(&f.data, &other).unwrap();
    let info = store
        .create_session(Uuid::new_v4(), "other source")
        .unwrap();
    store
        .enqueue_input(info.id, Uuid::new_v4(), &format!("source {}", f.ids[0]))
        .unwrap();
    ready(&mut store, info.id);
    f.ids.push(info.id);
    f.ids.sort();
    f.workspaces.insert(info.id, info.workspace_id);
    drop(store);
    let copy = f.backup("backup");
    let plan = f.plan(&copy);
    let done = f.apply(&copy, &plan);
    for member in done["members"].as_array().unwrap() {
        let id: Uuid = serde_json::from_value(member["session_id"].clone()).unwrap();
        assert_eq!(member["receipt"]["workspace_id"], json!(f.workspaces[&id]));
    }
    assert_eq!(fs::read(other.join("keep")).unwrap(), b"other");
    let store = Storage::open(&f.data, &f.workspace).unwrap();
    assert!(store.get_session(f.keep).is_ok());
    drop(store);
    assert_eq!(
        run(&f.data, &f.ids, None, None).unwrap()["action"],
        "already_retired"
    );
}

#[test]
fn session_retirement_group_completed_dangling_target_and_changed_selection_are_rejected() {
    let mut f = fixture();
    let copy = f.backup("backup");
    let plan = f.plan(&copy);
    f.apply(&copy, &plan);
    assert!(run(&f.data, &[f.ids[0], f.keep], None, None).is_err());
    let target = f.data.join("sessions").join(f.ids[0].to_string());
    symlink(f.root.path().join("absent"), &target).unwrap();
    assert!(run(&f.data, &f.ids, None, None).is_err());
    assert!(crate::storage::retire_session(&f.data, f.ids[0], None, None, None).is_err());
    assert!(
        fs::symlink_metadata(target)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}
