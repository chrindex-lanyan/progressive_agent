use super::*;
use crate::images::ImageSource;

pub(crate) async fn assert_image_evidence(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    bytes: &[u8],
) {
    assert_eq!(runtime.replay(session).await.unwrap()["replayable"], true);
    let transcript = runtime.transcript(session, 0, 128).await.unwrap();
    assert!(!transcript.to_string().contains("image_inputs"));
    assert!(!transcript.to_string().contains("data_base64"));
    let user = transcript["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item.get("images").is_some())
        .unwrap();
    assert_eq!(
        user["images"][0]["asset"],
        json!(crate::images::reference(bytes))
    );
    let store = runtime.store.lock().unwrap();
    let events = all_events(&store, session).unwrap();
    let event = events
        .iter()
        .find(|event| event.kind == "user.message" && event.payload.get("images").is_some())
        .unwrap();
    assert!(event.payload.get("message").is_none());
    let full = message_from(&store, event).unwrap();
    for variant in 0..5 {
        let mut changed = event.clone();
        changed
            .payload
            .as_object_mut()
            .unwrap()
            .remove("message_asset");
        changed.payload["message"] = full.clone();
        match variant {
            0 => {
                changed.payload["message"]
                    .as_object_mut()
                    .unwrap()
                    .remove("image_inputs");
            }
            1 => {
                changed.payload.as_object_mut().unwrap().remove("images");
            }
            2 => changed.payload["images"][0]["width"] = json!(4),
            3 => changed.payload["message"]["image_inputs"][0]["data_base64"] = json!("AA=="),
            _ => changed.payload["origin"] = json!("operator_verification"),
        }
        assert!(
            message_from(&store, &changed).is_err(),
            "mutation {variant}"
        );
    }
}

async fn enable_vision(f: &mut Fixture) {
    let mut config = f.runtime.provider_config.clone().unwrap();
    config.vision_enabled = true;
    let client = Arc::new(ChatClient::new(config.clone(), "loopback-test-only".into()).unwrap());
    f.runtime.shutdown();
    let (events, _) = broadcast::channel(256);
    f.runtime = RuntimeService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        Some(client),
        Some(config),
        f.runtime.live_settings(),
        events,
    );
    f.runtime.recover().await.unwrap();
}

#[tokio::test]
async fn compaction_preserves_the_original_user_image_between_replayable_summaries() {
    for manual in [false, true] {
        compact_around_image(manual).await;
    }
}

