use super::*;

pub(super) fn accounted(store: &Storage) -> usize {
    let bytes: usize = store
        .journal_cache
        .iter()
        .map(|entry| entry.accounted_bytes)
        .sum();
    assert!(bytes <= store.journal_cache_max_bytes);
    for entry in &store.journal_cache {
        let heap = entry
            .events
            .iter()
            .try_fold(0usize, |bytes, event| {
                bytes.checked_add(event_heap_bytes(event)?)
            })
            .unwrap();
        assert_eq!(entry.event_heap_bytes, heap);
        assert_eq!(
            Some(entry.accounted_bytes),
            journal_cache_charge(entry.events.capacity(), heap, &entry.head)
        );
    }
    bytes
}

fn retry(store: &mut Storage, event: &JournalEvent) {
    let result = store.append(EventDraft {
        event_id: event.event_id,
        session_id: event.session_id,
        kind: event.kind.clone(),
        created_at: event.created_at.clone(),
        payload: event.payload.clone(),
    });
    assert!(
        matches!(result, AppendOutcome::Committed(ref previous) if previous.event_id == event.event_id)
    );
}

fn restore(store: &mut Storage, entry: CachedJournal) -> bool {
    let CachedJournal {
        session,
        version,
        head,
        events,
        event_heap_bytes,
        ..
    } = entry;
    let admitted = store.reserve_cached_journal(
        session,
        version,
        head,
        events.capacity(),
        Some(event_heap_bytes),
    );
    if admitted {
        store.journal_cache.last_mut().unwrap().events = events;
    }
    admitted
}

#[test]
fn journal_cache_charge_counts_owned_capacities_and_recursive_json_slots() {
    let mut text = String::with_capacity(1024);
    text.push('x');
    let text_capacity = text.capacity();
    let mut key = String::with_capacity(64);
    key.push('k');
    let key_capacity = key.capacity();
    let mut object = serde_json::Map::new();
    object.insert(key, Value::String(text));
    let mut array = Vec::with_capacity(8);
    array.push(Value::Object(object));
    array.extend([Value::Null, Value::Bool(true), json!(42)]);
    let array_capacity = array.capacity();
    let payload = Value::Array(array);
    let heap = array_capacity * std::mem::size_of::<Value>()
        + std::mem::size_of::<(String, Value)>()
        + key_capacity
        + text_capacity;
    assert_eq!(value_heap_bytes(&payload), Some(heap));
    let event = JournalEvent {
        schema_version: SCHEMA_VERSION,
        event_id: Uuid::new_v4(),
        session_id: Uuid::new_v4(),
        seq: "1".into(),
        kind: "audit.note".into(),
        created_at: now_timestamp(),
        payload,
        checksum: Some("a".repeat(64)),
    };
    let expected = heap
        + event.seq.capacity()
        + event.kind.capacity()
        + event.created_at.capacity()
        + event.checksum.as_ref().unwrap().capacity();
    assert_eq!(event_heap_bytes(&event), Some(expected));
    let head = Some((1, "id".to_owned(), "digest".to_owned()));
    assert_eq!(
        journal_cache_charge(4, expected, &head),
        Some(
            std::mem::size_of::<CachedJournal>()
                + 4 * std::mem::size_of::<JournalEvent>()
                + expected
                + 2
                + 6
        )
    );
    assert_eq!(journal_cache_charge(usize::MAX, 0, &None), None);
    assert_eq!(journal_cache_charge(0, usize::MAX, &None), None);
}

#[test]
fn journal_cache_exact_budget_admits_and_one_byte_less_bypasses() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    assert_eq!(store.journal_cache_max_bytes, 64 * 1024 * 1024);
    let session = store
        .create_session(Uuid::new_v4(), "exact budget")
        .unwrap()
        .id;
    append_audit(&mut store, session, "body");
    let bytes = accounted(&store);
    let entry = store.journal_cache.pop().unwrap();
    store.journal_cache_max_bytes = bytes;
    assert!(restore(&mut store, entry));
    assert_eq!(accounted(&store), bytes);
    let entry = store.journal_cache.pop().unwrap();
    store.journal_cache_max_bytes = bytes - 1;
    assert!(!restore(&mut store, entry));
    assert_eq!(accounted(&store), 0);
    assert!(
        fs::metadata(store.journal_path(session)).unwrap().len()
            < store.journal_cache_max_bytes as u64
    );
    let measured = store.journal_cache_measured_events;
    append_audit(&mut store, session, "after rejected cache admission");
    assert_eq!(store.journal_cache_measured_events, measured);
    assert_eq!(store.events(session, 0, 1000).unwrap().len(), 3);
}

#[test]
fn journal_cache_zero_and_tiny_budgets_keep_bodies_uncached_in_all_open_paths() {
    for budget in [0, 1] {
        for mode in ["standalone", "default", "fixed"] {
            let temp = tempfile::tempdir().unwrap();
            let data = temp.path().join("data");
            let settings = StorageSettings {
                journal_cache_max_bytes: budget,
                ..Default::default()
            };
            let mut store = match mode {
                "fixed" => Storage::open_fixed_workspace_with_settings(
                    &data,
                    temp.path(),
                    Uuid::new_v4(),
                    settings,
                ),
                "default" => {
                    Storage::open_default_workspace_with_settings(&data, temp.path(), settings)
                }
                _ => Storage::open_with_settings(&data, temp.path(), settings),
            }
            .unwrap();
            assert_eq!(store.journal_cache_max_bytes, budget);
            let session = store.create_session(Uuid::new_v4(), "uncached").unwrap().id;
            let first = append_audit(&mut store, session, "one");
            append_audit(&mut store, session, "two");
            retry(&mut store, &first);
            // A positive budget can reuse the verified prefix for the second append.
            // Both modes reread the old event when retrying its identity.
            assert_eq!(
                store.journal_full_scan_count(),
                if budget == 0 { 3 } else { 2 }
            );
            assert_eq!(accounted(&store), 0);
            if budget == 0 {
                assert_eq!(store.journal_cache_measured_events, 0);
            }
            assert_eq!(store.events(session, 0, 1000).unwrap().len(), 3);
        }
    }
}

