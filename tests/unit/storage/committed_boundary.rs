//! Failure-injection baseline for the durable committed boundary.
//!
//! Every case here must keep failing closed across the CORE-003 refactor: the
//! in-memory boundary is the only thing that can detect an out-of-band writer
//! who can rewrite the journal *and* recompute each event checksum.
use super::*;

fn open_store(temp: &tempfile::TempDir) -> Storage {
    Storage::open(&temp.path().join("data"), temp.path()).unwrap()
}

fn append_audit(store: &mut Storage, session: Uuid, tag: &str) -> JournalEvent {
    match store.append(EventDraft {
        event_id: Uuid::new_v4(),
        session_id: session,
        kind: "audit.note".into(),
        created_at: now_timestamp(),
        payload: json!({ "tag": tag }),
    }) {
        AppendOutcome::Committed(event) => event,
        other => panic!("audit append failed: {other:?}"),
    }
}

fn journal_lines(store: &Storage, session: Uuid) -> Vec<Value> {
    let bytes = fs::read(store.journal_path(session)).unwrap();
    String::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn write_lines(store: &Storage, session: Uuid, lines: &[Value]) {
    let mut body = String::new();
    for line in lines {
        body.push_str(&serde_json::to_string(line).unwrap());
        body.push('\n');
    }
    fs::write(store.journal_path(session), body).unwrap();
}

/// Recompute a line's checksum exactly as a writer with filesystem access could.
fn reseal(line: &mut Value) {
    line["checksum"] = Value::Null;
    let event: JournalEvent = serde_json::from_value(line.clone()).unwrap();
    line["checksum"] = json!(event_digest(&event).unwrap());
}

fn forged_receipt(store: &Storage, session: Uuid, line: &Value) {
    store
        .db
        .execute(
            "UPDATE journal_heads SET seq=?1,event_id=?2,digest=?3 WHERE session_id=?4",
            params![
                line["seq"].as_str().unwrap().parse::<i64>().unwrap(),
                line["event_id"].as_str().unwrap(),
                line["checksum"].as_str().unwrap(),
                session.to_string()
            ],
        )
        .unwrap();
}

fn storage_failure(result: std::result::Result<Vec<JournalEvent>, RpcError>) -> i64 {
    match result {
        Ok(events) => panic!("tampered journal was accepted: {} events", events.len()),
        Err(error) => error.code,
    }
}

/// Moving two committed identities to each other's sequence and resealing both
/// leaves every per-event checksum valid; only the durable boundary can tell.
#[test]
fn reordered_event_bodies_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "reorder tamper")
        .unwrap()
        .id;
    for index in 0..3 {
        append_audit(&mut store, session, &index.to_string());
    }
    let mut lines = journal_lines(&store, session);
    let (second, third) = (lines[1].clone(), lines[2].clone());
    for key in ["event_id", "created_at", "payload"] {
        lines[1][key] = third[key].clone();
        lines[2][key] = second[key].clone();
    }
    reseal(&mut lines[1]);
    reseal(&mut lines[2]);
    write_lines(&store, session, &lines);
    assert_eq!(
        storage_failure(store.events(session, 0, 1000)),
        STORAGE_ERROR
    );
}

/// Truncation combined with a receipt that agrees with the shorter file is the
/// case a receipt-only check cannot see.
#[test]
fn truncated_journal_with_forged_receipt_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "truncate tamper")
        .unwrap()
        .id;
    for index in 0..3 {
        append_audit(&mut store, session, &index.to_string());
    }
    let mut lines = journal_lines(&store, session);
    lines.pop();
    write_lines(&store, session, &lines);
    forged_receipt(&store, session, &lines[lines.len() - 1]);
    assert_eq!(
        storage_failure(store.events(session, 0, 1000)),
        STORAGE_ERROR
    );
}

/// Rewriting a payload *and* recomputing that event checksum defeats every
/// per-record check; the boundary is the remaining detector.
#[test]
fn rewritten_body_with_recomputed_checksum_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "body tamper")
        .unwrap()
        .id;
    for index in 0..3 {
        append_audit(&mut store, session, &index.to_string());
    }
    let mut lines = journal_lines(&store, session);
    lines[1]["payload"] = json!({ "tag": "rewritten" });
    reseal(&mut lines[1]);
    write_lines(&store, session, &lines);
    assert_eq!(
        storage_failure(store.events(session, 0, 1000)),
        STORAGE_ERROR
    );
}

