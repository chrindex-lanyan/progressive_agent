//! Opt-in synthetic measurement of the actual append cache, not a memory cap.
use super::*;
use std::mem::size_of;
use std::time::Instant;

// A conservative accounting floor: known owned string/vector capacities only.
// serde_json map nodes, allocator overhead, SQLite, recent events, temporary
// clones and the rest of Storage are excluded. This is NOT RSS or peak memory.
fn value_heap_floor(value: &Value) -> usize {
    match value {
        Value::String(text) => text.capacity(),
        Value::Array(values) => {
            values.capacity() * size_of::<Value>()
                + values.iter().map(value_heap_floor).sum::<usize>()
        }
        Value::Object(values) => values
            .iter()
            .map(|(key, value)| key.capacity() + value_heap_floor(value))
            .sum(),
        _ => 0,
    }
}

fn event_heap_floor(event: &JournalEvent) -> usize {
    event.seq.capacity()
        + event.kind.capacity()
        + event.created_at.capacity()
        + event.checksum.as_ref().map_or(0, String::capacity)
        + value_heap_floor(&event.payload)
}

fn cache_snapshot(store: &Storage, sessions: &[Uuid]) -> Value {
    let entries: Vec<Value> = store
        .journal_cache
        .iter()
        .map(|entry| {
            let body_bytes: usize = entry
                .events
                .iter()
                .filter_map(|event| event.payload["tag"].as_str())
                .map(str::len)
                .sum();
            let event_bytes: usize = entry
                .events
                .iter()
                .map(|event| serde_json::to_vec(event).unwrap().len())
                .sum();
            let heap_floor = entry.events.capacity() * size_of::<JournalEvent>()
                + entry.events.iter().map(event_heap_floor).sum::<usize>()
                + entry
                    .head
                    .as_ref()
                    .map_or(0, |(_, id, hash)| id.capacity() + hash.capacity());
            assert!(heap_floor >= body_bytes);
            json!({
                "session_index": sessions.iter().position(|id| *id == entry.session).unwrap(),
                "events": entry.events.len(),
                "tag_utf8_bytes": body_bytes,
                "serialized_event_bytes": event_bytes,
                "visible_heap_floor_bytes": heap_floor,
            })
        })
        .collect();
    let total = |key: &str| {
        entries
            .iter()
            .map(|entry| entry[key].as_u64().unwrap())
            .sum::<u64>()
    };
    json!({
        "cached_sessions": entries.len(),
        "tag_utf8_bytes": total("tag_utf8_bytes"),
        "serialized_event_bytes": total("serialized_event_bytes"),
        "visible_heap_floor_bytes": total("visible_heap_floor_bytes")
            + (store.journal_cache.capacity() * size_of::<CachedJournal>()) as u64,
        "entries_oldest_first": entries,
    })
}

#[test]
fn journal_cache_measurement_accounts_for_owned_capacity_not_characters() {
    let mut text = String::with_capacity(64);
    text.push_str("缓存");
    let capacity = text.capacity();
    assert_eq!(text.len(), 6);
    let mut values = Vec::with_capacity(4);
    values.push(Value::String(text));
    let expected = values.capacity() * size_of::<Value>() + capacity;
    let array = Value::Array(values);
    assert_eq!(value_heap_floor(&array), expected);
    let mut key = String::with_capacity(32);
    key.push_str("key");
    let key_capacity = key.capacity();
    let object = Value::Object([(key, array)].into_iter().collect());
    assert_eq!(value_heap_floor(&object), key_capacity + expected);
}

fn measured_append(store: &mut Storage, session: Uuid, expected_scans: u64) -> Value {
    let scans = store.journal_full_scan_count();
    let journal_bytes = fs::metadata(store.journal_path(session)).unwrap().len();
    let started = Instant::now();
    let event = append_audit(store, session, "measurement probe");
    let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap();
    let scan_delta = store.journal_full_scan_count() - scans;
    assert_eq!(scan_delta, expected_scans);
    let seq = event.seq.parse::<u64>().unwrap();
    assert_eq!(
        receipt(store, session),
        Some((seq, event.event_id.to_string()))
    );
    assert_eq!(indexed_rows(store, session), i64::try_from(seq).unwrap());
    json!({
        "elapsed_us": elapsed_us,
        "append_full_scan_delta": scan_delta,
        "journal_bytes_before": journal_bytes,
        "new_seq": seq,
    })
}

