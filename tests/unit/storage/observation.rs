use super::*;

#[test]
fn observation_tail_checks_every_record_and_retains_a_contiguous_byte_window() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut store = Storage::open(&root.path().join("data"), &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "observation")
        .unwrap()
        .id;
    let mut added = Vec::new();
    for len in [4, 400_000, 400_000, 4] {
        let AppendOutcome::Committed(event) = store.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: session,
            kind: "audit.note".into(),
            created_at: now_timestamp(),
            payload: json!({"text":"x".repeat(len)}),
        }) else {
            panic!("failed to append test event")
        };
        added.push(event);
    }
    let (tail, high_water) = store.event_tail(session, 10).unwrap();
    assert_eq!(high_water, "5");
    assert_eq!(
        tail.iter().map(|e| e.seq.as_str()).collect::<Vec<_>>(),
        ["4", "5"]
    );
    assert_eq!(store.event_tail(session, 1).unwrap().0[0].seq, "5");
    let (first, next, more) = store.event_page(session, 1, 10, true).unwrap();
    assert_eq!(
        first.iter().map(|e| e.seq.as_str()).collect::<Vec<_>>(),
        ["2", "3"]
    );
    assert_eq!((next.as_str(), more), ("3", true));
    let (rest, next, more) = store.event_page(session, 3, 10, true).unwrap();
    assert_eq!(
        rest.iter().map(|e| e.seq.as_str()).collect::<Vec<_>>(),
        ["4", "5"]
    );
    assert_eq!((next.as_str(), more), ("5", false));
    let (empty, next, more) = store.event_page(session, 100, 1, true).unwrap();
    assert!(empty.is_empty());
    assert_eq!((next.as_str(), more), ("100", false));

    let projection_error = |store: &Storage| {
        store
            .visit_observed_journal(session, |_| {
                Err(RpcError::new(CONFLICT, "projection failed"))
            })
            .unwrap_err()
    };
    assert_eq!(projection_error(&store).code, CONFLICT);

    // A fully framed, checksum-valid change before the window is still invalid.
    let path = store.journal_path(session);
    let original = fs::read_to_string(&path).unwrap();
    let mut changed = added.remove(0);
    changed.payload["text"] = json!("changed");
    changed.checksum = Some(event_digest(&changed).unwrap());
    let lines: Vec<_> = original.lines().collect();
    fs::write(
        &path,
        format!(
            "{}\n{}\n{}\n",
            lines[0],
            serde_json::to_string(&changed).unwrap(),
            lines[2..].join("\n")
        ),
    )
    .unwrap();
    assert!(store.event_tail(session, 1).is_err());
    store.clear_journal_caches();
    assert_eq!(
        store
            .verified_transcript_end(session, u64::MAX)
            .unwrap_err()
            .code,
        crate::wire::STORAGE_ERROR
    );
    // A failed projection must still check the remaining journal before returning its error.
    assert_eq!(projection_error(&store).code, crate::wire::STORAGE_ERROR);
    assert!(store.with_live_observation(session, |_, _| Ok(())).is_err());

    fs::write(&path, original.trim_end_matches('\n')).unwrap();
    assert!(store.event_tail(session, 1).is_err());
    fs::write(&path, original).unwrap();
    assert_eq!(store.event_tail(session, 1).unwrap().1, "5");
    assert!(matches!(
        store.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: session,
            kind: "audit.note".into(),
            created_at: now_timestamp(),
            payload: json!({"text":"y".repeat(600_000)}),
        }),
        AppendOutcome::Committed(_)
    ));
    let (oversized, next, more) = store.event_page(session, 5, 10, true).unwrap();
    assert_eq!(oversized.len(), 1);
    assert_eq!((next.as_str(), more), ("6", false));
}

#[test]
fn startup_reconciles_each_journal_once_and_rebuilds_the_complete_index() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let data = root.path().join("data");
    let mut store = Storage::open(&data, &workspace).unwrap();
    let mut sessions = Vec::new();
    for title in ["one", "two"] {
        let session = store.create_session(Uuid::new_v4(), title).unwrap().id;
        let mut events = Vec::new();
        for seq in 2..=65 {
            let AppendOutcome::Committed(event) = store.append(EventDraft {
                event_id: Uuid::new_v4(),
                session_id: session,
                kind: "audit.note".into(),
                created_at: now_timestamp(),
                payload: json!({"seq":seq}),
            }) else {
                panic!("test journal append did not commit");
            };
            events.push(event.event_id);
        }
        sessions.push((session, events));
    }
    // Startup must still rebuild lost cache rows, not skip verification or rely
    // on anything left in event_index from the preceding process.
    store.db.execute("DELETE FROM event_index", []).unwrap();
    drop(store);
    let before = crate::storage::journal_scan_count_for_test();
    let store = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        crate::storage::journal_scan_count_for_test() - before,
        sessions.len()
    );
    for (session, events) in sessions {
        assert_eq!(store.event_count(session).unwrap(), 65);
        for event_id in events {
            assert_eq!(store.indexed_event_owner(event_id).unwrap(), Some(session));
        }
    }
}

