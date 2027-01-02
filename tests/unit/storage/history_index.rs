use super::*;

fn value(text: &str) -> Arc<VisibleText> {
    Arc::new(VisibleText::build(text.into(), Vec::new(), &|| Ok(())).unwrap())
}
fn key(event: Uuid) -> Key {
    Key {
        workspace: Uuid::from_u128(1),
        session: Uuid::from_u128(2),
        event,
        digest: "0".repeat(64),
    }
}
fn count(store: &Storage) -> usize {
    store.history_index.0.lock().unwrap().rows.len()
}
fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Storage, Uuid) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let project = root.path().join("project");
    fs::create_dir(&project).unwrap();
    let mut store = Storage::open(&data, &project).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "indexed source")
        .unwrap()
        .id;
    (root, data, project, store, session)
}
fn append(store: &mut Storage, session: Uuid, kind: &str, payload: Value) -> JournalEvent {
    match store.append(EventDraft {
        event_id: Uuid::new_v4(),
        session_id: session,
        kind: kind.into(),
        created_at: now_timestamp(),
        payload,
    }) {
        AppendOutcome::Committed(event) => event,
        result => panic!("{result:?}"),
    }
}
fn message(store: &mut Storage, session: Uuid, text: &str) -> JournalEvent {
    let message = json!({"role":"user","content":text});
    let payload = if text.len() > 500_000 {
        let asset = store
            .put_asset(&serde_json::to_vec(&message).unwrap())
            .unwrap();
        json!({"message_asset":asset})
    } else {
        json!({"message":message})
    };
    append(store, session, "user.message", payload)
}
fn search(store: &Storage, session: Uuid, query: &str) -> Value {
    store
        .session_search(
            serde_json::from_value(json!({"session_id":session,"query":query})).unwrap(),
        )
        .unwrap()
}
fn pages(store: &Storage, session: Uuid, query: &str, mode: &str) -> Vec<Value> {
    let mut result = Vec::new();
    let mut cursor = Value::Null;
    for _ in 0..16 {
        let page = store
            .session_search(
                serde_json::from_value(json!({
                    "session_id":session,"query":query,"case_mode":mode,"limit":2,"cursor":cursor
                }))
                .unwrap(),
            )
            .unwrap();
        cursor = page["next_cursor"].clone();
        result.push(page);
        if cursor.is_null() {
            return result;
        }
    }
    panic!("history cursor did not finish")
}

#[test]
fn history_index_filter_never_drops_literal_utf8_or_short_matches() {
    for text in ["", "a", "Ab", "AaB\0中午 café Αα 🌱\nNeedle", "aBcABc abc"] {
        let indexed = value(text);
        let boundaries: Vec<_> = text
            .char_indices()
            .map(|(i, _)| i)
            .chain([text.len()])
            .collect();
        for &start in &boundaries {
            for &end in boundaries.iter().filter(|&&end| end >= start) {
                let query = &text[start..end];
                assert!(indexed.may_contain(query), "{text:?} / {query:?}");
                assert!(indexed.may_contain(&query.to_ascii_uppercase()));
            }
        }
        assert_eq!(&*indexed.folded, text.to_ascii_lowercase());
    }
    assert!(!value("old conclusion").may_contain("zzzz"));
}

#[test]
fn history_index_bounds_memory_and_entries_with_lru_and_oversized_fallback() {
    let index = HistoryIndex::default();
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let small = value("bounded text");
    index.insert(key(first), small.clone());
    index.insert(key(second), small.clone());
    for _ in 2..MAX_ENTRIES {
        index.insert(key(Uuid::new_v4()), small.clone());
    }
    assert!(index.get(&key(first)).is_some());
    index.insert(key(Uuid::new_v4()), small);
    assert!(index.get(&key(first)).is_some());
    assert!(index.get(&key(second)).is_none());
    assert_eq!(index.0.lock().unwrap().rows.len(), MAX_ENTRIES);
    index.clear();
    let large = value(&"x".repeat(MAX_BYTES / 4));
    index.insert(key(first), large.clone());
    index.insert(key(second), large);
    assert!(index.get(&key(first)).is_none());
    assert!(index.get(&key(second)).is_some());
    assert!(index.0.lock().unwrap().bytes <= MAX_BYTES);
    index.insert(key(first), value(&"x".repeat(MAX_BYTES / 2)));
    assert!(index.get(&key(first)).is_none());
    assert!(index.get(&key(second)).is_some());
}

