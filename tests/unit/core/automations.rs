use super::*;
use std::time::Duration;

#[tokio::test]
async fn automation_public_rpc_crud_strict_shapes_and_missing_model_attention() {
    let temp = tempfile::tempdir().unwrap();
    let store = Storage::open(&temp.path().join("data"), temp.path()).unwrap();
    let core = Core::new(store, 1);
    core.configure_runtime(
        Arc::new(ToolHost::new(temp.path(), Default::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let session = core
        .business(
            "session.create",
            json!({"operation_id":Uuid::new_v4(),"title":"automation","interactive":false}),
        )
        .await
        .unwrap()["id"]
        .clone();
    let id = Uuid::new_v4();
    let mut args = json!({"id":id,"session_id":session,"expected_revision":0,"title":"scheduled","prompt":"inspect","due_at":"2026-01-01T00:00:00Z","interval_seconds":60,"timezone":"Asia/Shanghai","enabled":false});
    assert_eq!(
        core.business("automation.save", args.clone())
            .await
            .unwrap()["revision"],
        1
    );
    args["surprise"] = json!(true);
    assert_eq!(
        core.business("automation.save", args.clone())
            .await
            .unwrap_err()
            .code,
        -32602
    );
    args.as_object_mut().unwrap().remove("surprise");
    let list = core
        .business("automation.list", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(list["automations"].as_array().unwrap().len(), 1);
    assert_eq!(
        core.business(
            "automation.set_enabled",
            json!({"session_id":session,"id":id,"expected_revision":1,"enabled":true})
        )
        .await
        .unwrap()["revision"],
        2
    );
    let result = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let result = core
                .business("automation.runs", json!({"session_id":session,"id":id}))
                .await
                .unwrap();
            if !result["runs"].as_array().unwrap().is_empty() {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(result["runs"][0]["status"], "needs_attention");
    assert_eq!(result["runs"][0]["reason"], "model_unavailable");
    assert_eq!(result["runs"][0]["input_id"], Value::Null);
    assert!(
        core.business(
            "automation.delete",
            json!({"session_id":session,"id":id,"expected_revision":3,"confirm":false})
        )
        .await
        .is_err()
    );
    assert_eq!(
        core.business(
            "automation.delete",
            json!({"session_id":session,"id":id,"expected_revision":3,"confirm":true})
        )
        .await
        .unwrap()["deleted"],
        true
    );
    let info = core.business("system.info", json!({})).await.unwrap();
    for cap in crate::runtime::AUTOMATION_CAPABILITIES {
        assert!(
            info["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(cap))
        );
    }
    core.shutdown();
}
