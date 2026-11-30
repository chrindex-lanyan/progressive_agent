use super::*;

pub(super) fn script(n: usize, body: &Value) -> Value {
    assert_main_registry(body);
    match n {
        1 => calls(vec![call(
            "new-categories",
            "kb_category_list",
            json!({"limit":20}),
        )]),
        2 => {
            let categories = tool_result(body, "new-categories");
            assert_eq!(categories["categories"].as_array().unwrap().len(), 1);
            assert_eq!(categories["scope"], "workspace");
            let category = &categories["categories"][0];
            assert_eq!(category["name"], "New knowledge");
            calls(vec![call(
                "new-proposal",
                "kb_proposal_create_new",
                json!({
                    "category_id":category["id"],"reason":"new knowledge needs human review",
                    "candidate":{"title":"New model finding","body":CANDIDATE_BODY,
                        "process":"derived by comparing results","structure":"one finding",
                        "relation_summary":"connected to the current task","confidence":0.6}
                }),
            )])
        }
        3 => {
            let proposal = tool_result(body, "new-proposal");
            assert_eq!(proposal["status"], "pending_review");
            assert_eq!(proposal["applied"], false);
            assert_eq!(proposal["requires_review"], true);
            assert!(proposal["base"].is_null());
            calls(vec![call(
                "new-search",
                "kb_search",
                json!({"query":"New model finding"}),
            )])
        }
        4 => {
            assert!(
                tool_result(body, "new-search")["hits"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            text("A new item is awaiting human review and is not active knowledge.")
        }
        _ => panic!("unexpected model request {n}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kb_model_new_core_provider_review_and_frozen_export() {
    tokio::time::timeout(Duration::from_secs(45),async {
        let mock=Mock::with_modes(false,false,true).await;
        let f=fixture(&mock).await;let core=&f.core;let owner=f.owner;let client=f.client;
        dispatch(core,owner,client,"kb.category.create",json!({"scope":"workspace","name":"New knowledge"})).await.unwrap();
        let session=dispatch(core,owner,client,"session.create",json!({"operation_id":Uuid::new_v4(),"title":"New model KB"})).await.unwrap()["id"].as_str().unwrap().parse::<Uuid>().unwrap();
        dispatch(core,owner,client,"session.submit",json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":"Propose new workspace knowledge for review."})).await.unwrap();
        let state=wait_terminal(core,owner,client,session).await;
        assert_eq!(state["runs"][0]["status"],"completed");assert_eq!(mock.count(),4);
        let events=all_events(core,owner,client,session).await;
        assert!(events.iter().all(|e|e["type"]!="approval.requested"));
        for name in ["kb.category.list","kb.proposal.create_new","kb.search"] {
            let intent=events.iter().find(|e|e["type"]=="tool.intent"&&e["payload"]["plan"]["name"]==name).unwrap();
            let id=&intent["payload"]["call_id"];
            for kind in ["tool.started","tool.result"] {
                assert_eq!(events.iter().filter(|e|e["type"]==kind&&e["payload"]["call_id"]==*id).count(),1);
            }
        }
        let pending=dispatch(core,owner,client,"kb.proposal.list",json!({"scope":"workspace","status":"pending_review"})).await.unwrap();
        assert_eq!(pending["total"],1);let proposal=&pending["proposals"][0];
        assert_eq!(proposal["candidate"]["body"],CANDIDATE_BODY);
        assert_eq!(proposal["created_by"],format!("model:session:{session}"));
        assert!(proposal["base_revision"].is_null());
        assert_eq!(dispatch(core,owner,client,"kb.item.list",json!({"scope":"workspace"})).await.unwrap()["total"],0);

        let export=dispatch(core,owner,client,"session.export",json!({"session_id":session,"operation_id":Uuid::new_v4(),"redaction":"full"})).await.unwrap();
        let mut bytes=Vec::new();let mut offset=0;
        loop {
            let page=dispatch(core,owner,client,"session.asset",json!({"session_id":session,"export_id":export["export_id"],"reference":export["archive"],"offset":offset,"limit":49152})).await.unwrap();
            bytes.extend(base64::engine::general_purpose::STANDARD.decode(page["data_base64"].as_str().unwrap()).unwrap());
            offset=page["next_offset"].as_u64().unwrap();if page["eof"]==true {break;}
        }
        let report=verify_bundle(&bytes).unwrap();
        assert_eq!(report["verified"],true);assert_eq!(report["execution_authority"],false);
        assert_eq!(report["replay"]["network_called"],false);assert_eq!(report["replay"]["tools_called"],false);
        let replay=report["replay"]["requests"].as_array().unwrap();
        assert_eq!(replay.len(),4);assert!(replay.iter().all(|r|r["matches"]==true));
        let exported=zip_entries(&bytes);
        assert!(exported["events.jsonl"].contains("kb.proposal.create_new"));
        assert!(exported["events.jsonl"].contains("kb.category.list"));
        assert!(exported["events.jsonl"].contains("pending_review"));
        let approved=dispatch(core,owner,client,"kb.proposal.approve",json!({"scope":"workspace","proposal_id":proposal["id"],"expected_revision":1})).await.unwrap();
        assert_eq!(approved["item"]["id"],proposal["target_item_id"]);
        assert_eq!(approved["item"]["body"],CANDIDATE_BODY);assert_eq!(approved["item"]["revision"],1);
        assert_eq!(dispatch(core,owner,client,"kb.search",json!({"scope":"workspace","query":"New model finding"})).await.unwrap()["total"],1);
        assert_eq!(mock.count(),4,"review and replay never call the provider");
        core.shutdown();
    }).await.unwrap();
}
