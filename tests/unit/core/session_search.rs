use super::*;

#[tokio::test]
async fn session_fork_is_an_independent_prefix_with_closed_tool_pairs() {
    use crate::journal::{AppendOutcome, EventDraft, SessionAction};
    use crate::permission::PermissionMode;
    let (temp, core, ids) = setup(1);
    let source = ids[0];
    let through = Uuid::new_v4();
    let tool = Uuid::new_v4();
    let result = Uuid::new_v4();
    let call = Uuid::new_v4();
    {
        let mut store = core.storage.lock().unwrap();
        store
            .apply_session_action(
                source,
                Uuid::new_v4(),
                SessionAction::SetPermissionMode {
                    mode: PermissionMode::ReadOnly,
                    expected_revision: 0,
                    confirm_dangerous: false,
                },
            )
            .unwrap();
        let asset = store
            .put_asset(br#"{"role":"assistant","content":"first reply"}"#)
            .unwrap();
        for (id, kind, payload) in [
            (
                Uuid::new_v4(),
                "user.message",
                json!({"message":{"role":"user","content":"first question"}}),
            ),
            (
                tool,
                "model.response",
                json!({"purpose":"main","message":{"role":"assistant","content":"","tool_calls":[{"id":"c","type":"function","function":{"name":"file_read","arguments":"{}"}}]},
                "call_slots":[{"index":0,"call_id":call,"primary_result_event_id":result,"name":"file.read","provider_tool_id":"c","provider_tool_name":"file_read","raw_arguments":"{}"}]}),
            ),
            (
                result,
                "tool.result",
                json!({"message":{"role":"tool","tool_call_id":"c","content":"data"},"call_id":call,"primary_result_event_id":result,"provider_tool_id":"c","status":"completed","effect":"none"}),
            ),
            (
                through,
                "model.response",
                json!({"purpose":"main","message_asset":asset,"usage":{"prompt_tokens":32}}),
            ),
            (
                Uuid::new_v4(),
                "user.message",
                json!({"message":{"role":"user","content":"later question"}}),
            ),
        ] {
            let write = store.append(EventDraft {
                event_id: id,
                session_id: source,
                kind: kind.into(),
                created_at: chrono::Utc::now().to_rfc3339(),
                payload,
            });
            assert!(matches!(write, AppendOutcome::Committed(_)), "{write:?}");
        }
    }
    let operation = Uuid::new_v4();
    let params = json!({"operation_id":operation,"session_id":source,"event_id":through});
    let fork = core.business("session.fork", params.clone()).await.unwrap();
    assert_eq!(
        core.business("session.fork", params.clone()).await.unwrap(),
        fork
    );
    let id: Uuid = serde_json::from_value(fork["id"].clone()).unwrap();
    assert_ne!(id, source);
    let mut other = params.clone();
    other["event_id"] = json!(tool);
    assert!(core.business("session.fork", other.clone()).await.is_err());
    other["operation_id"] = json!(Uuid::new_v4());
    assert!(core.business("session.fork", other).await.is_err());
    assert!(
        core.business_with_subject("session.fork", params, "observer")
            .await
            .is_err()
    );
    drop(core);
    let store = Storage::open(&temp.path().join("data"), &temp.path().join("workspace")).unwrap();
    assert_eq!(store.list_all_sessions().unwrap().len(), 2);
    assert_eq!(
        store.session_metadata(id).unwrap().permission_mode,
        PermissionMode::ReadOnly
    );
    assert_eq!(store.observed_journal(source).unwrap().len(), 7);
    let history = store.observed_journal(id).unwrap();
    assert_eq!(history.len(), 5);
    assert_eq!(history[1].payload["message"]["content"], "first question");
    assert_ne!(history[2].event_id, tool);
    let slot = &history[2].payload["call_slots"][0];
    assert_eq!(slot["primary_result_event_id"], json!(history[3].event_id));
    assert_eq!(slot["call_id"], history[3].payload["call_id"]);
    assert_ne!(slot["call_id"], json!(call));
    assert!(history[4].payload.get("usage").is_none());
    let answer =
        crate::projection::message_from_reader(&|a| store.read_asset(a), &history[4]).unwrap();
    assert_eq!(answer["content"], "first reply");
}

#[tokio::test]
async fn session_fork_without_anchor_uses_last_answer_and_keeps_it_on_retry() {
    use crate::journal::{AppendOutcome, EventDraft};
    let (_temp, core, ids) = setup(1);
    let source = ids[0];
    let params = json!({"operation_id":Uuid::new_v4(),"session_id":source});
    let error = core
        .business("session.fork", params.clone())
        .await
        .unwrap_err();
    assert_eq!(error.data.unwrap()["reason"], "no_completed_answer");
    assert_eq!(
        core.storage
            .lock()
            .unwrap()
            .list_all_sessions()
            .unwrap()
            .len(),
        1
    );
    let append = |kind: &str, payload: Value| {
        let event_id = Uuid::new_v4();
        let write = core.storage.lock().unwrap().append(EventDraft {
            event_id,
            session_id: source,
            kind: kind.into(),
            created_at: chrono::Utc::now().to_rfc3339(),
            payload,
        });
        assert!(matches!(write, AppendOutcome::Committed(_)), "{write:?}");
        event_id
    };
    let answer = |text: &str| {
        append(
            "model.response",
            json!({"purpose":"main","message":{"role":"assistant","content":text}}),
        )
    };
    answer("first");
    let anchor = answer("second");
    append(
        "user.message",
        json!({"message":{"role":"user","content":"later"}}),
    );
    append(
        "model.response",
        json!({"purpose":"main","message":{"role":"assistant","content":"checking","tool_calls":[{"id":"c","type":"function","function":{"name":"file_read","arguments":"{}"}}]},
        "call_slots":[{"index":0,"call_id":Uuid::new_v4(),"primary_result_event_id":Uuid::new_v4(),"name":"file.read","provider_tool_id":"c","provider_tool_name":"file_read","raw_arguments":"{}"}]}),
    );
    let fork = core.business("session.fork", params.clone()).await.unwrap();
    let id = serde_json::from_value(fork["id"].clone()).unwrap();
    let history = core.storage.lock().unwrap().observed_journal(id).unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history[0].payload["fork"]["event_id"], json!(anchor));
    assert_eq!(history[2].payload["message"]["content"], "second");
    assert_eq!(
        core.business("session.fork", params.clone()).await.unwrap(),
        fork
    );
    let mut explicit = params;
    explicit["event_id"] = json!(anchor);
    assert!(core.business("session.fork", explicit).await.is_err());
}