#[test]
fn history_index_cold_warm_and_restart_preserve_pages_fingerprints_and_visibility() {
    let (_root, data, project, mut store, session) = fixture();
    let event = message(&mut store, session, "中文 Needle α needle NEEDLE\0");
    append(
        &mut store,
        session,
        "model.response",
        json!({"purpose":"main",
        "message":{"role":"assistant","content":"needle assistant","reasoning_content":"hidden needle"}}),
    );
    append(
        &mut store,
        session,
        "model.response",
        json!({"purpose":"auto_approval",
        "message":{"role":"assistant","content":"hidden needle"}}),
    );
    append(
        &mut store,
        session,
        "tool.result",
        json!({"message":{"role":"tool","content":"needle tool"}}),
    );
    let before = fs::read(store.journal_path(session)).unwrap();
    let cold = pages(&store, session, "needle", "ascii_insensitive");
    assert_eq!(
        cold.iter()
            .map(|p| p["matches"].as_array().unwrap().len())
            .sum::<usize>(),
        5
    );
    assert_eq!(count(&store), 3);
    let event_key = Key {
        workspace: store.workspace_id,
        session,
        event: event.event_id,
        digest: event.checksum.unwrap(),
    };
    let cached = store.history_index.get(&event_key).unwrap();
    assert_eq!(cold, pages(&store, session, "needle", "ascii_insensitive"));
    assert!(Arc::ptr_eq(
        &cached,
        &store.history_index.get(&event_key).unwrap()
    ));
    for (query, mode) in [
        ("中", "sensitive"),
        ("le", "ascii_insensitive"),
        ("NEEDLE", "sensitive"),
        ("hidden", "ascii_insensitive"),
    ] {
        let warm = pages(&store, session, query, mode);
        store.history_index.clear();
        assert_eq!(warm, pages(&store, session, query, mode));
        if query == "hidden" {
            assert!(warm[0]["matches"].as_array().unwrap().is_empty());
        }
    }
    assert_eq!(fs::read(store.journal_path(session)).unwrap(), before);
    drop(store);
    let store = Storage::open(&data, &project).unwrap();
    assert_eq!(count(&store), 0);
    assert_eq!(cold, pages(&store, session, "needle", "ascii_insensitive"));
    assert_eq!(fs::read(store.journal_path(session)).unwrap(), before);
}

#[test]
fn history_index_rebuild_preserves_scan_budget_utf8_boundary_and_frozen_cursor() {
    let (_root, _data, _project, mut store, session) = fixture();
    let text = "x".repeat(1024 * 1024 - 1) + "中Needle α tail Needle";
    message(&mut store, session, &text);
    let cold = pages(&store, session, "中N", "sensitive");
    assert_eq!(cold[0]["matches"][0]["match_start"], 1024 * 1024 - 1);
    assert_eq!(cold, pages(&store, session, "中N", "sensitive"));
    let absent = pages(&store, session, "absent", "sensitive");
    assert_eq!(absent[0]["limit_reason"], "scan_bytes");
    assert_eq!(absent[0]["scanned_bytes"], 1024 * 1024 + 2);
    assert!(absent[0]["matches"].as_array().unwrap().is_empty());
    assert!(absent.last().unwrap()["next_cursor"].is_null());
    store.history_index.clear();
    assert_eq!(absent, pages(&store, session, "absent", "sensitive"));
    message(&mut store, session, "absent appended after cutoff");
    store.history_index.clear();
    let continued = store.session_search(serde_json::from_value(json!({
        "session_id":session,"query":"absent","case_mode":"sensitive","limit":2,"cursor":absent[0]["next_cursor"]
    })).unwrap()).unwrap();
    assert_eq!(&continued, &absent[1]);
}

