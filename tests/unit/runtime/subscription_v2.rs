use super::*;

#[tokio::test]
#[ignore = "requires Node.js for the independent subscription plugin"]
async fn subscription_v2_resumes_approved_write_once_and_replays_offline() {
    let (_tmp, plugins) = crate::providers::subscription_fixture::install("v2");
    let plugins = Arc::new(plugins);
    let mut f = fixture_profile(vec![], RuntimeSettings::default(), Profile::OpenAi).await;
    let install = |f: &Fixture| {
        let catalog = serde_json::from_value(json!({
            "default":{"provider_id":"legacy","model_id":"default"},
            "providers":{"legacy":{"profile":"open_ai","provider_version":2,
                "plugin":"fixture","account_ref":"runtime","base_url":"https://example.org/api",
                "api_key_env":"","models":{"default":{"wire_model":"alpha"}}}}
        }))
        .unwrap();
        let registry = ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(|_| panic!("unexpected credential lookup")),
        )
        .unwrap();
        f.runtime
            .install_catalog(Arc::new(registry), CatalogSource::Settings);
        f.runtime.configure_plugin_registry(plugins.clone());
    };
    install(&f);
    set_fixture_read_only(&f).await;
    submit(&f).await;
    let approval = waiting(&f, None).await;
    f.runtime.stop(f.session, StopMode::Boundary).await.unwrap();
    f.runtime
        .approve(f.session, approval, true, "allow once".into())
        .await
        .unwrap();
    done(&f).await;
    let file = f.workspace.join("note.txt");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "saved");
    std::fs::write(&file, "edited after stop").unwrap();
    reopen_fixture(&mut f).await;
    install(&f);
    f.runtime.activate();
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    let history = events(&f).await;
    assert!(
        history
            .iter()
            .any(|e| e.kind == "run.finished" && e.payload["status"] == "completed")
    );
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.started").count(),
        1
    );
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.result").count(),
        1
    );
    assert_eq!(std::fs::read_to_string(file).unwrap(), "edited after stop");
    f.runtime.registry().set_provider_plugins(&[]);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}
