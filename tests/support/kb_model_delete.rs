use super::*;

pub(super) fn script(n: usize, body: &Value, expected: Expected) -> Value {
    assert_main_registry(body);
    match n {
        1 => calls(vec![call(
            "delete-read",
            "kb_item_get",
            json!({"id":expected.id}),
        )]),
        2 => {
            let read = tool_result(body, "delete-read");
            let item = find_item(&read, expected.id).unwrap();
            assert_eq!(item["revision"], expected.revision);
            calls(vec![call(
                "delete-request",
                "kb_item_delete",
                json!({"id":expected.id,"expected_revision":item["revision"],"reason":"outdated fixture knowledge"}),
            )])
        }
        3 => {
            let result = tool_envelope(body, "delete-request");
            assert_eq!(result["effect"], "none");
            text("Direct deletion is unavailable to the model.")
        }
        _ => panic!("unexpected deletion/approval model request {n}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kb_model_delete_core_rejects_guessed_delete_without_review_or_mutation() {
    let mock = Mock::with_all_modes(false, false, false, true).await;
    let f = fixture(&mock).await;
    let core = &f.core;
    let category = dispatch(
        core,
        f.owner,
        f.client,
        "kb.category.create",
        json!({"name":"Deletion fixture"}),
    )
    .await
    .unwrap();
    let item = dispatch(core, f.owner, f.client, "kb.item.create", json!({"category_id":category["category"]["id"],"title":"Deletion fixture","body":"keep","process":"p","structure":"s","relation_summary":"r","status":"active"})).await.unwrap()["item"].clone();
    let id = item["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    mock.expect(Expected {
        id,
        revision: 1,
        title: item["title"].as_str().unwrap().into(),
        body: item["body"].as_str().unwrap().into(),
    });
    let session = dispatch(
        core,
        f.owner,
        f.client,
        "session.create",
        json!({"operation_id":Uuid::new_v4(),"title":"Model deletion isolation"}),
    )
    .await
    .unwrap()["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    dispatch(core, f.owner, f.client, "session.submit", json!({"session_id":session,"operation_id":Uuid::new_v4(),"text":format!("Read item {id}; do not delete it.")})).await.unwrap();
    let state = wait_terminal(core, f.owner, f.client, session).await;
    assert_eq!(state["runs"][0]["status"], "completed");
    assert_eq!(mock.count(), 3);
    assert_eq!(
        dispatch(core, f.owner, f.client, "kb.item.get", json!({"id":id}))
            .await
            .unwrap()["item"],
        item
    );
    let events = all_events(core, f.owner, f.client, session).await;
    assert!(
        events
            .iter()
            .all(|event| event["type"] != "approval.requested")
    );
    core.shutdown();
}