#[test]
fn history_index_warm_negative_filter_still_verifies_rendered_and_original_assets() {
    for original in [false, true] {
        for missing in [false, true] {
            let (_root, _data, _project, mut store, session) = fixture();
            let mut payload = serde_json::to_value(
                crate::context::render_injected(
                    InputOrigin::User,
                    "2026-11-08T00:00:00Z",
                    "2026-11-08T00:01:00Z",
                    "canonical needle 中文",
                )
                .unwrap(),
            )
            .unwrap();
            let rendered_bytes = serde_json::to_vec(&payload["message"]).unwrap();
            let original_bytes = payload["original_content"]
                .as_str()
                .unwrap()
                .as_bytes()
                .to_vec();
            let rendered = store.put_asset(&rendered_bytes).unwrap();
            let input = store.put_asset(&original_bytes).unwrap();
            payload.as_object_mut().unwrap().remove("message");
            payload.as_object_mut().unwrap().remove("original_content");
            payload["message_asset"] = json!(rendered);
            payload["original_content_asset"] = json!(input);
            payload["step_id"] = json!(Uuid::new_v4());
            append(&mut store, session, "user.message", payload);
            let first = search(&store, session, "needle");
            assert_eq!(count(&store), 1);
            let asset = if original { &input } else { &rendered };
            let bytes = if original {
                &original_bytes
            } else {
                &rendered_bytes
            };
            let path = store.asset_directory().join(&asset.sha256);
            let permissions = fs::metadata(&path).unwrap().permissions();
            if missing {
                fs::remove_file(&path).unwrap();
            } else {
                let mut damaged = bytes.clone();
                damaged[0] ^= 1;
                fs::write(&path, damaged).unwrap();
            }
            let failure = store.session_search(
                serde_json::from_value(json!({"session_id":session,"query":"absent"})).unwrap(),
            );
            assert!(failure.is_err(), "original={original} missing={missing}");
            assert_eq!(count(&store), 0);
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(path, permissions).unwrap();
            assert_eq!(first, search(&store, session, "needle"));
        }
    }
}

#[test]
fn history_index_warm_hits_never_replace_canonical_journal_validation() {
    let (_root, _data, _project, mut store, session) = fixture();
    message(&mut store, session, "canonical needle");
    search(&store, session, "needle");
    assert_eq!(count(&store), 1);
    let path = store.journal_path(session);
    let bytes = fs::read_to_string(&path)
        .unwrap()
        .replace("canonical needle", "canonical NEEDLE");
    fs::write(path, bytes).unwrap();
    // Even a same-tick edit must be noticed by a later stable query.
    #[cfg(target_os = "linux")]
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(
        store
            .session_search(
                serde_json::from_value(json!({"session_id":session,"query":"needle"})).unwrap()
            )
            .is_err()
    );
}

#[test]
fn history_index_oversized_visible_text_remains_readable_without_index_admission() {
    let (_root, _data, _project, mut store, session) = fixture();
    let text = "中文 needle ".to_owned() + &"x".repeat(MAX_BYTES / 2);
    let event = message(&mut store, session, &text);
    let fingerprint = format!("{:x}", Sha256::digest(text.as_bytes()));
    for _ in 0..2 {
        let read = store.session_event_get(serde_json::from_value(json!({
            "session_id":session,"event_id":event.event_id,"max_bytes":14,"expected_text_sha256":fingerprint
        })).unwrap()).unwrap();
        assert_eq!(read["text"], &text[..14]);
        assert_eq!(read["text_bytes"], text.len());
        assert_eq!(read["end_of_event"], false);
        assert_eq!(count(&store), 0);
    }
}

#[test]
fn history_index_cancellation_at_any_warm_scan_boundary_never_publishes_partial_matches() {
    use std::cell::Cell;
    let (_root, _data, _project, mut store, session) = fixture();
    message(&mut store, session, "needle one needle two");
    message(&mut store, session, "unrelated");
    search(&store, session, "needle");
    let args = || serde_json::from_value(json!({"session_id":session,"query":"needle"})).unwrap();
    let calls = Cell::new(0);
    store
        .session_search_controlled(args(), &|| {
            calls.set(calls.get() + 1);
            Ok(())
        })
        .unwrap();
    for cutoff in 1..=calls.get() {
        let seen = Cell::new(0);
        let result = store.session_search_controlled(args(), &|| {
            seen.set(seen.get() + 1);
            if seen.get() >= cutoff {
                Err(RpcError::new(CONFLICT, "index fixture cancelled"))
            } else {
                Ok(())
            }
        });
        assert_eq!(
            result.unwrap_err().message,
            "index fixture cancelled",
            "cutoff={cutoff}"
        );
        store.check_healthy().unwrap();
    }
}

