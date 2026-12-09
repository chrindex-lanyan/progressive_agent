use super::*;

#[test]
fn journal_window_cursors_do_not_relax_legacy_sequence_validation() {
    let session = Uuid::new_v4();
    for invalid in [
        json!({"session_id":session,"after_seq":null}),
        json!({"session_id":session,"after_seq":"02"}),
        json!({"session_id":session,"tail":true,"after_seq":"0"}),
        json!({"session_id":session,"before_seq":"20","after_seq":"0"}),
    ] {
        assert!(
            object::<ReadEvents>(invalid)
                .and_then(|query| query.cursor())
                .is_err()
        );
    }
    let default: ReadEvents = object(json!({"session_id":session})).unwrap();
    assert!(matches!(default.cursor().unwrap(), JournalCursor::After(0)));
    let before: ReadEvents = object(json!({"session_id":session,"before_seq":"20"})).unwrap();
    assert!(matches!(
        before.cursor().unwrap(),
        JournalCursor::Before(20)
    ));
}

#[tokio::test]
async fn new_session_controls_are_not_exposed_to_plain_plugin_clients() {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(
        Storage::open(&dir.path().join("data"), dir.path()).unwrap(),
        1,
    );
    core.initialized();
    let bridge = Uuid::new_v4();
    let client = core
        .handle(bridge, "client.open", json!({"key":"test-client"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    let dispatch =
        |method, params| json!({"client_ref": client, "request": wire::request(1, method, params)});
    let create = core
        .handle(
            bridge,
            "rpc.dispatch",
            dispatch(
                "session.create",
                json!({"title":"team","operation_id":Uuid::new_v4()}),
            ),
        )
        .await
        .unwrap();
    let session = &create["response"]["result"]["id"];
    assert!(session.is_string(), "{create}");

    let plain = core
        .handle(bridge, "rpc.dispatch", dispatch("system.info", json!({})))
        .await
        .unwrap();
    let operator = core
        .handle_from_ingress(
            bridge,
            "rpc.dispatch",
            dispatch("system.info", json!({})),
            true,
        )
        .await
        .unwrap();
    assert!(
        !plain["response"]["result"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.mode.set"))
    );
    assert!(
        operator["response"]["result"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.mode.set"))
    );

    let request = dispatch(
        "team.mode.set",
        json!({"session_id":session,"enabled":true}),
    );
    let rejected = core
        .handle(bridge, "rpc.dispatch", request.clone())
        .await
        .unwrap();
    assert_eq!(rejected["response"]["error"]["code"], wire::NOT_READY);
    let result = core
        .handle_from_ingress(bridge, "rpc.dispatch", request, true)
        .await
        .unwrap();
    assert_eq!(
        result["response"]["result"],
        json!({"session_id":session,"enabled":true,"changed":true,"notice_queued":false})
    );
    let status = core
        .handle(
            bridge,
            "rpc.dispatch",
            dispatch("team.get", json!({"session_id":session})),
        )
        .await
        .unwrap();
    assert_eq!(status["response"]["result"]["enabled"], true);
}