fn setup(count: usize) -> (tempfile::TempDir, Arc<Core>, Vec<Uuid>) {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
    for index in 0..count {
        let title = if index + 1 == count {
            format!("Needle 校验 100%_ {index}")
        } else {
            format!("history {index}")
        };
        store.create_session(Uuid::new_v4(), &title).unwrap();
    }
    let ids = store
        .list_all_sessions()
        .unwrap()
        .iter()
        .map(|s| s.id)
        .collect();
    (temp, Core::new(store, 1), ids)
}

#[tokio::test]
async fn session_pages_reach_beyond_legacy_limit_and_search_complete_titles() {
    let (_temp, core, ids) = setup(225);
    let legacy = core.business("session.list", json!({})).await.unwrap();
    assert_eq!(legacy["sessions"].as_array().unwrap().len(), 100);
    assert_eq!(legacy["truncated"], true);
    let mut cursor = Value::Null;
    let mut seen = Vec::new();
    for _ in 0..20 {
        let page = core
            .business("session.list.page", json!({"limit":17,"cursor":cursor}))
            .await
            .unwrap();
        let sessions = page["sessions"].as_array().unwrap();
        assert!(sessions.len() <= 17);
        assert_eq!(page["metadata"].as_object().unwrap().len(), sessions.len());
        seen.extend(
            sessions
                .iter()
                .map(|s| Uuid::parse_str(s["id"].as_str().unwrap()).unwrap()),
        );
        cursor = page["next_cursor"].clone();
        assert_eq!(page["has_more"], !cursor.is_null());
        if cursor.is_null() {
            break;
        }
    }
    assert!(cursor.is_null());
    assert_eq!(seen, ids);
    for query in [
        "needle".to_string(),
        "校验 100%_".to_string(),
        ids.last().unwrap().to_string().to_uppercase(),
    ] {
        let page = core
            .business("session.list.page", json!({"query":query}))
            .await
            .unwrap();
        assert_eq!(page["sessions"].as_array().unwrap().len(), 1);
        assert!(
            page["sessions"][0]["title"]
                .as_str()
                .unwrap()
                .starts_with("Needle")
        );
        assert_eq!(page["has_more"], false);
    }
    assert!(
        core.business("session.list.page", json!({"query":"not present"}))
            .await
            .unwrap()["sessions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn session_page_shares_metadata_validation_without_exposing_prompt_text() {
    use crate::journal::{ModelSelection, SessionAction};

    let (_temp, core, ids) = setup(1);
    let id = ids[0];
    let selection = ModelSelection {
        provider_id: "test-provider".into(),
        model_id: "test-model".into(),
    };
    {
        let mut store = core.storage.lock().unwrap();
        store
            .apply_session_action(
                id,
                Uuid::new_v4(),
                SessionAction::SelectModel {
                    selection: selection.clone(),
                },
            )
            .unwrap();
        store
            .apply_session_action(
                id,
                Uuid::new_v4(),
                SessionAction::SetPrompt {
                    prompt: Some("synthetic private prompt".into()),
                    mode: crate::prompts::PromptMode::Append,
                },
            )
            .unwrap();
    }
    let page = core.business("session.list.page", json!({})).await.unwrap();
    assert_eq!(
        page["metadata"][id.to_string()],
        json!({"session_id":id,"lifecycle":"active","selection":selection,"revision":2,
            "has_prompt_override":true,"archived_at":null})
    );
    assert!(!page.to_string().contains("synthetic private prompt"));
    core.storage.lock().unwrap().deny_schema_version_pragma();
    assert!(core.business("session.list.page", json!({})).await.is_err());
}

#[tokio::test]
async fn session_pages_bind_cursor_query_workspace_and_recheck_lifecycle() {
    let (temp, core, ids) = setup(4);
    let page = core
        .business("session.list.page", json!({"limit":1}))
        .await
        .unwrap();
    let cursor = page["next_cursor"].clone();
    assert!(cursor.is_string());
    for params in [
        json!({"query":"changed","cursor":cursor}),
        json!({"lifecycle":"all","cursor":cursor}),
        json!({"cursor":"not a cursor"}),
        json!({"limit":0}),
        json!({"limit":1001}),
        json!({"query":"x".repeat(257)}),
        json!({"query":"line\nbreak"}),
        json!({"workspace_id":Uuid::new_v4()}),
    ] {
        assert_eq!(
            core.business("session.list.page", params)
                .await
                .unwrap_err()
                .code,
            -32602
        );
    }
    {
        let mut store = core.storage.lock().unwrap();
        store
            .apply_session_action(
                ids[1],
                Uuid::new_v4(),
                crate::journal::SessionAction::Archive,
            )
            .unwrap();
        store
            .apply_session_action(
                ids[2],
                Uuid::new_v4(),
                crate::journal::SessionAction::Delete,
            )
            .unwrap();
    }
    let rest = core
        .business("session.list.page", json!({"cursor":cursor}))
        .await
        .unwrap();
    assert_eq!(rest["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(rest["sessions"][0]["id"], ids[3].to_string());
    for (lifecycle, id) in [("archived", ids[1]), ("deleted", ids[2])] {
        let page = core
            .business("session.list.page", json!({"lifecycle":lifecycle}))
            .await
            .unwrap();
        assert_eq!(page["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(page["sessions"][0]["id"], id.to_string());
    }
    drop(core);
    let reopened = Core::new(
        Storage::open(&temp.path().join("data"), &temp.path().join("workspace")).unwrap(),
        1,
    );
    let rest = reopened
        .business("session.list.page", json!({"cursor":cursor}))
        .await
        .unwrap();
    assert_eq!(rest["sessions"][0]["id"], ids[3].to_string());
    drop(reopened);
    let other = temp.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let foreign = Core::new(Storage::open(&temp.path().join("data"), &other).unwrap(), 1);
    assert_eq!(
        foreign
            .business("session.list.page", json!({"cursor":cursor}))
            .await
            .unwrap_err()
            .code,
        -32602
    );
    assert!(
        foreign
            .business("session.list.page", json!({}))
            .await
            .unwrap()["sessions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

/// The archived-at fact a retention window is measured from must be derived
/// from the frozen archive action: stable across reopen, cleared by restore,
/// and absent for every non-archived lifecycle.
#[tokio::test]
async fn archived_at_is_derived_from_the_frozen_archive_action() {
    let (temp, core, ids) = setup(3);
    let archive_operation = Uuid::new_v4();
    {
        let mut store = core.storage.lock().unwrap();
        store
            .apply_session_action(
                ids[0],
                archive_operation,
                crate::journal::SessionAction::Archive,
            )
            .unwrap();
        store
            .apply_session_action(
                ids[2],
                Uuid::new_v4(),
                crate::journal::SessionAction::Delete,
            )
            .unwrap();
    }
    // The frozen business-audit record is the authority the derivation reads.
    let frozen: String = {
        let store = core.storage.lock().unwrap();
        let record = store
            .session_action_status(archive_operation)
            .unwrap()
            .unwrap();
        assert_eq!(record.session_id, ids[0]);
        assert_eq!(record.action, crate::journal::SessionAction::Archive);
        record.created_at
    };
    assert!(chrono::DateTime::parse_from_rfc3339(&frozen).is_ok());
    {
        let store = core.storage.lock().unwrap();
        assert_eq!(
            store.session_archived_at(ids[0]).unwrap(),
            Some(frozen.clone())
        );
        assert_eq!(store.session_archived_at(ids[1]).unwrap(), None);
        assert_eq!(store.session_archived_at(ids[2]).unwrap(), None);
    }
    let archived = core
        .business("session.list.page", json!({"lifecycle":"archived"}))
        .await
        .unwrap();
    assert_eq!(archived["sessions"][0]["id"], ids[0].to_string());
    let entry = &archived["metadata"][ids[0].to_string()];
    assert_eq!(entry["lifecycle"], "archived");
    assert_eq!(entry["archived_at"], json!(frozen));
    let legacy = core
        .business("session.list", json!({"lifecycle":"archived"}))
        .await
        .unwrap();
    let detail = core
        .business("session.metadata", json!({"session_id":ids[0]}))
        .await
        .unwrap();
    assert_eq!(legacy["metadata"][ids[0].to_string()], *entry);
    assert_eq!(detail["archived_at"], entry["archived_at"]);
    assert_eq!(detail["retention"], entry["retention"]);

    let active = core
        .business("session.list.page", json!({"lifecycle":"active"}))
        .await
        .unwrap();
    assert_eq!(active["metadata"].as_object().unwrap().len(), 1);
    assert!(active["metadata"][ids[1].to_string()]["archived_at"].is_null());
    let deleted = core
        .business("session.list.page", json!({"lifecycle":"deleted"}))
        .await
        .unwrap();
    assert!(deleted["metadata"][ids[2].to_string()]["archived_at"].is_null());
    // The fact lives in the audit chain, so a reopened Store derives the same
    // value without any new persisted column or in-memory copy.
    drop(core);
    let reopened = Core::new(
        Storage::open(&temp.path().join("data"), &temp.path().join("workspace")).unwrap(),
        1,
    );
    let page = reopened
        .business("session.list.page", json!({"lifecycle":"archived"}))
        .await
        .unwrap();
    assert_eq!(
        page["metadata"][ids[0].to_string()]["archived_at"],
        json!(frozen)
    );
    {
        let mut store = reopened.storage.lock().unwrap();
        store
            .apply_session_action(
                ids[0],
                Uuid::new_v4(),
                crate::journal::SessionAction::Restore,
            )
            .unwrap();
        assert_eq!(store.session_archived_at(ids[0]).unwrap(), None);
    }
    let restored = reopened
        .business("session.list.page", json!({"lifecycle":"active"}))
        .await
        .unwrap();
    assert!(restored["metadata"][ids[0].to_string()]["archived_at"].is_null());
    // Archiving again records a new frozen action, so the window restarts.
    {
        let mut store = reopened.storage.lock().unwrap();
        store
            .apply_session_action(
                ids[0],
                Uuid::new_v4(),
                crate::journal::SessionAction::Archive,
            )
            .unwrap();
        let again = store.session_archived_at(ids[0]).unwrap().unwrap();
        assert!(chrono::DateTime::parse_from_rfc3339(&again).is_ok());
        assert!(again >= frozen);
    }
}