#[test]
#[ignore = "opt-in synthetic disk/heap measurement; not a latency threshold"]
fn journal_cache_measurement_offline_baseline() {
    const EVENTS_PER_SESSION: usize = 16;
    let mut cases = Vec::new();
    for (name, body_sizes) in [
        ("one_small", vec![1024]),
        ("four_small", vec![1024; 4]),
        ("four_large", vec![256 * 1024; 4]),
        ("mixed_five", vec![1024, 1024, 1024, 256 * 1024, 1024]),
        // Stay below the existing 1 MiB per-line gate including JSON metadata.
        ("one_larger", vec![512 * 1024]),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mut store = open_store(&temp);
        let sessions: Vec<Uuid> = body_sizes
            .iter()
            .enumerate()
            .map(|(index, _)| {
                store
                    .create_session(Uuid::new_v4(), &format!("synthetic-{index}"))
                    .unwrap()
                    .id
            })
            .collect();
        for (session, bytes) in sessions.iter().zip(&body_sizes) {
            let body = "x".repeat(*bytes);
            for _ in 0..EVENTS_PER_SESSION {
                append_audit(&mut store, *session, &body);
            }
        }
        assert_eq!(store.journal_full_scan_count(), sessions.len() as u64);
        let baseline = cache_snapshot(&store, &sessions);
        let retained_start = sessions.len().saturating_sub(MAX_CACHED_JOURNALS);
        let expected_bytes: usize =
            body_sizes[retained_start..].iter().sum::<usize>() * EVENTS_PER_SESSION;
        assert_eq!(baseline["tag_utf8_bytes"], expected_bytes);
        assert_eq!(
            baseline["cached_sessions"],
            sessions.len().min(MAX_CACHED_JOURNALS)
        );
        let evicted_revisit = if sessions.len() > MAX_CACHED_JOURNALS {
            assert_eq!(baseline["entries_oldest_first"][0]["session_index"], 1);
            Some(measured_append(&mut store, sessions[0], 1))
        } else {
            None
        };
        // Choose the largest retained session, including in the mixed case.
        let target_index = body_sizes
            .iter()
            .enumerate()
            .max_by_key(|(_, bytes)| *bytes)
            .unwrap()
            .0;
        let target = sessions[target_index];
        assert!(
            store
                .journal_cache
                .iter()
                .any(|entry| entry.session == target)
        );
        let hot: Vec<Value> = (0..3)
            .map(|_| measured_append(&mut store, target, 0))
            .collect();
        // Explicit cache invalidation simulates a miss/bypass. It does not
        // implement or select any eviction budget, and does not delete data.
        let cold: Vec<Value> = (0..3)
            .map(|_| {
                store.invalidate_journal_cache(target);
                measured_append(&mut store, target, 1)
            })
            .collect();
        let rewarmed = measured_append(&mut store, target, 0);
        let after = cache_snapshot(&store, &sessions);
        for session in &sessions {
            // Full physical verification independently checks the final bytes,
            // checksums and committed boundary, not just the in-memory cache.
            let events = store.events(*session, 0, 1000).unwrap();
            let last = events.last().unwrap();
            assert_eq!(indexed_rows(&store, *session), events.len() as i64);
            assert_eq!(
                receipt(&store, *session),
                Some((events.len() as u64, last.event_id.to_string()))
            );
        }
        cases.push(json!({
            "name": name,
            "body_bytes_per_event_by_session": body_sizes,
            "events_per_session_before_probes": EVENTS_PER_SESSION,
            "baseline": baseline,
            "target_session_index": target_index,
            "evicted_revisit": evicted_revisit,
            "hot_appends": hot,
            "forced_cold_appends": cold,
            "rewarmed_append": rewarmed,
            "after_probes": after,
        }));
    }
    println!(
        "CORE003_MEASUREMENT {}",
        json!({
            "schema_version": 1,
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "debug_assertions": cfg!(debug_assertions),
            "configured_session_cap": MAX_CACHED_JOURNALS,
            "policy_changed": false,
            "scope": "isolated synthetic Storage; append misses, not OS page-cache misses",
            "heap_metric": "owned string/vector capacity floor, not RSS or peak; excludes JSON map nodes, allocator overhead, recent-event cache, SQLite and transient copies",
            "timing_scope": "three diagnostic samples per path in this build; no latency SLA or production extrapolation",
            "cases": cases,
        })
    );
}
