use super::*;
#[tokio::test]
async fn frozen_creation_choice_and_event_survive_changed_defaults() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let mut store = Storage::open(&temp.path().join("state"), &workspace).unwrap();
    let operation = Uuid::new_v4();
    let selected = crate::journal::ModelSelection {
        provider_id: "previous".into(),
        model_id: "original".into(),
    };
    let created = store
        .create_session_with_selection(operation, "frozen choice", Some(selected.clone()))
        .unwrap();
    let mut catalog =
        crate::providers::catalog::ProviderCatalog::from_legacy(Some(ProviderConfig {
            profile: crate::providers::chat::Profile::OpenAi,
            base_url: "http://127.0.0.1:9".into(),
            model: "new-default".into(),
            api_key_env: format!("PA_TEST_MISSING_{}", Uuid::new_v4().simple()),
            ..Default::default()
        }));
    catalog
        .providers
        .get_mut("legacy")
        .unwrap()
        .models
        .get_mut("default")
        .unwrap()
        .label = "New default".into();
    let core = Core::new(store, 4);
    let tools = Arc::new(ToolHost::new(&workspace, Default::default()).unwrap());
    core.configure_catalog_runtime(tools, catalog, Default::default(), Default::default())
        .await
        .unwrap();
    let mut events = core.events();
    let args = json!({"operation_id":operation,"title":"frozen choice"});
    let a = core.business("session.create", args.clone()).await.unwrap();
    let first = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
        .await
        .unwrap()
        .unwrap();
    let b = core.business("session.create", args).await.unwrap();
    let second = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a, b);
    assert_eq!(a, json!(created));
    assert_eq!(first, second);
    assert_eq!(first["method"], "session.event");
    assert_eq!(first["params"]["event"]["seq"], "1");
    assert_eq!(
        core.storage
            .lock()
            .unwrap()
            .session_metadata(created.id)
            .unwrap()
            .selection,
        Some(selected)
    );
    let fresh = core
        .business(
            "session.create",
            json!({"operation_id":Uuid::new_v4(),"title":"new choice"}),
        )
        .await
        .unwrap();
    let fresh_id = Uuid::parse_str(fresh["id"].as_str().unwrap()).unwrap();
    assert_eq!(
        core.storage
            .lock()
            .unwrap()
            .session_metadata(fresh_id)
            .unwrap()
            .selection
            .unwrap()
            .provider_id,
        "legacy"
    );
    core.shutdown();
    core.drain_runtime(std::time::Duration::from_secs(1)).await;
}