#[cfg(unix)]
#[test]
fn startup_does_not_require_a_writable_acknowledged_journal() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let data = root.path().join("data");
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "acknowledged")
        .unwrap()
        .id;
    let path = store.journal_path(session);
    let bytes = fs::read(&path).unwrap();
    drop(store);

    // A verified, durable journal is only read on reopen. The SQLite
    // store remains writable and recovery is still available to other logs.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
    let store = Storage::open(&data, &workspace).unwrap();
    let history = store.events(session, 0, 100).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].kind, "session.created");
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

fn index_rows(store: &Storage) -> Vec<(String, String, String)> {
    let mut statement = store
        .db
        .prepare(
            "SELECT event_id,session_id,seq FROM event_index ORDER BY session_id,length(seq),seq",
        )
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn append_index_note(store: &mut Storage, session: Uuid) -> JournalEvent {
    let AppendOutcome::Committed(event) = store.append(EventDraft {
        event_id: Uuid::new_v4(),
        session_id: session,
        kind: "audit.note".into(),
        created_at: now_timestamp(),
        payload: json!({}),
    }) else {
        panic!("test journal append did not commit");
    };
    event
}

#[test]
fn startup_keeps_verified_index_rows_without_writing_them() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let data = root.path().join("data");
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store.create_session(Uuid::new_v4(), "intact").unwrap().id;
    for _ in 2..=12 {
        append_index_note(&mut store, session);
    }
    let expected = index_rows(&store);
    for action in ["INSERT", "UPDATE", "DELETE"] {
        store
            .db
            .execute_batch(&format!(
                "CREATE TRIGGER reject_index_{action} BEFORE {action} ON event_index
             BEGIN SELECT RAISE(ABORT, 'clean event index rewritten'); END;"
            ))
            .unwrap();
    }
    drop(store);

    let before = crate::storage::journal_scan_count_for_test();
    let store = Storage::open(&data, &workspace).unwrap();
    assert_eq!(crate::storage::journal_scan_count_for_test() - before, 1);
    assert_eq!(index_rows(&store), expected);
}

#[test]
fn startup_repairs_wrong_owners_bad_sequences_and_orphaned_index_rows() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let data = root.path().join("data");
    let mut store = Storage::open(&data, &workspace).unwrap();
    let mut sessions = ["one", "two", "three"]
        .map(|title| store.create_session(Uuid::new_v4(), title).unwrap().id);
    sessions.sort_unstable();
    let [first, second, third] = sessions.map(|session| append_index_note(&mut store, session));
    let expected = index_rows(&store);
    // Same row counts and same sequences, but two IDs are owned by the wrong
    // session. The first session must be repairable while the second still has its ID.
    for (event, session, seq) in [
        (&first, second.session_id, "99"),
        (&second, first.session_id, "2"),
        (&first, second.session_id, "2"),
    ] {
        store
            .db
            .execute(
                "UPDATE event_index SET session_id=?1,seq=?2 WHERE event_id=?3",
                params![session.to_string(), seq, event.event_id.to_string()],
            )
            .unwrap();
    }
    store
        .db
        .execute(
            "UPDATE event_index SET seq=X'32' WHERE event_id=?1",
            [third.event_id.to_string()],
        )
        .unwrap();
    let absent = Uuid::new_v4().to_string();
    store.db.pragma_update(None, "foreign_keys", "OFF").unwrap();
    store
        .db
        .execute(
            "INSERT INTO event_index(event_id,session_id,seq) VALUES (?1,?2,'1')",
            params![Uuid::new_v4().to_string(), absent],
        )
        .unwrap();
    drop(store);

    let before = crate::storage::journal_scan_count_for_test();
    let store = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        crate::storage::journal_scan_count_for_test() - before,
        sessions.len()
    );
    assert_eq!(index_rows(&store), expected);

    // The cache-only exception must not relax checks on authoritative SQL.
    store.db.pragma_update(None, "foreign_keys", "OFF").unwrap();
    store
        .db
        .execute(
            "UPDATE journal_heads SET session_id=?1 WHERE session_id=?2",
            params![absent, third.session_id.to_string()],
        )
        .unwrap();
    drop(store);
    let error = Storage::open(&data, &workspace).err().unwrap();
    assert!(
        format!("{error:#}").contains("database foreign key violation"),
        "{error:#}"
    );
}

