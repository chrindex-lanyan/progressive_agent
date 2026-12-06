use super::*;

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
            "has_prompt_override":true,"archived_at":null,"retention":null})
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

/// The archived list row carries the server-computed retention window; other
/// lifecycles never do.
#[tokio::test]
async fn session_pages_expose_archive_retention_only_for_archived_rows() {
    let (_temp, core, ids) = setup(2);
    {
        let mut store = core.storage.lock().unwrap();
        store
            .apply_session_action(
                ids[0],
                Uuid::new_v4(),
                crate::journal::SessionAction::Archive,
            )
            .unwrap();
        store
            .apply_session_action(
                ids[1],
                Uuid::new_v4(),
                crate::journal::SessionAction::Delete,
            )
            .unwrap();
    }
    let archived = core
        .business("session.list.page", json!({"lifecycle":"archived"}))
        .await
        .unwrap();
    let retention = &archived["metadata"][ids[0].to_string()]["retention"];
    assert_eq!(retention["window_days"], 90);
    assert_eq!(retention["state"], "within_window");
    assert_eq!(retention["remaining_days"], 90);
    assert!(
        retention["expires_at"]
            .as_str()
            .unwrap()
            .parse::<chrono::DateTime<chrono::Utc>>()
            .is_ok()
    );
    for lifecycle in ["active", "deleted"] {
        let page = core
            .business("session.list.page", json!({"lifecycle":lifecycle}))
            .await
            .unwrap();
        for (id, row) in page["metadata"].as_object().unwrap() {
            assert!(
                row["retention"].is_null(),
                "{lifecycle} row {id} must not carry retention: {row}"
            );
        }
    }
    // The recycle bin still lists the deleted session, whose archive time is gone.
    let deleted = core
        .business("session.list.page", json!({"lifecycle":"deleted"}))
        .await
        .unwrap();
    assert_eq!(deleted["sessions"][0]["id"], ids[1].to_string());
    assert!(deleted["metadata"][ids[1].to_string()]["archived_at"].is_null());
}
