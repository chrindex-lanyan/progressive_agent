use super::*;
use crate::journal::{AppendOutcome, EventDraft, InputOrigin, SessionAction};

fn setup() -> (tempfile::TempDir, Arc<Core>, Uuid) {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&temp.path().join("data"), temp.path()).unwrap();
    let id = store
        .create_session(Uuid::new_v4(), "history search")
        .unwrap()
        .id;
    (temp, Core::new(store, 1), id)
}
fn append(core: &Arc<Core>, session: Uuid, kind: &str, payload: Value) -> Uuid {
    let id = Uuid::new_v4();
    let outcome = core.storage.lock().unwrap().append(EventDraft {
        event_id: id,
        session_id: session,
        kind: kind.into(),
        created_at: "2026-11-08T00:00:00Z".into(),
        payload,
    });
    assert!(
        matches!(outcome, AppendOutcome::Committed(_)),
        "{outcome:?}"
    );
    id
}
fn user(core: &Arc<Core>, session: Uuid, text: &str) -> Uuid {
    let mut payload = serde_json::to_value(
        crate::context::render_injected(
            InputOrigin::User,
            "2026-11-08T00:00:00Z",
            "2026-11-08T00:01:00Z",
            text,
        )
        .unwrap(),
    )
    .unwrap();
    payload["step_id"] = json!(Uuid::new_v4());
    append(core, session, "user.message", payload)
}

#[tokio::test]
async fn transcript_preview_rpc_uses_display_origin_and_business_arguments() {
    let (temp, core, session) = setup();
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let original = "界".repeat(35_000);
    let user_id = user(&core, session, &original);
    let business = json!({"text":"a".repeat(34_000)}).to_string();
    let args = format!("{{\"description\":\"intent private\",{}", &business[1..]);
    let assistant = append(
        &core,
        session,
        "model.response",
        json!({"purpose":"main","message":{
            "role":"assistant", "content":"", "reasoning_content": original, "tool_calls":[{"function":{"arguments":args}}]
        }}),
    );
    let aux = append(
        &core,
        session,
        "model.response",
        json!({"purpose":"auto_approval","message":{
            "role":"assistant", "content":"hidden auxiliary"
        }}),
    );
    let page = core
        .business("session.transcript", json!({"session_id":session}))
        .await
        .unwrap();
    let rows = page["messages"].as_array().unwrap();
    let row = |id: Uuid| {
        rows.iter()
            .find(|row| row["event_id"] == id.to_string())
            .unwrap()
    };
    assert_eq!(row(user_id)["display_truncated"], true);
    assert_eq!(
        row(assistant)["message"]["tool_calls"][0]["arguments_truncated"],
        true
    );
    let get = |event, section, fields: Value| {
        let mut params = json!({"session_id":session,"event_id":event,"section":section});
        params
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        core.business("session.transcript.preview", params)
    };
    assert_eq!(
        get(user_id, "body", json!({})).await.unwrap(),
        json!({"content":&original[..65535],"start_byte":0,"end_byte":65535,"total_bytes":105000})
    );
    assert_eq!(
        get(user_id, "body", json!({"from_byte":65535}))
            .await
            .unwrap(),
        json!({"content":&original[65535..],"start_byte":65535,"end_byte":105000,"total_bytes":105000})
    );
    assert_eq!(
        get(user_id, "body", json!({"before_byte":6}))
            .await
            .unwrap(),
        json!({"content":"界界","start_byte":0,"end_byte":6,"total_bytes":105000})
    );
    for (field, anchor) in [("before_byte", 0), ("from_byte", 105000)] {
        assert_eq!(
            get(user_id, "body", json!({(field):anchor})).await.unwrap(),
            json!({"content":"","start_byte":anchor,"end_byte":anchor,"total_bytes":105000})
        );
    }
    for fields in [
        json!({"from_byte":1}),
        json!({"before_byte":104999}),
        json!({"from_byte":105001}),
        json!({"before_byte":-1}),
        json!({"from_byte":1.5}),
        json!({"from_byte":null}),
        json!({"before_byte":0,"from_byte":0}),
    ] {
        assert_eq!(get(user_id, "body", fields).await.unwrap_err().code, -32602);
    }
    assert_eq!(
        get(assistant, "tool_arguments", json!({"tool_call_index":0}))
            .await
            .unwrap(),
        json!({"content":business,"start_byte":0,"end_byte":business.len(),"total_bytes":business.len()})
    );
    assert_eq!(
        get(assistant, "body", json!({})).await.unwrap(),
        json!({"content":"","start_byte":0,"end_byte":0,"total_bytes":0})
    );
    let thinking = json!({"session_id":session,"event_id":assistant,"section":"thinking"});
    assert_eq!(
        core.business_with_access(
            "session.transcript.preview",
            thinking.clone(),
            "member",
            false
        )
        .await
        .unwrap_err()
        .code,
        wire::NOT_FOUND
    );
    assert_eq!(
        core.business_with_access("session.transcript.preview", thinking, "operator", true)
            .await
            .unwrap(),
        json!({"content": &original[39465..], "start_byte":39465,"end_byte":105000,"total_bytes":105000})
    );
    let other = core
        .storage
        .lock()
        .unwrap()
        .create_session(Uuid::new_v4(), "other")
        .unwrap()
        .id;
    for (session_id, event_id) in [(session, aux), (other, user_id)] {
        assert_eq!(
            core.business(
                "session.transcript.preview",
                json!({"session_id":session_id,"event_id":event_id,"section":"body"})
            )
            .await
            .unwrap_err()
            .code,
            wire::NOT_FOUND
        );
    }
    assert_eq!(
        core.business(
            "session.transcript.preview",
            json!({"session_id":session,"event_id":assistant,"section":"tool_arguments"})
        )
        .await
        .unwrap_err()
        .code,
        -32602
    );
}