#[test]
fn journal_cache_byte_lru_evicts_before_the_four_entry_limit() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let mut events = Vec::new();
    for _ in 0..3 {
        let session = store.create_session(Uuid::new_v4(), "byte LRU").unwrap().id;
        events.push(append_audit(&mut store, session, &"x".repeat(8192)));
    }
    let max_entry = store
        .journal_cache
        .iter()
        .map(|entry| entry.accounted_bytes)
        .max()
        .unwrap();
    store.clear_journal_caches();
    store.journal_cache_max_bytes = max_entry * 2;
    retry(&mut store, &events[0]);
    retry(&mut store, &events[1]);
    assert_eq!(store.journal_cache.len(), 2);
    let scans = store.journal_full_scan_count();
    retry(&mut store, &events[0]); // Refresh recency without changing its charge.
    assert_eq!(store.journal_full_scan_count(), scans);
    retry(&mut store, &events[2]);
    assert_eq!(store.journal_full_scan_count(), scans + 1);
    assert_eq!(
        store
            .journal_cache
            .iter()
            .map(|entry| entry.session)
            .collect::<Vec<_>>(),
        vec![events[0].session_id, events[2].session_id]
    );
    accounted(&store);
    store.clear_journal_caches();
    assert_eq!(accounted(&store), 0);
}

#[test]
fn journal_cache_hot_growth_measures_only_the_new_event_and_releases_overflow() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store.create_session(Uuid::new_v4(), "growth").unwrap().id;
    let first = append_audit(&mut store, session, "one");
    for _ in 0..32 {
        let measured = store.journal_cache_measured_events;
        append_audit(&mut store, session, "warm");
        assert_eq!(store.journal_cache_measured_events, measured + 1);
        accounted(&store); // Checks actual Vec capacity after reallocations too.
    }
    let measured = store.journal_cache_measured_events;
    let before = accounted(&store);
    retry(&mut store, &first);
    assert_eq!(store.journal_cache_measured_events, measured);
    assert_eq!(accounted(&store), before);
    store.journal_cache_max_bytes = before;
    append_audit(&mut store, session, &"x".repeat(4096));
    assert_eq!(store.journal_cache_measured_events, measured + 1);
    assert_eq!(accounted(&store), 0);
    let scans = store.journal_full_scan_count();
    append_audit(&mut store, session, "cold oversized");
    assert_eq!(store.journal_full_scan_count(), scans + 1);
    assert_eq!(accounted(&store), 0);
}

#[test]
fn journal_cache_oversized_cold_journal_preserves_other_entries_and_detects_damage() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let small = store.create_session(Uuid::new_v4(), "small").unwrap().id;
    let large = store.create_session(Uuid::new_v4(), "large").unwrap().id;
    let small_event = append_audit(&mut store, small, "small");
    append_audit(&mut store, large, &"x".repeat(32768));
    let small_bytes = store
        .journal_cache
        .iter()
        .find(|entry| entry.session == small)
        .unwrap()
        .accounted_bytes;
    store.clear_journal_caches();
    store.journal_cache_max_bytes = small_bytes + 1024;
    retry(&mut store, &small_event);
    append_audit(&mut store, large, "uncached tail");
    assert_eq!(store.journal_cache.len(), 1);
    assert_eq!(store.journal_cache[0].session, small);
    accounted(&store);
    OpenOptions::new()
        .append(true)
        .open(store.journal_path(large))
        .unwrap()
        .write_all(b"{garbage")
        .unwrap();
    let scans = store.journal_full_scan_count();
    let outcome = store.append(EventDraft {
        event_id: Uuid::new_v4(),
        session_id: large,
        kind: "audit.note".into(),
        created_at: now_timestamp(),
        payload: json!({"tag":"after damage"}),
    });
    assert!(matches!(outcome, AppendOutcome::Indeterminate { .. }));
    assert!(store.is_poisoned());
    assert_eq!(store.journal_full_scan_count(), scans + 1);
    assert!(
        store
            .journal_cache
            .iter()
            .all(|entry| entry.session != large)
    );
}

#[test]
fn journal_cache_admission_overflow_and_post_write_failure_release_reservations() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store.create_session(Uuid::new_v4(), "failure").unwrap().id;
    let event = append_audit(&mut store, session, "body");
    for (capacity, heap) in [(usize::MAX, Some(0)), (0, Some(usize::MAX)), (0, None)] {
        let version = transcript_file_version(&store.journal_path(session))
            .unwrap()
            .unwrap();
        let head = store.journal_head(session).unwrap();
        assert!(!store.reserve_cached_journal(session, version, head, capacity, heap));
        assert_eq!(accounted(&store), 0);
        retry(&mut store, &event);
        assert!(accounted(&store) > 0);
    }
    store.db.execute_batch("CREATE TRIGGER reject_cache_test_insert BEFORE INSERT ON event_index BEGIN SELECT RAISE(ABORT, 'fixture'); END;").unwrap();
    let outcome = store.append(EventDraft {
        event_id: Uuid::new_v4(),
        session_id: session,
        kind: "audit.note".into(),
        created_at: now_timestamp(),
        payload: json!({"tag":"forced index failure"}),
    });
    assert!(matches!(outcome, AppendOutcome::Indeterminate { .. }));
    assert!(store.is_poisoned());
    assert_eq!(accounted(&store), 0);
}
