use super::*;

fn install_route(f: &Fixture, plugins: Arc<crate::plugin_registry::PluginRegistry>, account: &str) {
    let catalog = serde_json::from_value(json!({
        "default":{"provider_id":"legacy","model_id":"default"},
        "providers":{"legacy":{"profile":"open_ai","provider_version":2,
            "plugin":"fixture","account_ref":account,"base_url":"https://example.org/api",
            "api_key_env":"","models":{"default":{"wire_model":"alpha","max_output_tokens":4096}}}}
    }))
    .unwrap();
    let registry = ProviderRegistry::with_test_lookup(
        catalog,
        Arc::new(|_| panic!("unexpected credential lookup")),
    )
    .unwrap();
    f.runtime
        .install_catalog(Arc::new(registry), CatalogSource::Settings);
    f.runtime.configure_plugin_registry(plugins);
}

#[tokio::test]
#[ignore = "requires Node.js for the independent subscription plugin"]
async fn compaction_keeps_v2_tool_tail_and_stable_prefix_after_observing_unknown() {
    for notes in ["", "private fixture notes"] {
        check_v2_compaction_prefix(notes).await;
    }
}

async fn check_v2_compaction_prefix(notes: &'static str) {
    let (_tmp, plugins) = crate::providers::subscription_fixture::install("v2");
    let plugins = Arc::new(plugins);
    let mut f = fixture_profile(
        vec![],
        RuntimeSettings {
            context_budget_tokens: Some(128_000),
            compaction: crate::compaction::CompactionSettings {
                l1_keep_recent_messages: 2,
                soft_trigger_pct: Some(25),
                ..Default::default()
            },
            ..Default::default()
        },
        Profile::OpenAi,
    )
    .await;
    install_route(&f, plugins.clone(), "compact");
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    manual_segments::append_acknowledged_gap(&mut f).await;
    let session = f.session;
    f.runtime
        .db(move |s| {
            s.set_blackboard_mode(session, true)?;
            s.write_blackboard_file(session, notes)
        })
        .await
        .unwrap();
    install_route(&f, plugins.clone(), "compact");
    std::fs::write(f.workspace.join("source.txt"), "ok").unwrap();
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload("old details ".repeat(4000)),
        )
        .await
        .unwrap();
    submit(&f).await;
    if controls(&f).await.user_stopped {
        f.runtime.resume(f.session, false).await.unwrap();
    }
    done(&f).await;
    let history = events(&f).await;
    let snapshot = history
        .iter()
        .rev()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .unwrap();
    // The first main response already saw the unknown tool result.
    assert_eq!(
        snapshot.payload["context_plan_summary"]["l2"]["insertion_index"],
        0
    );
    assert!(snapshot.payload["context_v2_reset_prefix"].is_number());
    assert_eq!(history.last().unwrap().payload["status"], "completed");
    reopen_fixture(&mut f).await;
    install_route(&f, plugins, "compact");
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    assert_eq!(history.last().unwrap().payload["status"], "completed");
    let resumed = history
        .iter()
        .rfind(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .unwrap();
    {
        let store = f.runtime.store.lock().unwrap();
        let read = |r: &crate::journal::AssetRef| store.read_asset(r);
        let before = crate::projection::project_snapshot(&read, snapshot, &history).unwrap();
        let after = crate::projection::project_snapshot(&read, resumed, &history).unwrap();
        let prefix = before["messages"].as_array().unwrap();
        let following = after["messages"].as_array().unwrap();
        assert!(before.to_string().contains("@blackboard.md"));
        assert_eq!(
            before.to_string().contains("Blackboard:"),
            !notes.is_empty()
        );
        assert!(!before.to_string().contains("private fixture notes"));
        assert!(following.len() > prefix.len() && following.starts_with(prefix));
        assert_eq!(before["tools"], after["tools"]);
    }
    assert_eq!(
        history
            .iter()
            .filter(
                |e| e.kind == "tool.started" && e.payload["run_id"] == snapshot.payload["run_id"]
            )
            .count(),
        1
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
#[ignore = "requires Node.js for the independent subscription plugin"]
async fn subscription_v2_resumes_approved_write_once_and_replays_offline() {
    let (_tmp, plugins) = crate::providers::subscription_fixture::install("v2");
    let plugins = Arc::new(plugins);
    let mut f = fixture_profile(vec![], RuntimeSettings::default(), Profile::OpenAi).await;
    let install = |f: &Fixture| install_route(f, plugins.clone(), "runtime");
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