#[tokio::test]
async fn transcript_oversized_first_row_preserves_wire_cursor_and_tool_identity() {
    let (temp, core, session) = setup();
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let run = Uuid::new_v4();
    let step = Uuid::new_v4();
    let calls: Vec<_> = (0..64)
        .map(|n| {
            json!({"id":format!("call_{n}"),"type":"function",
        "function":{"name":"test_tool","arguments":"\0".repeat(2049)}})
        })
        .collect();
    let first = append(
        &core,
        session,
        "model.response",
        json!({"purpose":"main","run_id":run,
        "step_id":step,"message":{"role":"assistant","content":"界".repeat(11_000),"tool_calls":calls}}),
    );
    for cursor in [json!({"after_seq":"1"}), json!({"tail":true})] {
        let mut params = json!({"session_id":session,"limit":1});
        params
            .as_object_mut()
            .unwrap()
            .extend(cursor.as_object().unwrap().clone());
        let page = core.business("session.transcript", params).await.unwrap();
        assert!(serde_json::to_vec(&page).unwrap().len() + 4096 <= wire::MAX_FRAME_BYTES);
        assert_eq!(page["next_seq"], "2");
        let row = &page["messages"][0];
        assert_eq!(row["event_id"], json!(first));
        assert_eq!(row["seq"], "2");
        assert_eq!(row["run_id"], json!(run));
        assert_eq!(row["step_id"], json!(step));
        assert_eq!(row["row_truncated"], true);
        assert_eq!(row["body_truncated"], true);
        assert_eq!(row["message"]["tool_calls"].as_array().unwrap().len(), 64);
        assert_eq!(row["message"]["tool_calls"][63]["id"], "call_63");
        assert_eq!(
            row["message"]["tool_calls"][63]["function"]["name"],
            "test_tool"
        );
        assert_eq!(
            row["message"]["tool_calls"][63]["arguments_truncated"],
            true
        );
    }
}

#[tokio::test]
async fn transcript_page_and_preview_recheck_original_asset_after_a_cached_read() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Storage::open_with_settings(
        &temp.path().join("data"),
        temp.path(),
        crate::storage::StorageSettings {
            journal_cache_max_bytes: 192 * 1024,
        },
    )
    .unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "source recheck")
        .unwrap()
        .id;
    let core = Core::new(store, 1);
    append(
        &core,
        session,
        "audit.note",
        json!({"text":"x".repeat(200 * 1024)}),
    );
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let original = "界".repeat(30_000);
    let mut payload = serde_json::to_value(
        crate::context::render_injected(
            InputOrigin::User,
            "2026-11-08T00:00:00Z",
            "2026-11-08T00:01:00Z",
            &original,
        )
        .unwrap(),
    )
    .unwrap();
    payload["step_id"] = json!(Uuid::new_v4());
    let (message_asset, original_asset) = {
        let mut store = core.storage.lock().unwrap();
        (
            store
                .put_asset(&serde_json::to_vec(&payload["message"]).unwrap())
                .unwrap(),
            store.put_asset(original.as_bytes()).unwrap(),
        )
    };
    let object = payload.as_object_mut().unwrap();
    object.remove("message");
    object.remove("original_content");
    object.insert("message_asset".into(), json!(message_asset));
    object.insert("original_content_asset".into(), json!(original_asset));
    let event = append(&core, session, "user.message", payload);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let page = json!({"session_id":session,"tail":true,"limit":10});
    for _ in 0..2 {
        let result = core
            .business("session.transcript", page.clone())
            .await
            .unwrap();
        assert_eq!(result["messages"][0]["event_id"], json!(event));
    }
    let params = json!({"session_id":session,"event_id":event,"section":"body"});
    assert_eq!(
        core.business("session.transcript.preview", params.clone())
            .await
            .unwrap()["end_byte"],
        65535
    );
    let asset_root = temp.path().join("data/assets");
    let path = std::fs::read_dir(asset_root)
        .unwrap()
        .map(|entry| entry.unwrap().path().join(&message_asset.sha256))
        .find(|path| path.is_file())
        .unwrap();
    let mut corrupted = std::fs::read(&path).unwrap();
    let end = corrupted.len() - 1;
    corrupted[end] ^= 1;
    std::fs::write(path, corrupted).unwrap();
    assert_eq!(
        core.business("session.transcript", page)
            .await
            .unwrap_err()
            .code,
        wire::STORAGE_ERROR,
    );
    assert_eq!(
        core.business("session.transcript.preview", params)
            .await
            .unwrap_err()
            .code,
        wire::STORAGE_ERROR
    );
}

