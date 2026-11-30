use super::*;

#[test]
fn source_grant_and_global_authority_share_the_operation_lock_until_work_finishes() {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;
    let grants = Arc::new(KbGrants::default());
    let binding = SourceGrantBinding {
        consumer_workspace_id: Uuid::new_v4(),
        source_workspace_id: Uuid::new_v4(),
        source_scope_id: Uuid::new_v4(),
        source_workspace_revision: 1,
    };
    let source = grants
        .issue_source("owner", binding.clone(), Uuid::new_v4())
        .unwrap();
    grants.grant("owner", KbGrantScope::Write, "owner").unwrap();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let caller = grants.clone();
    let selected = binding.clone();
    let work = std::thread::spawn(move || {
        caller.with_merge_authorization("owner", Some(&selected), Some(KbGrantScope::Write), || {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(())
        })
    });
    entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let revoker = grants.clone();
    let (revoked_tx, revoked_rx) = mpsc::channel();
    let revoke = std::thread::spawn(move || {
        let result = revoker.revoke_source("owner", source.grant_id);
        revoked_tx.send(result).unwrap();
    });
    assert!(revoked_rx.recv_timeout(Duration::from_millis(50)).is_err());
    release_tx.send(()).unwrap();
    work.join().unwrap().unwrap();
    assert!(
        revoked_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap()
            .is_some()
    );
    revoke.join().unwrap();
    let mut called = false;
    let denied = grants
        .with_merge_authorization("owner", Some(&binding), Some(KbGrantScope::Write), || {
            called = true;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(denied.data.unwrap()["code"], "kb_source_grant_denied");
    assert!(!called);
}

fn events(snapshot: &Value) -> &[Value] {
    snapshot["history"]["events"].as_array().unwrap()
}

#[test]
fn grant_history_records_actual_changes_without_duplicate_or_failed_events() {
    let grants = KbGrants::default();
    let before = Utc::now();
    let grant = grants
        .grant(" client-a ", KbGrantScope::Read, " operator ")
        .unwrap();
    let first = grants.snapshot("client-a").unwrap();
    let created = &events(&first)[0];
    assert_eq!(created["action"], "granted");
    assert_eq!(created["actor"], "operator");
    assert_eq!(created["grant"]["subject"], "client-a");
    assert_eq!(created["grant"]["created_by"], "operator");
    assert_eq!(created["occurred_at"], grant.created_at);
    let at = chrono::DateTime::parse_from_rfc3339(&grant.created_at).unwrap();
    assert!(at.timestamp_micros() >= before.timestamp_micros() && at <= Utc::now());
    Uuid::parse_str(created["event_id"].as_str().unwrap()).unwrap();

    assert_eq!(
        grants
            .grant("client-a", KbGrantScope::Read, "different-actor")
            .unwrap(),
        grant
    );
    assert!(grants.revoke("client-b", grant.grant_id).is_err());
    assert!(grants.revoke("client-a", Uuid::new_v4()).is_err());
    assert_eq!(grants.snapshot("client-a").unwrap(), first);
    assert!(events(&grants.snapshot("client-b").unwrap()).is_empty());

    assert_eq!(grants.revoke("client-a", grant.grant_id).unwrap(), grant);
    let revoked = grants.snapshot("client-a").unwrap();
    assert_eq!(revoked["grants"], json!([]));
    assert_eq!(events(&revoked).len(), 2);
    assert_eq!(events(&revoked)[0]["action"], "revoked");
    assert_eq!(events(&revoked)[0]["actor"], "client-a");
    assert_eq!(events(&revoked)[0]["grant"], created["grant"]);
    assert_eq!(events(&revoked)[1], *created);
    assert_ne!(events(&revoked)[0]["event_id"], created["event_id"]);
    assert!(grants.revoke("client-a", grant.grant_id).is_err());
    assert_eq!(grants.snapshot("client-a").unwrap(), revoked);
    assert!(!grants.allows("client-a", KbGrantScope::Read));
    assert!(
        grants
            .with_authorization::<()>("client-a", KbGrantScope::Read, || panic!(
                "history restored authority"
            ))
            .is_err()
    );
}

#[test]
fn grant_history_eviction_does_not_evict_live_authority_or_other_clients() {
    let grants = KbGrants::default();
    let read = grants.grant("a", KbGrantScope::Read, "a").unwrap();
    grants.grant("b", KbGrantScope::Write, "b").unwrap();
    let other = grants.snapshot("b").unwrap();
    for _ in 0..70 {
        let write = grants.grant("a", KbGrantScope::Write, "a").unwrap();
        grants.revoke("a", write.grant_id).unwrap();
    }
    let snapshot = grants.snapshot("a").unwrap();
    assert_eq!(snapshot["history"]["version"], 1);
    assert_eq!(snapshot["history"]["retention"], "current_client_memory");
    assert_eq!(snapshot["history"]["limit"], 128);
    assert_eq!(snapshot["history"]["truncated"], true);
    assert_eq!(events(&snapshot).len(), 128);
    assert_eq!(events(&snapshot)[0]["action"], "revoked");
    assert!(
        events(&snapshot)
            .iter()
            .all(|event| event["grant"]["scope"] == "write")
    );
    assert_eq!(grants.list("a").unwrap(), vec![read]);
    assert!(grants.allows("a", KbGrantScope::Read));
    assert!(!grants.allows("a", KbGrantScope::Write));
    assert_eq!(grants.snapshot("b").unwrap(), other);
}

#[test]
fn client_and_core_cleanup_remove_history_as_well_as_active_grants() {
    let grants = KbGrants::default();
    for subject in ["a", "b"] {
        let grant = grants.grant(subject, KbGrantScope::Read, subject).unwrap();
        grants.revoke(subject, grant.grant_id).unwrap();
        grants.grant(subject, KbGrantScope::Write, subject).unwrap();
    }
    let other = grants.snapshot("b").unwrap();
    grants.clear_subject(" a ");
    assert!(grants.list("a").unwrap().is_empty());
    assert!(events(&grants.snapshot("a").unwrap()).is_empty());
    assert_eq!(grants.snapshot("b").unwrap(), other);
    grants.clear();
    assert!(grants.is_empty());
    for subject in ["a", "b"] {
        let snapshot = grants.snapshot(subject).unwrap();
        assert!(events(&snapshot).is_empty());
        assert_eq!(snapshot["history"]["truncated"], false);
    }
}

#[test]
fn grant_snapshot_never_combines_active_authority_with_a_different_history_instant() {
    let grants = Arc::new(KbGrants::default());
    let start = Arc::new(std::sync::Barrier::new(2));
    let writer = {
        let grants = grants.clone();
        let start = start.clone();
        std::thread::spawn(move || {
            start.wait();
            for _ in 0..30 {
                let grant = grants.grant("a", KbGrantScope::Read, "a").unwrap();
                std::thread::yield_now();
                grants.revoke("a", grant.grant_id).unwrap();
            }
        })
    };
    start.wait();
    for _ in 0..1000 {
        let snapshot = grants.snapshot("a").unwrap();
        if let Some(last) = events(&snapshot).first() {
            let active = snapshot["grants"].as_array().unwrap();
            if last["action"] == "granted" {
                assert_eq!(active, &vec![last["grant"].clone()]);
            } else {
                assert!(active.is_empty());
            }
        } else {
            assert_eq!(snapshot["grants"], json!([]));
        }
    }
    writer.join().unwrap();
    assert_eq!(events(&grants.snapshot("a").unwrap()).len(), 60);
}

#[test]
fn grant_list_rejects_caller_scope_and_history_is_not_restored_from_the_database() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let open = || {
        KbService::new(
            Arc::new(Mutex::new(Storage::open(&data, &workspace).unwrap())),
            &workspace,
            KbLimits::default(),
            vec![data.clone()],
        )
        .unwrap()
    };
    {
        let service = open();
        let granted = service
            .handle(
                "grant.grant",
                json!({"scopes":["read","read"]}),
                "authenticated-client",
            )
            .unwrap();
        assert_eq!(granted["grants"].as_array().unwrap().len(), 1);
        let list = service
            .handle("grant.list", json!({}), "authenticated-client")
            .unwrap();
        assert_eq!(events(&list).len(), 1);
        assert_eq!(
            events(&list)[0]["grant"]["created_by"],
            "authenticated-client"
        );
        for params in [
            Value::Null,
            json!([]),
            json!([{}]),
            json!({"subject":"other"}),
            json!({"scope":"global"}),
            json!({"target":"global"}),
            json!({"history":list["history"]}),
        ] {
            let error = service
                .handle("grant.list", params, "authenticated-client")
                .unwrap_err();
            assert_eq!(error.code, -32602);
            assert_eq!(error.data.unwrap()["code"], "kb_invalid_params");
        }
        assert!(events(&service.handle("grant.list", json!({}), "other").unwrap()).is_empty());
        assert_eq!(
            service
                .handle("grant.list", json!({}), "authenticated-client")
                .unwrap(),
            list
        );
    }
    let reopened = open();
    let list = reopened
        .handle("grant.list", json!({}), "authenticated-client")
        .unwrap();
    assert_eq!(list["grants"], json!([]));
    assert!(events(&list).is_empty());
    assert!(
        reopened
            .handle(
                "kb.observe.summary",
                json!({"scope":"global"}),
                "authenticated-client"
            )
            .is_err()
    );
}

#[test]
fn merge_preview_read_authority_is_held_until_the_target_read_finishes() {
    use crate::storage::Storage;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    for path in [&data, &workspace] {
        std::fs::create_dir(path).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let storage = Arc::new(Mutex::new(Storage::open(&data, &workspace).unwrap()));
    let service = Arc::new(
        KbService::new(storage.clone(), &workspace, KbLimits::default(), vec![data]).unwrap(),
    );
    let grant = service
        .grants()
        .grant("preview", KbGrantScope::Read, "preview")
        .unwrap();
    let locked_store = storage.lock().unwrap();
    let caller = service.clone();
    let preview = std::thread::spawn(move || {
        caller.handle("kb.merge.preview", json!({"update":{}}), "preview")
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    let held = loop {
        if service.grants().state.try_lock().is_err() {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::yield_now();
    };
    let revoker = service.clone();
    let (send, receive) = mpsc::channel();
    let revoke = std::thread::spawn(move || {
        let result = revoker.grants().revoke("preview", grant.grant_id);
        send.send(result).unwrap();
    });
    let blocked = receive.recv_timeout(Duration::from_millis(50)).is_err();
    drop(locked_store);
    let result = preview.join().unwrap();
    let revoked = receive.recv_timeout(Duration::from_secs(3));
    revoke.join().unwrap();
    assert!(
        held && blocked,
        "update preview must keep Grant -> Store ordering until its read returns"
    );
    assert!(result.is_ok());
    assert!(revoked.unwrap().is_ok());
    assert!(
        service
            .handle("kb.merge.preview", json!({"update":{}}), "preview")
            .is_err()
    );
    assert!(
        service
            .handle("kb.merge.preview", json!({}), "preview")
            .is_ok(),
        "source-only preview remains available without a global Grant"
    );
}
