use super::*;
use std::process::Command;

#[test]
fn session_retention_dependencies_embedded_uuid_spellings_are_not_missed() {
    let id = Uuid::new_v4();
    let ids = [id].into();
    let lookup = IdIndex::new(&ids);
    for text in [
        format!("session-{id}.json"),
        format!("prefixaa{}ffsuffix", id.simple()),
        format!("{{{}}}", id.to_string().to_uppercase()),
        format!("other/{}", id.simple()),
    ] {
        let mut output = BTreeSet::new();
        let mut budget = Budget { rows: 0, bytes: 0 };
        mentions(text.as_bytes(), &lookup, &mut output, &mut budget, 0).unwrap();
        assert_eq!(output, ids, "{text}");
    }
    let mut output = BTreeSet::new();
    raw_mentions(Uuid::new_v4().to_string().as_bytes(), &lookup, &mut output);
    assert!(output.is_empty());
}
#[test]
fn session_retention_dependencies_unknown_trigger_requires_review_without_execution() {
    let (root, data, _workspace, mut storage, source, _consumer) = fixture();
    storage
        .db
        .execute_batch(
            "CREATE TRIGGER extension_probe AFTER DELETE ON sessions BEGIN SELECT 1; END;",
        )
        .unwrap();
    ready(&mut storage, source);
    let record = root.path().join("record.zip");
    archive(&storage, source, &record);
    drop(storage);
    let report = session_retention::run(&data, source, Some(&record)).unwrap();
    assert_eq!(report["archive"]["full_record_verified"], true);
    assert!(has(&report, "unknown_schema_requires_review"));
    assert_eq!(
        report["dependencies"]["triggers"],
        json!(["extension_probe"])
    );
    assert_eq!(report["source_mutated"], false);
}

