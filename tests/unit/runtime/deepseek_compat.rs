//! Compatibility checks for v0.2.17 DeepSeek projection and route changes.
use super::*;

// The frozen projection was generated with 332d875 and synthetic messages.
// No stored request body is available to satisfy the digest check by copying.
#[test]
fn deepseek_v017_snapshot_rebuilds_the_original_request() {
    let case: Value =
        serde_json::from_str(include_str!("fixtures/deepseek-v0.2.17/request.json")).unwrap();
    let history: Vec<JournalEvent> = serde_json::from_value(case["history"].clone()).unwrap();
    let snapshot: JournalEvent = serde_json::from_value(case["snapshot"].clone()).unwrap();
    let assets: Vec<String> = serde_json::from_value(case["assets"].clone()).unwrap();
    let read = |reference: &AssetRef| {
        let bytes = assets
            .iter()
            .map(String::as_bytes)
            .find(|data| digest(data) == reference.sha256)
            .expect("missing frozen input");
        Ok(bytes.to_vec())
    };
    let body = crate::projection::project_snapshot(&read, &snapshot, &history).unwrap();
    assert_eq!(
        snapshot.payload["request_sha256"],
        digest(&encode(&body).unwrap())
    );
}

#[tokio::test]
async fn deepseek_manual_summary_uses_selected_model_and_surfaces_failure() {
    let f = fixture_profile(
        vec![
            (503, Value::Null),
            text("{"),
            l2_reply("summary after switching"),
        ],
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
        Profile::DeepSeek,
    )
    .await;
    let settings = ProviderSettings::new(f._temp.path().join("data"), Default::default());
    crate::settings_file::write_private(
        &settings.path(),
        include_bytes!("fixtures/deepseek-v0.2.17/provider-catalog.json"),
    )
    .unwrap();
    let (mut catalog, source) = settings.startup();
    let provider = catalog.providers.get_mut("legacy").unwrap();
    provider.base_url = f.runtime.provider_config.as_ref().unwrap().base_url.clone();
    provider.plugin = Some("deepseek".into());
    let mut flash = provider.models["default"].clone();
    flash.wire_model = "deepseek-v4.1-flash".into();
    flash.context_window = 1_000_000;
    flash.max_output_tokens = 128_000;
    flash.output_tokens = Some(128_000);
    provider.models.insert("flash".into(), flash);
    let registry =
        ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some("fake".into()))).unwrap();
    f.runtime.install_catalog(Arc::new(registry), source);
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for i in 0..5 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload(format!("old-{i}-{}", "中文".repeat(60_000))),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    for id in ["default", "flash"] {
        f.runtime
            .select_model(
                f.session,
                Uuid::new_v4(),
                crate::journal::ModelSelection {
                    provider_id: "legacy".into(),
                    model_id: id.into(),
                },
            )
            .await
            .unwrap();
        f.runtime.request_compact(f.session).await.unwrap();
        done(&f).await;
        let state = f.runtime.state_window(f.session).await.unwrap();
        let row = &state["usage"]["compaction"]["history"][0];
        if id == "default" {
            assert_eq!(row["summary_failure"]["error"]["http_status"], 503, "{row}");
            assert_eq!(row["summary_failure"]["selection"]["model_id"], "default");
            assert_eq!(row["summary_failure"]["wire_model"], "deepseek-flash");
        } else {
            assert_eq!(row["outcome"], "applied", "{row}");
        }
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests[0]["model"], "deepseek-flash");
    assert_eq!(requests[1]["model"], "deepseek-v4.1-flash");
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1], requests[2]);
    assert_eq!(requests[1]["max_tokens"], 128_000);
    assert!(
        requests
            .iter()
            .all(|r| r["thinking"]["type"] == "disabled" && r.get("tools").is_none())
    );
}

#[tokio::test]
async fn deepseek_v017_catalog_resumes_a_stopped_tool_step() {
    resume_stopped_tool_step(false).await;
}

