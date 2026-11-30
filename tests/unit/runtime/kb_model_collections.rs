use super::*;

fn candidate(id: Uuid, revision: u64) -> Value {
    json!({"target_item_id":id,"base_revision":revision,"reason":"review collection changes","candidate":{"collection_patch":{"evidence":{"upsert":[{"kind":"manual","locator":"runtime source","excerpt":"runtime collection evidence"}]}}}})
}

#[tokio::test]
async fn kb_model_collections_main_schema_dispatch_and_member_isolation() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install_kb(&f);
    let (id, revision) = active_item(&kb).await;
    let args = candidate(id, revision);
    let (run, step) = admission_owner(&f).await;
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    let schema = prefix
        .registry
        .iter()
        .find(|d| d["function"]["name"] == "kb.proposal.create")
        .unwrap();
    assert!(
        schema["function"]["parameters"]["properties"]["candidate"]["properties"]
            .get("collection_patch")
            .is_some()
    );
    let members = crate::runtime::kb_tools::member_definitions();
    let schema = members
        .iter()
        .find(|d| d["function"]["name"] == "kb.proposal.create")
        .unwrap();
    assert!(
        schema["function"]["parameters"]["properties"]["candidate"]["properties"]
            .get("collection_patch")
            .is_none()
    );
    let member_kb = kb.clone();
    let member_args = args.clone();
    let session = f.session;
    assert!(
        tokio::task::spawn_blocking(move || crate::runtime::kb_tools::model_proposal_create(
            &member_kb,
            session,
            Uuid::new_v4(),
            member_args
        ))
        .await
        .unwrap()
        .is_err()
    );
    let slot = kb_slot("kb.proposal.create", args);
    f.runtime.call(f.session, run, &step, &slot).await.unwrap();
    let history = events(&f).await;
    let (kinds, result) = kb_result(&history, slot.call_id);
    assert_eq!(kinds, json!(["tool.intent", "tool.started", "tool.result"]));
    assert_eq!(result["status"], "completed");
    assert_eq!(result["effect"], "confirmed");
    assert_eq!(result["result"]["applied"], false);
    assert_eq!(
        kb_handle(&kb, "kb.item.get", json!({"scope":"workspace","id":id})).await["item"]["evidence"],
        json!([])
    );
    let proposal = kb_handle(
        &kb,
        "kb.proposal.get",
        json!({"scope":"workspace","proposal_id":result["result"]["proposal_id"]}),
    )
    .await;
    assert_eq!(
        proposal["proposal"]["candidate"]["evidence"][0]["excerpt"],
        "runtime collection evidence"
    );
    kb_handle(&kb,"kb.proposal.approve",json!({"scope":"workspace","proposal_id":result["result"]["proposal_id"],"expected_revision":1})).await;
    assert_eq!(kb_handle(&kb,"kb.item.get",json!({"scope":"workspace","id":id})).await["item"]["evidence"].as_array().unwrap().len(),1);
}

#[tokio::test]
async fn kb_model_collections_cancellation_preserves_committed_pending_effect() {
    for phase in [1, 2] {
        let f = fixture(Vec::new(), RuntimeSettings::default()).await;
        let kb = install_kb(&f);
        let (id, revision) = active_item(&kb).await;
        let (run, step) = admission_owner(&f).await;
        let slot = kb_slot("kb.proposal.create", candidate(id, revision));
        let gate = kb_gate(f.session, phase);
        let (result, ()) = tokio::join!(f.runtime.call(f.session, run, &step, &slot), async {
            gate.entered.acquire().await.unwrap().forget();
            f.runtime
                .lock()
                .sessions
                .get(&f.session)
                .unwrap()
                .owner
                .as_ref()
                .unwrap()
                .cancel
                .cancel();
            gate.release.add_permits(1);
        });
        result.unwrap();
        crate::runtime::kb_tools::remove_kb_test_gate(&gate);
        let (_, result) = kb_result(&events(&f).await, slot.call_id);
        assert_eq!(
            result["effect"],
            if phase == 1 { "none" } else { "confirmed" }
        );
        assert_eq!(
            kb_handle(&kb, "kb.proposal.list", json!({"scope":"workspace"})).await["total"],
            u64::from(phase == 2)
        );
        assert_eq!(
            kb_handle(&kb, "kb.item.get", json!({"scope":"workspace","id":id})).await["item"]["evidence"],
            json!([])
        );
    }
}
