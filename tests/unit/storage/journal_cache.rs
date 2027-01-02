use super::*;

#[cfg(any(target_os = "linux", windows))]
#[path = "journal_cache_measurement.rs"]
mod measurement;

#[cfg(any(target_os = "linux", windows))]
#[path = "journal_cache_budget.rs"]
mod budget;

fn open_store(temp: &tempfile::TempDir) -> Storage {
    Storage::open(&temp.path().join("data"), temp.path()).unwrap()
}

fn append_audit(store: &mut Storage, session: Uuid, tag: &str) -> JournalEvent {
    match store.append(EventDraft {
        event_id: Uuid::new_v4(),
        session_id: session,
        kind: "audit.note".into(),
        created_at: now_timestamp(),
        payload: json!({"tag": tag}),
    }) {
        AppendOutcome::Committed(event) => event,
        other => panic!("audit append failed: {other:?}"),
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn receipt(store: &Storage, session: Uuid) -> Option<(u64, String)> {
    store
        .db
        .query_row(
            "SELECT seq,event_id FROM journal_heads WHERE session_id=?1",
            [session.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .unwrap()
}

fn indexed_rows(store: &Storage, session: Uuid) -> i64 {
    store
        .db
        .query_row(
            "SELECT count(*) FROM event_index WHERE session_id=?1",
            [session.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

#[cfg(any(target_os = "linux", windows))]
fn read_results(session: Uuid) -> [EventDraft; 2] {
    std::array::from_fn(|_| {
        let event_id = Uuid::new_v4();
        EventDraft {
            event_id,
            session_id: session,
            kind: "tool.result".into(),
            created_at: now_timestamp(),
            payload: json!({"call_id":Uuid::new_v4(),"primary_result_event_id":event_id,
                "status":"completed","effect":"read"}),
        }
    })
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn grouped_read_results_extend_the_cache_index_and_chain_in_order() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store.create_session(Uuid::new_v4(), "reads").unwrap().id;
    append_audit(&mut store, session, "prefix");
    let drafts = read_results(session);
    let results = store.try_append_read_results(&drafts).unwrap().unwrap();
    assert_eq!(results.len(), drafts.len());
    for (i, event) in results.iter().enumerate() {
        assert_eq!(event.seq, (3 + i).to_string());
        assert_eq!(event.event_id, drafts[i].event_id);
        assert_eq!(event.payload, drafts[i].payload);
        assert_eq!(
            store.indexed_event_owner(event.event_id).unwrap(),
            Some(session)
        );
    }
    assert_eq!(
        receipt(&store, session),
        Some((4, drafts[1].event_id.to_string()))
    );
    assert!(budget::accounted(&store) > 0);
    store.chain_check_for_test(session).unwrap();
    assert_eq!(append_audit(&mut store, session, "after group").seq, "5");
    assert_eq!(store.journal_full_scan_count(), 1);

    // A conflict in the second slot must leave even the first slot unwritten.
    let [fresh, _] = read_results(session);
    let mixed = [fresh, drafts[1].clone()];
    assert!(store.try_append_read_results(&mixed).unwrap().is_none());
    assert_eq!(store.events(session, 0, 100).unwrap().len(), 5);
    assert_eq!(indexed_rows(&store, session), 5);
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn oversized_append_reuses_verified_prefix_for_read_groups_and_skill_guards() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store.create_session(Uuid::new_v4(), "streamed").unwrap().id;
    store.journal_cache_max_bytes = 1;
    let selection = Uuid::new_v4();
    let draft = |event_id, kind: &str| EventDraft {
        event_id,
        session_id: session,
        kind: kind.into(),
        created_at: now_timestamp(),
        payload: json!({}),
    };
    assert!(matches!(
        store.append(draft(selection, "skill.selection")),
        AppendOutcome::Committed(_)
    ));
    let scans = store.journal_full_scan_count();
    // Ordinary run bookkeeping changes this connection's SQLite write count.
    store
        .db
        .execute(
            "UPDATE sessions SET title=title WHERE id=?1",
            [session.to_string()],
        )
        .unwrap();
    let reads = read_results(session);
    let results = store.try_append_read_results(&reads).unwrap().unwrap();
    assert_eq!(results[0].seq, "3");
    assert_eq!(results[1].seq, "4");
    let snapshot = draft(Uuid::new_v4(), "request.snapshot");
    let outcome = store.append_checking_latest(snapshot, "skill.selection", |latest| {
        assert_eq!(latest, Some(selection));
        Ok(())
    });
    assert!(matches!(outcome, AppendOutcome::Committed(_)));
    assert_eq!(store.journal_full_scan_count(), scans);
    assert!(store.journal_cache.is_empty());
    assert_eq!(indexed_rows(&store, session), 5);
    assert!(store.try_append_read_results(&reads).unwrap().is_none());
    store.chain_check_for_test(session).unwrap();
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn verified_append_supplies_the_next_main_and_ui_reads_without_a_scan() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store.create_session(Uuid::new_v4(), "warm").unwrap().id;
    append_audit(&mut store, session, "prefix");
    for _ in 0..2 {
        let tail = append_audit(&mut store, session, "new");
        let before = journal_scan_count_for_test();
        let (main, _, total) = store.main_request_history(session, true).unwrap();
        assert_eq!(main.len(), 1);
        store
            .with_live_observation(session, |_, all| {
                assert_eq!(all.len(), total);
                assert_eq!(all.last().unwrap().event_id, tail.event_id);
                Ok(())
            })
            .unwrap();
        store.visit_state_history(session, true, |_, _| {}).unwrap();
        assert_eq!(journal_scan_count_for_test(), before);
    }
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn pending_input_batch_uses_one_history_even_after_restart_and_eviction() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store.create_session(Uuid::new_v4(), "inputs").unwrap().id;
    let before = journal_scan_count_for_test();
    assert!(store.pending_input_batch(session).unwrap().0.is_empty());
    assert_eq!(journal_scan_count_for_test(), before);

    let [first, second, third] = ["one", "two", "three"].map(|text| {
        store
            .enqueue_input(session, Uuid::new_v4(), text)
            .unwrap()
            .id
    });
    // Crash after the first message, before the consuming snapshot.
    assert!(matches!(
        store.append(EventDraft {
            event_id: first,
            session_id: session,
            kind: "user.message".into(),
            created_at: now_timestamp(),
            payload: json!({"input_id":first}),
        }),
        AppendOutcome::Committed(_)
    ));
    append_audit(&mut store, session, &"x".repeat(32 * 1024));
    let check = |store: &Storage, scans| {
        let before = journal_scan_count_for_test();
        let (inputs, new_ids) = store.pending_input_batch(session).unwrap();
        assert!(inputs.iter().map(|i| i.id).eq([first, second, third]));
        assert_eq!(new_ids, HashSet::from([second, third]));
        assert_eq!(journal_scan_count_for_test() - before, scans);
    };
    check(&store, 0);
    drop(store);
    let mut store = open_store(&temp);
    store.clear_journal_caches();
    store.journal_cache_max_bytes = 8 * 1024;
    check(&store, 1);
    store.main_request_history(session, true).unwrap();
    assert!(store.verified_offsets(session).unwrap().unwrap().partial());
    check(&store, 0);

    let other = store.create_session(Uuid::new_v4(), "peer").unwrap().id;
    store
        .db
        .execute(
            "UPDATE event_index SET session_id=?1 WHERE event_id=?2",
            params![other.to_string(), first.to_string()],
        )
        .unwrap();
    assert_eq!(
        store.pending_input_batch(session).unwrap_err().code,
        CONFLICT
    );
    store
        .db
        .execute(
            "DELETE FROM event_index WHERE event_id=?1",
            [first.to_string()],
        )
        .unwrap();
    store.clear_journal_caches();
    check(&store, 1);
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn live_history_spills_snapshot_lists_but_preserves_raw_pages_and_counts() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store.create_session(Uuid::new_v4(), "live").unwrap().id;
    store.journal_cache_max_bytes = 120 * 1024;
    let marker = append_audit(&mut store, session, "warm-prefix");
    let ids = vec![marker.event_id; 450];
    for _ in 0..5 {
        let outcome = store.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: session,
            kind: "request.snapshot".into(),
            created_at: now_timestamp(),
            payload: json!({"purpose":"main","context_event_ids":ids}),
        });
        assert!(matches!(outcome, AppendOutcome::Committed(_)));
    }
    let path = store.journal_path(session);
    // Like a long conversation: raw bytes fit, decoded snapshot lists do not.
    assert!(fs::metadata(&path).unwrap().len() < store.journal_cache_max_bytes as u64);
    assert!(store.journal_cache.is_empty());
    let (initial, _, _) = store.main_request_history(session, true).unwrap();
    assert_eq!(initial[1].payload["context_event_ids"], json!([]));
    assert_eq!(initial[5].payload["context_event_ids"], json!(ids));
    assert!(store.live_index.is_some());
    append_audit(&mut store, session, "suffix");
    let before = journal_scan_count_for_test();
    let reads = read_results(session);
    store.try_append_read_results(&reads).unwrap().unwrap();
    let (next, _, total) = store.main_request_history(session, true).unwrap();
    assert_eq!(total, 10);
    assert_eq!(next.len(), 8);
    assert_eq!(next.last().unwrap().event_id, reads[1].event_id);
    let mut counts = Vec::new();
    store
        .visit_state_history(session, true, |_, n| counts.extend(n))
        .unwrap();
    assert_eq!(counts, vec![450; 5]);
    let raw = store.event_page(session, 2, 1, true).unwrap().0;
    assert_eq!(raw[0].payload["context_event_ids"], json!(ids));
    assert!(store.verified_transcript_end(session, 10).unwrap());
    store.visit_step_facts(session, |_| Ok(())).unwrap();
    assert_eq!(journal_scan_count_for_test(), before);
    // External edits invalidate the in-memory prefix even with a restored mtime.
    let mut bytes = fs::read(&path).unwrap();
    let at = bytes.windows(11).position(|b| b == b"warm-prefix").unwrap();
    bytes[at] = b'W';
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, bytes).unwrap();
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert_eq!(
        store.main_request_history(session, true).unwrap_err().code,
        STORAGE_ERROR
    );
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn live_history_loads_retired_catalogs_for_donors_recall_and_exact_reads() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store.create_session(Uuid::new_v4(), "catalogs").unwrap().id;
    store.journal_cache_max_bytes = 40 * 1024;
    let run = Uuid::new_v4();
    let append = |store: &mut Storage, kind: &str, payload| {
        let AppendOutcome::Committed(row) = store.append(EventDraft {
            session_id: session,
            event_id: Uuid::new_v4(),
            created_at: now_timestamp(),
            kind: kind.to_owned(),
            payload,
        }) else {
            panic!("fixture append failed")
        };
        row
    };
    let mut snapshots: Vec<JournalEvent> = Vec::new();
    for i in 0..6 {
        let mut payload = json!({
            "purpose":"main",
            "run_id":if i==0 {run} else {Uuid::new_v4()},
            "skills":{"catalog":"x".repeat(10 * 1024)},
            "project_instructions":{"system_offset":25,"sources":["AGENTS.md"]},
            "tool_name_mapping":{"file_read":"file.read"}
        });
        if i == 5 {
            payload[crate::projection::CHECKPOINT_FIELD] = json!(snapshots[1].event_id);
        }
        snapshots.push(append(&mut store, "request.snapshot", payload));
    }
    let (history, _, _) = store.main_request_history(session, true).unwrap();
    assert!(history[1].payload.get("skills").is_none());
    assert_eq!(
        history[1].payload["project_instructions"]["system_offset"],
        25
    );
    assert_eq!(
        history[1].payload["tool_name_mapping"]["file_read"],
        "file.read"
    );
    assert_eq!(history[2].payload, snapshots[1].payload);
    assert_eq!(history[6].payload, snapshots[5].payload);
    let index = store.live_index_for(session).unwrap().unwrap();
    assert!(index.charge() <= store.journal_cache_max_bytes);
    assert_eq!(index.rows()[6].payload, snapshots[5].payload);
    let scans = journal_scan_count_for_test();
    // A standalone checkpoint can supersede the previous donor, but the UI
    // still describes the most recent actual main request.
    append(
        &mut store,
        crate::projection::CHECKPOINT_KIND,
        json!({"purpose":"main", "context_checkpoint_snapshot_id":snapshots[1].event_id}),
    );
    let (checkpoint, _, _) = store.main_request_history(session, true).unwrap();
    assert_eq!(checkpoint[2].payload, snapshots[1].payload);
    assert_eq!(checkpoint[6].payload, snapshots[5].payload);
    append(
        &mut store,
        "tool.intent",
        json!({"run_id":run,"plan":{"name":"context.search"}}),
    );
    let (recalled, _, _) = store.main_request_history(session, true).unwrap();
    assert_eq!(recalled[1].payload, snapshots[0].payload);
    assert!(recalled[3].payload.get("skills").is_none());
    append(
        &mut store,
        "request.snapshot",
        json!({"purpose":"main","root_image_projection":{}}),
    );
    let (exact, _, _) = store.main_request_history(session, true).unwrap();
    for (event, original) in exact[1..].iter().zip(&snapshots) {
        assert_eq!(event.payload, original.payload);
    }
    assert_eq!(journal_scan_count_for_test(), scans);
    // Crossing the limit on append still keeps positions for earlier records.
    append_audit(&mut store, session, &"x".repeat(42 * 1024));
    assert!(store.live_index_for(session).unwrap().is_none());
    let tail = append_audit(&mut store, session, "later");
    let end = tail.seq.parse().unwrap();
    let scans = journal_scan_count_for_test();
    assert!(store.verified_transcript_end(session, end).unwrap());
    assert_eq!(
        store
            .live_event(session, snapshots[0].event_id)
            .unwrap()
            .unwrap()
            .payload,
        snapshots[0].payload
    );
    assert_eq!(
        store.event_page(session, end - 1, 1, true).unwrap().0[0].event_id,
        tail.event_id
    );
    assert_eq!(journal_scan_count_for_test(), scans);
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn hot_suffix_preserves_step_facts_and_raw_records_across_eviction_and_restart() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store.create_session(Uuid::new_v4(), "mixed").unwrap().id;
    let skill = Uuid::new_v4();
    let mut append = |kind: &str, payload: Value| {
        let AppendOutcome::Committed(row) = store.append(EventDraft {
            session_id: session,
            event_id: Uuid::new_v4(),
            kind: kind.into(),
            created_at: now_timestamp(),
            payload,
        }) else {
            panic!("fixture append")
        };
        row
    };
    append(
        "tool.intent",
        json!({"call_id":skill, "plan":{"name":"skill.read"}}),
    );
    let skill_result = append(
        "tool.result",
        json!({"call_id":skill,"status":"completed","message":{"content":"manifest"}}),
    );
    let scoped = append(
        "tool.intent",
        json!({"instruction_scopes":[{"dir":"src"}],"plan":{"name":"file.read","arguments":{"extra":"a".repeat(5000)}}}),
    );
    let old = append(
        "request.snapshot",
        json!({"purpose":"main","skills":{"catalog":"a".repeat(6000)},"context_event_ids":[skill_result.event_id],"project_instructions":{"system_offset":13,"extra":"long"}}),
    );
    for _ in 0..10 {
        append(
            "tool.intent",
            json!({"instruction_scopes":[],"plan":{"name":"file.read","arguments":{"extra":"a".repeat(3000)}}}),
        );
        append(
            "tool.result",
            json!({"call_id":Uuid::new_v4(),"status":"completed","message":{"content":"x".repeat(6000)}}),
        );
    }
    append(
        "request.snapshot",
        json!({"purpose":"main","context_event_ids":[scoped.event_id],"skills":{"catalog":"last"}}),
    );
    let original = store.verified_journal(session).unwrap();
    let (full, _, _) = store.main_request_history(session, true).unwrap();
    assert!(full[4].payload.get("skills").is_none());
    assert_eq!(full[4].payload["project_instructions"]["system_offset"], 13);
    assert_eq!(
        store.event_page(session, 4, 1, true).unwrap().0[0].payload,
        old.payload
    );
    store.clear_journal_caches();
    store.journal_cache_max_bytes = 24 * 1024;
    let (partial, _, _) = store.main_request_history(session, true).unwrap();
    assert_eq!(
        serde_json::to_value(partial).unwrap(),
        serde_json::to_value(full).unwrap()
    );
    let idx = store.verified_offsets(session).unwrap().unwrap();
    assert!(idx.partial() && idx.hot_rows().count() > 0);
    assert!(idx.charge() <= store.journal_cache_max_bytes);
    let mut seen = Vec::new();
    store
        .visit_step_facts(session, |event| {
            if event.event_id == scoped.event_id {
                assert_eq!(
                    event.payload["instruction_scopes"],
                    scoped.payload["instruction_scopes"]
                );
            }
            if event.event_id == skill_result.event_id {
                assert_eq!(event.payload, skill_result.payload);
            }
            seen.push(event.event_id);
            Ok(())
        })
        .unwrap();
    assert!(seen.contains(&scoped.event_id) && seen.contains(&skill_result.event_id));
    let mut ids = Vec::new();
    store
        .visit_state_history(session, true, |row, _| ids.push(row.event_id))
        .unwrap();
    assert!(original.iter().map(|row| row.event_id).eq(ids));
    // The first writer must establish its own proof. Thereafter the queue can wrap.
    append_audit(&mut store, session, "writer");
    let before = journal_scan_count_for_test();
    for _ in 0..24 {
        let last = append_audit(&mut store, session, &"z".repeat(2300));
        let (rows, _, total) = store.main_request_history(session, true).unwrap();
        assert_eq!(total.to_string(), last.seq);
        assert_eq!(rows.len(), original.len());
        assert_eq!(rows[4].payload["context_event_ids"], json!([]));
        assert!(
            store.verified_offsets(session).unwrap().unwrap().charge()
                <= store.journal_cache_max_bytes
        );
    }
    assert_eq!(journal_scan_count_for_test(), before);
    assert_eq!(
        store
            .live_event(session, old.event_id)
            .unwrap()
            .unwrap()
            .payload,
        old.payload
    );
    let expected = store.verified_journal(session).unwrap();
    drop(store);
    let store = open_store(&temp);
    assert_eq!(
        serde_json::to_value(store.verified_journal(session).unwrap()).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn live_index_keeps_positions_when_even_trimmed_events_exceed_budget() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store.create_session(Uuid::new_v4(), "offsets").unwrap().id;
    store.journal_cache_max_bytes = 8 * 1024;
    let large = append_audit(&mut store, session, &"x".repeat(12 * 1024));
    let first = store
        .with_transcript_page(session, TranscriptCursor::After(0), 3, true, |rows, _| {
            Ok(json!(rows.len()))
        })
        .unwrap();
    assert_eq!(first, 2);
    assert!(store.live_index_for(session).unwrap().is_none());
    let index = store.verified_offsets(session).unwrap().unwrap();
    assert!(index.charge() <= store.journal_cache_max_bytes);
    let scans = journal_scan_count_for_test();
    let again = store
        .with_transcript_page(session, TranscriptCursor::After(0), 3, true, |_, _| {
            panic!("expected a warm rendered page")
        })
        .unwrap();
    assert_eq!(again, first);
    assert_eq!(journal_scan_count_for_test(), scans);
    // A cold writer separately establishes its SQLite append proof.
    let tail = append_audit(&mut store, session, "suffix");
    let scans = journal_scan_count_for_test();
    assert!(store.verified_transcript_end(session, 3).unwrap());
    assert_eq!(
        store.indexed_event_at(session, 1).unwrap().unwrap().payload,
        large.payload
    );
    assert_eq!(
        store.event_page(session, 2, 1, true).unwrap().0[0].event_id,
        tail.event_id
    );
    assert_eq!(journal_scan_count_for_test(), scans);
    let (main, _, total) = store.main_request_history(session, true).unwrap();
    assert_eq!(total, 3);
    assert_eq!(main.len(), 1);
    assert_eq!(main[0].kind, "session.created");
    assert_eq!(journal_scan_count_for_test() - scans, 0);
    let selected = Uuid::new_v4();
    let outcome = store.append(EventDraft {
        event_id: selected,
        session_id: session,
        created_at: now_timestamp(),
        kind: "skill.selection".into(),
        payload: json!({}),
    });
    assert!(matches!(outcome, AppendOutcome::Committed(_)));
    let before = journal_scan_count_for_test();
    let mut seen = Vec::new();
    store
        .visit_step_facts(session, |event| {
            seen.push(event.event_id);
            Ok(())
        })
        .unwrap();
    assert!(seen.contains(&selected));
    assert_eq!(journal_scan_count_for_test(), before);
    // Never expose a partial ledger if even the retained facts cannot fit.
    let outcome = store.append(EventDraft {
        event_id: Uuid::new_v4(),
        session_id: session,
        created_at: now_timestamp(),
        kind: "budget.admitted".into(),
        payload: json!({"message":"x".repeat(12*1024)}),
    });
    assert!(matches!(outcome, AppendOutcome::Committed(_)));
    let mut count = 0;
    store
        .visit_step_facts(session, |_| {
            count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(count, 5);
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn grouped_read_results_recover_only_complete_lines_after_index_failure() {
    for (budget, torn_tail) in [None, Some(1), Some(16384)]
        .into_iter()
        .flat_map(|budget| [(budget, false), (budget, true)])
    {
        let temp = tempfile::tempdir().unwrap();
        let mut store = open_store(&temp);
        let session = store.create_session(Uuid::new_v4(), "recovery").unwrap().id;
        if let Some(bytes) = budget {
            store.journal_cache_max_bytes = bytes;
        }
        let prefix = append_audit(&mut store, session, &"x".repeat(32768));
        if budget == Some(16384) {
            store.main_request_history(session, true).unwrap();
            let index = store.verified_offsets(session).unwrap().unwrap();
            assert_eq!(index.mapped_stats().0, 1);
        }
        let drafts = read_results(session);
        let path = store.journal_path(session);
        store
            .db
            .execute_batch(
                "CREATE TEMP TRIGGER fail_second BEFORE INSERT ON event_index WHEN NEW.seq = '4'
                 BEGIN SELECT RAISE(ABORT, 'second result'); END;",
            )
            .unwrap();
        let error = store.try_append_read_results(&drafts).unwrap_err();
        assert_eq!(error.code, STORAGE_ERROR);
        assert!(store.is_poisoned());
        assert_eq!(indexed_rows(&store, session), 2);
        assert_eq!(
            receipt(&store, session),
            Some((2, prefix.event_id.to_string()))
        );
        drop(store);

        // Recreate a crash with the same old SQL head but a torn last line.
        let bytes = fs::read(&path).unwrap();
        let (keep, n) = if torn_tail {
            let last = bytes.split_inclusive(|&b| b == b'\n').next_back().unwrap();
            let start = bytes.len() - last.len();
            fs::write(&path, &bytes[..start + last.len() / 2]).unwrap();
            (start, 1)
        } else {
            (bytes.len(), 2)
        };
        for _ in 0..2 {
            let store = open_store(&temp);
            assert_eq!(fs::read(&path).unwrap(), &bytes[..keep]);
            assert_eq!(indexed_rows(&store, session), 2 + n as i64);
            assert_eq!(
                receipt(&store, session),
                Some((2 + n as u64, drafts[n - 1].event_id.to_string()))
            );
            store.chain_check_for_test(session).unwrap();
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn journal_cache_hit_avoids_full_scan_after_first_append() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "cache hit")
        .unwrap()
        .id;
    assert_eq!(store.journal_full_scan_count(), 0);
    let mut last = None;
    for index in 0..64 {
        last = Some(append_audit(&mut store, session, &index.to_string()));
    }
    // Only the first append needs the full physical verification; the other 63
    // serve the journal from the bounded cache.
    assert_eq!(store.journal_full_scan_count(), 1);
    let last = last.unwrap();
    assert_eq!(last.seq, "65");
    // The incremental index still ends with one row per event and the receipt
    // still describes the newest committed event.
    assert_eq!(indexed_rows(&store, session), 65);
    assert_eq!(
        receipt(&store, session),
        Some((65, last.event_id.to_string()))
    );
    // A full read still verifies the physical journal and sees every event.
    assert_eq!(store.events(session, 0, 1000).unwrap().len(), 65);
}

#[cfg(target_os = "linux")]
#[test]
fn journal_cache_live_windows_share_the_verified_file_and_detect_in_place_changes() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "observation")
        .unwrap()
        .id;
    let older = append_audit(&mut store, session, "keep-old-record");
    let head = append_audit(&mut store, session, "newest-record");
    store.clear_journal_caches();
    // Allow for Linux filesystems with coarse change timestamps. A just-written
    // generation must not be used for observation hits.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let before = journal_scan_count_for_test();
    let (tail, next) = store.event_tail(session, 1).unwrap();
    assert_eq!(next, "3");
    assert_eq!(tail[0].event_id, head.event_id);
    assert_eq!(journal_scan_count_for_test() - before, 1);
    let (events, next, more) = store.event_page(session, 1, 1, true).unwrap();
    assert_eq!(
        (next.as_str(), more, events[0].event_id),
        ("2", true, older.event_id)
    );
    // Retry the previous byte cursor, then resume from its end. The checked
    // page keeps these positions without repopulating the full append cache.
    assert_eq!(
        store.event_page(session, 1, 1, true).unwrap().0[0].event_id,
        older.event_id
    );
    assert_eq!(
        store.event_page(session, 2, 1, true).unwrap().0[0].event_id,
        head.event_id
    );
    assert!(store.journal_cache.is_empty());
    let (empty, next, more) = store.event_page(session, 3, 1, true).unwrap();
    assert!(empty.is_empty());
    assert_eq!((next.as_str(), more), ("3", false));
    assert_eq!(
        store.event_page(session, 2, 1, true).unwrap().0[0].event_id,
        head.event_id
    );
    assert_eq!(
        journal_scan_count_for_test() - before,
        1,
        "idle read must not decode the file again"
    );
    assert_eq!(store.events(session, 0, 1000).unwrap().len(), 3);
    assert_eq!(
        journal_scan_count_for_test() - before,
        2,
        "legacy audit still reads the physical file"
    );

    let path = store.journal_path(session);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mtime = file.metadata().unwrap().modified().unwrap();
    let mut bytes = std::io::read_to_string(&file).unwrap();
    bytes = bytes.replacen("keep-old-record", "edit-old-record", 1);
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(bytes.as_bytes()).unwrap();
    file.set_times(std::fs::FileTimes::new().set_modified(mtime))
        .unwrap();
    let error = store.event_page(session, 3, 1, true).unwrap_err();
    assert_eq!(error.code, crate::wire::STORAGE_ERROR);
}

#[cfg(target_os = "linux")]
#[test]
fn journal_cache_live_windows_require_a_stable_read_and_recheck_the_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store.create_session(Uuid::new_v4(), "receipt").unwrap().id;
    append_audit(&mut store, session, "durable head");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let before = journal_scan_count_for_test();
    assert_eq!(store.event_tail(session, 1).unwrap().1, "2");
    assert_eq!(journal_scan_count_for_test() - before, 0);
    assert_eq!(store.event_tail(session, 1).unwrap().1, "2");
    assert_eq!(
        journal_scan_count_for_test() - before,
        0,
        "a verified complete cache already holds the raw page"
    );
    store
        .db
        .execute(
            "UPDATE journal_heads SET digest=?2 WHERE session_id=?1",
            rusqlite::params![session.to_string(), "0".repeat(64)],
        )
        .unwrap();
    assert_eq!(
        store.event_tail(session, 1).unwrap_err().code,
        crate::wire::STORAGE_ERROR
    );
    assert_eq!(journal_scan_count_for_test() - before, 1);
}

#[cfg(target_os = "linux")]
#[test]
fn journal_cache_live_windows_keep_title_and_append_index_checks() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "original title")
        .unwrap()
        .id;
    store
        .rename_session_title(
            session,
            Uuid::new_v4(),
            "original title",
            "expected title",
            now_timestamp(),
        )
        .unwrap();
    append_audit(&mut store, session, "first");
    store.clear_journal_caches();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let before = journal_scan_count_for_test();
    assert_eq!(store.event_tail(session, 1).unwrap().1, "3");
    assert_eq!(store.event_tail(session, 1).unwrap().1, "3");
    assert_eq!(journal_scan_count_for_test() - before, 1);

    // The title projection lives outside the journal receipt. A warm read
    // must still reject a mismatch without any change to the file or head.
    let set_title = |store: &Storage, title: &str| {
        store
            .db
            .execute(
                "UPDATE sessions SET title=?2 WHERE id=?1",
                rusqlite::params![session.to_string(), title],
            )
            .unwrap();
    };
    let recovery_version = store.recovery_version(session).unwrap().unwrap();
    set_title(&store, "different title");
    assert!(store.recovery_version(session).unwrap().as_ref() != Some(&recovery_version));
    assert_eq!(
        store.event_tail(session, 1).unwrap_err().code,
        crate::wire::STORAGE_ERROR
    );
    assert_eq!(journal_scan_count_for_test() - before, 2);
    set_title(&store, "expected title");
    assert_eq!(store.event_tail(session, 1).unwrap().1, "3");

    // Warming observation alone cannot authorize incremental indexing: the
    // next append still rebuilds the derived index as on the original cold path.
    store
        .db
        .execute(
            "DELETE FROM event_index WHERE session_id=?1",
            [session.to_string()],
        )
        .unwrap();
    let prior_appends = store.journal_full_scan_count();
    let appended = append_audit(&mut store, session, "second");
    assert_eq!(store.journal_full_scan_count(), prior_appends + 1);
    assert_eq!(indexed_rows(&store, session), 4);
    let (events, next, more) = store.event_page(session, 3, 1, true).unwrap();
    assert_eq!(
        (events[0].event_id, next.as_str(), more),
        (appended.event_id, "4", false)
    );
}

#[cfg(any(target_os = "linux", windows))]
fn cached_body_addresses(store: &Storage, session: Uuid) -> Vec<(Uuid, usize)> {
    store
        .journal_cache
        .iter()
        .find(|cached| cached.session == session)
        .unwrap()
        .events
        .iter()
        .filter_map(|event| {
            event.payload["tag"]
                .as_str()
                .map(|body| (event.event_id, body.as_ptr() as usize))
        })
        .collect()
}

#[test]
fn oversized_append_checks_retry_identity_and_repairs_only_stale_index() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "large append")
        .unwrap()
        .id;
    store.journal_cache_max_bytes = 1;
    let first = append_audit(&mut store, session, "before");
    store
        .db
        .execute_batch(
            "CREATE TRIGGER keep_prefix BEFORE DELETE ON event_index
        BEGIN SELECT RAISE(ABORT, 'healthy index rewritten'); END;",
        )
        .unwrap();
    let next = append_audit(&mut store, session, "after");
    assert_eq!(next.seq, "3");
    assert!(store.journal_cache.is_empty());
    let snapshot = EventDraft {
        event_id: Uuid::new_v4(),
        session_id: session,
        kind: "request.snapshot".into(),
        created_at: now_timestamp(),
        payload: json!({"purpose":"main"}),
    };
    let refused = store.append_checking_latest(snapshot, "audit.note", |latest| {
        assert_eq!(latest, Some(next.event_id));
        Err(RpcError::new(CONFLICT, "latest event changed"))
    });
    assert!(matches!(refused, AppendOutcome::RejectedBeforeWrite(e) if e.code == CONFLICT));
    store.db.execute_batch("DROP TRIGGER keep_prefix").unwrap();
    store
        .db
        .execute(
            "DELETE FROM event_index WHERE event_id=?1",
            [first.event_id.to_string()],
        )
        .unwrap();
    let mut retry = EventDraft {
        event_id: first.event_id,
        session_id: session,
        kind: first.kind,
        created_at: first.created_at,
        payload: first.payload,
    };
    let other = Connection::open(temp.path().join("data/storage.sqlite3")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(
        matches!(store.append(retry.clone()),AppendOutcome::Committed(found) if found.seq=="2")
    );
    assert!(!store.is_poisoned());
    other.execute_batch("ROLLBACK").unwrap();
    retry.payload = json!({"tag":"conflict"});
    assert!(
        matches!(store.append(retry), AppendOutcome::RejectedBeforeWrite(e) if e.code==CONFLICT)
    );
    assert_eq!(append_audit(&mut store, session, "repair").seq, "4");
    assert_eq!(indexed_rows(&store, session), 4);
    assert_eq!(
        store.indexed_event_owner(first.event_id).unwrap(),
        Some(session)
    );

    // Re-establish the proof after repair. A separate SQLite writer must
    // invalidate it even though this connection's total_changes is unchanged.
    append_audit(&mut store, session, "warm");
    other
        .execute(
            "DELETE FROM event_index WHERE event_id=?1",
            [next.event_id.to_string()],
        )
        .unwrap();
    append_audit(&mut store, session, "repair external edit");
    assert_eq!(
        store.indexed_event_owner(next.event_id).unwrap(),
        Some(session)
    );
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn journal_cache_hot_append_reuses_existing_body_allocations() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "cache ownership")
        .unwrap()
        .id;
    append_audit(&mut store, session, &"retained body ".repeat(4096));
    for index in 0..16 {
        let before = cached_body_addresses(&store, session);
        append_audit(
            &mut store,
            session,
            &format!("body {index} {}", "x".repeat(512)),
        );
        let after = cached_body_addresses(&store, session);
        assert_eq!(&after[..before.len()], before.as_slice());
    }
    // Allocation identities, not elapsed time, prove the hot prefix was moved.
    assert_eq!(store.journal_full_scan_count(), 1);
    assert_eq!(indexed_rows(&store, session), 18);
    assert_eq!(store.events(session, 0, 1000).unwrap().len(), 18);
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn journal_cache_idempotent_retry_returns_prefix_and_conflict_invalidates() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "cache idempotency")
        .unwrap()
        .id;
    let first = append_audit(&mut store, session, "first body");
    let last = append_audit(&mut store, session, "tail body");
    let before = cached_body_addresses(&store, session);
    let draft = |event: &JournalEvent| EventDraft {
        event_id: event.event_id,
        session_id: session,
        kind: event.kind.clone(),
        created_at: event.created_at.clone(),
        payload: event.payload.clone(),
    };
    for event in [&first, &last] {
        let AppendOutcome::Committed(replayed) = store.append(draft(event)) else {
            panic!("identical retry must commit without another write");
        };
        assert_eq!(replayed.event_id, event.event_id);
        assert_eq!(cached_body_addresses(&store, session), before);
    }
    let next = append_audit(&mut store, session, "after retries");
    assert_eq!(next.seq, "4");
    assert_eq!(store.journal_full_scan_count(), 1);
    assert_eq!(indexed_rows(&store, session), 4);
    assert_eq!(
        receipt(&store, session),
        Some((4, next.event_id.to_string()))
    );

    let mut conflict = draft(&first);
    conflict.payload = json!({"tag":"different body"});
    assert!(matches!(
        store.append(conflict),
        AppendOutcome::RejectedBeforeWrite(_)
    ));
    assert!(store.journal_cache.is_empty());
    assert!(!store.is_poisoned());
    assert_eq!(
        append_audit(&mut store, session, "cold after conflict").seq,
        "5"
    );
    assert_eq!(store.journal_full_scan_count(), 2);
    assert_eq!(store.events(session, 0, 1000).unwrap().len(), 5);
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn journal_cache_bounds_sessions_and_keeps_interleaved_ones_warm() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let sessions: Vec<Uuid> = (0..5)
        .map(|index| {
            store
                .create_session(Uuid::new_v4(), &format!("cache session {index}"))
                .unwrap()
                .id
        })
        .collect();
    for (index, session) in sessions.iter().enumerate() {
        for round in 0..2 {
            append_audit(&mut store, *session, &format!("{index}-{round}"));
        }
    }
    // At most four sessions are retained; the oldest entry is the one evicted.
    let cached: Vec<Uuid> = store
        .journal_cache
        .iter()
        .map(|entry| entry.session)
        .collect();
    assert_eq!(cached, sessions[1..]);
    // Interleaved appends to retained sessions do not rescan their journals.
    let scans = store.journal_full_scan_count();
    append_audit(&mut store, sessions[4], "still cached");
    append_audit(&mut store, sessions[3], "still cached");
    assert_eq!(store.journal_full_scan_count(), scans);
    for (index, session) in sessions.iter().enumerate() {
        // Two fixture appends each, plus the two interleaved appends above.
        let expected = if index >= 3 { 4 } else { 3 };
        assert_eq!(store.events(*session, 0, 1000).unwrap().len(), expected);
    }
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn small_journals_share_the_mapped_index_budget_in_both_directions() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let large = store.create_session(Uuid::new_v4(), "mapped").unwrap().id;
    let peers = ["one", "two"].map(|name| store.create_session(Uuid::new_v4(), name).unwrap().id);
    for _ in 0..16 {
        let [mut draft, _] = read_results(large);
        draft.payload["message"] = json!({"role":"tool","content":"x".repeat(8192)});
        assert!(matches!(store.append(draft), AppendOutcome::Committed(_)));
    }
    let expected = store.main_request_history(large, true).unwrap().0;
    store.clear_journal_caches();
    store.journal_cache_max_bytes = 96 * 1024;
    append_audit(&mut store, large, "prime writer");
    store.main_request_history(large, true).unwrap();
    let mapped = store
        .verified_offsets(large)
        .unwrap()
        .unwrap()
        .mapped_stats();
    assert!(mapped.0 > 0);
    for peer in peers {
        append_audit(&mut store, peer, "prime peer");
    }
    let scans = journal_scan_count_for_test();
    for _ in 0..3 {
        for peer in peers {
            let last = append_audit(&mut store, peer, &"p".repeat(4096));
            let tail = store.event_tail(peer, 1).unwrap().0;
            assert_eq!(tail[0].event_id, last.event_id);
            let note = append_audit(&mut store, large, &"a".repeat(2048));
            let (actual, _, total) = store.main_request_history(large, true).unwrap();
            assert_eq!(total.to_string(), note.seq);
            assert_eq!(
                serde_json::to_vec(&actual).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
            let index = store.verified_offsets(large).unwrap().unwrap();
            assert!(index.mapped_stats().1 >= mapped.1);
            assert!(index.charge() + budget::accounted(&store) <= store.journal_cache_max_bytes);
            assert_eq!(store.journal_cache.len(), 2);
        }
    }
    // More than half the budget can be shared while both peers still fit.
    append_audit(&mut store, peers[0], &"p".repeat(32 * 1024));
    assert_eq!(store.journal_cache.len(), 2);
    // Once the complete journals no longer fit, evict the older one.
    append_audit(&mut store, peers[0], &"p".repeat(40 * 1024));
    assert!(store.cached_journal_index(peers[0]).is_some());
    assert!(store.cached_journal_index(peers[1]).is_none());
    let index = store.verified_offsets(large).unwrap().unwrap();
    assert!(index.charge() + budget::accounted(&store) <= store.journal_cache_max_bytes);
    assert!(index.hot_rows().next().is_some());
    assert_eq!(journal_scan_count_for_test(), scans);
    let original = store.verified_journal(large).unwrap();
    drop(store);
    let store = open_store(&temp);
    assert_eq!(
        serde_json::to_vec(&store.verified_journal(large).unwrap()).unwrap(),
        serde_json::to_vec(&original).unwrap()
    );
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn peer_pressure_does_not_invalidate_a_complete_step_ledger() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let large = store.create_session(Uuid::new_v4(), "facts").unwrap().id;
    let peer = store.create_session(Uuid::new_v4(), "peer").unwrap().id;
    store.journal_cache_max_bytes = 32 * 1024;
    let [mut draft, _] = read_results(large);
    draft.kind = "budget.admitted".into();
    draft.payload = json!({"text":"x".repeat(24 * 1024)});
    let id = draft.event_id;
    assert!(matches!(store.append(draft), AppendOutcome::Committed(_)));
    append_audit(&mut store, large, &"a".repeat(40 * 1024));
    store.main_request_history(large, true).unwrap();
    let peer_tail = append_audit(&mut store, peer, &"b".repeat(16 * 1024));
    let index = store.verified_offsets(large).unwrap().unwrap();
    assert!(index.step_rows().unwrap().any(|e| e.event_id == id));
    assert!(index.charge() + budget::accounted(&store) <= store.journal_cache_max_bytes);
    assert_eq!(
        store
            .verified_journal(peer)
            .unwrap()
            .last()
            .unwrap()
            .event_id,
        peer_tail.event_id
    );
    // If the ledgers cannot coexist, a peer that remains active must still
    // be able to warm its own reads and appends under the same total budget.
    append_audit(&mut store, peer, "warm");
    store.main_request_history(peer, true).unwrap();
    let scans = journal_scan_count_for_test();
    for _ in 0..3 {
        let last = append_audit(&mut store, peer, "next");
        let (_, _, count) = store.main_request_history(peer, true).unwrap();
        assert_eq!(count.to_string(), last.seq);
    }
    assert_eq!(journal_scan_count_for_test(), scans);
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn legacy_progress_in_the_cold_prefix_does_not_force_a_full_transcript() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store.create_session(Uuid::new_v4(), "old").unwrap().id;
    let [mut reminder, mut response] = read_results(session);
    reminder.kind = "progress.reminder".into();
    reminder.payload = json!({"message":{"role":"user","content":"legacy"}});
    response.kind = "model.response".into();
    response.payload = json!({"purpose":"main","message":{"role":"assistant","content":"ready"}});
    assert!(matches!(
        store.append(reminder),
        AppendOutcome::Committed(_)
    ));
    let gap = append_audit(&mut store, session, &"x".repeat(64 * 1024));
    assert!(matches!(
        store.append(response),
        AppendOutcome::Committed(_)
    ));
    drop(store);
    let mut store = open_store(&temp);
    store.journal_cache_max_bytes = 32 * 1024;
    store.main_request_history(session, true).unwrap();
    let after = gap.seq.parse().unwrap();
    store
        .with_transcript_page(
            session,
            TranscriptCursor::After(after),
            128,
            true,
            |view, _| {
                assert_eq!(view.offset, after as usize);
                assert_eq!(view.window.len(), 1);
                assert_eq!(view.window[0].kind, "model.response");
                Ok(json!({}))
            },
        )
        .unwrap();
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn journal_cache_invalidates_on_in_place_journal_change() {
    for budget in [StorageSettings::default().journal_cache_max_bytes, 1] {
        check_in_place_journal_change(budget);
    }
}

#[cfg(any(target_os = "linux", windows))]
fn check_in_place_journal_change(budget: usize) {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    store.journal_cache_max_bytes = budget;
    let session = store
        .create_session(Uuid::new_v4(), "cache tamper")
        .unwrap()
        .id;
    for index in 0..3 {
        append_audit(
            &mut store,
            session,
            &format!("tamper-{index}{}", "x".repeat(4096)),
        );
    }
    assert_eq!(store.journal_full_scan_count(), 1);
    let missing = Uuid::new_v4();
    assert!(store.event_status(session, missing).unwrap().is_none());
    // A same-length in-place write only moves ctime; wait out the coarse-clock
    // guard so the changed generation is observable on any filesystem.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let path = store.journal_path(session);
    let mut bytes = fs::read(&path).unwrap();
    let marker = b"tamper-1";
    let at = bytes
        .windows(marker.len())
        .position(|window| window == marker)
        .unwrap();
    bytes[at] = b'T';
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, &bytes).unwrap();
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert_eq!(
        store.event_status(session, missing).unwrap_err().code,
        STORAGE_ERROR
    );
    let outcome = store.append(EventDraft {
        event_id: Uuid::new_v4(),
        session_id: session,
        kind: "audit.note".into(),
        created_at: now_timestamp(),
        payload: json!({"tag": "after tamper"}),
    });
    assert!(
        matches!(outcome, AppendOutcome::Indeterminate { .. }),
        "externally changed journal must force a full verification: {outcome:?}"
    );
    assert!(store.is_poisoned());
    // The cache entry was not silently reused: the full scan ran and failed.
    assert_eq!(store.journal_full_scan_count(), 2);
    assert!(store.journal_cache.is_empty());
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn journal_cache_invalidates_on_appended_garbage() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "cache garbage")
        .unwrap()
        .id;
    for index in 0..3 {
        append_audit(&mut store, session, &index.to_string());
    }
    assert_eq!(store.journal_full_scan_count(), 1);
    let path = store.journal_path(session);
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{garbage")
        .unwrap();
    let outcome = store.append(EventDraft {
        event_id: Uuid::new_v4(),
        session_id: session,
        kind: "audit.note".into(),
        created_at: now_timestamp(),
        payload: json!({"tag": "after garbage"}),
    });
    assert!(
        matches!(outcome, AppendOutcome::Indeterminate { .. }),
        "appended garbage must force a full verification: {outcome:?}"
    );
    assert!(store.is_poisoned());
    assert_eq!(store.journal_full_scan_count(), 2);
    assert!(store.journal_cache.is_empty());
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn journal_cache_misses_when_durable_receipt_changes() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "cache receipt")
        .unwrap()
        .id;
    for index in 0..3 {
        append_audit(&mut store, session, &index.to_string());
    }
    assert_eq!(store.journal_full_scan_count(), 1);
    // Removing the receipt makes the cached head disagree with durable state.
    store
        .db
        .execute(
            "DELETE FROM journal_heads WHERE session_id=?1",
            [session.to_string()],
        )
        .unwrap();
    // A full verification still accepts the intact journal, rebuilds the
    // receipt and reindexes the whole session.
    let recovered = append_audit(&mut store, session, "after receipt loss");
    assert_eq!(recovered.seq, "5");
    assert_eq!(store.journal_full_scan_count(), 2);
    assert_eq!(
        receipt(&store, session),
        Some((5, recovered.event_id.to_string()))
    );
    assert_eq!(indexed_rows(&store, session), 5);
    // The rebuilt cache makes the next append a hit again.
    let next = append_audit(&mut store, session, "warm again");
    assert_eq!(next.seq, "6");
    assert_eq!(store.journal_full_scan_count(), 2);
    assert_eq!(store.events(session, 0, 1000).unwrap().len(), 6);
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn sparse_history_restores_checkpoint_and_late_image_after_eviction() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store.create_session(Uuid::new_v4(), "sparse").unwrap().id;
    let snapshot = |store: &mut Storage, payload| {
        let AppendOutcome::Committed(row) = store.append(EventDraft {
            session_id: session,
            event_id: Uuid::new_v4(),
            kind: "request.snapshot".into(),
            created_at: now_timestamp(),
            payload,
        }) else {
            panic!("snapshot append")
        };
        row
    };
    let marker = append_audit(&mut store, session, "gap");
    let donor = snapshot(
        &mut store,
        json!({"purpose":"main","context_event_ids":[marker.event_id],"skills":{"catalog":"keep"}}),
    );
    append_audit(&mut store, session, &"x".repeat(300_000));
    let latest = snapshot(
        &mut store,
        json!({"purpose":"main","context_checkpoint_snapshot_id":donor.event_id}),
    );
    store.clear_journal_caches();
    store.journal_cache_max_bytes = 16 * 1024;
    for _ in 0..2 {
        let (rows, _, total) = store.main_request_history(session, true).unwrap();
        assert_eq!((total, rows.len()), (5, 3));
        assert_eq!(rows[1].payload, donor.payload);
        assert_eq!(rows[2].event_id, latest.event_id);
        let index = store.verified_offsets(session).unwrap().unwrap();
        assert_eq!(index.cold_main_count(), 2);
        assert_eq!(index.mapped_stats().0, index.cold_main_count());
    }
    snapshot(
        &mut store,
        json!({"purpose":"main","shared_image_projection":{}}),
    );
    let original = store.verified_journal(session).unwrap();
    for _ in 0..2 {
        let (rows, compact, total) = store.main_request_history(session, true).unwrap();
        assert!(!compact);
        assert_eq!(total, original.len());
        assert_eq!(
            store
                .verified_offsets(session)
                .unwrap()
                .unwrap()
                .mapped_stats(),
            (0, 0)
        );
        assert_eq!(
            serde_json::to_value(rows).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
        store.clear_journal_caches();
    }
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn mapped_and_journal_rows_mix_without_changing_projection_or_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = store
        .create_session(Uuid::new_v4(), "mixed cache")
        .unwrap()
        .id;
    let append = |store: &mut Storage, kind: &str, payload| {
        let AppendOutcome::Committed(event) = store.append(EventDraft {
            session_id: session,
            event_id: Uuid::new_v4(),
            kind: kind.into(),
            created_at: now_timestamp(),
            payload,
        }) else {
            panic!("fixture append")
        };
        event
    };
    let unknown = append(
        &mut store,
        "tool.result",
        json!({"effect":"unknown","status":"failed"}),
    );
    let mut snapshots = Vec::new();
    for i in 0..8 {
        let note = append_audit(&mut store, session, "not a model input");
        snapshots.push(append(&mut store, "request.snapshot", json!({
            "purpose":"main", "context_event_ids":[unknown.event_id, note.event_id],
            "skills":{"catalog":"s".repeat(4096)}, "project_instructions":{"system_offset":42,"text":"instructions"},
            "extra":[i, "中文", u64::MAX, null, false, -1.5]
        })));
        append(
            &mut store,
            "model.response",
            json!({"purpose":"main","message":{"content":i.to_string()}}),
        );
    }
    // Cross the read buffer between selected events as well as the heap budget.
    append_audit(&mut store, session, &"a".repeat(300_000));
    append(
        &mut store,
        "context.summary",
        json!({"covered_event_ids":[unknown.event_id],"covered_count":1}),
    );
    append_audit(&mut store, session, &"b".repeat(32_768));
    let original = store.verified_journal(session).unwrap();
    let projection = |store: &mut Storage| {
        let (rows, _, total) = store.main_request_history(session, true).unwrap();
        assert_eq!(total, original.len());
        serde_json::to_vec(&rows).unwrap()
    };
    let expected = projection(&mut store);
    store.journal_cache_max_bytes = 16 * 1024;
    for capacity in [4_u64 << 30, 1024, 1] {
        store.clear_journal_caches();
        store.journal_map_max_bytes = capacity;
        // Initial projection, repeated cold reads, raw reads and state pagination.
        for _ in 0..2 {
            assert_eq!(projection(&mut store), expected);
        }
        let index = store.verified_offsets(session).unwrap().unwrap();
        let (mapped, bytes) = index.mapped_stats();
        assert!(bytes as u64 <= capacity);
        match capacity {
            1 => assert_eq!(mapped, 0),
            1024 => assert!((1..snapshots.len()).contains(&mapped)),
            _ => assert_eq!(mapped, index.cold_main_count()),
        }
        let mut seen = Vec::new();
        store
            .visit_state_history(session, true, |row, count| {
                if row.kind == "request.snapshot" {
                    assert_eq!(count, Some(2));
                    assert_eq!(row.payload["context_event_ids"], json!([unknown.event_id]));
                }
                seen.push(row.event_id);
            })
            .unwrap();
        assert!(original.iter().map(|row| row.event_id).eq(seen));
        assert_eq!(
            store.indexed_event_at(session, 3).unwrap().unwrap().payload,
            snapshots[0].payload
        );
    }
    drop(store);
    let mut store = open_store(&temp);
    store.journal_cache_max_bytes = 16 * 1024;
    assert_eq!(projection(&mut store), expected);
    assert_eq!(projection(&mut store), expected);
    assert_eq!(
        serde_json::to_vec(&store.verified_journal(session).unwrap()).unwrap(),
        serde_json::to_vec(&original).unwrap()
    );
}