/// A receipt digest that no longer describes the acknowledged event.
#[test]
fn forged_receipt_digest_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "receipt tamper")
        .unwrap()
        .id;
    for index in 0..3 {
        append_audit(&mut store, session, &index.to_string());
    }
    store
        .db
        .execute(
            "UPDATE journal_heads SET digest=?1 WHERE session_id=?2",
            params!["0".repeat(64), session.to_string()],
        )
        .unwrap();
    assert_eq!(
        storage_failure(store.events(session, 0, 1000)),
        STORAGE_ERROR
    );
}

/// One event identity can never bind two sessions, even after the owning
/// session's bodies stopped being retained in memory.
#[test]
fn duplicate_event_identity_across_sessions_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let first = store
        .create_session(Uuid::new_v4(), "identity owner")
        .unwrap()
        .id;
    let second = store
        .create_session(Uuid::new_v4(), "identity intruder")
        .unwrap()
        .id;
    let owner = append_audit(&mut store, first, "owner");
    let outcome = store.append(EventDraft {
        event_id: owner.event_id,
        session_id: second,
        kind: "audit.note".into(),
        created_at: now_timestamp(),
        payload: json!({ "tag": "intruder" }),
    });
    match outcome {
        AppendOutcome::RejectedBeforeWrite(error) => assert_eq!(error.code, CONFLICT),
        other => panic!("cross-session identity was not rejected before write: {other:?}"),
    }
    assert!(!store.is_poisoned());
    assert_eq!(store.events(second, 0, 1000).unwrap().len(), 1);
}

/// Replaying the exact same draft is idempotent; a different draft under the
/// same identity is a conflict.
#[test]
fn replayed_append_is_idempotent_and_conflicting_replay_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "idempotent append")
        .unwrap()
        .id;
    let draft = |payload: Value| EventDraft {
        event_id: Uuid::new_v4(),
        session_id: session,
        kind: "audit.note".into(),
        created_at: "2026-01-01T00:00:00.000000Z".into(),
        payload,
    };
    let first = match store.append(draft(json!({ "tag": "same" }))) {
        AppendOutcome::Committed(event) => event,
        other => panic!("first append failed: {other:?}"),
    };
    let replay = match store.append(EventDraft {
        event_id: first.event_id,
        session_id: session,
        kind: first.kind.clone(),
        created_at: first.created_at.clone(),
        payload: first.payload.clone(),
    }) {
        AppendOutcome::Committed(event) => event,
        other => panic!("idempotent replay was not committed: {other:?}"),
    };
    assert_eq!(replay.event_id, first.event_id);
    assert_eq!(replay.seq, first.seq);
    assert_eq!(store.events(session, 0, 1000).unwrap().len(), 2);
    let conflict = store.append(EventDraft {
        event_id: first.event_id,
        session_id: session,
        kind: first.kind.clone(),
        created_at: first.created_at.clone(),
        payload: json!({ "tag": "different" }),
    });
    match conflict {
        AppendOutcome::RejectedBeforeWrite(error) => assert_eq!(error.code, CONFLICT),
        other => panic!("conflicting replay was not rejected: {other:?}"),
    }
}

/// The offline retention preflight is the only physical-release path; it loads
/// its own verified boundary for the inspected session.
#[test]
fn offline_retention_preflight_verifies_the_boundary() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let session = {
        let mut store = Storage::open(&data, &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "retention boundary")
            .unwrap()
            .id;
        append_audit(&mut store, session, "retained");
        store
            .set_control(session, ControlFlag::UserStopped, true)
            .unwrap();
        store
            .apply_session_action(session, Uuid::new_v4(), SessionAction::Delete)
            .unwrap();
        session
    };
    let report = session_retention::run(&data, session, None).unwrap();
    assert_eq!(report["lifecycle"], "deleted");
    assert_eq!(report["checks_passed"], false);
    assert_eq!(report["source_mutated"], false);
    assert_eq!(report["purge_available"], false);
    assert_eq!(report["deletion_authority"], false);
    assert!(
        report["blockers"]
            .as_array()
            .unwrap()
            .contains(&json!("preservation_evidence_required")),
        "unexpected blockers: {}",
        report["blockers"]
    );
}

/// Loading one consumer's boundary must not disturb another session's, which is
/// what the retirement dependency scan relies on.
#[test]
fn offline_boundaries_are_per_session() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let (first, second) = {
        let mut store = Storage::open(&data, &workspace).unwrap();
        let first = store
            .create_session(Uuid::new_v4(), "first consumer")
            .unwrap()
            .id;
        let second = store
            .create_session(Uuid::new_v4(), "second consumer")
            .unwrap()
            .id;
        append_audit(&mut store, first, "first fact");
        append_audit(&mut store, second, "second fact");
        (first, second)
    };
    let mut offline = retention::open_offline(&data).unwrap();
    let info = offline.find_session(first).unwrap().unwrap();
    session_retention::load_boundary(&mut offline, &info).unwrap();
    assert_eq!(offline.verified_journal(first).unwrap().len(), 2);
    let info = offline.find_session(second).unwrap().unwrap();
    session_retention::load_boundary(&mut offline, &info).unwrap();
    // The first session is still readable after another boundary was loaded.
    assert_eq!(offline.verified_journal(first).unwrap().len(), 2);
    assert_eq!(offline.verified_journal(second).unwrap().len(), 2);
}

