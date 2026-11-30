use super::*;
#[path = "kb_model_global_write.rs"]
mod write_tests;
use crate::history_access::{
    GlobalKbSource, HistoryAccess, HistoryQuery, ReadContext, SourcePermission,
};

fn read_request(consumer: Uuid, method: &str, arguments: Value) -> model_global::ReadRequest {
    model_global::ReadRequest {
        consumer,
        run: Uuid::new_v4(),
        step: Uuid::new_v4(),
        call: Uuid::new_v4(),
        method: method.into(),
        arguments,
    }
}

fn identity(f: &Fixture, name: &str) -> (Uuid, Uuid, GlobalKbSource) {
    let mut store = f.storage.lock().unwrap();
    let session = store.create_session(Uuid::new_v4(), name).unwrap();
    (
        session.id,
        session.workspace_id,
        GlobalKbSource {
            global_scope_id: store.kb_scope_id(KbScope::Global).unwrap(),
        },
    )
}

#[test]
fn global_kb_model_reads_do_not_require_grant_and_keep_bounded_scope() {
    let f = fixture();
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let category = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"global category"}),
    )["category"]["id"]
        .clone();
    let tag =
        f.ok("kb.tag.create", json!({"scope":"global","name":"release"}))["tag"]["id"].clone();
    let (local_tag, _) = f.tag("private release");
    let local_category = f.category("private workspace", None).0;
    let local = f
        .item(local_category, "local-only secret", "local body", "active")
        .0;
    let mut active = Value::Null;
    let mut draft = Value::Null;
    for status in ["active", "draft"] {
        let item = f.ok("kb.item.create", json!({"scope":"global","category_id":category,
            "title":format!("global {status}"),"body":"界".repeat(30000),"process":"source","structure":"parts","relation_summary":"context","status":status,"tags":[tag]}));
        if status == "active" {
            active = item["item"]["id"].clone();
        } else {
            draft = item["item"]["id"].clone();
        }
    }
    let (session, workspace, source) = identity(&f, "model reader");
    let access = HistoryAccess::default();
    let call = |method, args| {
        f.service
            .model_global_read(read_request(session, method, args), &access, &|| Ok(()))
    };
    let (search, audit) = call("kb.global.search", json!({})).unwrap();
    assert_eq!(search["total"], 1);
    assert_eq!(search["hits"][0]["id"], active);
    assert_eq!(
        call("kb.global.search", json!({"tag_ids":[tag]}))
            .unwrap()
            .0["total"],
        1
    );
    assert_eq!(
        call("kb.global.search", json!({"tag_ids":[local_tag]}))
            .unwrap()
            .0["total"],
        0
    );
    assert_eq!(
        search["hits"][0]["three_elements"]["process"],
        json!({"text":"source","bytes":6,"truncated":false})
    );
    assert_eq!(search["hits"][0]["relations"]["total"], 0);
    assert_eq!(search["hits"][0]["revision"], 1);
    assert_eq!(audit.payload["version"], 5);
    assert_eq!(audit.payload["grant_ids"], json!([source.global_scope_id]));
    assert_eq!(
        audit.payload["result_sha256"],
        format!("{:x}", Sha256::digest(serde_json::to_vec(&search).unwrap()))
    );
    let (item, _) = call("kb.global.item.get", json!({"id":active})).unwrap();
    assert_eq!(item["item"]["id"], active);
    assert_eq!(item["truncated"], true);
    assert!(serde_json::to_vec(&item).unwrap().len() <= 32768);
    assert!(item["item"].get("revisions").is_none());
    for id in [json!(local), draft] {
        assert!(call("kb.global.item.get", json!({"id":id})).is_err());
    }
    for args in [
        json!({"scope":"workspace"}),
        json!({"subject":"client"}),
        json!({"limit":11}),
        json!({"offset":1000001}),
    ] {
        assert!(call("kb.global.search", args).is_err());
    }
    for n in 0..21 {
        f.ok(
            "kb.category.create",
            json!({"scope":"global","name":format!("Unused {n}")}),
        );
    }
    let (first, _) = call("kb.global.category.list", json!({})).unwrap();
    assert_eq!(first["scope"], "global");
    assert_eq!(first["categories"].as_array().unwrap().len(), 20);
    let (second, _) = call(
        "kb.global.category.list",
        json!({"after":first["next_after"]}),
    )
    .unwrap();
    assert_eq!(second["categories"].as_array().unwrap().len(), 2);
    assert!(call("kb.global.category.list", json!({"limit":21})).is_err());
    f.storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Global, true)
        .unwrap();
    call("kb.global.item.get", json!({"id":active})).unwrap();
    access.check_consumer(workspace, session).unwrap();
    // The original user/client grant still works independently.
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":active}))["item"]["id"],
        active
    );
    assert_eq!(
        f.storage
            .lock()
            .unwrap()
            .history_dependencies(session)
            .unwrap(),
        [SourcePermission::GlobalKb(source)].into()
    );
}

