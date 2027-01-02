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

#[cfg(target_os = "linux")]
#[tokio::test]
async fn ssh_job_shutdown_drains_before_plugin_and_does_not_wake() {
    use std::time::Duration;
    let (temp, core, session) = setup();
    let (backend, supervisor) = crate::workspace_backend::mock_remote_backend(&temp).await;
    core.configure_plugin_supervisor(supervisor).unwrap();
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    let jobs = core.runtime().unwrap().jobs().unwrap();
    let id = Uuid::new_v4();
    let plan = backend
        .prepare_remote_tool(
            id,
            "job.start",
            json!({"scripts":[{"executor":"managed-hang","args":[]}]}),
            crate::permission::PermissionMode::WorkspaceWrite,
            None,
        )
        .await
        .unwrap();
    jobs.start_remote(session, plan, Box::new(|| Ok(())), backend)
        .await
        .unwrap();
    let query = json!({"session_id":session,"job_id":id});
    tokio::time::timeout(Duration::from_secs(6), async {
        while jobs.handle("job.status", query.clone()).await.unwrap()["job"]["output_bytes"] != 7 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    core.drain_runtime(Duration::from_secs(5)).await;
    let storage = core.storage.lock().unwrap();
    let job = storage.background_job(session, id).unwrap();
    assert_eq!(job.status, "cancelled");
    assert_eq!(job.reason.as_deref(), Some("core_shutdown"));
    assert_eq!(job.result.unwrap()["reaped"], true);
    assert!(!storage.has_pending_job_notice(session).unwrap());
}

#[tokio::test]
async fn transcript_tail_indexes_recent_user_turns_outside_the_message_window() {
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
    let ids: Vec<_> = (1..=40)
        .map(|i| user(&core, session, &format!("prompt {i}")))
        .collect();
    let tail = core
        .business(
            "session.transcript",
            json!({"session_id":session,"tail":true,"limit":1}),
        )
        .await
        .unwrap();
    assert_eq!(tail["messages"].as_array().unwrap().len(), 1);
    let turns = tail["recent_turns"].as_array().unwrap();
    assert_eq!(turns.len(), 10);
    assert_eq!(
        turns[0],
        json!({"turn_index":31,"seq":"32","event_id":ids[30]})
    );
    assert_eq!(turns[9]["turn_index"], 40);
    assert_eq!(tail["turn_neighbors"][0]["turn_index"], 22);
    assert_eq!(tail["turn_neighbors"][8]["event_id"], json!(ids[29]));
    let preview = core
        .business(
            "session.transcript",
            json!({"session_id":session,"after_seq":"31","limit":1}),
        )
        .await
        .unwrap();
    assert_eq!(preview["messages"][0]["event_id"], turns[0]["event_id"]);
    assert_eq!(preview["messages"][0]["display_content"], "prompt 31");
    let neighbors = preview["turn_neighbors"].as_array().unwrap();
    assert_eq!(neighbors.len(), 18);
    assert_eq!(neighbors[0]["turn_index"], 22);
    assert_eq!(neighbors[8]["turn_index"], 30);
    assert_eq!(neighbors[9]["turn_index"], 32);
    assert_eq!(neighbors[17]["turn_index"], 40);
    let earlier = core
        .business(
            "session.transcript",
            json!({"session_id":session,"before_seq":"33","limit":1}),
        )
        .await
        .unwrap();
    assert_eq!(earlier["turn_neighbors"], preview["turn_neighbors"]);
    let last = user(&core, session, "next");
    let next = core
        .business(
            "session.transcript",
            json!({"session_id":session,"after_seq":tail["next_seq"]}),
        )
        .await
        .unwrap();
    assert_eq!(next["recent_turns"][0]["turn_index"], 32);
    assert_eq!(next["recent_turns"][9]["event_id"], json!(last));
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
async fn transcript_keeps_outcome_separate_from_tool_output_clipping() {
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
    for (status, business) in [
        ("failed", None),
        ("completed", Some(false)),
        ("completed", Some(true)),
    ] {
        let body = json!({"status":status,"effect":"none","result":{"stdout":"x".repeat(100_000),"business_success":business}});
        append(
            &core,
            session,
            "tool.result",
            json!({"status":status,"effect":"none",
            "message":{"role":"tool","tool_call_id":"test","content":body.to_string()}}),
        );
    }
    let page = core
        .business("session.transcript", json!({"session_id":session}))
        .await
        .unwrap();
    let rows = page["messages"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|item| item["body_truncated"] == true));
    assert_eq!(rows[0]["tool_failed"], true);
    assert_eq!(rows[1]["tool_failed"], true);
    assert!(rows[2].get("tool_failed").is_none());
}

#[tokio::test]
async fn clipped_job_receipts_keep_managed_and_legacy_outcomes_without_output() {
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
    let id = Uuid::new_v4();
    let mut payloads = [
        json!({"job_id":id,"state":"failed","reason":"timeout","exit_code":null,"signal":9}),
        json!({"job":{"id":id,"request":{"secret":"do not copy"},"status":"interrupted","reason":"core_restarted",
                    "effect":"unknown","output_truncated":true,
                    "result":{"code":"core_restarted","business_success":false,"reaped":false}}}),
    ];
    for result in &mut payloads {
        result["output"] = json!("x".repeat(100_000));
        let receipt = json!({"status":"completed","effect":"read","result":result});
        append(
            &core,
            session,
            "tool.result",
            json!({"status":"completed","effect":"read",
          "message":{"role":"tool","tool_call_id":"test","content":receipt.to_string()}}),
        );
    }
    let page = core
        .business("session.transcript", json!({"session_id":session}))
        .await
        .unwrap();
    let rows = page["messages"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let legacy = &rows[0]["job_receipt"];
    assert_eq!(legacy["state"], "failed");
    assert_eq!(legacy["reason"], "timeout");
    assert_eq!(legacy["signal"], 9);
    let managed = &rows[1]["job_receipt"]["job"];
    assert_eq!(managed["status"], "interrupted");
    assert_eq!(managed["effect"], "unknown");
    assert_eq!(managed["result"]["reaped"], false);
    assert_eq!(managed["result"]["business_success"], false);
    for row in rows {
        assert_eq!(row["body_truncated"], true);
        let compact = &row["job_receipt"];
        assert!(compact.to_string().len() < 512);
        assert!(compact["job"].get("request").is_none());
        assert!(compact.get("output").is_none());
        assert!(row.get("tool_failed").is_none());
    }
}

#[tokio::test]
async fn clipped_command_keeps_only_the_final_process_facts() {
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
    for reaped in [true, false] {
        let body = json!({"status":"failed","effect":"unknown","result":{
            "code":"timeout","business_success":false,
            "scripts":[{"exit_code":0,"reaped":true},{"timed_out":true,"reaped":reaped,"stderr":"x".repeat(100_000)}],
            "not_started":[{"ordinal":2}]
        }});
        append(
            &core,
            session,
            "tool.result",
            json!({"status":"failed","effect":"unknown",
            "message":{"role":"tool","tool_call_id":"test","content":body.to_string()}}),
        );
    }
    let page = core
        .business("session.transcript", json!({"session_id":session}))
        .await
        .unwrap();
    let rows = page["messages"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for (row, reaped) in rows.iter().zip([true, false]) {
        assert_eq!(row["body_truncated"], true);
        let receipt = &row["command_receipt"];
        assert_eq!(receipt["code"], "timeout");
        assert_eq!(receipt["has_not_started"], true);
        assert_eq!(receipt["scripts"].as_array().unwrap().len(), 1);
        assert_eq!(receipt["scripts"][0]["timed_out"], true);
        assert_eq!(receipt["scripts"][0]["reaped"], reaped);
        assert!(!receipt.to_string().contains("stderr"));
        assert!(
            !row["message"]["content"]
                .as_str()
                .unwrap()
                .contains("command_receipt")
        );
    }
}

#[tokio::test]
async fn transcript_preserves_file_evidence_when_both_previews_are_clipped() {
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
    let replacement = "\"\",".repeat(20_000);
    let args = json!({"path":"./src/lib.rs","edits":[{"old":"old","new":replacement}]});
    append(
        &core,
        session,
        "model.response",
        json!({"purpose":"main","message":{"role":"assistant","tool_calls":[
            {"id":"c1","function":{"name":"file_edit","arguments":args.to_string()}}
        ]}}),
    );
    let hash = "a".repeat(64);
    let receipt = json!({"status":"completed","effect":"confirmed",
        "result":{"sha256":hash,"created":false,"preview":replacement}});
    append(
        &core,
        session,
        "tool.result",
        json!({"call_id":Uuid::new_v4(),"effect":"confirmed","status":"completed",
            "message":{"role":"tool","tool_call_id":"c1","content":receipt.to_string()}}),
    );
    let page = core
        .business("session.transcript", json!({"session_id":session}))
        .await
        .unwrap();
    let call = &page["messages"][0];
    assert_eq!(
        call["message"]["tool_calls"][0]["display_path"],
        "./src/lib.rs"
    );
    assert_eq!(call["windows_paths"] == true, cfg!(windows));
    let row = &page["messages"][1];
    assert_eq!(row["body_truncated"], true);
    assert_eq!(row["file_receipt"]["status"], "completed");
    assert_eq!(row["file_receipt"]["result"]["sha256"], hash);
    assert!(row["file_receipt"]["result"].get("preview").is_none());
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
            ..Default::default()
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
fn stable_session_event_pages_reuse_verified_append() {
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
            0,
            "stable pages should borrow the verified append cache"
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
    #[cfg(unix)]
    let attached_path = "/assembly-fixture/attached";
    #[cfg(windows)]
    let attached_path = r"C:\assembly-fixture\attached";
    #[cfg(unix)]
    let fixture_cwd = "/assembly-fixture";
    #[cfg(windows)]
    let fixture_cwd = r"C:\assembly-fixture";
    let root_plan = json!({"name":"root.file.write","risk":"manual",
        "arguments":{"path":"destination.txt","root_id":root_id,"content":"not-in-view"},
        "root":{"root_id":root_id,"root_path":attached_path,"grant":"not-in-view"}});
    let missing = json!({"name":"ssh.exec","risk":"manual",
        "arguments":{"connection_id":"warehouse","command":"printf 'do not execute'"}});
    // Each argument fits, but JSON escaping brings the aggregate over the cap.
    let oversized = json!({"name":"command.execute","risk":"manual","command_cwds":[fixture_cwd],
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
        json!({"root":{"id":root_id,"path":attached_path},"arguments":{"path":"destination.txt"}})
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
    #[cfg(unix)]
    let bound_workdir = "/bound/workdir";
    #[cfg(windows)]
    let bound_workdir = r"C:\bound\workdir";
    let plan = json!({"name":"command.execute","call_id":call,"risk":"ask","command_cwds":[bound_workdir],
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
    assert_eq!(detail["display"]["commands"][0]["cwd"], bound_workdir);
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

    // A one-event increment must still find its older snapshot or start.
    for id in [reply, res_ok] {
        let expected = row(id);
        let seq = expected["seq"].as_str().unwrap().parse::<u64>().unwrap();
        let incremental = core
            .business(
                "session.transcript",
                json!({"session_id": session, "after_seq": (seq - 1).to_string(), "limit": 1}),
            )
            .await
            .unwrap();
        assert_eq!(incremental["messages"], json!([expected]));
    }
}