#[test]
fn startup_rejects_cross_journal_id_reuse_before_accepting_the_conflicting_tail() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let data = root.path().join("data");
    let mut store = Storage::open(&data, &workspace).unwrap();
    let mut sessions =
        ["one", "two"].map(|title| store.create_session(Uuid::new_v4(), title).unwrap().id);
    sessions.sort_unstable();
    let [first, second] = sessions;
    let mut duplicate = append_index_note(&mut store, first);
    duplicate.session_id = second;
    duplicate.checksum = Some(event_digest(&duplicate).unwrap());
    let mut file = OpenOptions::new()
        .append(true)
        .open(store.journal_path(second))
        .unwrap();
    writeln!(file, "{}", serde_json::to_string(&duplicate).unwrap()).unwrap();
    drop(file);
    drop(store);

    let error = Storage::open(&data, &workspace).err().unwrap();
    assert!(
        format!("{error:#}").contains("duplicate event identity across journals"),
        "{error:#}"
    );
    let db = Connection::open(data.join(DATABASE_NAME)).unwrap();
    let receipt: u64 = db
        .query_row(
            "SELECT seq FROM journal_heads WHERE session_id=?1",
            [second.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(receipt, 1);
}

/// Opt-in local timing, not a CI threshold. Only generated events are used.
#[test]
#[ignore = "synthetic wall-clock storage timings; run explicitly with --nocapture"]
fn synthetic_observation_timing_separates_index_and_validated_log_reads() {
    use std::{hint::black_box, io::BufWriter, time::Instant};

    fn measure(mut run: impl FnMut()) -> f64 {
        run(); // warmed read; this is not a cold-disk benchmark
        let mut times = [0.0; 5];
        for t in &mut times {
            let start = Instant::now();
            run();
            *t = start.elapsed().as_secs_f64() * 1_000.0;
        }
        times.sort_by(f64::total_cmp);
        times[2]
    }

    for (label, count, payload_bytes) in [
        ("short", 200, 128),
        ("long", 20_000, 128),
        ("large-text", 2_000, 8192),
    ] {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let data = root.path().join("data");
        let mut store = Storage::open(&data, &workspace).unwrap();
        let session = store.create_session(Uuid::new_v4(), label).unwrap().id;
        let path = store.journal_path(session);
        drop(store);
        // Generate valid physical records in one pass, then let normal startup
        // recovery rebuild the index. Repeated append would re-verify the whole
        // growing log, timing fixture creation rather than observation reads.
        let mut fixture = BufWriter::new(OpenOptions::new().append(true).open(&path).unwrap());
        let payload = json!({"text": "x".repeat(payload_bytes)});
        let timestamp = now_timestamp();
        for seq in 2..=count {
            let mut event = JournalEvent {
                schema_version: SCHEMA_VERSION,
                event_id: Uuid::new_v4(),
                session_id: session,
                seq: seq.to_string(),
                kind: "audit.note".into(),
                created_at: timestamp.clone(),
                payload: payload.clone(),
                checksum: None,
            };
            event.checksum = Some(event_digest(&event).unwrap());
            serde_json::to_writer(&mut fixture, &event).unwrap();
            fixture.write_all(b"\n").unwrap();
        }
        fixture.flush().unwrap();
        fixture.get_ref().sync_all().unwrap();
        drop(fixture);
        let mut store = Storage::open(&data, &workspace).unwrap();
        let bytes = path.metadata().unwrap().len();
        assert_eq!(store.event_count(session).unwrap(), count);
        assert_eq!(store.event_tail(session, 100).unwrap().1, count.to_string());
        let indexed = measure(|| {
            black_box(store.event_count(session).unwrap());
        });
        let log = measure(|| {
            black_box(
                store
                    .with_live_observation(session, |_, journal| Ok(journal.len()))
                    .unwrap(),
            );
        });
        let tail = measure(|| {
            black_box(store.event_tail(session, 100).unwrap());
        });
        let verified = measure(|| {
            black_box(store.observed_journal(session).unwrap());
        });
        let second_read = measure(|| {
            black_box(store.observed_journal(session).unwrap());
            black_box(store.observed_journal(session).unwrap());
        });
        // Reproduce the old Runtime aggregation in this same build and fixture.
        // One sample here avoids spending most of the benchmark on the old path.
        let start = Instant::now();
        let before = crate::storage::journal_scan_count_for_test();
        let mut after = 0;
        let mut paged = Vec::new();
        loop {
            let page = store.events(session, after, 1000).unwrap();
            let Some(last) = page.last() else { break };
            after = last.seq.parse().unwrap();
            paged.extend(page);
        }
        let paged_ms = start.elapsed().as_secs_f64() * 1_000.0;
        let paged_scans = crate::storage::journal_scan_count_for_test() - before;
        assert_eq!(paged.len(), count);
        assert_eq!(paged_scans, count.div_ceil(1000) + 1);
        drop(paged);
        drop(store);
        let startup = measure(|| {
            drop(Storage::open(&data, &workspace).unwrap());
        });
        println!(
            "observation fixture={label} events={count} journal_bytes={bytes} indexed_ms={indexed:.3} live_observation_ms={log:.3} tail100_ms={tail:.3} one_verified_read_ms={verified:.3} two_verified_reads_ms={second_read:.3} storage_reopen_ms={startup:.3} old_runtime_paginated_ms={paged_ms:.3} old_runtime_scans={paged_scans}"
        );
    }
}

#[test]
fn recall_history_reuses_verified_rows_without_substituting_a_partial_tail() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let mut store = Storage::open(&data, dir.path()).unwrap();
    let session = store.create_session(Uuid::new_v4(), "recall").unwrap().id;
    let run = Uuid::new_v4();
    let user = Uuid::new_v4();
    let snapshot = Uuid::new_v4();
    for (event_id, kind, payload) in [
        (
            user,
            "user.message",
            json!({"message":{"role":"user","content":"cold source"}}),
        ),
        (
            snapshot,
            "request.snapshot",
            json!({"purpose":"main","run_id":run,
              "skills":{"catalog":[]},"context_event_ids":[user]}),
        ),
        (
            Uuid::new_v4(),
            "audit.note",
            json!({"text":"x".repeat(65_536)}),
        ),
        (
            Uuid::new_v4(),
            "request.snapshot",
            json!({"purpose":"main","run_id":run,"context_event_ids":[]}),
        ),
        (
            Uuid::new_v4(),
            "tool.intent",
            json!({"run_id":run,"plan":{"name":"context.search"}}),
        ),
    ] {
        assert!(matches!(
            store.append(EventDraft {
                session_id: session,
                event_id,
                kind: kind.into(),
                created_at: now_timestamp(),
                payload
            }),
            AppendOutcome::Committed(_)
        ));
    }
    let full = store.observed_journal(session).unwrap();
    drop(store);
    // A packed cold prefix, an exhausted mapping and the complete decoded cache.
    for (cache, mapping) in [(16 << 10, 256 << 20), (16 << 10, 1), (2 << 20, 1)] {
        let mut store = Storage::open_with_settings(
            &data,
            dir.path(),
            StorageSettings {
                journal_cache_max_bytes: cache,
                journal_map_max_bytes: mapping,
            },
        )
        .unwrap();
        // Real sessions append the intent before recall.
        append_index_note(&mut store, session);
        store.main_request_history(session, true).unwrap();
        let before = journal_scan_count_for_test();
        let history = store.recall_history(session, run, &|| Ok(())).unwrap();
        for id in [user, snapshot] {
            let restored = history.iter().find(|e| e.event_id == id).unwrap();
            let original = full.iter().find(|e| e.event_id == id).unwrap();
            assert_eq!(json!(restored), json!(original));
        }
        assert_eq!(journal_scan_count_for_test(), before);
        drop(history);
        store.clear_journal_caches();
        let cold = store.recall_history(session, run, &|| Ok(())).unwrap();
        assert!(cold.iter().any(|e| e.event_id == user));
        assert_eq!(journal_scan_count_for_test(), before + 1);
    }
}

