use super::*;
#[path = "kb_model_global_collections.rs"]
mod collection_tests;

fn write_request(
    consumer: Uuid,
    call: Uuid,
    method: &str,
    arguments: Value,
) -> model_global::WriteRequest {
    model_global::WriteRequest {
        consumer,
        run: Uuid::new_v4(),
        step: Uuid::new_v4(),
        call,
        method: method.into(),
        arguments,
    }
}

fn new_args(category: Value) -> Value {
    json!({"category_id":category,"reason":"explicit new finding","candidate":{
        "title":"Global pending finding","body":"new global candidate","process":"observed","structure":"parts","relation_summary":"context","confidence":0.7}})
}

fn grants(
    access: &HistoryAccess,
    session: Uuid,
    workspace: Uuid,
    source: GlobalKbSource,
) -> (Uuid, Uuid, Uuid) {
    let client = Uuid::new_v4();
    let read = access
        .grant_model_global_kb(
            client,
            workspace,
            session,
            source.clone(),
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let write = access
        .grant_model_global_kb_write(
            client,
            workspace,
            session,
            source,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    (client, read.grant_id, write.grant_id)
}

#[test]
fn global_kb_write_proposals_stay_pending_replay_exactly_and_need_human_review() {
    let f = fixture();
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let category = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"global pending"}),
    )["category"]["id"]
        .clone();
    let active=f.ok("kb.item.create",json!({"scope":"global","category_id":category,"title":"existing global","body":"old body","process":"p","structure":"s","relation_summary":"r","status":"active"}))["item"].clone();
    let (session, workspace, source) = identity(&f, "global writer");
    let access = HistoryAccess::default();
    let (client, _, write) = grants(&access, session, workspace, source.clone());
    let operation = Uuid::new_v4();
    let args = new_args(category.clone());
    let create = || {
        f.service.model_global_write(
            write_request(
                session,
                operation,
                "kb.global.proposal.create_new",
                args.clone(),
            ),
            &access,
            &|| Ok(()),
        )
    };
    let (new, audit) = create().unwrap();
    assert_eq!(new["status"], "pending_review");
    assert_eq!(new["applied"], false);
    assert_eq!(new["base"], Value::Null);
    assert_eq!(audit.payload["version"], 6);
    assert_eq!(audit.payload["write_grant_id"], json!(write));
    assert_eq!(audit.payload["grant_ids"], json!([source.global_scope_id]));
    assert_eq!(create().unwrap().0, new);
    assert_eq!(f.ok("kb.item.list", json!({"scope":"global"}))["total"], 1);
    let edit = json!({"target_item_id":active["id"],"base_revision":active["revision"],"candidate":{"body":"updated candidate"},"reason":"correct earlier observation"});
    let update = f
        .service
        .model_global_write(
            write_request(session, Uuid::new_v4(), "kb.global.proposal.create", edit),
            &access,
            &|| Ok(()),
        )
        .unwrap()
        .0;
    assert_eq!(update["applied"], false);
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":active["id"]}))["item"],
        active
    );
    assert_eq!(
        f.ok(
            "kb.proposal.list",
            json!({"scope":"global","status":"pending_review"})
        )["total"],
        2
    );
    let approved = f.ok(
        "kb.proposal.approve",
        json!({"scope":"global","proposal_id":new["proposal_id"],"expected_revision":1}),
    );
    assert_eq!(approved["item"]["body"], args["candidate"]["body"]);
    assert_eq!(approved["item"]["revision"], 1);
    assert_eq!(create().unwrap().0, new);
    f.ok("kb.proposal.reject",json!({"scope":"global","proposal_id":update["proposal_id"],"expected_revision":1,"reason":"retain current body"}));
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":active["id"]}))["item"],
        active
    );
    access.revoke_model_global_kb(client, write).unwrap();
    assert!(create().is_err());
    access.check_consumer(workspace, session).unwrap();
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
fn global_kb_write_denies_client_authority_overrides_wrong_scope_and_cross_subject_replay() {
    let f = fixture();
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let category = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"global validation"}),
    )["category"]["id"]
        .clone();
    let local = f.category("workspace category", None).0;
    let (session, workspace, source) = identity(&f, "first writer");
    let (other, _, _) = identity(&f, "other writer");
    let access = HistoryAccess::default();
    let args = new_args(category);
    let operation = Uuid::new_v4();
    let call = |session, operation, arguments| {
        f.service.model_global_write(
            write_request(
                session,
                operation,
                "kb.global.proposal.create_new",
                arguments,
            ),
            &access,
            &|| Ok(()),
        )
    };
    assert!(call(session, operation, args.clone()).is_err());
    grants(&access, session, workspace, source.clone());
    grants(&access, other, workspace, source);
    for (key, value) in [
        ("scope", json!("global")),
        ("subject", json!("forged")),
        ("operation_id", json!(operation)),
        ("grant_id", json!(Uuid::new_v4())),
        ("category_id", json!(local)),
    ] {
        let mut bad = args.clone();
        bad[key] = value;
        assert!(call(session, Uuid::new_v4(), bad).is_err());
    }
    let first = call(session, operation, args.clone()).unwrap().0;
    assert!(call(other, operation, args.clone()).is_err());
    let mut changed = args;
    changed["candidate"]["body"] = json!("different operation contents");
    assert!(call(session, operation, changed).is_err());
    assert_eq!(
        f.ok("kb.proposal.list", json!({"scope":"global"}))["total"],
        1
    );
    assert_eq!(
        f.ok(
            "kb.proposal.get",
            json!({"scope":"global","proposal_id":first["proposal_id"]})
        )["proposal"]["created_by"],
        format!("model:session:{session}")
    );
}