use tokio_util::sync::CancellationToken;

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Storage, Uuid, Uuid) {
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
    (root, data, workspace, storage, source, consumer)
}
fn ready(storage: &mut Storage, id: Uuid) {
    storage
        .set_control(id, ControlFlag::UserStopped, true)
        .unwrap();
    storage
        .apply_session_action(id, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
}
fn archive(storage: &Storage, id: Uuid, path: &Path) {
    let record =
        crate::bundle::build_export(storage, id, Default::default(), &CancellationToken::new())
            .unwrap();
    private_file(path)
        .unwrap()
        .write_all(&record.bytes)
        .unwrap();
}
fn backup(data: &Path, path: &Path) {
    let out = Command::new("python3")
        .arg("-B")
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
        .args(["backup", "--data-dir"])
        .arg(data)
        .arg("--output")
        .arg(path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
fn note(storage: &mut Storage, id: Uuid, payload: Value) -> Uuid {
    let event = Uuid::new_v4();
    assert!(matches!(
        storage.append(EventDraft {
            event_id: event,
            session_id: id,
            kind: "audit.note".into(),
            created_at: now_timestamp(),
            payload
        }),
        AppendOutcome::Committed(_)
    ));
    event
}
fn has(report: &Value, code: &str) -> bool {
    report["blockers"]
        .as_array()
        .unwrap()
        .contains(&json!(code))
}
#[test]
fn session_retention_dependencies_own_rows_do_not_create_external_references_and_remain_read_only()
{
    let (root, data, workspace, mut storage, source, _consumer) = fixture();
    storage
        .enqueue_input(source, Uuid::new_v4(), &format!("self reference {source}"))
        .unwrap();
    ready(&mut storage, source);
    let record = root.path().join("record.zip");
    archive(&storage, source, &record);
    let before = fs::read(storage.journal_path(source)).unwrap();
    drop(storage);
    let report = session_retention::run(&data, source, Some(&record)).unwrap();
    assert_eq!(report["checks_passed"], true, "{report}");
    assert_eq!(report["dependencies"]["owned_rows"]["sessions"], 1);
    assert_eq!(report["dependencies"]["owned_rows"]["inputs"], 1);
    assert_eq!(report["dependencies"]["owned_rows"]["operations"], 1);
    assert_eq!(report["dependencies"]["release_authority"], false);
    assert_eq!(
        report["dependencies"]["external_database_mentions"],
        json!([])
    );
    assert_eq!(report["dependencies"]["incoming_history"], json!([]));
    assert_eq!(
        session_retention::run(&data, source, Some(&record)).unwrap(),
        report
    );
    assert!(!data.join("maintenance").exists());
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(fs::read(storage.journal_path(source)).unwrap(), before);
}
#[test]
fn session_retention_dependencies_revoked_and_deleted_history_consumer_still_preserves_source() {
    let (root, data, _workspace, mut storage, source, consumer) = fixture();
    let workspace = storage.workspace_id;
    storage.append(EventDraft {
        event_id: Uuid::new_v4(),
        session_id: consumer,
        kind: "audit.note".into(),
        created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true),
        payload: json!({
            "action": crate::history_access::AUDIT_ACTION,
            "version": 2,
            "workspace_id": workspace,
            "consumer_session_id": consumer,
            "source_session_ids": [source],
            "source_permissions": [crate::history_access::SourcePermission::new(
                source,
                crate::history_access::ReadTarget::SessionHistory,
            )],
            "grant_ids": [Uuid::new_v4()],
            "run_id": Uuid::new_v4(),
            "step_id": Uuid::new_v4(),
            "call_id": Uuid::new_v4(),
            "method": "history.search",
            "result_bytes": 128,
            "result_sha256": "a".repeat(64),
        }),
    });
    ready(&mut storage, consumer);
    ready(&mut storage, source);
    let record = root.path().join("record.zip");
    archive(&storage, source, &record);
    drop(storage);
    let report = session_retention::run(&data, source, Some(&record)).unwrap();
    assert_eq!(report["archive"]["full_record_verified"], true);
    assert!(has(&report, "retained_history_consumers"));
    assert_eq!(
        report["dependencies"]["incoming_history"][0]["consumer_session_id"],
        json!(consumer)
    );
    assert!(has(&report, "external_journal_mentions_require_review"));
    assert_eq!(report["checks_passed"], false);
}
#[test]
fn session_retention_dependencies_external_default_and_composite_foreign_keys_survive_valid_backup()
{
    for composite in [false, true] {
        let (root, data, _workspace, mut storage, source, _consumer) = fixture();
        if composite {
            let input = storage
                .enqueue_input(source, Uuid::new_v4(), "pending input")
                .unwrap();
            storage.db.execute_batch("CREATE UNIQUE INDEX fixture_input_scope ON inputs(id,session_id);
                CREATE TABLE extension_pointer(input_id TEXT, session_id TEXT, FOREIGN KEY(input_id,session_id) REFERENCES inputs(id,session_id));").unwrap();
            storage
                .db
                .execute(
                    "INSERT INTO extension_pointer VALUES (?1,?2)",
                    params![input.id.to_string(), source.to_string()],
                )
                .unwrap();
        } else {
            storage
                .db
                .execute_batch(
                    "CREATE TABLE extension_pointer(origin_session TEXT REFERENCES sessions);",
                )
                .unwrap();
            storage
                .db
                .execute(
                    "INSERT INTO extension_pointer VALUES (?1)",
                    [source.to_string()],
                )
                .unwrap();
        }
        ready(&mut storage, source);
        drop(storage);
        let copy = root.path().join("backup");
        backup(&data, &copy);
        let report = session_retention::run_with_backup(&data, source, None, Some(&copy)).unwrap();
        assert_eq!(report["backup"]["current_data_verified"], true);
        assert!(has(&report, "external_relational_references"), "{report}");
        assert!(has(&report, "unknown_schema_requires_review"));
        assert_eq!(
            report["dependencies"]["external_foreign_keys"][0]["rows"],
            1
        );
        assert_eq!(report["checks_passed"], false);
    }
}
#[test]
fn session_retention_dependencies_nested_kb_receipts_match_event_ids_without_disclosing_text() {
    let (root, data, _workspace, mut storage, source, _consumer) = fixture();
    let event = note(
        &mut storage,
        source,
        json!({"action":"fixture","note":"source fact"}),
    );
    let text = event.to_string().to_uppercase();
    let first = text.chars().next().unwrap();
    let encoded = text.replacen(first, &format!("\\u{:04x}", first as u32), 1);
    let inner =
        format!("{{\"source\":\"{encoded}\",\"note\":\"never-print-this-knowledge-body\"}}");
    let body = serde_json::to_string(&json!({"nested":inner})).unwrap();
    storage.db.execute_batch("CREATE TABLE IF NOT EXISTS kb_ops(operation_id TEXT PRIMARY KEY, scope_id TEXT, kind TEXT, digest TEXT, result_json TEXT, created_at TEXT);").unwrap();
    storage.db.execute("INSERT INTO kb_ops(operation_id,scope_id,kind,digest,result_json,created_at) VALUES (?1,?2,'fixture',?3,?4,?5)",
        params![Uuid::new_v4().to_string(),storage.workspace_id.to_string(),"1".repeat(64),body,now_timestamp()]).unwrap();
    ready(&mut storage, source);
    let record = root.path().join("record.zip");
    archive(&storage, source, &record);
    drop(storage);
    let report = session_retention::run(&data, source, Some(&record)).unwrap();
    assert!(
        has(&report, "external_database_mentions_require_review"),
        "{report}"
    );
    let rows = report["dependencies"]["external_database_mentions"]
        .as_array()
        .unwrap();
    assert!(
        rows.iter().any(|r| r["table"] == "kb_ops"
            && r["identifiers"].as_array().unwrap().contains(&json!(event)))
    );
    assert!(
        !report
            .to_string()
            .contains("never-print-this-knowledge-body")
    );
    assert_eq!(report["dependencies"]["unknown_tables"], json!([]));
}
#[test]
fn session_retention_dependencies_plan_and_recovery_fragments_require_complete_backup() {
    let (root, data, _workspace, mut storage, source, _consumer) = fixture();
    storage
        .db
        .execute(
            "INSERT INTO session_plans(session_id) VALUES (?1)",
            [source.to_string()],
        )
        .unwrap();
    ready(&mut storage, source);
    let partial = storage
        .journal_path(source)
        .parent()
        .unwrap()
        .join(format!("events.partial-{}.bin", Uuid::new_v4()));
    private_file(&partial)
        .unwrap()
        .write_all(b"unreconstructed evidence")
        .unwrap();
    let record = root.path().join("record.zip");
    archive(&storage, source, &record);
    drop(storage);
    let report = session_retention::run(&data, source, Some(&record)).unwrap();
    assert_eq!(report["archive"]["full_record_verified"], true);
    assert!(has(
        &report,
        "additional_business_state_outside_record_archive"
    ));
    assert!(has(&report, "recovery_evidence_requires_full_backup"));
    assert_eq!(
        report["dependencies"]["record_missing_tables"]["session_plans"],
        1
    );
    let copy = root.path().join("backup");
    backup(&data, &copy);
    let complete = session_retention::run_with_backup(&data, source, None, Some(&copy)).unwrap();
    assert_eq!(complete["checks_passed"], true, "{complete}");
    assert_eq!(
        complete["dependencies"]["recovery_evidence"][0]["bytes"],
        24
    );
    assert_eq!(fs::read(partial).unwrap(), b"unreconstructed evidence");
}
#[test]
fn session_retention_dependencies_cross_workspace_journal_mentions_preserve_reference() {
    let (root, data, _workspace, mut storage, source, _consumer) = fixture();
    let event = note(
        &mut storage,
        source,
        json!({"action":"fixture","note":"source trace"}),
    );
    ready(&mut storage, source);
    let record = root.path().join("record.zip");
    archive(&storage, source, &record);
    drop(storage);
    let second = root.path().join("second-project");
    fs::create_dir(&second).unwrap();
    let mut other = Storage::open(&data, &second).unwrap();
    let workspace = other.workspace_id;
    let consumer = other
        .create_session(Uuid::new_v4(), "different workspace")
        .unwrap()
        .id;
    note(
        &mut other,
        consumer,
        json!({"action":"fixture","reference":event.simple().to_string(),"private":"do-not-return-journal-body"}),
    );
    ready(&mut other, consumer);
    drop(other);
    let report = session_retention::run(&data, source, Some(&record)).unwrap();
    assert!(
        has(&report, "external_journal_mentions_require_review"),
        "{report}"
    );
    let rows = report["dependencies"]["external_journal_mentions"]
        .as_array()
        .unwrap();
    assert!(
        rows.iter()
            .any(|r| r["consumer_session_id"] == json!(consumer)
                && r["workspace_id"] == json!(workspace))
    );
    assert!(!report.to_string().contains("do-not-return-journal-body"));
}
#[test]
fn session_retention_dependencies_malformed_provenance_fails_and_restores_offline_cache() {
    let (_root, data, _workspace, mut storage, source, consumer) = fixture();
    note(
        &mut storage,
        consumer,
        json!({"action":crate::history_access::AUDIT_ACTION,"version":3}),
    );
    ready(&mut storage, source);
    drop(storage);
    let mut storage = retention::open_offline(&data).unwrap();
    storage
        .db
        .execute_batch("BEGIN DEFERRED TRANSACTION")
        .unwrap();
    let target = storage.find_session(source).unwrap().unwrap();
    storage.workspace_id = target.workspace_id;
    session_retention::load_boundary(&mut storage, &target).unwrap();
    let old = storage.boundaries.keys().copied().collect::<BTreeSet<_>>();
    assert!(inspect(&mut storage, source).is_err());
    assert_eq!(storage.workspace_id, target.workspace_id);
    assert_eq!(
        storage.boundaries.keys().copied().collect::<BTreeSet<_>>(),
        old
    );
}
#[test]
fn session_retention_dependencies_scan_budget_refuses_partial_results() {
    let id = Uuid::new_v4();
    let ids = [id].into();
    let mut found = BTreeSet::new();
    let mut budget = Budget {
        rows: 0,
        bytes: MAX_BYTES - 1,
    };
    assert!(
        mentions(
            id.to_string().as_bytes(),
            &IdIndex::new(&ids),
            &mut found,
            &mut budget,
            0
        )
        .is_err()
    );
    assert!(found.is_empty());
    let mut budget = Budget {
        rows: MAX_ROWS,
        bytes: 0,
    };
    assert!(budget.row().is_err());
}

fn partial(storage: &Storage, session: Uuid, bytes: &[u8]) -> PathBuf {
    let path = storage
        .journal_path(session)
        .parent()
        .unwrap()
        .join(format!("events.partial-{}.bin", Uuid::new_v4()));
    let mut file = private_file(&path).unwrap();
    file.write_all(bytes).unwrap();
    file.sync_all().unwrap();
    path
}
#[test]
fn session_retention_recovery_external_tail_blocks_both_preservation_modes_without_disclosure() {
    for encoded in [false, true] {
        let (root, data, _workspace, mut storage, source, consumer) = fixture();
        let event = storage.events(source, 0, 100).unwrap()[0].event_id;
        ready(&mut storage, source);
        ready(&mut storage, consumer);
        let source_text = if encoded {
            source
                .to_string()
                .chars()
                .map(|c| format!("\\u{:04x}", c as u32))
                .collect::<String>()
        } else {
            source.to_string()
        };
        let content = format!(
            "{{\"private\":\"do-not-disclose-tail-content\",\"source\":\"{source_text}\",\"event\":\"{event}\",\"unfinished\":"
        );
        let path = partial(&storage, consumer, content.as_bytes());
        let archive_path = root.path().join("source.zip");
        archive(&storage, source, &archive_path);
        let journal = storage.journal_path(source);
        let before = fs::read(&journal).unwrap();
        drop(storage);
        let copy = root.path().join("backup");
        backup(&data, &copy);
        for (record, full) in [
            (Some(archive_path.as_path()), None),
            (None, Some(copy.as_path())),
        ] {
            let report = crate::storage::retire_session(&data, source, record, full, None).unwrap();
            assert_eq!(report["checks_passed"], false);
            assert!(has(&report, "external_recovery_mentions_require_review"));
            let findings = report["dependencies"]["external_recovery_mentions"]
                .as_array()
                .unwrap();
            assert_eq!(findings.len(), 1);
            assert_eq!(findings[0]["consumer_session_id"], json!(consumer));
            assert!(
                findings[0]["identifiers"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(source))
            );
            assert!(
                findings[0]["identifiers"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(event))
            );
            assert_eq!(
                findings[0]["file_sha256"],
                format!("{:x}", Sha256::digest(content.as_bytes()))
            );
            assert!(!report.to_string().contains("do-not-disclose-tail-content"));
            assert_eq!(
                crate::storage::retire_session(&data, source, record, full, None).unwrap(),
                report
            );
            assert!(
                crate::storage::retire_session(
                    &data,
                    source,
                    record,
                    full,
                    report["plan_id"].as_str()
                )
                .is_err()
            );
            assert!(!data.join("maintenance").exists());
        }
        assert_eq!(fs::read(&journal).unwrap(), before);
        assert_eq!(fs::read(&path).unwrap(), content.as_bytes());
    }
}
#[test]
fn session_retention_recovery_cross_workspace_owned_identifier_preserves_source() {
    let (root, data, _workspace, mut storage, source, _consumer) = fixture();
    let input = storage
        .enqueue_input(source, Uuid::new_v4(), "owned input")
        .unwrap();
    ready(&mut storage, source);
    let record = root.path().join("record.zip");
    archive(&storage, source, &record);
    drop(storage);
    let other = root.path().join("other");
    fs::create_dir(&other).unwrap();
    let mut storage = Storage::open(&data, &other).unwrap();
    let consumer = storage
        .create_session(Uuid::new_v4(), "other consumer")
        .unwrap()
        .id;
    let workspace = storage.workspace_id;
    ready(&mut storage, consumer);
    partial(
        &storage,
        consumer,
        format!(
            "unfinished ownership reference: prefixaa{}ffsuffix",
            input.id.simple().to_string().to_uppercase()
        )
        .as_bytes(),
    );
    drop(storage);
    fs::remove_dir(&other).unwrap();
    let report = session_retention::run(&data, source, Some(&record)).unwrap();
    let findings = &report["dependencies"]["external_recovery_mentions"];
    assert_eq!(findings[0]["workspace_id"], json!(workspace));
    assert_eq!(findings[0]["consumer_session_id"], json!(consumer));
    assert!(
        findings[0]["identifiers"]
            .as_array()
            .unwrap()
            .contains(&json!(input.id))
    );
    assert!(has(&report, "external_recovery_mentions_require_review"));
    assert!(!data.join("maintenance").exists());
}
#[test]
fn session_retention_recovery_unsafe_or_oversized_tail_restores_original_read_boundary() {
    use std::os::unix::fs::symlink;
    for variant in ["large", "symlink", "hardlink", "unknown"] {
        let (root, _data, _workspace, mut storage, source, consumer) = fixture();
        let directory = storage
            .journal_path(consumer)
            .parent()
            .unwrap()
            .to_path_buf();
        let path = directory.join(format!("events.partial-{}.bin", Uuid::new_v4()));
        match variant {
            "large" => {
                private_file(&path)
                    .unwrap()
                    .set_len(MAX_LINE_BYTES as u64 + 1)
                    .unwrap();
            }
            "symlink" | "hardlink" => {
                let outside = root.path().join("outside");
                private_file(&outside)
                    .unwrap()
                    .write_all(source.to_string().as_bytes())
                    .unwrap();
                if variant == "symlink" {
                    symlink(&outside, &path).unwrap();
                } else {
                    fs::hard_link(&outside, &path).unwrap();
                }
            }
            "unknown" => {
                private_file(&directory.join("unrecognized.bin")).unwrap();
            }
            _ => unreachable!(),
        }
        let workspace = storage.workspace_id;
        let saved: BTreeSet<_> = storage.boundaries.keys().copied().collect();
        assert!(inspect(&mut storage, source).is_err(), "{variant}");
        assert_eq!(storage.workspace_id, workspace);
        assert_eq!(
            storage.boundaries.keys().copied().collect::<BTreeSet<_>>(),
            saved
        );
    }
}
#[test]
fn session_retention_recovery_truncated_unicode_mentions_remain_bounded_and_conservative() {
    let id = Uuid::new_v4();
    let ids = [id].into();
    let index = IdIndex::new(&ids);
    for slash_count in [1, 2, 4] {
        let encoded = id
            .to_string()
            .to_uppercase()
            .chars()
            .map(|c| format!("{}u{:04x}", "\\".repeat(slash_count), c as u32))
            .collect::<String>();
        let bytes = format!("{{\"truncated\":\"{encoded}");
        let mut found = BTreeSet::new();
        let mut budget = Budget { rows: 0, bytes: 0 };
        recovery_mentions(bytes.as_bytes(), &index, &mut found, &mut budget).unwrap();
        assert_eq!(found, ids);
    }
    let mut budget = Budget {
        rows: 0,
        bytes: MAX_BYTES,
    };
    let mut found = BTreeSet::new();
    assert!(recovery_mentions(id.to_string().as_bytes(), &index, &mut found, &mut budget).is_err());
}

#[test]
fn session_retention_group_dependencies_exclude_only_selected_consumer_owners() {
    let (_root, _data, _workspace, mut storage, source, consumer) = fixture();
    storage
        .enqueue_input(source, Uuid::new_v4(), &format!("peer {consumer}"))
        .unwrap();
    storage
        .enqueue_input(consumer, Uuid::new_v4(), &format!("source {source}"))
        .unwrap();
    note(
        &mut storage,
        source,
        json!({"action":"group_fixture","peer":consumer}),
    );
    note(
        &mut storage,
        consumer,
        json!({"action":"group_fixture","source":source}),
    );
    partial(
        &storage,
        source,
        format!("partial peer {consumer}").as_bytes(),
    );
    partial(
        &storage,
        consumer,
        format!("partial source {source}").as_bytes(),
    );
    let members = [source, consumer].into();
    let single = inspect(&mut storage, source).unwrap();
    assert!(
        !single["external_database_mentions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !single["external_journal_mentions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !single["external_recovery_mentions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let grouped = inspect_selected(&mut storage, source, &members).unwrap();
    for field in [
        "external_database_mentions",
        "external_journal_mentions",
        "external_recovery_mentions",
        "external_foreign_keys",
        "incoming_history",
    ] {
        assert_eq!(grouped[field], json!([]), "{field}: {grouped}");
    }
    assert_eq!(grouped["owned_rows"]["inputs"], 1);
    assert_eq!(grouped["recovery_evidence"].as_array().unwrap().len(), 1);
    let outside = storage
        .create_session(Uuid::new_v4(), "outside group")
        .unwrap()
        .id;
    storage
        .enqueue_input(
            outside,
            Uuid::new_v4(),
            &format!("both {source} {consumer}"),
        )
        .unwrap();
    note(
        &mut storage,
        outside,
        json!({"action":"group_fixture","source":source}),
    );
    partial(&storage, outside, format!("unfinished {source}").as_bytes());
    let saved: BTreeSet<_> = storage.boundaries.keys().copied().collect();
    let workspace = storage.workspace_id;
    let blocked = inspect_selected(&mut storage, source, &members).unwrap();
    assert!(
        !blocked["external_database_mentions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        blocked["external_journal_mentions"][0]["consumer_session_id"],
        json!(outside)
    );
    assert_eq!(
        blocked["external_recovery_mentions"][0]["consumer_session_id"],
        json!(outside)
    );
    assert_eq!(storage.workspace_id, workspace);
    assert_eq!(
        storage.boundaries.keys().copied().collect::<BTreeSet<_>>(),
        saved
    );
}
#[test]
fn session_retention_group_dependencies_keep_external_foreign_keys_and_consuming_ownership() {
    let (_root, _data, _workspace, mut storage, source, consumer) = fixture();
    let source_team = storage.ensure_team(source).unwrap().id;
    let consumer_team = storage.ensure_team(consumer).unwrap().id;
    let source_task = Uuid::new_v4();
    let consumer_task = Uuid::new_v4();
    for (task, team) in [(source_task, source_team), (consumer_task, consumer_team)] {
        storage.db.execute("INSERT INTO team_tasks(id,team_id,subject,status,created_at,updated_at) VALUES(?1,?2,'group fixture','pending',?3,?3)",
            params![task.to_string(),team.to_string(),now_timestamp()]).unwrap();
    }
    storage
        .db
        .execute(
            "INSERT INTO team_task_dependencies VALUES(?1,?2)",
            params![consumer_task.to_string(), source_task.to_string()],
        )
        .unwrap();
    let single = inspect(&mut storage, source).unwrap();
    assert_eq!(single["owned_rows"]["team_task_dependencies"], 0);
    assert!(
        single["external_foreign_keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["table"] == "team_task_dependencies")
    );
    let members = [source, consumer].into();
    let grouped = inspect_selected(&mut storage, source, &members).unwrap();
    assert_eq!(grouped["external_foreign_keys"], json!([]));
    assert_eq!(grouped["owned_rows"]["team_task_dependencies"], 0);
    assert_eq!(
        inspect_selected(&mut storage, consumer, &members).unwrap()["owned_rows"]["team_task_dependencies"],
        1
    );
    let outside = storage
        .create_session(Uuid::new_v4(), "external team")
        .unwrap()
        .id;
    let team = storage.ensure_team(outside).unwrap().id;
    let task = Uuid::new_v4();
    storage.db.execute("INSERT INTO team_tasks(id,team_id,subject,status,created_at,updated_at) VALUES(?1,?2,'external fixture','pending',?3,?3)",
        params![task.to_string(),team.to_string(),now_timestamp()]).unwrap();
    storage
        .db
        .execute(
            "INSERT INTO team_task_dependencies VALUES(?1,?2)",
            params![task.to_string(), source_task.to_string()],
        )
        .unwrap();
    let blocked = inspect_selected(&mut storage, source, &members).unwrap();
    assert!(
        blocked["external_foreign_keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["table"] == "team_task_dependencies" && f["rows"] == 1)
    );
}
#[test]
fn session_retention_group_dependencies_validate_the_complete_selection() {
    let (_root, _data, _workspace, mut storage, source, consumer) = fixture();
    assert_eq!(
        inspect(&mut storage, source).unwrap(),
        inspect_selected(&mut storage, source, &[source].into()).unwrap()
    );
    let mut oversized: BTreeSet<_> = (0..MAX_RELEASE_SESSIONS).map(|_| Uuid::new_v4()).collect();
    oversized.insert(source);
    for members in [
        BTreeSet::new(),
        [consumer].into(),
        [source, Uuid::nil()].into(),
        [source, Uuid::new_v4()].into(),
        oversized,
    ] {
        assert!(inspect_selected(&mut storage, source, &members).is_err());
    }
}

#[test]
fn session_retention_dependencies_v31_grants_do_not_block_normal_retirement() {
    let (root, data, workspace, mut storage, source, consumer) = fixture();
    storage
        .db
        .execute(
            "INSERT INTO session_history_grants VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                Uuid::new_v4().to_string(),
                storage.workspace_id.to_string(),
                consumer.to_string(),
                source.to_string(),
                Uuid::new_v4().to_string(),
                Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true),
            ],
        )
        .unwrap();
    ready(&mut storage, source);
    let remaining: i64 = storage
        .db
        .query_row("SELECT count(*) FROM session_history_grants", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(remaining, 0);
    let record = root.path().join("record.zip");
    archive(&storage, source, &record);
    drop(storage);
    let preview =
        crate::storage::session_retirement::run(&data, source, Some(&record), None, None).unwrap();
    assert_eq!(preview["checks_passed"], true, "{preview}");
    let retired = crate::storage::session_retirement::run(
        &data,
        source,
        Some(&record),
        None,
        preview["plan_id"].as_str(),
    )
    .unwrap();
    assert_eq!(retired["cleanup_completed"], true);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert!(storage.get_session(source).is_err());
    assert!(storage.get_session(consumer).is_ok());
}

#[test]
fn session_retention_dependencies_v31_replaced_or_missing_grant_trigger_blocks_release() {
    for replaced in [false, true] {
        let (root, data, _, mut storage, source, _) = fixture();
        ready(&mut storage, source);
        storage
            .db
            .execute_batch("DROP TRIGGER session_history_grants_session_retired;")
            .unwrap();
        if replaced {
            storage.db.execute_batch("CREATE TRIGGER session_history_grants_session_retired AFTER UPDATE OF lifecycle ON session_metadata BEGIN SELECT 1; END;").unwrap();
        }
        let record = root.path().join("record.zip");
        archive(&storage, source, &record);
        drop(storage);
        let report = session_retention::run(&data, source, Some(&record)).unwrap();
        assert!(has(&report, "unknown_schema_requires_review"));
        assert_eq!(
            report["dependencies"]["triggers"],
            json!(["session_history_grants_session_retired"])
        );
    }
}

#[test]
fn session_retention_dependencies_v31_preserves_unexpected_grant_rows_and_team_modes() {
    let (root, data, _, mut storage, source, consumer) = fixture();
    ready(&mut storage, source);
    // Simulate a malformed old writer, not a grant issuable via the runtime.
    storage
        .db
        .execute(
            "INSERT INTO session_history_grants VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                Uuid::new_v4().to_string(),
                storage.workspace_id.to_string(),
                consumer.to_string(),
                source.to_string(),
                Uuid::new_v4().to_string(),
                now_timestamp()
            ],
        )
        .unwrap();
    storage
        .db
        .execute(
            "INSERT INTO session_team_modes VALUES (?1,1)",
            [source.to_string()],
        )
        .unwrap();
    let record = root.path().join("record.zip");
    archive(&storage, source, &record);
    drop(storage);
    let report = session_retention::run(&data, source, Some(&record)).unwrap();
    assert!(has(&report, "external_relational_references"), "{report}");
    assert!(!has(&report, "unknown_schema_requires_review"));
    assert_eq!(
        report["dependencies"]["owned_rows"]["session_team_modes"],
        1
    );
    assert_eq!(
        report["dependencies"]["record_missing_tables"]["session_team_modes"],
        1
    );
}