#[test]
fn live_main_history_restores_anchor_ancestry_and_private_proof_records() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut store = Storage::open(&dir.path().join("data"), &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "main history")
        .unwrap()
        .id;
    let append = |store: &mut Storage, kind: &str, payload: Value| {
        let AppendOutcome::Committed(row) = store.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: session,
            kind: kind.into(),
            created_at: now_timestamp(),
            payload,
        }) else {
            panic!("fixture event did not commit")
        };
        row
    };
    let user = append(
        &mut store,
        "user.message",
        json!({"message":{"role":"user","content":"original"}}),
    );
    let notice = append(
        &mut store,
        "progress.reminder",
        json!({"requires_binding":true}),
    );
    let ids = json!([user.event_id, notice.event_id]);
    let mut payload = json!({"purpose":"main","context_event_ids":ids});
    let older = append(&mut store, "request.snapshot", payload.clone());
    let recall_run = Uuid::new_v4();
    let target = append(
        &mut store,
        "request.snapshot",
        json!({"purpose":"main","run_id":recall_run,"context_event_ids":ids}),
    );

    let anchor = append(&mut store, "request.snapshot", payload.clone());
    payload[crate::projection::CHECKPOINT_FIELD] = json!(anchor.event_id);
    let next = append(&mut store, "request.snapshot", payload.clone());
    payload[crate::projection::CHECKPOINT_FIELD] = json!(next.event_id);
    let last = append(&mut store, "request.snapshot", payload);
    let summary = append(
        &mut store,
        "context.summary",
        json!({"covered_event_ids":ids}),
    );
    let (history, committed_body, _) = store.main_request_history(session, true).unwrap();
    assert!(committed_body);
    let find = |id| history.iter().find(|e| e.event_id == id).unwrap();
    assert_eq!(
        find(older.event_id).payload["context_event_ids"],
        json!([notice.event_id])
    );
    for original in [anchor, next, last] {
        assert_eq!(find(original.event_id).payload, original.payload);
    }
    assert!(
        find(summary.event_id)
            .payload
            .get("covered_event_ids")
            .is_none()
    );
    append(
        &mut store,
        "tool.intent",
        json!({"run_id":recall_run,"plan":{"name":"context.search"}}),
    );
    let (scoped, committed_body, _) = store.main_request_history(session, true).unwrap();
    assert!(!committed_body);
    let find = |id| scoped.iter().find(|e| e.event_id == id).unwrap();
    assert_eq!(find(target.event_id).payload, target.payload);
    assert_eq!(
        find(older.event_id).payload["context_event_ids"],
        json!([notice.event_id])
    );
    assert!(
        find(summary.event_id)
            .payload
            .get("covered_event_ids")
            .is_none()
    );
    append(
        &mut store,
        "tool.intent",
        json!({"plan":{"name":"context.search"}}),
    );
    let original = store.observed_journal(session).unwrap();
    let (private, committed_body, total) = store.main_request_history(session, true).unwrap();
    assert_eq!(total, original.len());
    assert!(!committed_body);
    assert_eq!(
        serde_json::to_value(private).unwrap(),
        serde_json::to_value(original).unwrap()
    );
}

// In addition to the original audit-heavy series, replace six of each
// ten rows by two file-read intent/start/result sequences.
const TOOL_HEAVY: usize = 40_000;

