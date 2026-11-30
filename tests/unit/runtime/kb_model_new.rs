use super::*;

async fn candidate(kb: &Arc<crate::kb::KbService>) -> Value {
    let row = kb_handle(
        kb,
        "kb.category.create",
        json!({"scope":"workspace","name":"New model category"}),
    )
    .await;
    json!({"category_id":row["category"]["id"],"reason":"new information for review","candidate":{
        "title":"Runtime new proposal","body":"pending only","process":"p","structure":"s","relation_summary":"r"
    }})
}

#[tokio::test]
async fn kb_model_new_registry_help_and_member_permissions() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    install_kb(&f);
    let (run, step) = admission_owner(&f).await;
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    let names: Vec<_> = prefix
        .registry
        .iter()
        .filter_map(|d| d["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"kb.category.list") && names.contains(&"kb.proposal.create_new"));
    let members = crate::runtime::kb_tools::member_definitions();
    for name in ["kb.category.list", "kb.proposal.create_new"] {
        assert!(members.iter().any(|d| d["function"]["name"] == name));
    }
    assert!(!f.runtime.team_read_only_tool_allowed("kb.category.list"));
    assert!(
        !f.runtime
            .team_read_only_tool_allowed("kb.proposal.create_new")
    );
    for name in [
        "kb.global.search",
        "kb.item.delete",
        "kb.proposal.approve",
        "kb.proposal.reject",
        "kb.proposal.create_collection",
    ] {
        assert!(members.iter().all(|d| d["function"]["name"] != name));
        assert!(!f.runtime.team_read_only_tool_allowed(name));
    }
    let slot = kb_slot(
        "help",
        json!({"names":["kb_category_list","kb_proposal_create_new"]}),
    );
    f.runtime.call(f.session, run, &step, &slot).await.unwrap();
    let (_, result) = kb_result(&events(&f).await, slot.call_id);
    let definitions = result["result"]["tools"].as_array().unwrap();
    assert_eq!(definitions.len(), 2);
    assert!(
        definitions
            .iter()
            .any(|d| d["function"]["name"] == "kb_proposal_create_new"
                && d["function"]["parameters"]["required"]
                    == json!(["category_id", "candidate", "reason", "description"]))
    );
}

#[tokio::test]
async fn kb_model_new_runtime_audits_read_and_pending_write_without_approving() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install_kb(&f);
    let args = candidate(&kb).await;
    let (run, step) = admission_owner(&f).await;
    let categories = kb_slot("kb.category.list", json!({"limit":1}));
    f.runtime
        .call(f.session, run, &step, &categories)
        .await
        .unwrap();
    let (_, read) = kb_result(&events(&f).await, categories.call_id);
    assert_eq!(read["status"], "completed");
    assert_eq!(read["effect"], "none");
    assert_eq!(read["result"]["categories"][0]["id"], args["category_id"]);
    let slot = kb_slot("kb.proposal.create_new", args);
    f.runtime.call(f.session, run, &step, &slot).await.unwrap();
    let events = events(&f).await;
    let (kinds, result) = kb_result(&events, slot.call_id);
    assert_eq!(kinds, json!(["tool.intent", "tool.started", "tool.result"]));
    assert_eq!(result["status"], "completed");
    assert_eq!(result["effect"], "confirmed");
    assert_eq!(result["result"]["status"], "pending_review");
    assert_eq!(result["result"]["applied"], false);
    assert!(result["result"]["base"].is_null());
    assert!(events.iter().all(|e| e.kind != "approval.requested"));
    let proposals = kb_handle(&kb, "kb.proposal.list", json!({"scope":"workspace"})).await;
    assert_eq!(proposals["total"], 1);
    assert_eq!(
        proposals["proposals"][0]["created_by"],
        format!("model:session:{}", f.session)
    );
    assert_eq!(
        kb_handle(&kb, "kb.item.list", json!({"scope":"workspace"})).await["total"],
        0
    );
}

#[tokio::test]
async fn kb_model_new_cancellation_before_and_after_dispatch_preserves_real_effect() {
    for phase in [1, 2] {
        let f = fixture(Vec::new(), RuntimeSettings::default()).await;
        let kb = install_kb(&f);
        let args = candidate(&kb).await;
        let (run, step) = admission_owner(&f).await;
        let slot = kb_slot("kb.proposal.create_new", args);
        let gate = kb_gate(f.session, phase);
        let call = f.runtime.call(f.session, run, &step, &slot);
        let cancel = async {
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
        };
        let (result, ()) = tokio::join!(call, cancel);
        result.unwrap();
        crate::runtime::kb_tools::remove_kb_test_gate(&gate);
        let (_, result) = kb_result(&events(&f).await, slot.call_id);
        assert_eq!(
            result["status"],
            if phase == 1 {
                "interrupted"
            } else {
                "completed"
            }
        );
        assert_eq!(
            result["effect"],
            if phase == 1 { "none" } else { "confirmed" }
        );
        assert_eq!(
            kb_handle(&kb, "kb.proposal.list", json!({"scope":"workspace"})).await["total"],
            if phase == 1 { 0 } else { 1 }
        );
        assert_eq!(
            kb_handle(&kb, "kb.item.list", json!({"scope":"workspace"})).await["total"],
            0
        );
    }
}