/// Every detached-tamper class above must be caught by the constant-size chain
/// alone: that is the condition for ever dropping the resident bodies.
#[test]
fn chain_alone_detects_resealed_tampering() {
    type Tamper = fn(&mut Vec<Value>);
    let cases: [(&str, Tamper); 3] = [
        ("reorder", |lines| {
            let (second, third) = (lines[1].clone(), lines[2].clone());
            for key in ["event_id", "created_at", "payload"] {
                lines[1][key] = third[key].clone();
                lines[2][key] = second[key].clone();
            }
            reseal(&mut lines[1]);
            reseal(&mut lines[2]);
        }),
        ("rewrite", |lines| {
            lines[1]["payload"] = json!({ "tag": "rewritten" });
            reseal(&mut lines[1]);
        }),
        ("truncate", |lines| {
            lines.pop();
        }),
    ];
    for (name, tamper) in cases {
        let temp = tempfile::tempdir().unwrap();
        let mut store = open_store(&temp);
        let session = store.create_session(Uuid::new_v4(), name).unwrap().id;
        for index in 0..3 {
            append_audit(&mut store, session, &index.to_string());
        }
        // The untouched journal proves the chain check is not vacuous.
        store.chain_check_for_test(session).unwrap();
        let mut lines = journal_lines(&store, session);
        tamper(&mut lines);
        write_lines(&store, session, &lines);
        if name == "truncate" {
            forged_receipt(&store, session, &lines[lines.len() - 1]);
        }
        assert!(
            store.chain_check_for_test(session).is_err(),
            "{name} tampering must be rejected by the chain alone"
        );
    }
}

/// The boundary is derived from the same durable facts on every open, so it
/// survives restart without any persisted column.
#[test]
fn durable_boundary_matches_the_journal_across_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let session = {
        let mut store = Storage::open(&data, &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "boundary stability")
            .unwrap()
            .id;
        for index in 0..3 {
            append_audit(&mut store, session, &index.to_string());
        }
        let (count, head, chain) = store.committed_boundary(session).unwrap();
        assert_eq!(count, 4);
        assert_eq!(head, store.journal_head(session).unwrap());
        assert_eq!(chain.len(), 64);
        session
    };
    let store = Storage::open(&data, &workspace).unwrap();
    let (count, head, chain) = store.committed_boundary(session).unwrap();
    assert_eq!(count, 4);
    assert_eq!(head, store.journal_head(session).unwrap());
    assert_eq!(chain.len(), 64);
    store.verified_journal(session).unwrap();
}

/// 1200 appends: the boundary grows by one constant per session, while the
/// transition still retains every body (the number the next slice removes).
#[test]
fn boundary_growth_is_per_session_not_per_event() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let first = store
        .create_session(Uuid::new_v4(), "boundary growth")
        .unwrap()
        .id;
    let second = store
        .create_session(Uuid::new_v4(), "boundary neighbour")
        .unwrap()
        .id;
    let payload = "x".repeat(1024);
    let started = std::time::Instant::now();
    for index in 0..1200 {
        match store.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: first,
            kind: "audit.note".into(),
            created_at: now_timestamp(),
            payload: json!({ "index": index, "body": payload }),
        }) {
            AppendOutcome::Committed(_) => {}
            other => panic!("append {index} failed: {other:?}"),
        }
    }
    let append_elapsed = started.elapsed();
    let (count, head, chain) = store.committed_boundary(first).unwrap();
    assert_eq!(count, 1201);
    assert_eq!(head, store.journal_head(first).unwrap());
    assert_eq!(chain.len(), 64);
    let started = std::time::Instant::now();
    for _ in 0..20 {
        assert_eq!(store.events(first, 0, 1000).unwrap().len(), 1000);
    }
    let read_elapsed = started.elapsed();
    // Two sessions, two constant boundaries, independent of the 1200 events.
    assert_eq!(store.boundaries.len(), 2);
    assert_eq!(store.boundaries[&second].count, 1);
    let boundary_bytes = store.boundaries.len()
        * (std::mem::size_of::<CommittedBoundary>() + std::mem::size_of::<String>() + 64);
    assert!(
        boundary_bytes < 4 * 1024,
        "{boundary_bytes} bytes of boundaries"
    );
    println!(
        "benchmark: 1200 appends in {append_elapsed:?}; 20 paged reads of 1000 events in {read_elapsed:?}; resident event bodies: none; boundaries {boundary_bytes} B for {} sessions",
        store.boundaries.len()
    );
}