#[test]
fn global_kb_write_audit_failure_is_uncertain_and_reopen_reuses_original_pending_operation() {
    let f = fixture();
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let category = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"global audit fault"}),
    )["category"]["id"]
        .clone();
    let (session, workspace, source) = identity(&f, "global uncertain writer");
    let access = HistoryAccess::default();
    grants(&access, session, workspace, source.clone());
    access
        .load_dependencies(workspace, session, BTreeSet::new())
        .unwrap();
    let data = f._root.path().join("data");
    let sessions = data.join("sessions");
    let parked = data.join("parked-sessions");
    fs::rename(&sessions, &parked).unwrap();
    fs::write(&sessions, b"audit failure after pending commit").unwrap();
    let operation = Uuid::new_v4();
    let args = new_args(category);
    let error = f
        .service
        .model_global_write(
            write_request(
                session,
                operation,
                "kb.global.proposal.create_new",
                args.clone(),
            ),
            &access,
            &|| Ok(()),
        )
        .unwrap_err();
    assert_eq!(error.code, wire::STORAGE_ERROR);
    assert!(access.has_dependencies(session));
    let pending = f.ok("kb.proposal.list", json!({"scope":"global"}));
    assert_eq!(pending["total"], 1);
    assert_eq!(f.ok("kb.item.list", json!({"scope":"global"}))["total"], 0);
    let Fixture {
        _root: root,
        storage,
        service,
        workspace: path,
        ..
    } = f;
    drop(service);
    drop(storage);
    fs::remove_file(&sessions).unwrap();
    fs::rename(&parked, &sessions).unwrap();
    let store = Arc::new(Mutex::new(Storage::open(&data, &path).unwrap()));
    assert!(
        store
            .lock()
            .unwrap()
            .history_dependencies(session)
            .unwrap()
            .is_empty()
    );
    let service = KbService::new(store.clone(), path, KbLimits::default(), vec![]).unwrap();
    let restored = HistoryAccess::default();
    assert!(
        service
            .model_global_write(
                write_request(
                    session,
                    operation,
                    "kb.global.proposal.create_new",
                    args.clone()
                ),
                &restored,
                &|| Ok(())
            )
            .is_err()
    );
    grants(&restored, session, workspace, source.clone());
    let (result, audit) = service
        .model_global_write(
            write_request(session, operation, "kb.global.proposal.create_new", args),
            &restored,
            &|| Ok(()),
        )
        .unwrap();
    assert_eq!(result["proposal_id"], pending["proposals"][0]["id"]);
    assert_eq!(audit.payload["version"], 6);
    assert_eq!(
        store.lock().unwrap().history_dependencies(session).unwrap(),
        [SourcePermission::GlobalKb(source)].into()
    );
    drop(service);
    drop(store);
    drop(root);
}

#[test]
fn global_kb_write_provenance_rejects_missing_or_misbound_write_authority() {
    for edit in 0..7 {
        let f = fixture();
        let (session, workspace, source) = identity(&f, "invalid write audit");
        let read = Uuid::new_v4();
        let mut audit = json!({"action":crate::history_access::AUDIT_ACTION,"version":6,"workspace_id":workspace,"consumer_session_id":session,
            "source_session_ids":[],"source_permissions":[{"global_scope_id":source.global_scope_id}],"cross_read_authorizations":[],
            "grant_ids":[read],"write_grant_id":Uuid::new_v4(),"run_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),"call_id":Uuid::new_v4(),
            "method":"kb.global.proposal.create_new","result_bytes":100,"result_sha256":"a".repeat(64)});
        match edit {
            0 => {
                audit.as_object_mut().unwrap().remove("write_grant_id");
            }
            1 => audit["write_grant_id"] = json!(Uuid::nil()),
            2 => audit["write_grant_id"] = json!(read),
            3 => audit["version"] = json!(5),
            4 => audit["method"] = json!("kb.global.search"),
            5 => audit["source_permissions"][0]["global_scope_id"] = json!(Uuid::new_v4()),
            _ => audit["result_bytes"] = json!(32769),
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