#[test]
fn history_index_poisoned_derived_state_falls_back_to_canonical_reads_and_can_rebuild() {
    let (_root, _data, _project, mut store, session) = fixture();
    message(&mut store, session, "needle preserved");
    let before = search(&store, session, "needle");
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = store.history_index.0.lock().unwrap();
            panic!("derived index fixture fault");
        }))
        .is_err()
    );
    assert_eq!(search(&store, session, "needle"), before);
    store.history_index.clear();
    assert_eq!(count(&store), 0);
    assert_eq!(search(&store, session, "needle"), before);
    assert_eq!(count(&store), 1);
    store.check_healthy().unwrap();
}

#[test]
fn history_index_session_lifecycle_purges_entries_and_rebuilds_only_visible_history() {
    let (_root, _data, _project, mut store, session) = fixture();
    let event = message(&mut store, session, "retained needle");
    search(&store, session, "needle");
    for action in [
        SessionAction::Archive,
        SessionAction::Delete,
        SessionAction::Restore,
    ] {
        store
            .apply_session_action(session, Uuid::new_v4(), action.clone())
            .unwrap();
        assert_eq!(count(&store), 0);
        let read = store.session_event_get(
            serde_json::from_value(json!({"session_id":session,"event_id":event.event_id}))
                .unwrap(),
        );
        if matches!(action, SessionAction::Delete) {
            assert!(read.is_err());
            let page = store
                .workspace_history_search(
                    serde_json::from_value(json!({"query":"needle","lifecycle":"all"})).unwrap(),
                )
                .unwrap();
            assert!(page["matches"].as_array().unwrap().is_empty());
            assert_eq!(count(&store), 0);
        } else {
            assert_eq!(read.unwrap()["text"], "retained needle");
            assert_eq!(
                search(&store, session, "needle")["matches"][0]["event_id"],
                json!(event.event_id)
            );
            assert_eq!(count(&store), 1);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn history_index_workspace_lifecycle_discards_entries_without_altering_retained_text() {
    let (_root, _data, _project, mut store, session) = fixture();
    message(&mut store, session, "retained needle");
    let before = search(&store, session, "needle");
    for archived in [true, false] {
        let args = workspaces::WorkspaceActionArgs {
            workspace_id: store.workspace_id,
            operation_id: Uuid::new_v4(),
            expected_revision: store.workspace_info().unwrap()["revision"]
                .as_u64()
                .unwrap(),
            confirm: true,
        };
        let transition = store.change_workspace(args, archived, "operator").unwrap();
        transition.guard.unwrap().finish().unwrap();
        assert_eq!(count(&store), 0);
        assert_eq!(search(&store, session, "needle"), before);
        assert_eq!(count(&store), 1);
    }
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn search_and_detail_borrow_live_rows_and_keep_cursor_after_snapshot_retirement() {
    let (_root, _data, _project, mut store, session) = fixture();
    store.journal_cache_max_bytes = 48 * 1024;
    let first = message(&mut store, session, "first needle");
    let second = message(&mut store, session, "second needle");
    let payload = json!({"purpose":"main","skills":{"catalog":"x".repeat(12*1024)}});
    for _ in 0..5 {
        append(&mut store, session, "request.snapshot", payload.clone());
    }
    store.main_request_history(session, true).unwrap();
    // Explicit searches wait out a coarse Linux change timestamp before a hit.
    #[cfg(target_os = "linux")]
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let page = store
        .session_search(
            serde_json::from_value(json!({
                "session_id":session,"query":"needle","limit":1
            }))
            .unwrap(),
        )
        .unwrap();
    assert_eq!(page["matches"][0]["event_id"], json!(first.event_id));
    assert!(page["next_cursor"].is_string());
    append(&mut store, session, "request.snapshot", payload);
    #[cfg(target_os = "linux")]
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let next = store
        .session_search(
            serde_json::from_value(json!({
                "session_id":session,"query":"needle","limit":1,"cursor":page["next_cursor"]
            }))
            .unwrap(),
        )
        .unwrap();
    assert_eq!(next["matches"][0]["event_id"], json!(second.event_id));
    let before = crate::storage::journal_scan_count_for_test();
    assert_eq!(
        search(&store, session, "needle")["matches"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let read = store
        .session_event_get(
            serde_json::from_value(json!({
                "session_id":session,"event_id":second.event_id
            }))
            .unwrap(),
        )
        .unwrap();
    assert_eq!(read["text"], "second needle");
    assert_eq!(crate::storage::journal_scan_count_for_test(), before);
}
