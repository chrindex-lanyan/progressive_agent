use super::*;

#[tokio::test]
async fn progress_rpc_is_strict_scoped_idempotent_and_does_not_start_a_run() {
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
            json!({"operation_id":Uuid::new_v4(),"title":"progress"}),
        )
        .await
        .unwrap()["id"]
        .clone();
    let view = core
        .business("session.progress.get", json!({"session_id":session}))
        .await
        .unwrap();
    let info = core.business("system.info", json!({})).await.unwrap();
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("session.progress.save"))
    );
    let mut args = json!({"session_id":session,"operation_id":Uuid::new_v4(),"update":{"expected_revision":0,"source_cutoff":view["source_cutoff"],"source_digest":view["source_digest"],"enabled":true,"document":crate::progress::Document::default()}});
    let saved = core
        .business("session.progress.save", args.clone())
        .await
        .unwrap();
    assert_eq!(saved["revision"], 1);
    assert_eq!(
        core.business("session.progress.save", args.clone())
            .await
            .unwrap()["event_id"],
        saved["event_id"]
    );
    args["generated_by"] = json!("model");
    assert_eq!(
        core.business("session.progress.save", args)
            .await
            .unwrap_err()
            .code,
        -32602
    );
    assert_eq!(
        core.business(
            "session.progress.get",
            json!({"session_id":session,"member_id":Uuid::new_v4()})
        )
        .await
        .unwrap_err()
        .code,
        -32602
    );
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("session.progress.history"))
    );
    for (previous, pending) in [(1, "Plan revised"), (2, "Review completed")] {
        let view = core
            .business("session.progress.get", json!({"session_id":session}))
            .await
            .unwrap();
        let document = crate::progress::Document {
            pending: vec![pending.into()],
            ..Default::default()
        };
        let saved = core.business("session.progress.save", json!({"session_id":session,"operation_id":Uuid::new_v4(),
            "update":{"expected_revision":previous,"source_cutoff":view["source_cutoff"],"source_digest":view["source_digest"],
                "enabled":true,"document":document}})).await.unwrap();
        assert_eq!(saved["revision"], previous + 1);
    }
    let first = core
        .business(
            "session.progress.history",
            json!({"session_id":session,"limit":2}),
        )
        .await
        .unwrap();
    assert_eq!(first["session_id"], session);
    assert_eq!(first["history"][0]["revision"], 3);
    assert_eq!(
        first["history"][0]["document"]["pending"],
        json!(["Review completed"])
    );
    assert_eq!(first["history"][0]["author"], "user");
    assert!(first["history"][0].get("source_revisions").is_none());
    assert_eq!(first["history"][1]["revision"], 2);
    assert_eq!(first["next_before_revision"], 2);
    let older = core
        .business(
            "session.progress.history",
            json!({"session_id":session,"before_revision":first["next_before_revision"],"limit":2}),
        )
        .await
        .unwrap();
    assert_eq!(older["history"].as_array().unwrap().len(), 1);
    assert_eq!(older["history"][0]["revision"], 1);
    assert!(older["next_before_revision"].is_null());
    let other = core
        .business(
            "session.create",
            json!({"operation_id":Uuid::new_v4(),"title":"different session"}),
        )
        .await
        .unwrap()["id"]
        .clone();
    let empty = core
        .business("session.progress.history", json!({"session_id":other}))
        .await
        .unwrap();
    assert_eq!(empty["history"], json!([]));
    for extra in [
        json!({"limit":11}),
        json!({"before_revision":0}),
        json!({"member_id":Uuid::new_v4()}),
    ] {
        let mut params = extra.as_object().unwrap().clone();
        params.insert("session_id".into(), session.clone());
        assert_eq!(
            core.business("session.progress.history", Value::Object(params))
                .await
                .unwrap_err()
                .code,
            -32602
        );
    }
    let session = serde_json::from_value::<Uuid>(session).unwrap();
    assert!(
        core.storage
            .lock()
            .unwrap()
            .list_runs(session)
            .unwrap()
            .is_empty()
    );
    assert!(
        core.storage
            .lock()
            .unwrap()
            .list_inputs(session)
            .unwrap()
            .is_empty()
    );
}