struct LongHistory {
    session: Uuid,
    ids: Vec<Uuid>,
    snapshot: Uuid,
    catalog: Vec<Value>,
}

impl LongHistory {
    fn seed(root: &tempfile::TempDir, count: usize) -> Self {
        let data = root.path().join("data");
        let mut store = Storage::open(&data, root.path()).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "cache boundary")
            .unwrap()
            .id;
        let path = store.journal_path(session);
        drop(store);
        let mut file =
            std::io::BufWriter::new(OpenOptions::new().append(true).open(&path).unwrap());
        let catalog = vec![
            json!({"name":"fixture","description":"s".repeat(64),
            "source":"project","enabled":true});
            34
        ];
        let stamp = now_timestamp();
        let mut ids = Vec::new();
        let mut snapshot = Uuid::nil();
        let mut call_id = Uuid::nil();
        for seq in 2..=count {
            let id = Uuid::new_v4();
            let (kind, payload) = match seq % 10 {
                0 => {
                    snapshot = id;
                    let recent = &ids[ids.len().saturating_sub(420)..];
                    (
                        "request.snapshot",
                        json!({"purpose":"main","skills":{"catalog":catalog},
                        "context_event_ids":recent,"projection_version":2}),
                    )
                }
                1 => {
                    ids.push(id);
                    (
                        "model.response",
                        json!({"purpose":"main","snapshot_event_id":snapshot,
                        "message":{"role":"assistant","content":"a".repeat(3100)}}),
                    )
                }
                2 => {
                    ids.push(id);
                    (
                        "tool.result",
                        json!({"call_id":id,"status":"completed","effect":"none",
                        "message":{"role":"tool","content":"b".repeat(3800)}}),
                    )
                }
                3 | 6 if count == TOOL_HEAVY => {
                    call_id = id;
                    (
                        "tool.intent",
                        json!({"call_id":call_id,"instruction_scopes":[],
                        "plan":{"name":"file.read","arguments":{"path":"src/lib.rs"}}}),
                    )
                }
                4 | 7 if count == TOOL_HEAVY => ("tool.started", json!({"call_id":call_id})),
                5 | 8 if count == TOOL_HEAVY => {
                    ids.push(id);
                    (
                        "tool.result",
                        json!({"call_id":call_id,"status":"completed","effect":"none",
                        "message":{"role":"tool","content":"f".repeat(3800)}}),
                    )
                }
                _ => (
                    "audit.note",
                    json!({"text":"x".repeat(2200),"action":"fixture"}),
                ),
            };
            let mut event = JournalEvent {
                schema_version: SCHEMA_VERSION,
                session_id: session,
                event_id: id,
                seq: seq.to_string(),
                kind: kind.into(),
                created_at: stamp.clone(),
                payload,
                checksum: None,
            };
            event.checksum = Some(event_digest(&event).unwrap());
            serde_json::to_writer(&mut file, &event).unwrap();
            file.write_all(b"\n").unwrap();
        }
        file.flush().unwrap();
        Self {
            session,
            ids,
            snapshot,
            catalog,
        }
    }
}

