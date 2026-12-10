use super::*;
fn setup() -> (tempfile::TempDir, Arc<Core>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Storage::open(&dir.path().join("data"), dir.path()).unwrap();
    (dir, Core::new(store, 1))
}
#[tokio::test]
async fn document_source_reads_an_accepted_input_before_it_is_consumed() {
    use crate::document_uploads::{DocumentFormat, LoadedDocument};
    use base64::Engine as _;

    let (_dir, core) = setup();
    let original = b"%PDF-1.4 original";
    let (session, other, document) = {
        let mut store = core.storage.lock().unwrap();
        let session = store.create_session(Uuid::new_v4(), "original").unwrap().id;
        let other = store.create_session(Uuid::new_v4(), "other").unwrap().id;
        let uploads = [LoadedDocument {
            upload_id: Uuid::new_v4(),
            format: DocumentFormat::Pdf,
            sha256: crate::compaction::digest(original),
            bytes: Arc::new(original.to_vec()),
        }];
        let prepared = store
            .prepare_loaded_attachment_input(session, Uuid::new_v4(), "queued", &[], &uploads)
            .unwrap();
        let input = store
            .persist_loaded_attachment_input(prepared, &[], &uploads)
            .unwrap();
        assert!(input.consumed_by.is_none());
        (session, other, input.documents.into_iter().next().unwrap())
    };
    let args = json!({"session_id":session, "document_id":document.document_id, "expected_sha256":document.asset.sha256});
    let result = core
        .business(document_uploads::SOURCE, args.clone())
        .await
        .unwrap();
    assert_eq!(
        result,
        json!({"sha256":document.asset.sha256,"bytes":original.len(),"media_type":"application/pdf"})
    );
    let page = core
        .business(
            "session.asset",
            json!({"session_id":session,"reference":document.asset}),
        )
        .await
        .unwrap();
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(page["data_base64"].as_str().unwrap())
            .unwrap(),
        original
    );
    for (field, value) in [
        ("session_id", json!(other)),
        ("document_id", json!(document.upload_id)),
        ("expected_sha256", json!("0".repeat(64))),
    ] {
        let mut invalid = args.clone();
        invalid[field] = value;
        assert_eq!(
            core.business(document_uploads::SOURCE, invalid)
                .await
                .unwrap_err()
                .code,
            wire::NOT_FOUND
        );
    }
    assert_eq!(
        core.business_with_access(document_uploads::SOURCE, args.clone(), "plugin", false)
            .await
            .unwrap_err()
            .code,
        wire::NOT_FOUND
    );
    core.storage
        .lock()
        .unwrap()
        .apply_session_action(
            session,
            Uuid::new_v4(),
            crate::journal::SessionAction::Archive,
        )
        .unwrap();
    assert_eq!(
        core.business(document_uploads::SOURCE, args)
            .await
            .unwrap_err()
            .code,
        wire::NOT_FOUND
    );
}