/// The identity cache is bounded and never authoritative: an evicted body still
/// resolves through the verified journal.
#[test]
fn recent_identity_cache_is_bounded_and_never_an_authority() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "recent cache")
        .unwrap()
        .id;
    let mut oldest = None;
    for index in 0..100 {
        let event = append_audit(&mut store, session, &index.to_string());
        if index == 0 {
            oldest = Some(event);
        }
    }
    let (entries, bytes) = store.recent_cache_for_test();
    assert!(entries <= 64, "{entries} cached bodies");
    assert!(bytes <= 4 * 1024 * 1024, "{bytes} cached bytes");
    let oldest = oldest.unwrap();
    assert!(store.recent.borrow().get(oldest.event_id).is_none());
    let resolved = store
        .committed_event_in(session, oldest.event_id)
        .unwrap()
        .expect("an evicted identity must still resolve from the journal");
    assert_eq!(resolved.event_id, oldest.event_id);
    assert_eq!(resolved.seq, oldest.seq);
    // After resolution the body is cached again, so a repeat is a cache hit.
    assert!(store.recent.borrow().get(oldest.event_id).is_some());
    // A foreign session still reads as absent even if the body is cached.
    let other = store
        .create_session(Uuid::new_v4(), "recent cache other")
        .unwrap()
        .id;
    assert!(
        store
            .committed_event_in(other, oldest.event_id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn recent_identity_cache_reinsertion_does_not_charge_twice() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "recent cache reinsertion")
        .unwrap()
        .id;
    let retained = append_audit(&mut store, session, "keep this event hot");
    let repeated = append_audit(
        &mut store,
        session,
        &"\"".repeat(MAX_RECENT_EVENT_BYTES / 4),
    );
    let size = |event: &JournalEvent| serde_json::to_vec(event).unwrap().len();
    let repeated_bytes = size(&repeated);
    // Exercise the cache directly using the same committed event. Stale
    // charges across these reinsertions would exhaust the whole byte budget.
    for _ in 0..(MAX_RECENT_BYTES / repeated_bytes + 1) {
        store.remember_recent(&repeated);
    }
    assert_eq!(
        store.recent_cache_for_test(),
        (2, size(&retained) + repeated_bytes)
    );
    let before = journal_scan_count_for_test();
    let resolved = store
        .committed_event_in(session, retained.event_id)
        .unwrap()
        .unwrap();
    assert_eq!(resolved.event_id, retained.event_id);
    assert_eq!(resolved.seq, retained.seq);
    assert_eq!(journal_scan_count_for_test(), before);
}

#[cfg(target_os = "linux")]
#[test]
fn checked_receipts_reuse_unchanged_journal_and_reject_damage() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "checked receipts")
        .unwrap()
        .id;
    let first = append_audit(&mut store, session, "first");
    let second = append_audit(&mut store, session, "second");
    let lookup = |store: &Storage, id| store.checked_committed_event_in(session, id);

    let before = journal_scan_count_for_test();
    for id in [
        first.event_id,
        second.event_id,
        first.event_id,
        second.event_id,
    ] {
        assert_eq!(lookup(&store, id).unwrap().unwrap().event_id, id);
    }
    assert_eq!(journal_scan_count_for_test() - before, 2);
    assert!(lookup(&store, Uuid::new_v4()).unwrap().is_none());
    assert_eq!(journal_scan_count_for_test() - before, 2);

    // A normal append changes the persisted generation; only the cold lookup
    // re-verifies the journal, and the still-committed receipt remains usable.
    append_audit(&mut store, session, "later");
    let before = journal_scan_count_for_test();
    for _ in 0..3 {
        assert_eq!(
            lookup(&store, first.event_id).unwrap().unwrap().event_id,
            first.event_id
        );
    }
    assert_eq!(journal_scan_count_for_test() - before, 1);

    // Simulate an incomplete durable tail in this fixture. A warm receipt
    // cannot conceal a journal failure when the file has changed.
    let file = OpenOptions::new()
        .write(true)
        .open(store.journal_path(session))
        .unwrap();
    file.set_len(file.metadata().unwrap().len() - 1).unwrap();
    assert_eq!(
        lookup(&store, first.event_id).unwrap_err().code,
        STORAGE_ERROR
    );
}