#[test]
fn global_kb_model_provenance_follows_imported_history_and_survives_restart() {
    let f = fixture();
    let (source_session, workspace, source) = identity(&f, "global reader");
    let (consumer, _, _) = identity(&f, "history reader");
    let access = HistoryAccess::default();
    let client = Uuid::new_v4();
    f.service
        .model_global_read(
            read_request(source_session, "kb.global.search", json!({})),
            &access,
            &|| Ok(()),
        )
        .unwrap();
    {
        let mut store = f.storage.lock().unwrap();
        assert!(matches!(
            store.append(crate::journal::EventDraft {
                event_id: Uuid::new_v4(),
                session_id: source_session,
                kind: "model.response".into(),
                created_at: now(),
                payload: json!({"message":{"role":"assistant","content":"global-derived answer"}}),
            }),
            crate::journal::AppendOutcome::Committed(_)
        ));
        access
            .load_dependencies(
                workspace,
                consumer,
                store.history_dependencies(consumer).unwrap(),
            )
            .unwrap();
    }
    let request = || {
        ReadContext { consumer, run: Uuid::new_v4(), step: Uuid::new_v4(), call: Uuid::new_v4(),
        query: HistoryQuery::Search(serde_json::from_value(json!({"session_id":source_session,"query":"global-derived","limit":5,"snippet_bytes":256})).unwrap()) }
    };
    assert!(
        f.storage
            .lock()
            .unwrap()
            .read_session_history(request(), &access, &|| Ok(()))
            .is_err()
    );
    let grant = access
        .grant(
            client,
            workspace,
            consumer,
            source_session,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let (result, audit) = f
        .storage
        .lock()
        .unwrap()
        .read_session_history(request(), &access, &|| Ok(()))
        .unwrap();
    assert!(result.to_string().contains("global-derived"));
    assert_eq!(audit.payload["version"], 5);
    let required = BTreeSet::from([
        SourcePermission::history(source_session),
        SourcePermission::GlobalKb(source),
    ]);
    assert_eq!(
        f.storage
            .lock()
            .unwrap()
            .history_dependencies(consumer)
            .unwrap(),
        required
    );
    access.revoke(client, grant.grant_id).unwrap();
    assert!(access.check_consumer(workspace, consumer).is_err());
    let Fixture {
        _root: root,
        service,
        storage,
        workspace: path,
        ..
    } = f;
    drop(service);
    drop(storage);
    let store = Storage::open(&root.path().join("data"), &path).unwrap();
    assert_eq!(store.history_dependencies(consumer).unwrap(), required);
    let recovered = HistoryAccess::default();
    recovered
        .load_dependencies(workspace, consumer, required)
        .unwrap();
    assert!(recovered.check_consumer(workspace, consumer).is_err());
}

#[test]
fn global_kb_model_does_not_release_read_result_when_audit_write_fails() {
    let f = fixture();
    let (session, workspace, source) = identity(&f, "audit failure");
    let access = HistoryAccess::default();
    access
        .grant_model_global_kb(
            Uuid::new_v4(),
            workspace,
            session,
            source.clone(),
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    access
        .load_dependencies(workspace, session, BTreeSet::new())
        .unwrap();
    let data = f._root.path().join("data");
    let sessions = data.join("sessions");
    let parked = data.join("parked-sessions");
    fs::rename(&sessions, &parked).unwrap();
    fs::write(&sessions, b"injected audit failure").unwrap();
    let error = f
        .service
        .model_global_read(
            read_request(session, "kb.global.search", json!({})),
            &access,
            &|| Ok(()),
        )
        .unwrap_err();
    assert_eq!(error.code, crate::wire::STORAGE_ERROR);
    assert!(access.has_dependencies(session));
    let Fixture {
        _root: root,
        service,
        storage,
        workspace: path,
        ..
    } = f;
    drop(service);
    drop(storage);
    fs::remove_file(&sessions).unwrap();
    fs::rename(&parked, &sessions).unwrap();
    let store = Storage::open(&data, &path).unwrap();
    assert!(!store.is_poisoned());
    let required = store.history_dependencies(session).unwrap();
    // This filesystem failure rejects the append before preparation. No
    // result was returned, so reopening must not invent a consumed-data audit.
    assert!(required.is_empty());
    let recovered = HistoryAccess::default();
    recovered
        .load_dependencies(workspace, session, required)
        .unwrap();
    assert!(recovered.model_global_kb_available(session));
    recovered
        .with_model_global_kb_read(workspace, session, source, |_| Ok(()))
        .unwrap();
    drop(store);
    drop(root);
}

#[test]
fn global_kb_model_provenance_rejects_wrong_scope_method_version_and_size() {
    for edit in 0..7 {
        let f = fixture();
        let (session, workspace, source) = identity(&f, "invalid audit");
        let mut audit = json!({"action":crate::history_access::AUDIT_ACTION,"version":5,
            "workspace_id":workspace,"consumer_session_id":session,"source_session_ids":[],
            "source_permissions":[{"global_scope_id":source.global_scope_id}],"cross_read_authorizations":[],
            "grant_ids":[Uuid::new_v4()],"run_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),"call_id":Uuid::new_v4(),
            "method":"kb.global.search","result_bytes":1,"result_sha256":"a".repeat(64)});
        match edit {
            0 => audit["version"] = json!(3),
            1 => audit["source_permissions"][0]["global_scope_id"] = json!(Uuid::new_v4()),
            2 => audit["method"] = json!("root.file.read"),
            3 => audit["method"] = json!("kb.global.item.delete"),
            4 => audit["result_bytes"] = json!(32769),
            5 => audit["source_session_ids"] = json!([Uuid::new_v4()]),
            _ => audit["source_permissions"][0]["session_id"] = json!(session),
        }
        let mut store = f.storage.lock().unwrap();
        assert!(matches!(
            store.append(crate::journal::EventDraft {
                event_id: Uuid::new_v4(),
                session_id: session,
                kind: "audit.note".into(),
                created_at: now(),
                payload: audit
            }),
            crate::journal::AppendOutcome::Committed(_)
        ));
        assert!(store.history_dependencies(session).is_err());
    }
}