#[tokio::test]
async fn ready_and_client_boundary() {
    let (_dir, core) = setup();
    let owner = Uuid::new_v4();
    assert_eq!(
        core.handle(owner, "client.open", json!({"key":"a"}))
            .await
            .unwrap_err()
            .code,
        wire::NOT_READY
    );
    core.initialized();
    let client = core
        .handle(owner, "client.open", json!({"key":"a"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    let response = core.handle(owner,"rpc.dispatch",json!({"client_ref":client,"request":wire::request(1,"client.open",json!({"key":"b"}))})).await.unwrap();
    assert_eq!(response["response"]["error"]["code"], -32601);
    assert_eq!(core.status()["active_clients"], 1);
    assert_eq!(
        core.handle(
            Uuid::new_v4(),
            "rpc.dispatch",
            json!({"client_ref":client,"request":wire::request(1,"system.info",json!({}))})
        )
        .await
        .unwrap_err()
        .code,
        wire::CLIENT_CLOSED
    );
    core.clear_instance(owner);
    assert!(core.is_ready()); // Runtime ingress loss does not reset startup.
}
#[tokio::test]
async fn retired_team_and_plan_rpc_methods_are_not_found() {
    let (_dir, core) = setup();
    core.initialized();
    let owner = Uuid::new_v4();
    let client = core
        .handle(owner, "client.open", json!({"key":"a"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    for method in [
        "member.list",
        "message.list",
        "task.list",
        "board.list",
        "board.history",
        "board.acquire",
        "board.put",
        "board.release",
        "message.send",
        "task.save",
        "member.stop",
        "member.create",
        "member.invoke",
        "plan.get",
    ] {
        let output = core
            .handle(
                owner,
                "rpc.dispatch",
                json!({"client_ref":client,"request":wire::request(1, method, json!({}))}),
            )
            .await
            .unwrap();
        assert_eq!(output["response"]["error"]["code"], -32601, "{method}");
    }
}

#[tokio::test]
async fn blackboard_read_rpc_is_scoped_and_has_no_write_companion() {
    const LIST: &str = "session.blackboard.list";
    async fn open(core: &Core, owner: Uuid) -> Value {
        core.initialized();
        core.handle(owner, "client.open", json!({"key":"board-reader"}))
            .await
            .unwrap()["client_ref"]
            .clone()
    }
    async fn call(core: &Core, owner: Uuid, client: &Value, name: &str, args: Value) -> Value {
        core.handle(
            owner,
            "rpc.dispatch",
            json!({"client_ref":client,"request":wire::request(1,name,args)}),
        )
        .await
        .unwrap()["response"]
            .clone()
    }
    let (_a, a) = setup();
    let (_b, b) = setup();
    let session = {
        let mut storage = a.storage.lock().unwrap();
        let id = storage.create_session(Uuid::new_v4(), "board").unwrap().id;
        storage.set_blackboard_mode(id, true).unwrap();
        storage
            .put_blackboard_entry(id, Uuid::new_v4(), "same key", "only A", 0)
            .unwrap();
        id
    };
    let owner = Uuid::new_v4();
    let ac = open(&a, owner).await;
    let bc = open(&b, owner).await;
    assert!(
        call(&a, owner, &ac, "system.info", json!({})).await["result"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!(LIST))
    );
    let args = json!({"session_id":session});
    assert_eq!(
        call(&a, owner, &ac, LIST, args.clone()).await["result"],
        json!({"session_id":session,"enabled":true,"entries":[{"key":"same key","text":"only A","revision":1}]})
    );
    assert_eq!(
        call(&a, owner, &ac, "team.board.acquire", args.clone()).await["error"]["code"],
        -32601
    );
    assert_eq!(
        call(&a, owner, &ac, "session.goal.get", args.clone()).await["error"]["code"],
        -32601
    );
    assert_eq!(
        call(&a, owner, &ac, "session.progress.get", args.clone()).await["error"]["code"],
        -32601
    );
    assert_eq!(
        call(&b, owner, &bc, LIST, args.clone()).await["error"]["code"],
        wire::NOT_FOUND
    );
    assert_eq!(
        a.handle(
            Uuid::new_v4(),
            "rpc.dispatch",
            json!({"client_ref":ac,"request":wire::request(1,LIST,args.clone())})
        )
        .await
        .unwrap_err()
        .code,
        wire::CLIENT_CLOSED
    );
    assert_eq!(
        call(&a, owner, &ac, "session.blackboard.put", args.clone()).await["error"]["code"],
        -32601
    );
    for (action, readable) in [
        (crate::journal::SessionAction::Archive, true),
        (crate::journal::SessionAction::Delete, false),
    ] {
        a.storage
            .lock()
            .unwrap()
            .apply_session_action(session, Uuid::new_v4(), action)
            .unwrap();
        let reply = call(&a, owner, &ac, LIST, args.clone()).await;
        if readable {
            assert_eq!(reply["result"]["entries"][0]["text"], "only A");
        } else {
            assert_eq!(reply["error"]["code"], wire::NOT_FOUND);
        }
    }
}

#[tokio::test]
async fn batch_notifications_and_durable_create() {
    let (_dir, core) = setup();
    core.initialized();
    let owner = Uuid::new_v4();
    let client = core
        .handle(owner, "client.open", json!({"key":"one"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    let op = Uuid::new_v4();
    let batch = json!([
        wire::request(
            1,
            "session.create",
            json!({"operation_id":op,"title":"test"})
        ),
        wire::notification("system.info", json!({})),
        wire::request(2, "session.list", json!({}))
    ]);
    let output = core
        .handle(
            owner,
            "rpc.dispatch",
            json!({"client_ref":client,"request":batch}),
        )
        .await
        .unwrap();
    assert_eq!(output["response"].as_array().unwrap().len(), 2);
    assert_eq!(
        output["response"][1]["result"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let repeated=core.handle(owner,"rpc.dispatch",json!({"client_ref":client,"request":wire::request(3,"session.create",json!({"operation_id":op,"title":"test"}))})).await.unwrap();
    assert_eq!(
        output["response"][0]["result"]["id"],
        repeated["response"]["result"]["id"]
    );
}

#[tokio::test]
async fn tool_outcome_acknowledgement_is_an_operator_capability() {
    let (_dir, core) = setup();
    let method = "tool.verification.acknowledge";
    let visible = |info: &Value| {
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!(method))
    };
    assert!(visible(
        &core.business("system.info", json!({})).await.unwrap()
    ));
    let other = Uuid::new_v4().to_string();
    let untrusted = core
        .business_with_access("system.info", json!({}), &other, false)
        .await
        .unwrap();
    assert!(!visible(&untrusted));
    let args = json!({"session_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),
        "call_id":Uuid::new_v4(),"primary_event_id":Uuid::new_v4()});
    assert_eq!(
        core.business_with_access(method, args.clone(), &other, false)
            .await
            .unwrap_err()
            .code,
        wire::NOT_FOUND
    );
    assert_eq!(
        core.business(method, args).await.unwrap_err().code,
        wire::NOT_READY
    );
}

#[tokio::test]
async fn model_discovery_capability_requires_a_wired_runtime() {
    let (_dir, core) = setup();
    let info = core.business("system.info", json!({})).await.unwrap();
    let capabilities = info["capabilities"].as_array().unwrap();
    assert!(!capabilities.contains(&json!("team.task.redispatch")));
    assert!(!capabilities.contains(&json!("provider.models.discover")));
}

#[tokio::test]
async fn ingress_info_is_startup_only_and_never_returns_argument_or_env_values() {
    let (_dir, core) = setup();
    let capabilities = |value: &Value| -> Vec<String> {
        value["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    let before = core.business("system.info", json!({})).await.unwrap();
    assert!(!capabilities(&before).contains(&"ingress.info".to_owned()));
    assert!(!capabilities(&before).contains(&"tool.executors.discover".to_owned()));
    assert!(!capabilities(&before).contains(&"ingress.settings.get".to_owned()));
    assert_eq!(
        core.business("ingress.info", json!({}))
            .await
            .unwrap_err()
            .code,
        wire::NOT_READY
    );

    core.configure_ingress(IngressInfo {
        name: "webui".into(),
        command: Some(std::path::PathBuf::from("/opt/plugin with space/run.sh")),
        args_count: 3,
        cwd: Some(std::path::PathBuf::from("/tmp/plugin work")),
        env_allowlist: vec!["PATH".into(), "PA_DEBUG_UI_TOKEN".into()],
    })
    .unwrap();
    let after = core.business("system.info", json!({})).await.unwrap();
    assert!(capabilities(&after).contains(&"ingress.info".to_owned()));

    let info = core.business("ingress.info", json!({})).await.unwrap();
    assert_eq!(info["name"], "webui");
    assert_eq!(info["command"], "/opt/plugin with space/run.sh");
    assert_eq!(info["args_count"], 3);
    assert_eq!(info["cwd"], "/tmp/plugin work");
    assert_eq!(info["env_allowlist"], json!(["PATH", "PA_DEBUG_UI_TOKEN"]));
    assert_eq!(info["restart_required"], true);
    assert_eq!(info["source"], "config");
    assert!(info.get("args").is_none());
    assert!(info.get("env").is_none());
    let rendered = info.to_string();
    assert!(!rendered.contains("--token"));
    assert!(!rendered.contains("secret-value"));
}

#[tokio::test]
async fn ingress_settings_save_is_cas_guarded_and_never_hot_applies() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = Storage::open(&data, dir.path()).unwrap();
    let core = Core::new(store, 1);
    let base = crate::config::IngressConfig::default();
    let owner = crate::ingress_settings::IngressSettings::new(&data, base.clone());
    core.configure_ingress_settings(
        owner.clone(),
        IngressInfo {
            name: base.name.clone(),
            command: base.command.clone(),
            args_count: base.args.len(),
            cwd: base.cwd.clone(),
            env_allowlist: base.env_allowlist.clone(),
        },
        crate::ingress_settings::IngressSource::Config,
        None,
    )
    .unwrap();

    let info = core.business("system.info", json!({})).await.unwrap();
    let capabilities: Vec<_> = info["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for capability in [
        "ingress.settings.get",
        "ingress.settings.save",
        "ingress.settings.reset",
    ] {
        assert!(capabilities.contains(&capability), "missing {capability}");
    }

    let initial = core
        .business("ingress.settings.get", json!({}))
        .await
        .unwrap();
    assert_eq!(initial["source"], "config");
    assert_eq!(initial["revision"], 0);
    assert_eq!(initial["revision_token"], json!({"effective": "0"}));
    assert_eq!(initial["restart_required"], true);
    assert_eq!(initial["current"]["name"], "webui");
    assert_eq!(serde_json::to_value(&base).unwrap(), initial["effective"]);

    let mut next = base.clone();
    next.name = "edited-plugin".into();
    next.command = Some("/opt/plugin with space/run".into());
    next.args = vec!["--safe".into(), "value".into()];
    next.cwd = Some("/tmp/work dir".into());
    next.env_allowlist = vec!["PATH".into(), "HOME".into()];
    next.config = json!({"bind":"127.0.0.1","port":9999});
    let saved = core
        .business(
            "ingress.settings.save",
            json!({"ingress": serde_json::to_value(&next).unwrap(), "expected_revision":0}),
        )
        .await
        .unwrap();
    assert_eq!(saved["source"], "settings");
    assert_eq!(saved["revision"], 1);
    assert_eq!(saved["restart_required"], true);
    assert_eq!(saved["effective"]["name"], "edited-plugin");
    assert_eq!(saved["effective"]["args"], json!(["--safe", "value"]));
    assert_eq!(saved["effective"]["env_allowlist"], json!(["PATH", "HOME"]));
    // The live startup view and ingress.info are unchanged until restart.
    assert_eq!(saved["current"]["name"], "webui");
    let live = core.business("ingress.info", json!({})).await.unwrap();
    assert_eq!(live["name"], "webui");
    assert_eq!(live["args_count"], 0);
    assert!(live.get("args").is_none());
    assert!(live.get("env").is_none());

    let stale = core
        .business(
            "ingress.settings.save",
            json!({"ingress": serde_json::to_value(&base).unwrap(), "expected_revision":0}),
        )
        .await
        .unwrap_err();
    assert_eq!(stale.code, wire::CONFLICT);
    assert_eq!(
        stale.data.as_ref().unwrap()["code"],
        "ingress_settings_revision_mismatch"
    );
    assert_eq!(stale.data.as_ref().unwrap()["current_revision"], 1);

    let mut invalid = next.clone();
    invalid.command = Some("relative/plugin".into());
    let error = core
        .business(
            "ingress.settings.save",
            json!({"ingress": serde_json::to_value(&invalid).unwrap(), "expected_revision":1}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, -32602);
    assert_eq!(error.data.as_ref().unwrap()["section"], "ingress");
    assert_eq!(error.data.as_ref().unwrap()["field"], "command");
    assert_eq!(owner.load().unwrap().unwrap().ingress.name, "edited-plugin");

    let reset = core
        .business("ingress.settings.reset", json!({"expected_revision":1}))
        .await
        .unwrap();
    assert_eq!(reset["source"], "config");
    assert_eq!(reset["revision"], 0);
    assert_eq!(reset["restart_required"], true);
    assert!(reset["effective"].get("command").is_some());
    assert!(owner.load().unwrap().is_none());
    let reset_again = core
        .business("ingress.settings.reset", json!({}))
        .await
        .unwrap();
    assert_eq!(reset_again["source"], "config");
}

fn setup_ingress_settings_overlay(
    revision: u64,
    ingress: &Value,
) -> (tempfile::TempDir, Arc<Core>) {
    use crate::config::IngressConfig;
    use crate::ingress_settings::IngressSettings;
    use std::os::unix::fs::PermissionsExt;

    let (dir, core) = setup();
    let owner = IngressSettings::new(dir.path().join("data"), IngressConfig::default());
    std::fs::write(
        owner.path(),
        serde_json::to_vec(&json!({"version": 1, "revision": revision, "ingress": ingress}))
            .unwrap(),
    )
    .unwrap();
    std::fs::set_permissions(owner.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
    let (boot, source, warning) = owner.startup();
    core.configure_ingress_settings(
        owner,
        IngressInfo {
            name: boot.name,
            command: boot.command,
            args_count: boot.args.len(),
            cwd: boot.cwd,
            env_allowlist: boot.env_allowlist,
        },
        source,
        warning,
    )
    .unwrap();
    (dir, core)
}

#[tokio::test]
async fn ingress_settings_rpc_recovers_only_the_observed_rejected_overlay() {
    let base = crate::config::IngressConfig::default();
    let legacy = json!({"name": "ignored-old-plugin", "env_allowlist": [wire::loopback::ENV]});
    for save in [true, false] {
        let (_dir, core) = setup_ingress_settings_overlay(1, &legacy);

        let observed = core
            .business("ingress.settings.get", json!({}))
            .await
            .unwrap();
        assert_eq!(observed["effective"], serde_json::to_value(&base).unwrap());
        assert_eq!(observed["source"], "config");
        assert_eq!(observed["revision"], 0);
        assert_eq!(observed["rejected_revision"], "1");
        assert_eq!(observed["revision_token"], json!({"rejected": "1"}));
        let stale = core
            .business("ingress.settings.reset", json!({"expected_revision":1}))
            .await
            .unwrap_err();
        assert_eq!(
            stale.data.as_ref().unwrap()["current_revision_token"],
            observed["revision_token"]
        );

        assert_eq!(
            observed["warnings"],
            json!(["ingress_settings_file_reserved_environment"])
        );
        let expected = json!({"rejected": observed["rejected_revision"]});

        let invalid = core
            .business(
                "ingress.settings.save",
                json!({"ingress": legacy, "expected_revision": expected}),
            )
            .await
            .unwrap_err();
        assert_eq!(invalid.code, -32602);
        assert_eq!(
            invalid.data.as_ref().unwrap()["code"],
            "reserved_environment"
        );

        let mut next = base.clone();
        next.name = "replacement".into();
        let changed = if save {
            let saved = core
                .business(
                    "ingress.settings.save",
                    json!({"ingress": next, "expected_revision": expected}),
                )
                .await
                .unwrap();
            assert_eq!(saved["revision"], 2);
            assert_eq!(saved["effective"]["name"], "replacement");
            saved
        } else {
            let reset = core
                .business(
                    "ingress.settings.reset",
                    json!({"expected_revision": expected}),
                )
                .await
                .unwrap();
            assert_eq!(reset["revision"], 0);
            assert_eq!(reset["source"], "config");
            assert!(reset["rejected_revision"].is_null());
            let recreated = core
                .business(
                    "ingress.settings.save",
                    json!({"ingress": next, "expected_revision": 0}),
                )
                .await
                .unwrap();
            assert_eq!(recreated["revision"], 1); // Same number as the rejected overlay.
            recreated
        };
        assert!(changed["rejected_revision"].is_null());
        assert_eq!(changed["current"]["name"], base.name);
        assert_eq!(changed["restart_required"], true);

        let stale = core
            .business(
                "ingress.settings.reset",
                json!({"expected_revision": expected}),
            )
            .await
            .unwrap_err();
        assert_eq!(stale.code, wire::CONFLICT);
        assert_eq!(
            stale.data.as_ref().unwrap()["current_revision"],
            changed["revision"]
        );
        let stale_save = core
            .business(
                "ingress.settings.save",
                json!({"ingress": {"name": "stale"}, "expected_revision": expected}),
            )
            .await
            .unwrap_err();
        assert_eq!(stale_save.code, wire::CONFLICT);
        assert_eq!(
            stale_save.data.as_ref().unwrap()["current_revision_token"],
            changed["revision_token"]
        );
        let current = core
            .business("ingress.settings.get", json!({}))
            .await
            .unwrap();
        assert_eq!(current["effective"]["name"], "replacement");
    }
}

#[tokio::test]
async fn ingress_settings_rpc_keeps_exact_cas_after_large_rejected_overlay_recovery() {
    let (_dir, core) = setup_ingress_settings_overlay(
        9_007_199_254_740_991,
        &json!({"env_allowlist": [wire::loopback::ENV]}),
    );
    let rejected = core
        .business("ingress.settings.get", json!({}))
        .await
        .unwrap();
    assert_eq!(
        rejected["revision_token"],
        json!({"rejected": "9007199254740991"})
    );
    let recovered = core
        .business(
            "ingress.settings.save",
            json!({"ingress": {"name": "recovered"}, "expected_revision": rejected["revision_token"]}),
        )
        .await
        .unwrap();
    assert_eq!(recovered["revision"].as_u64(), Some(9_007_199_254_740_992));
    assert_eq!(
        recovered["revision_token"],
        json!({"effective": "9007199254740992"})
    );
    assert!(recovered["rejected_revision"].is_null());

    let mut latest = core
        .business("ingress.settings.get", json!({}))
        .await
        .unwrap();
    assert_eq!(latest, recovered);
    for (name, revision) in [
        ("first", 9_007_199_254_740_993u64),
        ("second", 9_007_199_254_740_994),
    ] {
        latest = core
            .business(
                "ingress.settings.save",
                json!({"ingress": {"name": name}, "expected_revision": latest["revision_token"]}),
            )
            .await
            .unwrap();
        assert_eq!(latest["effective"]["name"], name);
        assert_eq!(latest["revision"].as_u64(), Some(revision));
        assert_eq!(
            latest["revision_token"],
            json!({"effective": revision.to_string()})
        );
    }
    let reset = core
        .business(
            "ingress.settings.reset",
            json!({"expected_revision": latest["revision_token"]}),
        )
        .await
        .unwrap();
    assert_eq!(reset["source"], "config");
    assert_eq!(reset["revision"], 0);
    assert_eq!(reset["revision_token"], json!({"effective": "0"}));
}

#[tokio::test]
async fn ingress_settings_rpc_can_reset_but_not_increment_max_revision() {
    let (_dir, core) = setup_ingress_settings_overlay(
        u64::MAX - 1,
        &json!({"config": {"token_env": wire::loopback::ENV}}),
    );
    let rejected = core
        .business("ingress.settings.get", json!({}))
        .await
        .unwrap();
    let saved = core
        .business(
            "ingress.settings.save",
            json!({"ingress": {"name": "at-limit"}, "expected_revision": rejected["revision_token"]}),
        )
        .await
        .unwrap();
    assert_eq!(saved["revision"].as_u64(), Some(u64::MAX));
    assert_eq!(
        saved["revision_token"],
        json!({"effective": "18446744073709551615"})
    );
    let overflow = core
        .business(
            "ingress.settings.save",
            json!({"ingress": {"name": "overflow"}, "expected_revision": saved["revision_token"]}),
        )
        .await
        .unwrap_err();
    assert_eq!(overflow.code, wire::STORAGE_ERROR);
    let current = core
        .business("ingress.settings.get", json!({}))
        .await
        .unwrap();
    assert_eq!(current, saved);
    let reset = core
        .business(
            "ingress.settings.reset",
            json!({"expected_revision": current["revision_token"]}),
        )
        .await
        .unwrap();
    assert_eq!(reset["source"], "config");
    assert_eq!(reset["revision_token"], json!({"effective": "0"}));
}

#[tokio::test]
async fn m5a_core_drain_budget_covers_coordinator_providers() {
    let (_dir, core) = setup();
    core.recover_team_dispatches().await.unwrap();
    core.activate_services().unwrap();
    core.start_team_coordinator().await.unwrap();
    core.mark_initialized().unwrap();
    let coordinator = core.team_coordinator.get().unwrap();
    coordinator.install_pending_provider_for_test().await;
    core.begin_shutdown();
    let start = std::time::Instant::now();
    core.drain_runtime(std::time::Duration::from_millis(50))
        .await;
    assert!(
        start.elapsed() < std::time::Duration::from_secs(1),
        "core drain ignored coordinator budget: {:?}",
        start.elapsed()
    );
}

#[test]
fn m5a_team_run_registry_retains_early_exit_for_recovery() {
    let runs = crate::runtime::ActiveRunRegistry::new();
    let run_id = Uuid::new_v4();
    assert!(runs.register(
        run_id,
        Uuid::new_v4(),
        Uuid::new_v4(),
        None,
        tokio_util::sync::CancellationToken::new()
    ));
    assert!(runs.active(run_id).is_some());
    assert_eq!(
        runs.begin_shutdown(),
        1,
        "an early/finalizer failure must not hide the active run from recovery"
    );
}

#[tokio::test]
async fn m5a_finalizer_failure_retains_run_and_emits_recovery_required() {
    let (_dir, core) = setup();
    core.recover_team_dispatches().await.unwrap();
    core.mark_initialized().unwrap();
    core.start_team_coordinator().await.unwrap();
    core.team_dispatch_ready
        .store(true, std::sync::atomic::Ordering::Release);
    core.team_coordinator
        .get()
        .unwrap()
        .set_readiness(true, true);
    assert!(core.team_dispatch_ready());
    let mut events = core.events.subscribe();
    let session = Uuid::new_v4();
    let member = Uuid::new_v4();
    let run = Uuid::new_v4();
    assert!(core.team_runs.register(
        run,
        session,
        member,
        None,
        tokio_util::sync::CancellationToken::new(),
    ));
    let result = core
        .finalize_member_failure(
            session,
            run,
            member,
            crate::core::MemberFailureFinalization {
                kind: "protocol".into(),
                code: "injected_finalizer_failure".into(),
                http_status: None,
                progress: None,
            },
        )
        .await;
    assert!(result.is_err(), "the missing run must fail finalization");
    assert!(core.team_runs.active(run).is_some());
    assert!(!core.team_dispatch_ready());
    assert!(!core.team_coordinator.get().unwrap().is_dispatch_ready());
    assert!(core.completion_read_ready());
    let event = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event["method"], "team.activity");
    assert_eq!(event["params"]["kind"], "recovery_required");
    assert_eq!(event["params"]["status"], "finalizer_failed");
    assert_eq!(event["params"]["run_id"], run.to_string());
    assert_eq!(core.team_runs.begin_shutdown(), 1);
}

#[tokio::test]
async fn team_wake_capabilities_are_storage_bound_and_runtime_independent() {
    let (dir, core) = setup();
    let fresh = core.business("system.info", json!({})).await.unwrap();
    assert_eq!(fresh["team"]["message_wake"], false);
    assert_eq!(fresh["team"]["completion_wake"], false);
    assert_eq!(fresh["team"]["manual_completion_wake"], false);
    assert_eq!(fresh["team"]["task_invoke"], false);
    assert!(
        !fresh["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.completion.wake"))
    );
    assert!(
        !fresh["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.message.wake"))
    );
    assert!(!core.message_wake_ready());

    core.recover_team_dispatches().await.unwrap();
    let recovered = core.business("system.info", json!({})).await.unwrap();
    assert_eq!(recovered["team"]["message_wake"], true);
    assert_eq!(recovered["team"]["completion_wake"], true);
    assert_eq!(recovered["team"]["manual_completion_wake"], true);
    assert_eq!(recovered["team"]["task_invoke"], false);
    assert!(
        recovered["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.completion.wake"))
    );
    assert!(
        recovered["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.message.wake"))
    );
    assert!(core.runtime.get().is_none());
    assert!(
        recovered["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("session.input.documents.page"))
    );
    assert!(recovered.get("document_upload_limits").is_none());
    assert!(
        recovered["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!(document_uploads::SOURCE))
    );
    let session = core
        .storage
        .lock()
        .unwrap()
        .create_session(Uuid::new_v4(), "wake capability")
        .unwrap()
        .id;
    let documents = core
        .business(
            "session.input.documents.page",
            json!({"session_id":session}),
        )
        .await
        .unwrap();
    assert_eq!(documents, json!({"items":[],"next_cursor":null}));
    core.storage.lock().unwrap().ensure_team(session).unwrap();
    let view = core
        .business("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(view["capabilities"]["message_wake"], true);
    assert_eq!(view["capabilities"]["completion_wake"], true);
    assert_eq!(view["capabilities"]["manual_completion_wake"], true);
    assert_eq!(view["capabilities"]["task_invoke"], false);
    assert_eq!(view["capabilities"]["await"], false);
    assert_eq!(view["capabilities"]["auto_wake"], false);

    let db_path = dir.path().join("data/storage.sqlite3");
    let header = rusqlite::Connection::open(&db_path).unwrap();
    header.pragma_update(None, "user_version", 12).unwrap();
    drop(header);
    assert!(!core.message_wake_ready());
    let old_schema = core.business("system.info", json!({})).await.unwrap();
    assert_eq!(old_schema["team"]["message_wake"], false);
    assert_eq!(old_schema["team"]["completion_wake"], false);
    assert_eq!(old_schema["team"]["manual_completion_wake"], false);
    assert!(
        !old_schema["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.completion.wake"))
    );
    assert!(
        !old_schema["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.message.wake"))
    );
    let header = rusqlite::Connection::open(&db_path).unwrap();
    header.pragma_update(None, "user_version", 13).unwrap();
    drop(header);
    assert!(core.message_wake_ready());
    assert!(!core.completion_wake_ready());
    let v13 = core.business("system.info", json!({})).await.unwrap();
    assert_eq!(v13["team"]["message_wake"], true);
    assert_eq!(v13["team"]["completion_wake"], false);
    assert_eq!(v13["team"]["manual_completion_wake"], false);
    assert!(
        !v13["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.completion.wake"))
    );
    let header = rusqlite::Connection::open(&db_path).unwrap();
    header.pragma_update(None, "user_version", 14).unwrap();
    drop(header);
    assert!(core.completion_wake_ready());
    assert!(!core.manual_completion_wake_ready());
    let v14 = core.business("system.info", json!({})).await.unwrap();
    assert_eq!(v14["team"]["completion_wake"], true);
    assert_eq!(v14["team"]["manual_completion_wake"], false);
    let header = rusqlite::Connection::open(&db_path).unwrap();
    header.pragma_update(None, "user_version", 15).unwrap();
    drop(header);
    assert!(core.manual_completion_wake_ready());

    core.stopping
        .store(true, std::sync::atomic::Ordering::Release);
    assert!(!core.message_wake_ready());
    let stopped = core.business("system.info", json!({})).await.unwrap();
    assert_eq!(stopped["team"]["message_wake"], false);
    assert_eq!(stopped["team"]["completion_wake"], false);
    assert_eq!(stopped["team"]["manual_completion_wake"], false);
    assert!(
        !stopped["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.completion.wake"))
    );
    assert!(
        !stopped["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.message.wake"))
    );
    core.stopping
        .store(false, std::sync::atomic::Ordering::Release);
    assert!(core.message_wake_ready());
    assert!(core.completion_wake_ready());
    assert!(core.manual_completion_wake_ready());
    core.storage.lock().unwrap().deny_schema_version_pragma();
    assert!(!core.message_wake_ready());
    assert!(!core.completion_wake_ready());
    assert!(!core.manual_completion_wake_ready());
    let broken = core.business("system.info", json!({})).await.unwrap();
    assert_eq!(broken["team"]["message_wake"], false);
    assert_eq!(broken["team"]["completion_wake"], false);
    assert_eq!(broken["team"]["manual_completion_wake"], false);
    assert!(
        !broken["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.completion.wake"))
    );
    assert_eq!(broken["team"]["persistence"], "sqlite_v0");
    assert!(
        !broken["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("team.message.wake"))
    );
    let broken_view = core
        .business("team.get", json!({"session_id":session}))
        .await
        .unwrap();
    assert_eq!(broken_view["capabilities"]["message_wake"], false);
    assert_eq!(broken_view["capabilities"]["completion_wake"], false);
    assert_eq!(broken_view["capabilities"]["manual_completion_wake"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_commit_notify_failure_leaves_durable_retryable_message() {
    use axum::routing::post;
    use std::sync::atomic::AtomicUsize;
    let requests = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new().route(
        "/chat/completions",
        post({
            let requests = requests.clone();
            move |axum::Json(_body): axum::Json<Value>| {
                let requests = requests.clone();
                async move {
                    requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let event = json!({"id":"mock","model":"notify-test","choices":[{"index":0,
                        "delta":{"role":"assistant","content":"wake turn"},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}});
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        format!("data: {event}\n\ndata: [DONE]\n\n"),
                    )
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "notify retry")
        .unwrap()
        .id;
    let team = store.ensure_team(session).unwrap();
    let member = store
        .create_member(session, "alpha", None, "alpha")
        .unwrap();
    let core = Core::new(store, 4);
    let config = ProviderConfig {
        profile: crate::providers::chat::Profile::OpenAi,
        base_url: format!("http://{address}"),
        model: "notify-test".into(),
        ..ProviderConfig::default()
    };
    let provider = Arc::new(
        crate::providers::chat::ChatClient::new(config.clone(), "local-test-key".into()).unwrap(),
    );
    core.configure_runtime(
        Arc::new(ToolHost::new(&workspace, crate::tools::ToolSettings::default()).unwrap()),
        Some(provider),
        Some(config),
        RuntimeSettings::default(),
    )
    .await
    .unwrap();
    core.initialized();
    let operation = Uuid::new_v4();
    let params = json!({"session_id":session,"sender_member_id":member.id,
        "recipient_member_id":team.leader_member_id,"content":"durable",
        "operation_id":operation});
    core.runtime().unwrap().fail_next_team_message_notify();
    let accepted = core
        .business("team.message.send", params.clone())
        .await
        .unwrap();
    assert_eq!(accepted["id"], json!(operation));
    let snapshot = { core.storage.lock().unwrap().list_inputs(session).unwrap() };
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].id, operation);
    assert_eq!(snapshot[0].origin, crate::journal::InputOrigin::TeamMessage);
    assert!(snapshot[0].consumed_by.is_none());
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 0);
    let retried = core.business("team.message.send", params).await.unwrap();
    assert_eq!(retried["id"], json!(operation));
    for _ in 0..300 {
        let consumed = {
            core.storage
                .lock()
                .unwrap()
                .list_inputs(session)
                .unwrap()
                .first()
                .is_some_and(|input| input.consumed_by.is_some())
        };
        if consumed && requests.load(std::sync::atomic::Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    let again = core
        .business(
            "team.message.send",
            json!({"session_id":session,"sender_member_id":member.id,
                "recipient_member_id":team.leader_member_id,"content":"durable",
                "operation_id":operation}),
        )
        .await
        .unwrap();
    assert_eq!(again["id"], json!(operation));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        requests.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the same operation must not create a second turn"
    );
    core.shutdown();
    core.drain_runtime(std::time::Duration::from_secs(2)).await;
    server.abort();
    let _ = server.await;
}

#[test]
fn member_prompts_do_not_claim_every_tool_is_read_only() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let core = std::fs::read_to_string(root.join("src/core.rs")).unwrap();
    let coordinator =
        std::fs::read_to_string(root.join("src/runtime/team_coordinator.rs")).unwrap();
    for (name, source) in [("core", core), ("coordinator", coordinator)] {
        assert!(
            !source.contains("Use only the exposed read-only workspace tools"),
            "{name} still has the blanket read-only member prompt"
        );
    }
}

pub(super) async fn dispatch(
    core: &Core,
    instance: Uuid,
    client_ref: Uuid,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let forwarded = core
        .handle(
            instance,
            "rpc.dispatch",
            json!({
                "client_ref": client_ref,
                "request": wire::request("rpc-test", method, params),
            }),
        )
        .await?;
    let response = forwarded["response"].clone();
    if let Some(error) = response.get("error") {
        return Err(serde_json::from_value(error.clone()).unwrap());
    }
    Ok(response["result"].clone())
}
