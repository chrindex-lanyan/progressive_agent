use super::*;
use crate::progress::{CompletedOperation, Document, Entry, Generator, Update};

fn source(s: &mut Storage, session: Uuid, text: &str) -> JournalEvent {
    committed(
        s,
        draft(
            session,
            "user.message",
            json!({"message":{"role":"user","content":text}}),
        ),
    )
}
fn update(s: &Storage, session: Uuid, text: &str) -> Update {
    let view = s.progress_get(session).unwrap();
    Update {
        expected_revision: view["revision"].as_u64().unwrap(),
        source_cutoff: view["source_cutoff"].as_str().unwrap().into(),
        source_digest: view["source_digest"].as_str().unwrap().into(),
        enabled: true,
        document: Document {
            pending: vec![text.into()],
            ..Default::default()
        },
    }
}

#[test]
fn progress_cas_idempotency_stale_and_reopen_preserve_one_revision_chain() {
    let (_temp, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    let session = s.create_session(Uuid::new_v4(), "progress").unwrap().id;
    let first = source(&mut s, session, "Inspect the failing test");
    let mut args = update(&s, session, "Run the test");
    args.document.goals.push(Entry {
        text: "Fix the test".into(),
        evidence_refs: vec![first.event_id],
    });
    let operation = Uuid::new_v4();
    let saved = s
        .progress_save(session, operation, args.clone(), Generator::User)
        .unwrap();
    assert_eq!(saved.revision, 1);
    assert_eq!(
        s.progress_save(session, operation, args.clone(), Generator::User)
            .unwrap()
            .event_id,
        saved.event_id
    );
    assert_eq!(s.progress_get(session).unwrap()["status"], "current");
    source(&mut s, session, "Also preserve compatibility");
    assert_eq!(s.progress_get(session).unwrap()["status"], "stale");
    args.expected_revision = 1;
    assert_eq!(
        s.progress_save(session, Uuid::new_v4(), args, Generator::User)
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert_eq!(
        s.progress_get(session).unwrap()["last_error"]["code"],
        "source_changed"
    );
    let next = update(&s, session, "Recheck compatibility");
    assert_eq!(
        s.progress_save(session, Uuid::new_v4(), next, Generator::User)
            .unwrap()
            .summary_id,
        saved.summary_id
    );
    drop(s);
    let s = Storage::open(&data, &workspace).unwrap();
    let current = s.progress_get(session).unwrap();
    assert_eq!(current["revision"], 2);
    assert_eq!(current["status"], "current");
    assert_eq!(
        current["summary"]["document"]["pending"][0],
        "Recheck compatibility"
    );
}

#[test]
fn progress_rejects_foreign_evidence_oversize_and_unknown_effect_without_replacing_content() {
    let (_temp, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    let session = s.create_session(Uuid::new_v4(), "leader").unwrap().id;
    let foreign = s.create_session(Uuid::new_v4(), "other").unwrap().id;
    let evidence = source(&mut s, foreign, "Private source");
    let original = update(&s, session, "Keep me");
    s.progress_save(session, Uuid::new_v4(), original, Generator::User)
        .unwrap();
    let mut args = update(&s, session, "New");
    args.document.established_facts.push(Entry {
        text: "foreign".into(),
        evidence_refs: vec![evidence.event_id],
    });
    assert!(
        s.progress_save(session, Uuid::new_v4(), args, Generator::User)
            .is_err()
    );
    let call = Uuid::new_v4();
    committed(
        &mut s,
        draft(
            session,
            "tool.intent",
            json!({"call_id":call,"plan":{"name":"command.execute"}}),
        ),
    );
    let evidence = committed(
        &mut s,
        draft(
            session,
            "tool.result",
            json!({"call_id":call,"status":"unknown","effect":"unknown","message":{"role":"tool","tool_call_id":"test","content":"unknown"}}),
        ),
    );
    let mut args = update(&s, session, "New");
    args.document.completed_operations.push(CompletedOperation {
        call_id: call,
        result_event_id: evidence.event_id,
    });
    assert!(
        s.progress_save(session, Uuid::new_v4(), args, Generator::User)
            .is_err()
    );
    let mut args = update(&s, session, "New");
    args.document.pending = vec!["大".repeat(342)];
    assert_eq!(
        s.progress_save(session, Uuid::new_v4(), args, Generator::User)
            .unwrap_err()
            .code,
        -32602
    );
    let current = s.progress_get(session).unwrap();
    assert_eq!(current["revision"], 1);
    assert_eq!(current["summary"]["document"]["pending"][0], "Keep me");
    assert_eq!(current["status"], "update_failed");
    assert!(!s.controls(session).unwrap().needs_review);
    assert!(s.list_inputs(session).unwrap().is_empty());
}

#[test]
fn progress_catalog_bounds_utf8_and_excludes_model_reasoning_and_bookkeeping() {
    let (_temp, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    let session = s.create_session(Uuid::new_v4(), "progress").unwrap().id;
    for _ in 0..18 {
        source(&mut s, session, &"汉".repeat(200));
    }
    let before = s.progress_get(session).unwrap();
    committed(
        &mut s,
        draft(
            session,
            "model.response",
            json!({"purpose":"main","message":{"role":"assistant","reasoning_content":"private","content":"assertion"}}),
        ),
    );
    let call = Uuid::new_v4();
    committed(
        &mut s,
        draft(
            session,
            "tool.intent",
            json!({"call_id":call,"plan":{"name":"progress.get"}}),
        ),
    );
    committed(
        &mut s,
        draft(
            session,
            "tool.result",
            json!({"call_id":call,"message":{"role":"tool","content":"bookkeeping"}}),
        ),
    );
    let after = s.progress_get(session).unwrap();
    assert_eq!(after["source_digest"], before["source_digest"]);
    assert_eq!(after["source_count"], 18);
    assert_eq!(after["sources"].as_array().unwrap().len(), 16);
    assert!(
        after["sources"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["text"].as_str().unwrap().len() == 510 && s["truncated"] == true)
    );
    assert!(!after.to_string().contains("private"));
}

#[test]
fn progress_bad_revision_and_old_conflict_do_not_hide_current_failure() {
    let (_temp, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    let session = s.create_session(Uuid::new_v4(), "progress").unwrap().id;
    let first = update(&s, session, "Original");
    s.progress_save(session, Uuid::new_v4(), first.clone(), Generator::User)
        .unwrap();
    let mut bad = update(&s, session, "New");
    bad.document.pending = vec!["".into()];
    assert!(
        s.progress_save(session, Uuid::new_v4(), bad, Generator::User)
            .is_err()
    );
    assert!(
        s.progress_save(session, Uuid::new_v4(), first, Generator::User)
            .is_err()
    );
    assert_eq!(
        s.progress_get(session).unwrap()["last_error"]["code"],
        "invalid_document"
    );
    let count = s.event_count(session).unwrap();
    let mut bad = update(&s, session, "New");
    bad.expected_revision = u64::MAX;
    assert!(
        s.progress_save(session, Uuid::new_v4(), bad, Generator::User)
            .is_err()
    );
    assert_eq!(s.event_count(session).unwrap(), count);
    assert_eq!(s.progress_get(session).unwrap()["revision"], 1);
}

#[test]
fn progress_archive_workspace_scope_and_operation_reservation_survive_reopen() {
    let (temp, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    let session = s.create_session(Uuid::new_v4(), "progress").unwrap().id;
    let operation = Uuid::new_v4();
    let args = update(&s, session, "Checkpoint");
    s.progress_save(session, operation, args, Generator::User)
        .unwrap();
    assert_eq!(
        s.create_session(operation, "duplicate").unwrap_err().code,
        CONFLICT
    );
    drop(s);
    let mut s = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        s.create_session(operation, "duplicate").unwrap_err().code,
        CONFLICT
    );
    s.apply_session_action(session, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    let args = update(&s, session, "Cannot change archived artifact");
    assert_eq!(
        s.progress_save(session, Uuid::new_v4(), args, Generator::User)
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert_eq!(s.progress_get(session).unwrap()["revision"], 1);
    drop(s);
    let other = temp.path().join("other-workspace");
    fs::create_dir(&other).unwrap();
    let s = Storage::open(&data, &other).unwrap();
    assert!(s.progress_get(session).is_err());
}

#[test]
fn progress_old_evidence_requires_intact_assets_and_bounded_reads() {
    let (_temp, data, workspace) = setup();
    let mut s = Storage::open(&data, &workspace).unwrap();
    let session = s.create_session(Uuid::new_v4(), "progress").unwrap().id;
    let asset = s
        .put_asset(
            &serde_json::to_vec(&json!({"role":"user","content":"original evidence"})).unwrap(),
        )
        .unwrap();
    let old = committed(
        &mut s,
        draft(session, "user.message", json!({"message_asset":asset})),
    );
    for _ in 0..17 {
        source(&mut s, session, "recent");
    }
    let first = update(&s, session, "keep original");
    s.progress_save(session, Uuid::new_v4(), first, Generator::User)
        .unwrap();
    let mut candidate = update(&s, session, "replace");
    candidate.document.established_facts = vec![Entry {
        text: "Fact".into(),
        evidence_refs: vec![old.event_id],
    }];
    fs::write(s.asset_directory().join(&asset.sha256), b"corrupt").unwrap();
    assert!(
        s.progress_save(session, Uuid::new_v4(), candidate, Generator::User)
            .is_err()
    );
    assert_eq!(
        s.progress_get(session).unwrap()["summary"]["document"]["pending"][0],
        "keep original"
    );
    let huge = committed(
        &mut s,
        draft(
            session,
            "user.message",
            json!({"message_asset":{"sha256":"0".repeat(64),"bytes":crate::progress::MAX_SOURCE_BYTES+1}}),
        ),
    );
    let view = s.progress_get(session).unwrap();
    let last = view["sources"].as_array().unwrap().last().unwrap();
    assert_eq!(last["preview_unavailable"], "read_budget");
    let mut candidate = update(&s, session, "replace");
    candidate.document.established_facts = vec![Entry {
        text: "Fact".into(),
        evidence_refs: vec![huge.event_id],
    }];
    assert!(
        s.progress_save(session, Uuid::new_v4(), candidate, Generator::User)
            .unwrap_err()
            .message
            .contains("read budget")
    );
    assert_eq!(s.progress_get(session).unwrap()["revision"], 1);
}
