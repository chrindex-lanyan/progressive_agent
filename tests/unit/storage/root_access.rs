use super::*;
use crate::history_access::{
    AUDIT_ACTION, AccessAudit, HistoryAccess, HistoryQuery, ReadContext, SourcePermission,
};
use std::collections::BTreeSet;
use std::sync::Arc;

#[test]
fn workspace_roots_imported_history_requires_its_own_root_grant_and_rehydrates_fail_closed() {
    let (temp, data, primary) = setup();
    let attached = temp.path().join("attached");
    std::fs::create_dir(&attached).unwrap();
    let mut store = Storage::open(&data, &primary).unwrap();
    let source = store.create_session(Uuid::new_v4(), "source").unwrap().id;
    let consumer = store.create_session(Uuid::new_v4(), "consumer").unwrap().id;
    let workspace = store.get_session(source).unwrap().workspace_id;
    let (sender, _) = tokio::sync::broadcast::channel(32);
    let access = HistoryAccess::new(sender);
    access.install_roots(Arc::new(
        crate::tools::ToolHost::new(&primary, Default::default()).unwrap(),
    ));
    let prepared = access
        .roots()
        .unwrap()
        .prepare(workspace, attached.to_str().unwrap())
        .unwrap();
    let root = prepared.source().clone();
    let audit = AccessAudit {
        write_grant_id: None,
        action: AUDIT_ACTION.into(),
        version: 3,
        workspace_id: workspace,
        consumer_session_id: source,
        source_session_ids: vec![],
        source_permissions: Some(vec![SourcePermission::Root(root.clone())]),
        cross_read_authorizations: None,
        grant_ids: vec![Uuid::new_v4()],
        run_id: Uuid::new_v4(),
        step_id: Uuid::new_v4(),
        call_id: Uuid::new_v4(),
        method: "root.file.read".into(),
        result_bytes: 12,
        result_sha256: "a".repeat(64),
    };
    committed(
        &mut store,
        draft(source, "audit.note", serde_json::to_value(&audit).unwrap()),
    );
    committed(
        &mut store,
        draft(
            source,
            "model.response",
            json!({"message":{"role":"assistant","content":"root-secret derived answer"}}),
        ),
    );
    access
        .load_dependencies(
            workspace,
            consumer,
            store.history_dependencies(consumer).unwrap(),
        )
        .unwrap();
    access
        .grant(
            Uuid::new_v4(),
            workspace,
            consumer,
            source,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let request = || ReadContext {
        consumer,
        run: Uuid::new_v4(),
        step: Uuid::new_v4(),
        call: Uuid::new_v4(),
        query: HistoryQuery::Search(
            serde_json::from_value(
                json!({"session_id":source,"query":"root-secret","limit":5,"snippet_bytes":256}),
            )
            .unwrap(),
        ),
    };
    assert!(
        store
            .read_session_history(request(), &access, &|| Ok(()))
            .is_err()
    );
    let grant = access
        .grant_root(
            Uuid::new_v4(),
            workspace,
            consumer,
            prepared,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let (result, event) = store
        .read_session_history(request(), &access, &|| Ok(()))
        .unwrap();
    assert!(result.to_string().contains("root-secret"));
    assert_eq!(event.payload["version"], 3);
    let required = store.history_dependencies(consumer).unwrap();
    assert_eq!(
        required,
        [
            SourcePermission::history(source),
            SourcePermission::Root(root)
        ]
        .into()
    );
    access
        .revoke_root(grant.created_by, grant.grant_id)
        .unwrap();
    assert!(access.check_consumer(workspace, consumer).is_err());
    drop(store);
    let store = Storage::open(&data, &primary).unwrap();
    assert_eq!(store.history_dependencies(consumer).unwrap(), required);
    let restarted = HistoryAccess::default();
    restarted
        .load_dependencies(workspace, consumer, required)
        .unwrap();
    assert!(restarted.check_consumer(workspace, consumer).is_err());
}

#[test]
fn workspace_roots_provenance_rejects_forged_id_path_version_scope_and_oversized_body() {
    for edit in 0..8 {
        let (temp, data, primary) = setup();
        let attached = temp.path().join("attached");
        std::fs::create_dir(&attached).unwrap();
        let mut store = Storage::open(&data, &primary).unwrap();
        let consumer = store.create_session(Uuid::new_v4(), "consumer").unwrap().id;
        let workspace = store.get_session(consumer).unwrap().workspace_id;
        let (sender, _) = tokio::sync::broadcast::channel(1);
        let access = HistoryAccess::new(sender);
        access.install_roots(Arc::new(
            crate::tools::ToolHost::new(&primary, Default::default()).unwrap(),
        ));
        let prepared = access
            .roots()
            .unwrap()
            .prepare(workspace, attached.to_str().unwrap())
            .unwrap();
        let mut audit = json!({"action":AUDIT_ACTION,"version":3,"workspace_id":workspace,"consumer_session_id":consumer,
            "source_session_ids":[],"source_permissions":[prepared.source()],"grant_ids":[Uuid::new_v4()],"run_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),"call_id":Uuid::new_v4(),
            "method":"root.file.read","result_bytes":65536,"result_sha256":"a".repeat(64)});
        match edit {
            0 => audit["source_permissions"][0]["root_id"] = json!(Uuid::new_v4()),
            1 => audit["source_permissions"][0]["root_path"] = json!("/different/root"),
            2 => audit["version"] = json!(2),
            3 => audit["method"] = json!("root.job.start"),
            4 => audit["result_bytes"] = json!(65537),
            5 => audit["source_permissions"][0]["target"] = json!("session_history"),
            6 => {
                audit["method"] = json!("history.search");
                audit["result_bytes"] = json!(100);
            }
            _ => audit["source_session_ids"] = json!([Uuid::new_v4()]),
        }
        committed(&mut store, draft(consumer, "audit.note", audit));
        assert!(store.history_dependencies(consumer).is_err(), "edit {edit}");
    }
}

#[test]
fn root_document_audit_recovers_only_the_exact_typed_method() {
    let (temp, data, primary) = setup();
    let attached = temp.path().join("attached");
    std::fs::create_dir(&attached).unwrap();
    let mut store = Storage::open(&data, &primary).unwrap();
    let first = store.create_session(Uuid::new_v4(), "source").unwrap().id;
    let workspace = store.get_session(first).unwrap().workspace_id;
    let (sender, _) = tokio::sync::broadcast::channel(32);
    let access = HistoryAccess::new(sender.clone());
    let host = Arc::new(crate::tools::ToolHost::new(&primary, Default::default()).unwrap());
    access.install_roots(host.clone());
    let root = access
        .roots()
        .unwrap()
        .prepare(workspace, attached.to_str().unwrap())
        .unwrap()
        .source()
        .clone();
    let typed = SourcePermission::root_document(root.clone());
    let audit = |consumer, method: &str, permissions: Vec<SourcePermission>| {
        json!({
            "action":AUDIT_ACTION,"version":3,"workspace_id":workspace,"consumer_session_id":consumer,
            "source_session_ids":permissions.iter().filter_map(SourcePermission::session_id).collect::<Vec<_>>(),
            "grant_ids":permissions.iter().map(|_|Uuid::new_v4()).collect::<Vec<_>>(),
            "source_permissions":permissions,"run_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),"call_id":Uuid::new_v4(),
            "method":method,"result_bytes":12,"result_sha256":"a".repeat(64),
        })
    };
    committed(
        &mut store,
        draft(
            first,
            "audit.note",
            audit(first, "root.document.inspect", vec![typed.clone()]),
        ),
    );
    for (method, permissions) in [
        ("root.file.read", vec![typed.clone()]),
        (
            "root.document.inspect",
            vec![SourcePermission::Root(root.clone())],
        ),
        (
            "root.document.inspect",
            vec![typed.clone(), SourcePermission::Root(root.clone())],
        ),
        (
            "history.search",
            vec![typed.clone(), SourcePermission::history(first)],
        ),
    ] {
        let invalid = store.create_session(Uuid::new_v4(), "invalid").unwrap().id;
        committed(
            &mut store,
            draft(invalid, "audit.note", audit(invalid, method, permissions)),
        );
        assert!(store.history_dependencies(invalid).is_err(), "{method}");
    }
    drop(store);
    let mut store = Storage::open(&data, &primary).unwrap();
    let restored = store.history_dependencies(first).unwrap();
    assert_eq!(restored, [typed].into());
    let restarted = HistoryAccess::new(sender);
    restarted.install_roots(host);
    restarted
        .load_dependencies(workspace, first, restored)
        .unwrap();
    let root_path = attached.to_str().unwrap();
    let roots = restarted.roots().unwrap();
    let client = Uuid::new_v4();
    let grant = |consumer, document| {
        restarted
            .grant_root(
                client,
                workspace,
                consumer,
                roots
                    .prepare_scoped_with_document_read(
                        workspace,
                        root_path,
                        crate::workspace_roots::RootScope::Read,
                        document,
                    )
                    .unwrap(),
                restarted.prepare_generation().unwrap(),
            )
            .unwrap()
    };
    grant(first, false);
    assert!(restarted.check_consumer(workspace, first).is_err());
    grant(first, true);
    restarted.check_consumer(workspace, first).unwrap();
    let other = store.create_session(Uuid::new_v4(), "other").unwrap().id;
    restarted
        .load_dependencies(workspace, other, BTreeSet::new())
        .unwrap();
    restarted
        .grant(
            client,
            workspace,
            other,
            first,
            restarted.prepare_generation().unwrap(),
        )
        .unwrap();
    grant(other, true);
    let error = store
        .read_session_history(
            ReadContext {
                consumer: other,
                run: Uuid::new_v4(),
                step: Uuid::new_v4(),
                call: Uuid::new_v4(),
                query: HistoryQuery::Search(
                    serde_json::from_value(json!({"session_id":first,
            "query":"content","limit":5,"snippet_bytes":256}))
                    .unwrap(),
                ),
            },
            &restarted,
            &|| Ok(()),
        )
        .unwrap_err();
    assert_eq!(
        error.message,
        "attached document provenance cannot cross sessions"
    );
}
