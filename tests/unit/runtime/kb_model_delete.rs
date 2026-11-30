use super::*;

#[tokio::test]
async fn model_cannot_delete_in_either_scope_even_with_global_write_grant() {
    let f = fixture(Vec::new(), kb_registry_settings()).await;
    let kb = install_kb(&f);
    let access = Arc::new(crate::history_access::HistoryAccess::default());
    f.runtime.install_history_access(access.clone());
    let session = f.session;
    let (workspace, global_scope_id) = f
        .runtime
        .db(move |store| {
            Ok((
                store.get_session(session)?.workspace_id,
                store.kb_scope_id(crate::kb::KbScope::Global)?,
            ))
        })
        .await
        .unwrap();
    access
        .grant_model_global_kb_write(
            Uuid::new_v4(),
            workspace,
            session,
            crate::history_access::GlobalKbSource { global_scope_id },
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let (item, revision) = active_item(&kb).await;
    let (run, step) = admission_owner(&f).await;
    let prefix = f.runtime.main_prefix(session, &step).await.unwrap();
    for name in ["kb.item.delete", "kb.global.item.delete"] {
        assert!(
            !prefix
                .registry
                .iter()
                .any(|tool| tool["function"]["name"] == name)
        );
        let slot = kb_slot(
            name,
            json!({"id":item,"expected_revision":revision,"reason":"test"}),
        );
        f.runtime.call(session, run, &step, &slot).await.unwrap();
        let (_, outcome) = kb_result(&events(&f).await, slot.call_id);
        assert_eq!(outcome["effect"], "none");
    }
    assert!(
        events(&f)
            .await
            .iter()
            .all(|event| event.kind != "approval.requested")
    );
    assert_eq!(
        kb_handle(&kb, "kb.item.get", json!({"scope":"workspace","id":item})).await["item"]["revision"],
        revision
    );
}