async fn compact_around_image(manual: bool) {
    let mut f = fixture(
        vec![
            calls(&[("read", "file.read", json!({"path":"source.txt"}))]),
            text("saw the image"),
            l2_reply("BEFORE IMAGE"),
            text("first step"),
            l2_reply("AFTER IMAGE"),
            text("second step"),
            text("reopened"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(128_000),
            compaction: crate::compaction::CompactionSettings {
                l1_min_result_bytes: 2048,
                l1_preview_bytes: 2048,
                l1_keep_recent_messages: 2,
                soft_trigger_pct: Some(25),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    enable_vision(&mut f).await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    f.runtime
        .append(
            f.session,
            "user.message",
            old_user_payload("first old message ".repeat(550)),
        )
        .await
        .unwrap();
    let bytes = crate::images::tests::png_bytes(2, 3, false);
    std::fs::write(f.workspace.join("picture.png"), &bytes).unwrap();
    std::fs::write(f.workspace.join("source.txt"), "tool source\n".repeat(750)).unwrap();
    f.runtime.activate();
    f.runtime
        .submit_with_images(
            f.session,
            Uuid::new_v4(),
            "describe this picture".into(),
            vec![ImageSource {
                path: "picture.png".into(),
            }],
        )
        .await
        .unwrap();
    done(&f).await;
    std::fs::write(f.workspace.join("picture.png"), b"changed").unwrap();
    for message in [
        "second old message ".repeat(6700),
        "recent one".into(),
        "recent two".into(),
    ] {
        f.runtime
            .append(f.session, "user.message", old_user_payload(message))
            .await
            .unwrap();
    }
    for _ in 0..2 {
        if manual {
            f.runtime.queue_compact(f.session).await.unwrap();
        }
        submit(&f).await;
        done(&f).await;
    }
    reopen_fixture(&mut f).await;
    submit(&f).await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 7, "manual={manual}");
    for i in [2, 4] {
        let summary = requests[i].to_string();
        assert!(!summary.contains("describe this picture"));
        assert!(!summary.contains("image_inputs"));
        assert!(!summary.contains("data:image/"));
    }
    let original = &requests[0]["messages"][2];
    assert!(original["content"][1]["image_url"]["url"].is_string());
    // Preserve the tool preview on the first pass, then use it in the second summary.
    for i in [3, 4] {
        assert!(
            requests[i]
                .to_string()
                .contains(crate::compaction::TRUNCATION_PREFIX)
        );
    }
    for i in [3, 5, 6] {
        let messages = &requests[i]["messages"];
        assert!(messages[1].to_string().contains("BEFORE IMAGE"));
        assert_eq!(&messages[2], original);
        if i >= 5 {
            assert!(messages[3].to_string().contains("AFTER IMAGE"));
            assert!(!messages.to_string().contains("old message"));
        }
    }
    assert_image_evidence(&f.runtime, f.session, &bytes).await;
}

#[tokio::test]
async fn image_input_chat_queued_retry_file_change_and_tool_turn_keep_original() {
    let mut f = fixture(
        vec![
            calls(&[("read", "file.read", json!({"path":"source.txt"}))]),
            text("looked at original"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
    )
    .await;
    enable_vision(&mut f).await;
    let bytes = crate::images::tests::png_bytes(2, 3, false);
    std::fs::write(f.workspace.join("picture.bin"), &bytes).unwrap();
    std::fs::write(f.workspace.join("source.txt"), "tool source").unwrap();
    let operation = Uuid::new_v4();
    let sources = vec![ImageSource {
        path: "picture.bin".into(),
    }];
    let first = f
        .runtime
        .submit_with_images(f.session, operation, "describe".into(), sources.clone())
        .await
        .unwrap();
    assert_eq!(
        first["input"]["images"][0]["asset"],
        json!(crate::images::reference(&bytes))
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
    std::fs::write(
        f.workspace.join("picture.bin"),
        b"changed original is not even an image",
    )
    .unwrap();
    f.runtime.activate();
    let retry = f
        .runtime
        .submit_with_images(f.session, operation, "describe".into(), sources)
        .await
        .unwrap();
    assert_eq!(retry["input"]["id"], first["input"]["id"]);
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let find = |body: &Value| {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "user" && m["content"].is_array())
            .unwrap()["content"][1]
            .clone()
    };
    assert_eq!(find(&requests[0]), find(&requests[1]));
    use base64::Engine;
    assert_eq!(
        find(&requests[0])["image_url"]["url"],
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        )
    );
    assert_image_evidence(&f.runtime, f.session, &bytes).await;
    assert_eq!(
        f.runtime
            .store
            .lock()
            .unwrap()
            .list_inputs(f.session)
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn image_input_disabled_model_rejects_before_file_read_or_enqueue() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let error = f
        .runtime
        .submit_with_images(
            f.session,
            Uuid::new_v4(),
            "describe".into(),
            vec![ImageSource {
                path: "does-not-exist.png".into(),
            }],
        )
        .await
        .unwrap_err();
    assert!(error.message.contains("not activated"));
    assert!(
        f.runtime
            .store
            .lock()
            .unwrap()
            .list_inputs(f.session)
            .unwrap()
            .is_empty()
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[test]
#[cfg(target_os = "linux")]
fn image_input_source_obeys_workspace_confinement_protected_paths_and_byte_limit() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let bytes = crate::images::tests::png_bytes(2, 3, false);
    std::fs::write(workspace.join("valid.bin"), &bytes).unwrap();
    std::fs::write(root.path().join("outside.png"), &bytes).unwrap();
    symlink(
        root.path().join("outside.png"),
        workspace.join("escape.png"),
    )
    .unwrap();
    std::fs::create_dir(workspace.join(".git")).unwrap();
    std::fs::write(workspace.join(".git/secret.png"), &bytes).unwrap();
    std::fs::write(
        workspace.join("large.png"),
        vec![0; crate::images::MAX_IMAGE_BYTES + 1],
    )
    .unwrap();
    let host = ToolHost::new(&workspace, ToolSettings::default()).unwrap();
    assert_eq!(
        host.read_image_source(&ImageSource {
            path: "valid.bin".into()
        })
        .unwrap(),
        bytes
    );
    assert_eq!(
        host.read_image_source(&ImageSource {
            path: root.path().join("outside.png").to_str().unwrap().into(),
        })
        .unwrap(),
        bytes
    );
    for path in [
        "../outside.png",
        "escape.png",
        ".git/secret.png",
        "large.png",
        ".",
        "missing.png",
    ] {
        assert!(
            host.read_image_source(&ImageSource { path: path.into() })
                .is_err(),
            "{path}"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn image_upload_submit_mixed_sources_keeps_bytes_and_durable_retry() {
    use crate::{
        clients::ClientRegistry,
        history_access::HistoryAccess,
        image_uploads::{BeginArgs, ChunkArgs, Owner},
        images::InputImageSource,
    };
    use base64::Engine as _;
    use std::sync::atomic::AtomicBool;

    let mut f = fixture(
        vec![text("saw both original images")],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
    )
    .await;
    enable_vision(&mut f).await;

    let mut clients = ClientRegistry::new(2);
    let client = clients.open(Uuid::new_v4(), "upload-test").unwrap();
    let owner = Owner {
        client,
        clients: Arc::new(Mutex::new(clients)),
        history: Arc::new(HistoryAccess::default()),
        stopping: Arc::new(AtomicBool::new(false)),
    };
    let bytes = crate::images::tests::png_bytes(2, 3, false);
    let path_bytes = crate::images::tests::png_bytes(3, 2, false);
    let reference = crate::images::reference(&bytes);
    let begin: BeginArgs = serde_json::from_value(json!({
        "session_id":f.session,"upload_id":Uuid::new_v4(),"bytes":bytes.len(),"sha256":reference.sha256
    })).unwrap();
    let request = begin.request().unwrap();
    owner.begin(request, begin, || Ok(())).unwrap();
    for (offset, part) in [(0, &bytes[..10]), (0, &bytes[..10]), (10, &bytes[10..])] {
        let chunk: ChunkArgs = serde_json::from_value(json!({
            "session_id":f.session,"upload_id":request.upload_id,"offset":offset,
            "data_base64":base64::engine::general_purpose::STANDARD.encode(part)
        }))
        .unwrap();
        owner.chunk(chunk).unwrap();
    }
    let ready = owner.finish(request).await.unwrap();
    assert_eq!(ready["state"], "ready");
    assert_eq!(ready["sha256"], reference.sha256);
    assert_eq!(ready["width"], 2);
    let workspace_id = f
        .runtime
        .store
        .lock()
        .unwrap()
        .get_session(f.session)
        .unwrap()
        .workspace_id;
    let asset = f
        ._temp
        .path()
        .join("data/assets")
        .join(workspace_id.to_string())
        .join(&reference.sha256);
    assert!(!asset.exists());
    assert!(f.mock.requests.lock().unwrap().is_empty());

    let sources = vec![
        InputImageSource::upload(request.upload_id),
        ImageSource {
            path: "workspace.png".into(),
        }
        .into(),
    ];
    let refused = f
        .runtime
        .submit_image_sources(
            f.session,
            Uuid::new_v4(),
            "describe".into(),
            sources.clone(),
            Some(owner.clone()),
        )
        .await
        .unwrap_err();
    assert_eq!(
        refused.data.unwrap()["code"],
        "image_upload_submit_rejected"
    );
    assert!(!asset.exists());
    assert_eq!(owner.status(request).unwrap()["state"], "ready");

    std::fs::write(f.workspace.join("workspace.png"), &path_bytes).unwrap();
    let operation = Uuid::new_v4();
    let first = f
        .runtime
        .submit_image_sources(
            f.session,
            operation,
            "describe".into(),
            sources.clone(),
            Some(owner.clone()),
        )
        .await
        .unwrap();
    assert_eq!(
        first["input"]["images"][0]["source"],
        json!({"upload_id":request.upload_id})
    );
    assert_eq!(
        first["input"]["images"][1]["source"],
        json!({"path":"workspace.png"})
    );
    assert_eq!(std::fs::read(&asset).unwrap(), bytes);
    assert!(owner.status(request).is_err());
    assert!(
        f.runtime
            .store
            .lock()
            .unwrap()
            .image_upload_was_used(request.upload_id)
            .unwrap()
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());

    f.runtime.activate();
    let retry = f
        .runtime
        .submit_image_sources(
            f.session,
            operation,
            "describe".into(),
            sources.clone(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(retry["input"]["id"], first["input"]["id"]);
    done(&f).await;
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let content = requests[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "user" && message["content"].is_array())
            .unwrap()["content"]
            .as_array()
            .unwrap();
        for (index, data) in [&bytes, &path_bytes].into_iter().enumerate() {
            assert_eq!(
                content[index + 1]["image_url"]["url"],
                format!(
                    "data:image/png;base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(data)
                )
            );
        }
    }
    assert_image_evidence(&f.runtime, f.session, &bytes).await;
    reopen_fixture(&mut f).await;
    let retry = f
        .runtime
        .submit_image_sources(f.session, operation, "describe".into(), sources, None)
        .await
        .unwrap();
    assert_eq!(retry["input"]["id"], first["input"]["id"]);
    assert_eq!(retry["queued"], false);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn dropped_image_upload_submit_keeps_worker_leases_until_settlement() {
    use crate::{
        clients::ClientRegistry,
        history_access::HistoryAccess,
        image_uploads::Owner,
        images::InputImageSource,
        runtime::controls::image_submit_worker_pause::{self, Stage},
    };

    let mut f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let mut config = f.runtime.provider_config.clone().unwrap();
    config.vision_enabled = true;
    let client = Arc::new(ChatClient::new(config.clone(), "loopback-test-only".into()).unwrap());
    f.runtime.shutdown();
    let (events, _) = broadcast::channel(256);
    f.runtime = RuntimeService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        Some(client),
        Some(config),
        f.runtime.live_settings(),
        events,
    );
    f.runtime.recover().await.unwrap();

    let mut clients = ClientRegistry::new(2);
    let client = clients.open(Uuid::new_v4(), "worker-lease-test").unwrap();
    let owner = Owner {
        client,
        clients: Arc::new(Mutex::new(clients)),
        history: Arc::new(HistoryAccess::default()),
        stopping: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    for stage in [Stage::Paths, Stage::Commit] {
        let session = f.session;
        let operation = Uuid::new_v4();
        let (reached, release) = image_submit_worker_pause::install(session, stage);
        let request = tokio::spawn({
            let runtime = f.runtime.clone();
            let owner = owner.clone();
            async move {
                runtime
                    .submit_image_sources(
                        session,
                        operation,
                        "describe".into(),
                        vec![InputImageSource::upload(Uuid::new_v4())],
                        Some(owner),
                    )
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), reached)
            .await
            .unwrap()
            .unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert!(f.runtime.workspace_gate.begin_change().is_err());
        assert!(owner.reserve_submit(session, operation).is_err());
        release.send(()).unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(lease) = owner.reserve_submit(session, operation) {
                    drop(lease);
                    if let Ok(change) = f.runtime.workspace_gate.begin_change() {
                        drop(change);
                        break;
                    }
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    assert!(
        f.runtime
            .store
            .lock()
            .unwrap()
            .list_inputs(f.session)
            .unwrap()
            .is_empty()
    );
}