/// Exercise the decoded-size limit separately from the size of the JSONL file.
/// Timings are for comparison on the same machine, never pass/fail thresholds.
#[test]
#[ignore = "long synthetic history; run explicitly with --nocapture"]
fn long_history_across_cache_budget() {
    use std::time::Instant;

    fn assert_visible(rows: &[JournalEvent], expected: &[Uuid]) {
        let visible = crate::projection::live_model_history(rows);
        assert!(
            rows.iter()
                .filter(|row| visible(row))
                .map(|row| row.event_id)
                .eq(expected.iter().copied())
        );
    }

    fn last_snapshot(rows: &[JournalEvent]) -> &JournalEvent {
        rows.iter()
            .rfind(|row| row.kind == "request.snapshot")
            .unwrap()
    }

    for (count, mib) in [
        (13_000, 64),
        (15_000, 64),
        (15_000, 128),
        (17_000, 64),
        (22_000, 64),
        (26_000, 16),
        (26_000, 64),
        (26_000, 80),
        (26_000, 128),
        (26_000, 256),
        (TOOL_HEAVY, 64),
        (100_000, 64),
    ] {
        println!("start events={count} mib={mib}");
        let root = tempfile::tempdir().unwrap();
        let LongHistory {
            session,
            mut ids,
            snapshot,
            catalog,
        } = LongHistory::seed(&root, count);
        let data = root.path().join("data");
        println!("stage=reopen");
        let mut store = Storage::open_with_settings(
            &data,
            root.path(),
            StorageSettings {
                journal_cache_max_bytes: mib * 1024 * 1024,
                ..Default::default()
            },
        )
        .unwrap();
        let path = store.journal_path(session);
        println!("stage=initial");
        let initial = Instant::now();
        let audit = append_index_note(&mut store, session);
        let (rows, _, total) = store.main_request_history(session, true).unwrap();
        println!("initial_ms={}", initial.elapsed().as_millis());
        assert_eq!(total, count + 1);
        let returned = rows.len();
        assert_visible(&rows, &ids);
        let first = rows
            .iter()
            .find(|row| row.kind == "request.snapshot")
            .unwrap();
        assert_eq!(first.payload["context_event_ids"], json!([]));
        assert!(first.payload.get("skills").is_none());
        let latest = last_snapshot(&rows);
        assert_eq!(latest.event_id, snapshot);
        assert_eq!(latest.payload["skills"]["catalog"], json!(catalog));
        assert_eq!(
            latest.payload["context_event_ids"],
            json!(&ids[ids.len() - 420..])
        );
        drop(rows);
        println!("stage=pages");
        let before = journal_scan_count_for_test();
        let start = Instant::now();
        for _ in 0..3 {
            assert!(
                store
                    .verified_transcript_end(session, (count + 1) as u64)
                    .unwrap()
            );
            let (page, _, _) = store
                .event_page(session, (count - 1) as u64, 1, true)
                .unwrap();
            assert_eq!(page[0].event_id, snapshot);
            assert_eq!(page[0].payload["skills"]["catalog"], json!(catalog));
        }
        let ms = start.elapsed().as_millis();
        let scans = journal_scan_count_for_test() - before;
        let index = store.verified_offsets(session).unwrap();
        let hot = index.map(|idx| idx.hot_rows().count());
        let cold_main = index.map(|idx| idx.cold_main_count());
        let (mapped, mapped_bytes) = index.map(|idx| idx.mapped_stats()).unwrap_or_default();
        let charged = index
            .map(|idx| idx.charge())
            .unwrap_or_else(|| store.journal_cache.iter().map(|c| c.accounted_bytes).sum());
        assert!(charged <= mib * 1024 * 1024);
        let full = store.cached_journal_index(session).is_some();
        #[cfg(any(target_os = "linux", windows))]
        assert_eq!(
            scans, 0,
            "repeated point and tail reads scanned the journal"
        );
        println!("stage=steps");
        let before = journal_scan_count_for_test();
        let start = Instant::now();
        for i in 0..3 {
            append_index_note(&mut store, session);
            let (rows, _, total) = store.main_request_history(session, true).unwrap();
            assert_eq!(total, count + 2 + i);
            assert_eq!(last_snapshot(&rows).event_id, snapshot);
            drop(rows);
            let _ = store.team_mode(session).unwrap();
        }
        println!(
            "events={count} mib={mib} bytes={} full={full} hot={hot:?} charged={charged} reads_ms={ms} read_scans={scans} steps_ms={} step_scans={} returned={returned} cold_main={cold_main:?} mapped={mapped} mapped_bytes={mapped_bytes}",
            path.metadata().unwrap().len(),
            start.elapsed().as_millis(),
            journal_scan_count_for_test() - before
        );
        // Grow the same live session through its first eviction. Keep the
        // distributions visible without a timing threshold tied to this host.
        #[cfg(any(target_os = "linux", windows))]
        if count == 22_000 {
            println!("stage=growth");
            let scans = journal_scan_count_for_test();
            let mut phases = [Vec::new(), Vec::new()];
            for _ in 0..96 {
                let started = Instant::now();
                let result = store.append(EventDraft {
                    event_id: Uuid::new_v4(),
                    session_id: session,
                    kind: "audit.note".into(),
                    created_at: now_timestamp(),
                    payload: json!({"text":"x".repeat(128 * 1024)}),
                });
                let AppendOutcome::Committed(tail) = result else {
                    panic!("append failed")
                };
                let (rows, _, total) = store.main_request_history(session, true).unwrap();
                assert_eq!(total.to_string(), tail.seq);
                assert_eq!(last_snapshot(&rows).event_id, snapshot);
                drop(rows);
                let elapsed = started.elapsed().as_micros();
                let idx = store.verified_offsets(session).unwrap().unwrap();
                assert!(idx.charge() <= store.journal_cache_max_bytes);
                if idx.partial() && phases[1].is_empty() {
                    println!("stage=eviction");
                }
                phases[usize::from(idx.partial())].push(elapsed);
            }
            assert_eq!(journal_scan_count_for_test(), scans);
            report_history_phases(phases);
        }
        println!("stage=increment");
        let AppendOutcome::Committed(next) = store.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: session,
            kind: "user.message".into(),
            created_at: now_timestamp(),
            payload: json!({"message":{"role":"user","content":"continue"}}),
        }) else {
            panic!("test message did not commit");
        };
        let (rows, _, total) = store.main_request_history(session, true).unwrap();
        assert_eq!(total.to_string(), next.seq);
        let last = rows.last().unwrap();
        assert_eq!(last.event_id, next.event_id);
        assert_eq!(last.payload, next.payload);
        ids.push(next.event_id);
        assert_visible(&rows, &ids);
        drop(rows);
        let (raw, _, _) = store.event_page(session, count as u64, 1, true).unwrap();
        assert_eq!(raw[0].event_id, audit.event_id);
        let (raw, _, _) = store.event_page(session, 9, 1, true).unwrap();
        assert_eq!(raw[0].payload["skills"]["catalog"], json!(catalog));
        assert!(
            !raw[0].payload["context_event_ids"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

/// Use the actual UI read path. Appending and storage diagnostics stay outside
/// each sample. The smaller mapping in the growth case isolates both transitions.
#[cfg(any(target_os = "linux", windows))]
#[tokio::test]
#[ignore = "long incremental transcript timing; run with --release --nocapture"]
async fn incremental_transcript_across_cache_budget() {
    use crate::runtime::{RuntimeService, RuntimeSettings};
    use crate::tools::{ToolHost, ToolSettings};
    use std::{collections::BTreeMap, sync::Mutex, time::Instant};

    for count in [22_000, TOOL_HEAVY, 100_000] {
        println!("start events={count} mib=64");
        let root = tempfile::tempdir().unwrap();
        let session = LongHistory::seed(&root, count).session;
        let growing = count == 22_000;
        let mut settings = StorageSettings::default();
        if growing {
            settings.journal_map_max_bytes = 1 << 20;
        }
        let mut store =
            Storage::open_with_settings(&root.path().join("data"), root.path(), settings).unwrap();
        let mut end = append_index_note(&mut store, session).seq.parse().unwrap();
        drop(store.main_request_history(session, true).unwrap());
        let store = Arc::new(Mutex::new(store));
        let runtime = RuntimeService::new(
            store.clone(),
            Arc::new(ToolHost::new(root.path(), ToolSettings::default()).unwrap()),
            None,
            None,
            RuntimeSettings::default(),
            tokio::sync::broadcast::channel(16).0,
        );
        let append = |kind: &str, payload| {
            let AppendOutcome::Committed(event) = store.lock().unwrap().append(EventDraft {
                session_id: session,
                event_id: Uuid::new_v4(),
                kind: kind.into(),
                created_at: now_timestamp(),
                payload,
            }) else {
                panic!("failed to append {kind}")
            };
            event
        };
        let mut samples = BTreeMap::<_, Vec<_>>::new();
        println!("stage=increment");
        for n in 0..if growing { 64 } else { 16 } {
            if growing {
                append("audit.note", json!({"text":"x".repeat(256 * 1024)}));
            }
            let event = if n % 2 == 0 {
                let snapshot = append(
                    "request.snapshot",
                    json!({"purpose":"main","context_event_ids":[]}),
                );
                append(
                    "model.response",
                    json!({"purpose":"main","snapshot_event_id":snapshot.event_id,
                    "message":{"role":"assistant","content":"reply"}}),
                )
            } else {
                let call = Uuid::new_v4();
                append(
                    "tool.intent",
                    json!({"call_id":call,"plan":{"name":"file.read"}}),
                );
                append("tool.started", json!({"call_id":call}));
                append(
                    "tool.result",
                    json!({"call_id":call,"status":"completed","effect":"none",
                    "timing":{"execution_ms":1},"message":{"role":"tool","content":"done"}}),
                )
            };
            let start = Instant::now();
            let page = runtime
                .transcript_after(session, end, 128, true)
                .await
                .unwrap();
            let new_us = start.elapsed().as_micros();
            assert_eq!(page["messages"].as_array().unwrap().len(), 1);
            assert_eq!(page["messages"][0]["event_id"], json!(event.event_id));
            assert_eq!(page["next_seq"], event.seq);
            let start = Instant::now();
            let repeat = runtime
                .transcript_after(session, end, 128, true)
                .await
                .unwrap();
            let repeat_us = start.elapsed().as_micros();
            assert_eq!(page, repeat);
            end = event.seq.parse().unwrap();
            let start = Instant::now();
            let idle = runtime
                .transcript_after(session, end, 128, true)
                .await
                .unwrap();
            let idle_us = start.elapsed().as_micros();
            assert_eq!(idle["messages"], json!([]));
            let guard = store.lock().unwrap();
            let index = guard.verified_offsets(session).unwrap().unwrap();
            let phase = if !index.partial() {
                "hot"
            } else if index.mapped_stats().0 < index.cold_main_count() {
                "overflow"
            } else {
                "mapped"
            };
            samples
                .entry((phase, event.kind))
                .or_default()
                .push([new_us, repeat_us, idle_us]);
        }
        if growing {
            for expected in ["hot", "mapped", "overflow"] {
                assert!(samples.keys().any(|(phase, _)| *phase == expected));
            }
        }
        for ((phase, kind), mut series) in samples {
            let n = series.len();
            for (i, op) in ["new", "repeat", "idle"].iter().enumerate() {
                series.sort_unstable_by_key(|times| times[i]);
                println!(
                    "events={count} phase={phase} kind={kind} op={op} n={n} p50_us={} p95_us={} max_us={}",
                    series[n / 2][i],
                    series[(n * 95).div_ceil(100) - 1][i],
                    series[n - 1][i]
                );
            }
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
fn report_history_phases(phases: [Vec<u128>; 2]) {
    for (phase, mut times) in phases.into_iter().enumerate() {
        assert!(!times.is_empty());
        let first = times[0];
        times.sort_unstable();
        let n = times.len();
        println!(
            "phase={phase} n={n} first_us={first} p50_us={} p95_us={} max_us={}",
            times[n / 2],
            times[(n * 95).div_ceil(100) - 1],
            times[n - 1]
        );
    }
}

// Use large tool outputs to reach the minimum production mapping size
// without generating millions of events. Time steady reads on both sides.
#[cfg(any(target_os = "linux", windows))]
#[test]
#[ignore = "256 MiB mapping boundary; run explicitly with --release --nocapture"]
fn request_history_across_mapping_limit() {
    let root = tempfile::tempdir().unwrap();
    let settings = StorageSettings {
        journal_cache_max_bytes: 16 << 20,
        journal_map_max_bytes: 256 << 20,
    };
    let mut store =
        Storage::open_with_settings(&root.path().join("data"), root.path(), settings).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "map boundary")
        .unwrap()
        .id;
    let mut phases = [Vec::new(), Vec::new()];
    let mut sealed = None;
    let mut slowest = (0, 0, 0, 0);
    let body = "x".repeat(512 * 1024);
    println!("start events=576 mib=16");
    let mut before = 0;
    for n in 1..=576 {
        let draft = EventDraft {
            event_id: Uuid::new_v4(),
            session_id: session,
            kind: "tool.result".into(),
            created_at: now_timestamp(),
            payload: json!({"status":"completed","effect":"none","message":{"role":"tool","content":body},"n":n}),
        };
        let start = std::time::Instant::now();
        assert!(matches!(store.append(draft), AppendOutcome::Committed(_)));
        if n < 510 {
            continue;
        }
        let committed = start.elapsed().as_micros();
        let (rows, _, total) = store.main_request_history(session, true).unwrap();
        let projected = start.elapsed().as_micros();
        assert_eq!(rows.len(), total);
        assert!(
            rows.iter()
                .skip(1)
                .enumerate()
                .all(|(i, row)| row.payload["n"] == i + 1)
        );
        assert_eq!(rows.last().unwrap().payload["message"]["content"], body);
        drop(rows);
        let elapsed = start.elapsed().as_micros();
        if n == 510 {
            println!("stage=steady");
            before = journal_scan_count_for_test();
            continue;
        }
        let build = projected - committed;
        let release = elapsed - projected;
        slowest = slowest.max((elapsed, n, committed, build));
        let index = store.verified_offsets(session).unwrap().unwrap();
        let (mapped, bytes) = index.mapped_stats();
        assert!(bytes as u64 <= settings.journal_map_max_bytes);
        if mapped < index.cold_main_count() {
            if sealed.is_none() {
                println!("stage=full");
                println!(
                    "at={n} mapped={mapped} mapped_bytes={bytes} append_us={committed} build_us={build} check_drop_us={release}"
                );
            }
            assert_eq!(*sealed.get_or_insert((mapped, bytes)), (mapped, bytes));
        }
        phases[usize::from(sealed.is_some())].push(elapsed);
    }
    assert_eq!(journal_scan_count_for_test(), before);
    let (total, n, append, build) = slowest;
    println!(
        "slowest_at={n} total_us={total} append_us={append} build_us={build} check_drop_us={}",
        total - append - build
    );
    report_history_phases(phases);
}

#[cfg(any(target_os = "linux", windows))]
#[test]
#[ignore = "alternating long and short sessions; run explicitly with --release --nocapture"]
fn interleaved_history_across_cache_budget() {
    use std::time::Instant;

    for count in [32_000, 100_000] {
        let root = tempfile::tempdir().unwrap();
        let LongHistory { session, ids, .. } = LongHistory::seed(&root, count);
        let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
        let peers =
            ["one", "two"].map(|name| store.create_session(Uuid::new_v4(), name).unwrap().id);
        append_index_note(&mut store, session);
        store.main_request_history(session, true).unwrap();
        for peer in peers {
            append_index_note(&mut store, peer);
        }
        let scans = journal_scan_count_for_test();
        let mut phases = [Vec::new(), Vec::new()];
        for peer in peers.into_iter().cycle().take(8) {
            let AppendOutcome::Committed(last) = store.append(EventDraft {
                event_id: Uuid::new_v4(),
                session_id: peer,
                kind: "audit.note".into(),
                created_at: now_timestamp(),
                payload: json!({"text":"p".repeat(16_000)}),
            }) else {
                panic!("peer append failed");
            };
            assert_eq!(
                store.event_tail(peer, 1).unwrap().0[0].event_id,
                last.event_id
            );
            let note = append_index_note(&mut store, session);
            // Measure the next request and then a repeated read of the same version.
            for samples in &mut phases {
                let start = Instant::now();
                {
                    let (rows, _, total) = store.main_request_history(session, true).unwrap();
                    assert_eq!(total.to_string(), note.seq);
                    let visible = crate::projection::live_model_history(&rows);
                    assert!(
                        rows.iter()
                            .filter(|r| visible(r))
                            .map(|r| r.event_id)
                            .eq(ids.iter().copied())
                    );
                }
                samples.push(start.elapsed().as_micros());
            }
        }
        let rescans = journal_scan_count_for_test() - scans;
        let (mapped, bytes) = store
            .verified_offsets(session)
            .unwrap()
            .unwrap()
            .mapped_stats();
        println!(
            "events={count} scans={rescans} mapped={mapped} mapped_bytes={bytes} phase0=after_peer phase1=warm"
        );
        report_history_phases(phases);
        assert_eq!(rescans, 0);
        assert!(mapped > 0);
    }
}