#[tokio::test]
async fn transcript_preview_rejects_noncanonical_versioned_original() {
    let (temp, core, session) = setup();
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let mut payload = serde_json::to_value(
        crate::context::render_injected(
            InputOrigin::User,
            "2026-11-08T00:00:00Z",
            "2026-11-08T00:01:00Z",
            "actual",
        )
        .unwrap(),
    )
    .unwrap();
    payload["step_id"] = json!(Uuid::new_v4());
    payload["original_content"] = json!("not the frozen body");
    let event = append(&core, session, "user.message", payload);
    let error = core
        .business(
            "session.transcript.preview",
            json!({"session_id":session,"event_id":event,"section":"body"}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, wire::CONFLICT);
}

#[cfg(target_os = "linux")]
#[test]
fn stable_session_event_pages_share_one_verified_scan() {
    use crate::storage::journal_scan_count_for_test;

    // All RPC reads and the thread-local scan counter run on the same worker.
    let executor = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    executor.block_on(async {
        let (temp, core, session) = setup();
        core.initialized();
        for _ in 0..2 {
            append(
                &core,
                session,
                "audit.note",
                json!({"text":"x".repeat(270_000)}),
            );
        }
        // Exercise a generation outside the coarse timestamp protection window.
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let before = tokio::task::spawn_blocking(journal_scan_count_for_test)
            .await
            .unwrap();
        let far = u64::MAX.to_string();
        for (after, limit, more, expected, next) in [
            ("0", 1, None, &["1"][..], "1"),
            ("1", 2, None, &["2", "3"], "3"),
            ("1", 2, Some(true), &["2"], "2"),
            (far.as_str(), 2, None, &[], far.as_str()),
        ] {
            let mut params = json!({"session_id":session,"after_seq":after,"limit":limit});
            if more.is_some() {
                params["window"] = json!(true);
            }
            let result = core.business("session.events", params).await.unwrap();
            let seqs: Vec<_> = result["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|event| event["seq"].as_str().unwrap())
                .collect();
            assert_eq!(seqs, expected);
            assert_eq!(result["next_seq"], next);
            assert_eq!(result.get("has_more").and_then(Value::as_bool), more);
        }
        let after = tokio::task::spawn_blocking(journal_scan_count_for_test)
            .await
            .unwrap();
        assert_eq!(
            after - before,
            1,
            "stable pages should share one physical scan"
        );

        let path = temp
            .path()
            .join("data/sessions")
            .join(session.to_string())
            .join("events.jsonl");
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_len(file.metadata().unwrap().len() - 1).unwrap();
        let error = core
            .business(
                "session.events",
                json!({"session_id":session,"after_seq":far}),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, wire::STORAGE_ERROR);
        let failed = tokio::task::spawn_blocking(journal_scan_count_for_test)
            .await
            .unwrap();
        assert_eq!(
            failed - after,
            1,
            "a changed file must be rechecked even for an empty page"
        );
    });
}

#[tokio::test]
async fn session_event_pages_reject_unsubstantiated_reasoning_compatibility() {
    for metadata in [
        json!({"responses_reasoning_compat":"missing_encrypted_content"}),
        json!({"anthropic_thinking_compat":"missing_signature"}),
        json!({"anthropic_thinking_compat":null}),
        json!({"profile":"anthropic_messages","profile_version":3}),
    ] {
        let (_temp, core, session) = setup();
        let message = json!({"role":"assistant","content":"ordinary reply"});
        let clean = append(&core, session, "model.response", json!({"message":message}));
        let pages = [
            json!({"session_id":session,"after_seq":"0"}),
            json!({"session_id":session,"after_seq":"0","window":true}),
            json!({"session_id":session,"tail":true}),
        ];
        for (index, params) in pages.iter().enumerate() {
            let page = core
                .business("session.events", params.clone())
                .await
                .unwrap();
            assert_eq!(page["next_seq"], "2");
            assert_eq!(page["events"][1]["event_id"], clean.to_string());
            assert_eq!(
                page.get("has_more"),
                (index == 1).then_some(&Value::Bool(false))
            );
        }
        append(
            &core,
            session,
            "model.response",
            json!({"message":message,"metadata":metadata}),
        );
        for params in pages {
            let error = core.business("session.events", params).await.unwrap_err();
            assert_eq!(
                error.message, "invalid durable provider continuation contract",
                "{metadata}"
            );
        }
    }
}

#[tokio::test]
async fn session_history_search_reads_original_utf8_and_excludes_hidden_fields() {
    let (_temp, core, session) = setup();
    let original = "中文 needle α needle";
    let event = user(&core, session, original);
    append(
        &core,
        session,
        "model.response",
        json!({"purpose":"main","message":{"role":"assistant","content":"Visible NEEDLE","reasoning_content":"forbidden secret needle","tool_calls":[{"function":{"arguments":"forbidden"}}]}}),
    );
    let auxiliary = append(
        &core,
        session,
        "model.response",
        json!({"purpose":"auto_approval","message":{"role":"assistant","content":"forbidden needle"}}),
    );
    append(
        &core,
        session,
        "tool.result",
        json!({"call_id":Uuid::new_v4(),"message":{"role":"tool","content":"tool needle"}}),
    );
    let before = core.storage.lock().unwrap().event_count(session).unwrap();
    let first = core
        .business(
            "session.search",
            json!({"session_id":session,"query":"needle","limit":1}),
        )
        .await
        .unwrap();
    assert_eq!(first["matches"].as_array().unwrap().len(), 1);
    assert_eq!(first["matches"][0]["event_id"], event.to_string());
    assert_eq!(first["matches"][0]["match_start"], 7);
    assert_eq!(first["matches"][0]["text"], original);
    assert_eq!(first["matches"][0]["instruction_authority"], "none");
    assert_eq!(
        core.storage.lock().unwrap().event_count(session).unwrap(),
        before
    );
    for query in ["forbidden", "Harness-added metadata"] {
        let page = core
            .business(
                "session.search",
                json!({"session_id":session,"query":query}),
            )
            .await
            .unwrap();
        assert!(page["matches"].as_array().unwrap().is_empty());
        assert_eq!(page["has_more"], false);
    }
    let read = core
        .business(
            "session.event.get",
            json!({"session_id":session,"event_id":event,"max_bytes":6,
        "expected_text_sha256":first["matches"][0]["text_sha256"]}),
        )
        .await
        .unwrap();
    assert_eq!(read["text"], "中文");
    assert_eq!(read["next_offset"], 6);
    assert_eq!(read["end_of_event"], false);
    let tail = core
        .business(
            "session.event.get",
            json!({"session_id":session,"event_id":event,"offset":6}),
        )
        .await
        .unwrap();
    assert_eq!(tail["text"], " needle α needle");
    assert_eq!(tail["end_of_event"], true);
    for params in [
        json!({"session_id":session,"event_id":event,"offset":1}),
        json!({"session_id":session,"event_id":event,"max_bytes":1}),
        json!({"session_id":session,"event_id":event,"max_bytes":4097}),
        json!({"session_id":session,"event_id":event,"offset":9999}),
    ] {
        assert_eq!(
            core.business("session.event.get", params)
                .await
                .unwrap_err()
                .code,
            -32602
        );
    }
    assert!(
        core.business(
            "session.event.get",
            json!({"session_id":session,"event_id":event,"expected_text_sha256":"changed"})
        )
        .await
        .is_err()
    );
    assert_eq!(
        core.business(
            "session.event.get",
            json!({"session_id":session,"event_id":event,"expected_text_sha256":"0".repeat(64)})
        )
        .await
        .unwrap_err()
        .code,
        wire::CONFLICT
    );
    assert_eq!(
        core.business(
            "session.event.get",
            json!({"session_id":session,"event_id":auxiliary})
        )
        .await
        .unwrap_err()
        .code,
        wire::NOT_FOUND
    );
    assert!(
        core.business(
            "session.search",
            json!({"session_id":session,"query":"changed","cursor":first["next_cursor"]})
        )
        .await
        .is_err()
    );
    user(&core, session, "new needle after frozen search");
    let mut cursor = first["next_cursor"].clone();
    let mut count = 1;
    while !cursor.is_null() {
        let page = core
            .business(
                "session.search",
                json!({"session_id":session,"query":"needle","limit":1,"cursor":cursor}),
            )
            .await
            .unwrap();
        count += page["matches"].as_array().unwrap().len();
        cursor = page["next_cursor"].clone();
    }
    assert_eq!(count, 4);
    assert_eq!(
        core.business(
            "session.search",
            json!({"session_id":session,"query":"needle"})
        )
        .await
        .unwrap()["matches"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert!(core.runtime.get().is_none());
}

#[tokio::test]
async fn session_history_large_asset_zero_hit_pages_and_cross_boundary_matches_progress() {
    let (_temp, core, session) = setup();
    let text = format!(
        "{}aaaaaaa{}中文 needle",
        "x".repeat(1024 * 1024 - 2),
        "y".repeat(1024 * 1024 + 13)
    );
    let asset = core
        .storage
        .lock()
        .unwrap()
        .put_asset(
            serde_json::to_string(&json!({"role":"tool","content":text}))
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
    let event = append(
        &core,
        session,
        "tool.result",
        json!({"call_id":Uuid::new_v4(),"message_asset":asset}),
    );
    for (query, expected) in [("aaaa", 1), ("needle", 1), ("absent", 0)] {
        let mut cursor = Value::Null;
        let mut hits = Vec::new();
        let mut pages = 0;
        for _ in 0..8 {
            let page = core
                .business(
                    "session.search",
                    json!({"session_id":session,"query":query,"cursor":cursor}),
                )
                .await
                .unwrap();
            if pages == 0 && query != "aaaa" {
                assert!(page["matches"].as_array().unwrap().is_empty());
                assert_eq!(page["has_more"], true);
            }
            hits.extend(page["matches"].as_array().unwrap().iter().cloned());
            pages += 1;
            let next = page["next_cursor"].clone();
            if !next.is_null() {
                assert_ne!(next, cursor);
            }
            cursor = next;
            if cursor.is_null() {
                break;
            }
        }
        assert!(cursor.is_null());
        assert!(pages >= 3);
        assert_eq!(hits.len(), expected);
        for hit in hits {
            assert_eq!(hit["event_id"], event.to_string());
            assert!(hit["text"].as_str().unwrap().contains(query));
        }
    }
}

#[tokio::test]
async fn session_history_rechecks_lifecycle_and_source_scope_on_every_read() {
    let (temp, core, session) = setup();
    let event = user(&core, session, "needle needle");
    let page = core
        .business(
            "session.search",
            json!({"session_id":session,"query":"needle","limit":1}),
        )
        .await
        .unwrap();
    let cursor = page["next_cursor"].clone();
    let other = core
        .storage
        .lock()
        .unwrap()
        .create_session(Uuid::new_v4(), "other")
        .unwrap()
        .id;
    assert_eq!(
        core.business(
            "session.event.get",
            json!({"session_id":other,"event_id":event})
        )
        .await
        .unwrap_err()
        .code,
        wire::NOT_FOUND
    );
    assert!(
        core.business(
            "session.search",
            json!({"session_id":other,"query":"needle","cursor":cursor})
        )
        .await
        .is_err()
    );
    core.storage
        .lock()
        .unwrap()
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    assert_eq!(
        core.business(
            "session.search",
            json!({"session_id":session,"query":"needle","cursor":cursor})
        )
        .await
        .unwrap()["matches"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        core.business(
            "session.event.get",
            json!({"session_id":session,"event_id":event})
        )
        .await
        .is_ok()
    );
    drop(core);
    let core = Core::new(
        Storage::open(&temp.path().join("data"), temp.path()).unwrap(),
        1,
    );
    assert_eq!(
        core.business(
            "session.search",
            json!({"session_id":session,"query":"needle","cursor":cursor})
        )
        .await
        .unwrap()["matches"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    core.storage
        .lock()
        .unwrap()
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    for (method, params) in [
        (
            "session.search",
            json!({"session_id":session,"query":"needle","cursor":cursor}),
        ),
        (
            "session.event.get",
            json!({"session_id":session,"event_id":event}),
        ),
    ] {
        assert_eq!(
            core.business(method, params).await.unwrap_err().code,
            wire::NOT_FOUND
        );
    }
}

#[tokio::test]
async fn session_history_missing_assets_are_errors_and_queries_are_strict() {
    let (_temp, core, session) = setup();
    for params in [
        json!({"session_id":session,"query":" "}),
        json!({"session_id":session,"query":"x".repeat(257)}),
        json!({"session_id":session,"query":"x","limit":0}),
        json!({"session_id":session,"query":"x","snippet_bytes":1025}),
        json!({"session_id":session,"query":"x","case_mode":"unicode"}),
        json!({"session_id":session,"query":"x","workspace_id":Uuid::new_v4()}),
    ] {
        assert_eq!(
            core.business("session.search", params)
                .await
                .unwrap_err()
                .code,
            -32602
        );
    }
    let event = append(
        &core,
        session,
        "tool.result",
        json!({"message_asset":{"sha256":"f".repeat(64),"bytes":100}}),
    );
    assert!(
        core.business("session.search", json!({"session_id":session,"query":"x"}))
            .await
            .is_err()
    );
    assert!(
        core.business(
            "session.event.get",
            json!({"session_id":session,"event_id":event})
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn session_history_revalidates_asset_bytes_after_a_successful_read() {
    let (temp, core, session) = setup();
    let (asset, workspace) = {
        let mut store = core.storage.lock().unwrap();
        (
            store
                .put_asset(br#"{"role":"tool","content":"needle"}"#)
                .unwrap(),
            store.get_session(session).unwrap().workspace_id,
        )
    };
    let event = append(
        &core,
        session,
        "tool.result",
        json!({"message_asset":asset}),
    );
    let page = core
        .business(
            "session.search",
            json!({"session_id":session,"query":"needle"}),
        )
        .await
        .unwrap();
    let params = json!({"session_id":session,"event_id":event,"expected_text_sha256":page["matches"][0]["text_sha256"]});
    assert_eq!(
        core.business("session.event.get", params.clone())
            .await
            .unwrap()["text"],
        "needle"
    );
    // Preserve file size and valid JSON: only digest verification detects this replacement.
    std::fs::write(
        temp.path()
            .join("data/assets")
            .join(workspace.to_string())
            .join(asset.sha256),
        br#"{"role":"tool","content":"spoof!"}"#,
    )
    .unwrap();
    assert!(core.business("session.event.get", params).await.is_err());
    assert!(
        core.business(
            "session.search",
            json!({"session_id":session,"query":"spoof!"})
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn workspace_history_search_rpc_is_read_only_and_keeps_existing_session_search() {
    let (_temp, core, a) = setup();
    let b = core
        .storage
        .lock()
        .unwrap()
        .create_session(Uuid::new_v4(), "other source")
        .unwrap()
        .id;
    user(&core, a, "needle one");
    user(&core, b, "needle two");
    let before = [a, b].map(|id| core.storage.lock().unwrap().event_count(id).unwrap());
    let info = core.business("system.info", json!({})).await.unwrap();
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("session.search.page"))
    );
    let page = core
        .business("session.search.page", json!({"query":"needle"}))
        .await
        .unwrap();
    assert_eq!(page["matches"].as_array().unwrap().len(), 2);
    assert_eq!(page["has_more"], false);
    assert_eq!(page["instruction_authority"], "none");
    let single = core
        .business("session.search", json!({"session_id":a,"query":"needle"}))
        .await
        .unwrap();
    assert_eq!(single["matches"].as_array().unwrap().len(), 1);
    assert_eq!(single["session_id"], json!(a));
    assert_eq!(
        core.business(
            "session.search.page",
            json!({"query":"needle","workspace_id":Uuid::new_v4()})
        )
        .await
        .unwrap_err()
        .code,
        -32602
    );
    assert_eq!(
        [a, b].map(|id| core.storage.lock().unwrap().event_count(id).unwrap()),
        before
    );
    assert!(core.runtime.get().is_none());
}

#[tokio::test]
async fn approval_inspection_projects_bound_targets_only_for_operators() {
    let (temp, core, session) = setup();
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let host_plan = json!({"name":"ssh.exec","risk":"manual",
        "arguments":{"connection_id":"warehouse","command":"printf '%s' 'a  b'"},
        "ssh":{"host":"example.invalid","port":2222,"user":"fixture-user","connection_id":"warehouse",
            "configuration_sha256":"not-in-view","password":"not-in-view"}});
    let root_id = Uuid::new_v4();
    let root_plan = json!({"name":"root.file.write","risk":"manual",
        "arguments":{"path":"destination.txt","root_id":root_id,"content":"not-in-view"},
        "root":{"root_id":root_id,"root_path":"/assembly-fixture/attached","grant":"not-in-view"}});
    let missing = json!({"name":"ssh.exec","risk":"manual",
        "arguments":{"connection_id":"warehouse","command":"printf 'do not execute'"}});
    // Each argument fits, but JSON escaping brings the aggregate over the cap.
    let oversized = json!({"name":"command.execute","risk":"manual","command_cwds":["/assembly-fixture"],
        "arguments":{"scripts":[{"executor":"sh","args":["\\".repeat(13_000),"\"".repeat(13_000)]}]}});
    let put = |plan: Value| {
        let id = Uuid::new_v4();
        core.storage
            .lock()
            .unwrap()
            .create_approval(id, session, Uuid::new_v4(), json!({"plan":plan}))
            .unwrap();
        id
    };
    let ssh = put(host_plan);
    let root = put(root_plan);
    let bad = put(missing);
    let huge = put(oversized);
    let request = |id| json!({"session_id":session,"approval_id":id});
    assert_eq!(
        core.business_with_access("approval.inspect", request(ssh), "member", false)
            .await
            .unwrap_err()
            .code,
        wire::NOT_FOUND
    );
    let inspect = |id| core.business_with_access("approval.inspect", request(id), "operator", true);
    let view = inspect(ssh).await.unwrap();
    assert_eq!(view["can_allow"], true);
    assert_eq!(
        view["display"],
        json!({"ssh":{"id":"warehouse","host":"example.invalid","port":2222,"user":"fixture-user"},
        "commands":[{"command":"printf '%s' 'a  b'"}]})
    );
    let view = inspect(root).await.unwrap();
    assert_eq!(
        view["display"],
        json!({"root":{"id":root_id,"path":"/assembly-fixture/attached"},"arguments":{"path":"destination.txt"}})
    );
    for id in [bad, huge] {
        let view = inspect(id).await.unwrap();
        assert_eq!(view["can_allow"], false);
        assert!(view["display"].is_null());
    }
}

#[tokio::test]
async fn approval_evaluation_inspection_requires_unique_prior_intent() {
    let (temp, core, session) = setup();
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let (run, step, call) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let plan = json!({"name":"command.execute","call_id":call,"risk":"ask","command_cwds":["/bound/workdir"],
        "command_execution_boundaries":["host_no_os_sandbox"],
        "arguments":{"scripts":[{"executor":"sh","args":["-c","printf 'exact  command'"]}]}});
    let raw_arguments =
        r#"{"description":"Check fixture output","scripts":["not the prepared command"]}"#;
    append(
        &core,
        session,
        "model.response",
        json!({"purpose":"main","run_id":run,"step_id":step,
        "message":{"role":"assistant","tool_calls":[{"id":"p1","type":"function","function":{
            "name":"command_execute","arguments":raw_arguments}}]},
        "call_slots":[{"index":0,"provider_tool_id":"p1","call_id":call,"primary_result_event_id":Uuid::new_v4(),
            "name":"command.execute","provider_tool_name":"command_execute","raw_arguments":raw_arguments}]}),
    );
    let intent = json!({"run_id":run,"step_id":step,"call_id":call,"plan":plan});
    append(&core, session, "tool.intent", intent.clone());
    let evaluation = append(
        &core,
        session,
        "audit.note",
        json!({"action":"approval_evaluation","run_id":run,
        "step_id":step,"call_id":call,"tool":"command.execute","decision":"allow","reason":"freeform reason"}),
    );
    let inspect = || {
        core.business_with_access(
            "approval.inspect",
            json!({"session_id":session,"evaluation_id":evaluation}),
            "operator",
            true,
        )
    };
    let detail = inspect().await.unwrap();
    assert_eq!(detail["display"]["description"], "Check fixture output");
    assert_eq!(
        detail["display"]["commands"][0]["argv"],
        json!(["-c", "printf 'exact  command'"])
    );
    assert_eq!(detail["display"]["commands"][0]["cwd"], "/bound/workdir");
    assert_eq!(
        detail["display"]["commands"][0]["execution_boundary"],
        "host_no_os_sandbox"
    );
    assert!(!detail.to_string().contains("freeform reason"));
    for window in [false, true] {
        let state = core
            .business_with_access(
                "session.state",
                json!({"session_id":session,"window":window}),
                "operator",
                true,
            )
            .await
            .unwrap();
        assert!(!state.to_string().contains("exact  command"));
        assert!(!state.to_string().contains("freeform reason"));
    }
    append(&core, session, "tool.intent", intent);
    assert!(inspect().await.unwrap()["display"].is_null());
}

#[tokio::test]
async fn history_explicit_copy_is_owned_only_after_destination_submission() {
    use std::time::Duration;

    let (temp, core, source) = setup();
    // Only the completion is mocked. The client, submissions, runner injection,
    // main snapshots, model tools, and journal use the real Core paths.
    let next_calls = Arc::new(Mutex::new(None::<Vec<Value>>));
    let app = axum::Router::new().route(
        "/chat/completions",
        axum::routing::post({
            let next_calls = next_calls.clone();
            move || {
                let calls = next_calls.lock().unwrap().take();
                async move {
                    let (delta, reason) = match calls {
                        Some(calls) => (
                            json!({"role":"assistant","content":null,"tool_calls":calls}),
                            "tool_calls",
                        ),
                        None => (
                            json!({"role":"assistant","content":"fixture reply"}),
                            "stop",
                        ),
                    };
                    let event = json!({"id":"copy-fixture","model":"copy-fixture","choices":[
                        {"index":0,"delta":delta,"finish_reason":reason}],
                        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}});
                    (
                        [("content-type", "text/event-stream")],
                        format!("data: {event}\n\ndata: [DONE]\n\n"),
                    )
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = ProviderConfig {
        profile: crate::providers::chat::Profile::OpenAi,
        base_url: format!("http://{addr}"),
        model: "copy-fixture".into(),
        max_output_tokens: 128,
        max_output_tokens_declared: true,
        total_timeout_ms: 3000,
        idle_timeout_ms: 2000,
        ..ProviderConfig::default()
    };
    let provider = Arc::new(ChatClient::new(config.clone(), "local-fixture".into()).unwrap());
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        Some(provider),
        Some(config),
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();

    let instance = Uuid::new_v4();
    let client = core
        .handle(instance, "client.open", json!({"key":"copy-fixture"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    let rpc = async |method: &str, params: Value| {
        let reply = core
            .handle(
                instance,
                "rpc.dispatch",
                json!({"client_ref":client,"request":wire::request(1,method,params)}),
            )
            .await
            .unwrap();
        assert!(reply["response"].get("error").is_none(), "{reply}");
        reply["response"]["result"].clone()
    };
    let submit = async |session: Uuid, text: &str| {
        let reply = rpc(
            "session.submit",
            json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":text}),
        )
        .await;
        let input = reply["input"]["id"].clone();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let state = core.runtime().unwrap().state(session).await.unwrap();
                if state["active_run_id"].is_null()
                    && state["inputs"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|row| row["id"] == input && row["consumed_by"].is_string())
                {
                    let run = state["runs"].as_array().unwrap().last().unwrap();
                    assert_eq!(run["status"], "completed", "fixture input {input}: {run}");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        input
    };
    let create = async |title: &str| {
        serde_json::from_value::<Uuid>(
            rpc(
                "session.create",
                json!({"operation_id":Uuid::new_v4(),"title":title}),
            )
            .await["id"]
                .clone(),
        )
        .unwrap()
    };
    let (destination, reader) = (create("copy destination").await, create("reader").await);
    let original = "copy-fixture-needle：原文\n第二行";
    let source_input = submit(source, original).await;
    let view = rpc(
        "session.event.get",
        json!({"session_id":source,"event_id":source_input}),
    )
    .await;
    let fingerprint = &view["text_sha256"];
    assert!(fingerprint.is_string());
    assert_eq!(view["text"], original);
    let reference = format!(
        "See session {source}, event {}",
        source_input.as_str().unwrap()
    );
    let reference_input = submit(destination, &reference).await;

    let search = |query| json!({"session_id":destination,"query":query});
    let get = |session_id, event_id: &Value| {
        json!({"session_id":session_id,
        "event_id":event_id,"expected_text_sha256":fingerprint})
    };
    let ask = async |specs: Vec<(&str, &str, Value)>| {
        *next_calls.lock().unwrap() = Some(
            specs
                .into_iter()
                .enumerate()
                .map(|(index, (id, name, args))| {
                    json!({"index":index,"id":id,"type":"function",
                "function":{"name":name,"arguments":args.to_string()}})
                })
                .collect(),
        );
        submit(reader, "Read the specified historical text.").await;
        core.storage.lock().unwrap().events(reader, 0, 100).unwrap()
    };
    let body = |history: &[crate::journal::JournalEvent], id| -> Value {
        let event = history
            .iter()
            .find(|event| event.kind == "tool.result" && event.payload["provider_tool_id"] == id)
            .unwrap_or_else(|| panic!("missing tool result {id}"));
        serde_json::from_str(event.payload["message"]["content"].as_str().unwrap()).unwrap()
    };
    let before = ask(vec![
        (
            "before-copy",
            "history_search",
            search("copy-fixture-needle"),
        ),
        (
            "literal-reference",
            "history_search",
            search(source_input.as_str().unwrap()),
        ),
    ])
    .await;
    let hidden = body(&before, "before-copy");
    assert_eq!(hidden["status"], "completed", "{hidden}");
    assert_eq!(hidden["result"]["matches"], json!([]));
    let literal = body(&before, "literal-reference");
    assert_eq!(literal["result"]["matches"][0]["event_id"], reference_input);
    assert_eq!(literal["result"]["matches"][0]["text"], reference);

    // Explicitly submit the viewed text as a new input in B, not a link to A.
    let copy_input = submit(destination, view["text"].as_str().unwrap()).await;
    assert_ne!(copy_input, source_input);
    assert_ne!(copy_input, reference_input);
    let after = ask(vec![
        (
            "after-copy",
            "history_search",
            search("copy-fixture-needle"),
        ),
        (
            "read-copy",
            "history_event_get",
            get(destination, &copy_input),
        ),
        (
            "do-not-follow",
            "history_event_get",
            get(destination, &source_input),
        ),
        // Only after both B reads does C explicitly target A.
        (
            "read-source",
            "history_event_get",
            get(source, &source_input),
        ),
    ])
    .await;
    let search = body(&after, "after-copy");
    let matches = search["result"]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["event_id"], copy_input);
    assert_eq!(&matches[0]["text_sha256"], fingerprint);
    assert_eq!(body(&after, "read-copy")["result"]["text"], original);
    assert_eq!(body(&after, "do-not-follow")["status"], "failed");
    assert_eq!(body(&after, "read-source")["result"]["text"], original);
    let audits: Vec<_> = after
        .iter()
        .filter(|e| e.payload["action"] == "session_history_read")
        .collect();
    assert_eq!(audits.len(), 5);
    assert!(audits.iter().all(|e| e.payload["grant_ids"] == json!([])));
    assert!(
        audits[..4]
            .iter()
            .all(|e| e.payload["source_session_ids"] == json!([destination]))
    );
    assert_eq!(audits[4].payload["source_session_ids"], json!([source]));
    core.shutdown();
    core.drain_runtime(Duration::from_secs(2)).await;
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn transcript_reports_durable_request_and_tool_durations() {
    let (temp, core, session) = setup();
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();

    let append_at = |kind: &str, at: &str, payload: Value| {
        let id = Uuid::new_v4();
        let outcome = core.storage.lock().unwrap().append(EventDraft {
            event_id: id,
            session_id: session,
            kind: kind.into(),
            created_at: at.into(),
            payload,
        });
        assert!(
            matches!(outcome, AppendOutcome::Committed(_)),
            "{outcome:?}"
        );
        id
    };

    let snap = append_at(
        "request.snapshot",
        "2026-11-08T00:00:01.000Z",
        json!({"purpose":"main"}),
    );
    let call_ok = Uuid::new_v4();
    let call_denied = Uuid::new_v4();
    let call_skew = Uuid::new_v4();
    let reply = append_at(
        "model.response",
        "2026-11-08T00:00:03.420Z",
        json!({
            "purpose": "main",
            "snapshot_event_id": snap,
            "message": {
                "role": "assistant",
                "content": "",
                "reasoning_content": "plan",
                "tool_calls": [
                    {"id": "c1", "function": {"name": "file_read", "arguments": "{}"}},
                    {"id": "c2", "function": {"name": "file_read", "arguments": "{}"}},
                    {"id": "c3", "function": {"name": "file_read", "arguments": "{}"}}
                ]
            }
        }),
    );
    // 5.58s after response simulates approval wait: duration must start at tool.started.
    append_at(
        "tool.started",
        "2026-11-08T00:00:09.000Z",
        json!({"call_id": call_ok}),
    );
    let res_ok = append_at(
        "tool.result",
        "2026-11-08T00:00:09.250Z",
        json!({"call_id": call_ok, "effect": "none", "message": {"role": "tool", "tool_call_id": "c1", "content": "ok"}}),
    );
    let res_denied = append_at(
        "tool.result",
        "2026-11-08T00:00:09.500Z",
        json!({"call_id": call_denied, "effect": "none", "message": {"role": "tool", "tool_call_id": "c2", "content": "denied"}}),
    );
    append_at(
        "tool.started",
        "2026-11-08T00:00:10.500Z",
        json!({"call_id": call_skew}),
    );
    let res_skew = append_at(
        "tool.result",
        "2026-11-08T00:00:10.000Z",
        json!({"call_id": call_skew, "effect": "none", "message": {"role": "tool", "tool_call_id": "c3", "content": "skew"}}),
    );

    let page = core
        .business("session.transcript", json!({"session_id": session}))
        .await
        .unwrap();
    let rows = page["messages"].as_array().unwrap();
    let row = |id: Uuid| {
        rows.iter()
            .find(|r| r["event_id"] == id.to_string())
            .unwrap()
    };

    assert_eq!(row(reply)["request_duration_ms"], 2420);
    assert_eq!(row(res_ok)["duration_ms"], 250);
    assert!(row(res_denied).get("duration_ms").is_none());
    assert!(row(res_skew).get("duration_ms").is_none());
}