#[tokio::test]
async fn deepseek_v017_tool_history_resumes_through_the_preset() {
    resume_stopped_tool_step(true).await;
}

async fn resume_stopped_tool_step(plugin_on_resume: bool) {
    let mut call = calls(&[(
        "write-1",
        "file.write",
        json!({"path":"note.txt","content":"saved","create_new":true}),
    )]);
    call.1["reasoning_content"] = json!("synthetic reasoning");
    let mut reply = text("done");
    reply.1["reasoning_content"] = json!("synthetic reply");
    let mut f = fixture_profile(
        vec![call, reply],
        RuntimeSettings::default(),
        Profile::DeepSeek,
    )
    .await;
    let settings = ProviderSettings::new(f._temp.path().join("data"), Default::default());
    let original = include_bytes!("fixtures/deepseek-v0.2.17/provider-catalog.json");
    crate::settings_file::write_private(&settings.path(), original).unwrap();
    let url = f.runtime.provider_config.as_ref().unwrap().base_url.clone();
    let install = |f: &Fixture, plugin: bool| {
        let (mut catalog, source) = settings.startup();
        assert_eq!(source, CatalogSource::Settings);
        let provider = catalog.providers.get_mut("legacy").unwrap();
        provider.base_url = url.clone();
        if plugin {
            provider.plugin = Some("deepseek".into());
        }
        let registry =
            ProviderRegistry::with_test_lookup(catalog, Arc::new(|_| Some("fake".into()))).unwrap();
        f.runtime.install_catalog(Arc::new(registry), source);
    };
    install(&f, false);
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
    assert_eq!(tokio::fs::read_to_string(&file).await.unwrap(), "saved");
    tokio::fs::write(&file, "edited after stop").await.unwrap();
    reopen_fixture(&mut f).await;
    install(&f, plugin_on_resume);
    if plugin_on_resume {
        let registry = f.runtime.registry();
        let selected = registry.default_selection().unwrap();
        registry.set_provider_plugins(&[]);
        assert!(f.runtime.validate_selection(&selected).is_err());
        assert_eq!(
            f.runtime.replay(f.session).await.unwrap()["replayable"],
            true
        );
        // v0.2.17 plugin manifests declared search but omitted effort and image fields.
        let legacy = serde_json::from_value(json!({
            "id":"deepseek","protocol":"deep_seek","supports_web_search":true
        }))
        .unwrap();
        registry.set_provider_plugins(&[legacy]);
        f.runtime.validate_selection(&selected).unwrap();
    }
    f.runtime.activate();
    f.runtime.resume(f.session, false).await.unwrap();
    done(&f).await;
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    assert_eq!(std::fs::read(settings.path()).unwrap(), original);
    assert_eq!(
        tokio::fs::read_to_string(file).await.unwrap(),
        "edited after stop"
    );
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
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    // The provider must receive exactly the projection frozen for replay,
    // including after reopening the session with a different transport.
    let mut snapshots = history
        .iter()
        .filter(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main");
    for request in requests.iter() {
        assert_eq!(
            snapshots.next().unwrap().payload["request_sha256"],
            digest(&encode(request).unwrap())
        );
    }
    assert!(snapshots.next().is_none());
    let next = &requests[1];
    assert_eq!(next["model"], "deepseek-flash");
    assert_eq!(next["thinking"]["type"], "enabled");
    assert_eq!(next["reasoning_effort"], "max");
    let messages = next["messages"].as_array().unwrap();
    let mut tools = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m["role"] == "tool");
    let (tool, result) = tools.next().unwrap();
    assert!(tools.next().is_none());
    assert_eq!(result["tool_call_id"], "write-1");
    assert_eq!(
        messages[tool - 1]["reasoning_content"],
        "synthetic reasoning"
    );
    assert_eq!(messages[tool - 1]["tool_calls"][0]["id"], "write-1");
}
