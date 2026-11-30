use super::*;
use std::collections::BTreeSet;

struct Fixture {
    root: tempfile::TempDir,
    data: PathBuf,
    project: PathBuf,
    store: Storage,
}
fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let project = root.path().join("project");
    fs::create_dir(&project).unwrap();
    let store = Storage::open(&data, &project).unwrap();
    Fixture {
        root,
        data,
        project,
        store,
    }
}
fn session(store: &mut Storage, title: &str, text: &str) -> Uuid {
    let id = store.create_session(Uuid::new_v4(), title).unwrap().id;
    message(store, id, text);
    id
}
fn message(store: &mut Storage, id: Uuid, text: &str) -> Uuid {
    let event = Uuid::new_v4();
    assert!(matches!(
        store.append(EventDraft {
            event_id: event,
            session_id: id,
            kind: "user.message".into(),
            created_at: now_timestamp(),
            payload: json!({"input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),
                "step_id":Uuid::new_v4(),"injected_at":now_timestamp(),
                "message":{"role":"user","content":text}})
        }),
        AppendOutcome::Committed(_)
    ));
    event
}
fn search(store: &Storage, args: Value) -> Value {
    store
        .workspace_history_search(serde_json::from_value(args).unwrap())
        .unwrap()
}
fn matches(page: &Value) -> BTreeSet<Uuid> {
    page["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| serde_json::from_value(r["session_id"].clone()).unwrap())
        .collect()
}
#[test]
fn workspace_history_search_aggregates_only_canonical_workspace_and_visible_lifecycle() {
    let mut f = fixture();
    let a = session(&mut f.store, "first", "中文 needle");
    let b = session(&mut f.store, "second", "NEEDLE second");
    let archived = session(&mut f.store, "archived", "needle archive");
    let deleted = session(&mut f.store, "deleted", "needle deleted");
    f.store
        .apply_session_action(archived, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    f.store
        .apply_session_action(deleted, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    let workspace = f.store.workspace_id;
    let before = [a, b, archived, deleted].map(|id| (id, f.store.event_count(id).unwrap()));
    let other = f.root.path().join("other");
    fs::create_dir(&other).unwrap();
    drop(f.store);
    let mut foreign = Storage::open(&f.data, &other).unwrap();
    let foreign_id = session(&mut foreign, "foreign", "needle foreign");
    drop(foreign);
    f.store = Storage::open(&f.data, &f.project).unwrap();
    let page = search(&f.store, json!({"query":"needle"}));
    assert_eq!(page["workspace_id"], json!(workspace));
    assert_eq!(matches(&page), [a, b].into());
    assert!(!page.to_string().contains(&foreign_id.to_string()));
    assert_eq!(
        matches(&search(
            &f.store,
            json!({"query":"needle","lifecycle":"all"})
        )),
        [a, b, archived].into()
    );
    assert_eq!(
        matches(&search(
            &f.store,
            json!({"query":"needle","lifecycle":"archived"})
        )),
        [archived].into()
    );
    assert_eq!(
        matches(&search(
            &f.store,
            json!({"query":"needle","case_mode":"sensitive"})
        )),
        [a].into()
    );
    for hit in page["matches"].as_array().unwrap() {
        let body = f
            .store
            .session_event_get(
                serde_json::from_value(json!({"session_id":hit["session_id"],
            "event_id":hit["event_id"],"expected_text_sha256":hit["text_sha256"]}))
                .unwrap(),
            )
            .unwrap();
        assert_eq!(body["text_sha256"], hit["text_sha256"]);
        assert_eq!(hit["instruction_authority"], "none");
        assert!(hit["session_title"].is_string());
    }
    for (id, count) in before {
        assert_eq!(f.store.event_count(id).unwrap(), count);
    }
}
#[test]
fn workspace_history_search_keeps_source_cursor_and_catalog_upper_but_rechecks_current_rows() {
    let mut f = fixture();
    let a = session(&mut f.store, "first", "needle one needle two");
    let b = session(&mut f.store, "second", "needle other");
    let first = search(&f.store, json!({"query":"needle","limit":1}));
    assert_eq!(matches(&first), [a].into());
    assert_eq!(first["has_more"], true);
    message(&mut f.store, a, "needle appended after source cutoff");
    let new = session(
        &mut f.store,
        "new after catalog cutoff",
        "needle never in old catalog",
    );
    let mut cursor = first["next_cursor"].clone();
    let mut texts = Vec::new();
    let mut seen = BTreeSet::new();
    for _ in 0..10 {
        let page = search(
            &f.store,
            json!({"query":"needle","limit":1,"cursor":cursor}),
        );
        seen.extend(matches(&page));
        texts.extend(
            page["matches"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| h["text"].as_str().unwrap().to_owned()),
        );
        cursor = page["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    assert!(cursor.is_null());
    assert!(seen.contains(&b));
    assert!(!seen.contains(&new));
    assert!(!texts.iter().any(|s| s.contains("appended after")));
    let first = search(&f.store, json!({"query":"needle","limit":1}));
    f.store
        .apply_session_action(a, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    let after = search(
        &f.store,
        json!({"query":"needle","cursor":first["next_cursor"]}),
    );
    assert!(!matches(&after).contains(&a));
    assert!(matches(&after).contains(&b));
}
#[test]
fn workspace_history_search_zero_hit_pages_advance_across_bounded_catalog_visits() {
    let mut f = fixture();
    for i in 0..34 {
        session(&mut f.store, &format!("empty {i}"), "unrelated");
    }
    let target = session(&mut f.store, "last source", "needle final");
    let mut cursor = Value::Null;
    let mut found = BTreeSet::new();
    let mut zero_page = false;
    for _ in 0..40 {
        let page = search(&f.store, json!({"query":"needle","cursor":cursor}));
        assert!(page["scanned_sessions"].as_u64().unwrap() <= 32);
        assert!(page["scanned_events"].as_u64().unwrap() <= 1000);
        zero_page |= page["matches"].as_array().unwrap().is_empty() && page["has_more"] == true;
        found.extend(matches(&page));
        let next = page["next_cursor"].clone();
        if !next.is_null() {
            assert_ne!(cursor, next);
        }
        cursor = next;
        if cursor.is_null() {
            break;
        }
    }
    assert!(zero_page);
    assert!(cursor.is_null());
    assert_eq!(found, [target].into());
}
#[test]
fn workspace_history_search_rejects_invalid_changed_and_foreign_cursors_and_cancellation() {
    let mut f = fixture();
    session(&mut f.store, "source", "needle needle");
    let first = search(&f.store, json!({"query":"needle","limit":1}));
    for args in [
        json!({"query":""}),
        json!({"query":"x".repeat(257)}),
        json!({"query":"needle","limit":0}),
        json!({"query":"needle","limit":51}),
        json!({"query":"needle","lifecycle":"deleted"}),
        json!({"query":"needle","workspace_id":Uuid::new_v4()}),
        json!({"query":"needle","case_mode":"unknown"}),
        json!({"query":"needle","snippet_bytes":1}),
        json!({"query":"other","cursor":first["next_cursor"]}),
        json!({"query":"needle","lifecycle":"all","cursor":first["next_cursor"]}),
        json!({"query":"needle","case_mode":"sensitive","cursor":first["next_cursor"]}),
        json!({"query":"needle","cursor":"a".repeat(8193)}),
    ] {
        let parsed = serde_json::from_value(args);
        assert!(parsed.is_err() || f.store.workspace_history_search(parsed.unwrap()).is_err());
    }
    let encoded = first["next_cursor"].as_str().unwrap();
    let mut bad: Cursor =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded).unwrap()).unwrap();
    bad.workspace_id = Uuid::new_v4();
    let bad = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&bad).unwrap());
    assert!(
        f.store
            .workspace_history_search(
                serde_json::from_value(json!({"query":"needle","cursor":bad})).unwrap()
            )
            .is_err()
    );
    let calls = Cell::new(0);
    let error = f
        .store
        .workspace_history_search_controlled(
            serde_json::from_value(json!({"query":"needle"})).unwrap(),
            &|| {
                calls.set(calls.get() + 1);
                if calls.get() >= 5 {
                    Err(RpcError::new(CONFLICT, "cancelled workspace query"))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
    assert_eq!(error.message, "cancelled workspace query");
}
#[cfg(target_os = "linux")]
#[test]
fn workspace_history_search_old_cursor_does_not_resurrect_physically_retired_source() {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = fixture();
    let source = session(&mut f.store, "retire", "needle one needle two");
    let keep = session(&mut f.store, "keep", "needle still readable");
    let page = search(&f.store, json!({"query":"needle","limit":1}));
    assert_eq!(matches(&page), [source].into());
    f.store
        .set_control(source, ControlFlag::UserStopped, true)
        .unwrap();
    f.store
        .apply_session_action(source, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    let archive = f.root.path().join("record.zip");
    let record = crate::bundle::build_export(
        &f.store,
        source,
        Default::default(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .unwrap();
    let mut output = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&archive)
        .unwrap();
    output.write_all(&record.bytes).unwrap();
    output.sync_all().unwrap();
    drop(output);
    drop(f.store);
    let plan = crate::storage::retire_session(&f.data, source, Some(&archive), None, None).unwrap();
    assert_eq!(plan["retirement_available"], true);
    crate::storage::retire_session(
        &f.data,
        source,
        Some(&archive),
        None,
        plan["plan_id"].as_str(),
    )
    .unwrap();
    f.store = Storage::open(&f.data, &f.project).unwrap();
    let remaining = search(
        &f.store,
        json!({"query":"needle","cursor":page["next_cursor"]}),
    );
    assert_eq!(matches(&remaining), [keep].into());
    assert_eq!(remaining["has_more"], false);
    assert!(!f.data.join("sessions").join(source.to_string()).exists());
}

#[test]
fn workspace_history_search_shares_event_scan_budget_across_sources() {
    let mut f = fixture();
    let a = session(&mut f.store, "first", "unrelated");
    let b = session(&mut f.store, "second", "unrelated");
    for id in [a, b] {
        for _ in 0..600 {
            assert!(matches!(
                f.store.append(EventDraft {
                    event_id: Uuid::new_v4(),
                    session_id: id,
                    kind: "audit.note".into(),
                    created_at: now_timestamp(),
                    payload: json!({"action":"workspace_search_fixture"}),
                }),
                AppendOutcome::Committed(_)
            ));
        }
    }
    let target = message(&mut f.store, b, "needle final");
    let first = search(&f.store, json!({"query":"needle"}));
    assert_eq!(first["scanned_events"], 1000);
    assert_eq!(first["scanned_sessions"], 2);
    assert_eq!(first["limit_reason"], "scan_events");
    assert!(first["matches"].as_array().unwrap().is_empty());
    let rest = search(
        &f.store,
        json!({"query":"needle","cursor":first["next_cursor"]}),
    );
    assert_eq!(rest["matches"][0]["event_id"], json!(target));
    assert_eq!(rest["has_more"], false);
}
#[test]
fn workspace_history_search_shares_text_budget_and_resumes_inside_the_next_source() {
    let mut f = fixture();
    session(&mut f.store, "first", &"a".repeat(600_000));
    let b = session(&mut f.store, "second", &("b".repeat(600_000) + "needle"));
    let first = search(&f.store, json!({"query":"needle"}));
    assert_eq!(first["scanned_bytes"], SCAN_BYTES);
    assert_eq!(first["scanned_sessions"], 2);
    assert_eq!(first["limit_reason"], "scan_bytes");
    assert!(first["matches"].as_array().unwrap().is_empty());
    let rest = search(
        &f.store,
        json!({"query":"needle","cursor":first["next_cursor"]}),
    );
    assert_eq!(matches(&rest), [b].into());
    assert_eq!(rest["matches"][0]["match_start"], 600_000);
    assert_eq!(rest["has_more"], false);
}
#[test]
fn workspace_history_search_corrupt_later_source_refuses_earlier_partial_matches() {
    let mut f = fixture();
    session(&mut f.store, "first", "needle earlier");
    let source = session(&mut f.store, "second", "unrelated");
    let asset = f
        .store
        .put_asset(br#"{"role":"user","content":"needle asset"}"#)
        .unwrap();
    assert!(matches!(
        f.store.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: source,
            kind: "user.message".into(),
            created_at: now_timestamp(),
            payload: json!({"message_asset":asset})
        }),
        AppendOutcome::Committed(_)
    ));
    let path = f
        .data
        .join("assets")
        .join(f.store.workspace_id.to_string())
        .join(&asset.sha256);
    // Populate the derived index before the later source becomes unreadable.
    let warm = search(&f.store, json!({"query":"needle"}));
    assert_eq!(warm["matches"].as_array().unwrap().len(), 2);
    fs::write(path, b"corrupt source").unwrap();
    let result = f
        .store
        .workspace_history_search(serde_json::from_value(json!({"query":"needle"})).unwrap());
    assert!(result.is_err());
}
