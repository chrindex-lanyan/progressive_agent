use super::*;
use crate::history_access::HistoryAccess;
use crate::root_images::RootImageRecord;

pub(crate) fn attach(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    root: &std::path::Path,
) -> (Arc<HistoryAccess>, crate::workspace_roots::RootGrant) {
    attach_with_image_permission(runtime, session, root, true)
}

pub(crate) fn attach_with_image_permission(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    root: &std::path::Path,
    image_read: bool,
) -> (Arc<HistoryAccess>, crate::workspace_roots::RootGrant) {
    let access = install_image_authority(runtime);
    let workspace = runtime
        .store
        .lock()
        .unwrap()
        .get_session(session)
        .unwrap()
        .workspace_id;
    let prepared = access
        .roots()
        .unwrap()
        .prepare_scoped_with_reads(
            workspace,
            root.to_str().unwrap(),
            crate::workspace_roots::RootScope::Read,
            false,
            image_read,
        )
        .unwrap();
    let grant = access
        .grant_root(
            Uuid::new_v4(),
            workspace,
            session,
            prepared,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    (access, grant)
}

fn install_image_authority(runtime: &Arc<RuntimeService>) -> Arc<HistoryAccess> {
    // Production installs one authority before the first request. Reuse the
    // actual OnceCell owner instead of granting on an uninstalled new Arc.
    runtime.history_access.get().cloned().unwrap_or_else(|| {
        let (sender, _) = broadcast::channel(64);
        let access = Arc::new(HistoryAccess::new(sender));
        access.install_roots(runtime.tools.clone());
        runtime.install_history_access(access.clone());
        runtime.history_access.get().unwrap().clone()
    })
}

pub(crate) fn with_vision(runtime: &Arc<RuntimeService>) -> Arc<RuntimeService> {
    runtime.shutdown();
    let mut config = runtime.provider_config.clone().unwrap();
    config.vision_enabled = true;
    let client = Arc::new(ChatClient::new(config.clone(), "loopback-test-only".into()).unwrap());
    let (events, _) = broadcast::channel(64);
    RuntimeService::new(
        runtime.store.clone(),
        runtime.tools.clone(),
        Some(client),
        Some(config),
        runtime.live_settings(),
        events,
    )
}

fn vision(f: &mut Fixture) {
    f.runtime = with_vision(&f.runtime);
}

async fn image_fixture(
    budget: usize,
) -> (
    Fixture,
    std::path::PathBuf,
    Arc<HistoryAccess>,
    crate::workspace_roots::RootGrant,
) {
    let mut f = fixture(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(budget),
            ..Default::default()
        },
    )
    .await;
    vision(&mut f);
    f.runtime.recover().await.unwrap();
    let root = f._temp.path().join("attached");
    std::fs::create_dir(&root).unwrap();
    let (access, grant) = attach(&f.runtime, f.session, &root);
    (f, root, access, grant)
}

// The fixture names every provenance identity and source/normalized-image pair.
#[allow(clippy::too_many_arguments)]
fn record(
    f: &Fixture,
    grant: &crate::workspace_roots::RootGrant,
    run: Uuid,
    step: Uuid,
    call: Uuid,
    result: Uuid,
    source: &[u8],
    normalized: &[u8],
    info: crate::images::ImageInfo,
) -> RootImageRecord {
    RootImageRecord {
        version: 1,
        workspace_id: f
            .runtime
            .store
            .lock()
            .unwrap()
            .get_session(f.session)
            .unwrap()
            .workspace_id,
        session_id: f.session,
        root: grant.source.clone(),
        path: "picture.png".into(),
        run_id: run,
        step_id: step,
        call_id: call,
        primary_result_event_id: result,
        source_sha256: digest(source),
        source_bytes: source.len() as u64,
        normalized_sha256: digest(normalized),
        normalized_bytes: normalized.len() as u64,
        media_type: info.media_type.into(),
        width: info.width,
        height: info.height,
    }
}

pub(crate) fn assert_private_evidence(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    normalized: &[u8],
) {
    let store = runtime.store.lock().unwrap();
    let history = all_events(&store, session).unwrap();
    let results: Vec<_> = history
        .iter()
        .filter(|event| event.payload.get("root_image").is_some())
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].kind, "tool.result");
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "audit.note" && event.payload["version"] == 7)
            .count(),
        1
    );
    assert!(
        store
            .read_asset(&crate::images::reference(normalized))
            .is_err()
    );
    assert!(
        !history
            .iter()
            .any(|event| event.payload.to_string().contains("data_base64"))
    );
    assert!(
        history
            .iter()
            .filter(|event| event.payload.get("root_image_projection").is_some())
            .all(|event| event.payload.get("request_body_asset").is_none())
    );
}

#[tokio::test]
async fn root_image_primary_workspace_needs_no_grant_and_reopens_frozen_bytes() {
    use base64::Engine as _;
    let mut f = fixture(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
    )
    .await;
    vision(&mut f);
    f.runtime.recover().await.unwrap();
    install_image_authority(&f.runtime);
    let picture = f.workspace.join("picture.png");
    let source = crate::images::tests::png_bytes(2, 3, false);
    let (normalized, _) = crate::images::normalize_private(&source).unwrap();
    std::fs::write(&picture, &source).unwrap();
    f.mock.replies.lock().unwrap().extend([
        calls(&[("image", "root.image.read", json!({"path":"picture.png"}))]),
        text("primary image seen"),
    ]);
    f.runtime.activate();
    f.runtime
        .submit(
            f.session,
            Uuid::new_v4(),
            "inspect the workspace image".into(),
        )
        .await
        .unwrap();
    done(&f).await;
    let base64 = base64::engine::general_purpose::STANDARD.encode(&normalized);
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0]["tools"].as_array().unwrap().iter().any(|tool| {
            tool["function"]["name"] == "root_image_read"
                && tool["function"]["parameters"]["required"]
                    .as_array()
                    .is_some_and(|required| {
                        required.iter().any(|name| name == "path")
                            && !required.iter().any(|name| name == "root_id")
                    })
        }));
        assert!(requests[1].to_string().contains(&base64));
    }
    assert_private_evidence(&f.runtime, f.session, &normalized);
    let history = events(&f).await;
    let result = history
        .iter()
        .find(|event| event.payload.get("root_image").is_some())
        .unwrap();
    let record: RootImageRecord =
        serde_json::from_value(result.payload["root_image"].clone()).unwrap();
    assert_eq!(record.version, 2);
    let audit = history
        .iter()
        .find(|event| event.kind == "audit.note" && event.payload["method"] == "root.image.read")
        .unwrap();
    assert_eq!(
        audit.payload["source_permissions"][0]["owner_session_id"],
        json!(f.session)
    );
    assert!(
        !record
            .permission()
            .valid_for(record.workspace_id, Uuid::new_v4())
    );
    assert!(
        !history
            .iter()
            .any(|event| event.kind.starts_with("approval."))
    );
    assert!(!f.runtime.member_history_allowed(f.session));

    std::fs::remove_file(&picture).unwrap();
    reopen_fixture(&mut f).await;
    install_image_authority(&f.runtime);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let private = f
        ._temp
        .path()
        .join("data")
        .join(record.private_ref().unwrap().relative_path());
    std::fs::write(private, crate::images::tests::png_bytes(3, 2, false)).unwrap();
    assert!(f.runtime.replay(f.session).await.is_err());
}

#[tokio::test]
async fn root_image_primary_rejects_escape_and_explicit_ungranted_root() {
    let mut f = fixture(Vec::new(), RuntimeSettings::default()).await;
    vision(&mut f);
    f.runtime.recover().await.unwrap();
    install_image_authority(&f.runtime);
    let outside = f._temp.path().join("outside.png");
    std::fs::write(&outside, crate::images::tests::png_bytes(2, 3, false)).unwrap();
    std::os::unix::fs::symlink(outside, f.workspace.join("link.png")).unwrap();
    f.mock.replies.lock().unwrap().extend([
        calls(&[("escape", "root.image.read", json!({"path":"link.png"}))]),
        calls(&[(
            "ungranted",
            "root.image.read",
            json!({"root_id":Uuid::new_v4(),"path":"picture.png"}),
        )]),
        text("read unavailable"),
    ]);
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "inspect those images".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    let history = events(&f).await;
    assert!(
        !history
            .iter()
            .any(|event| event.payload.get("root_image").is_some()
                || event.payload.get("root_image_projection").is_some()
                || event.payload["method"] == "root.image.read"
                || event.kind.starts_with("approval."))
    );
    assert!(f.runtime.member_history_allowed(f.session));
}

#[tokio::test]
async fn root_image_chat_reopen_replay_and_exact_regrant_use_only_the_private_copy() {
    use base64::Engine as _;
    let (mut f, root, access, grant) = image_fixture(1_048_576).await;
    let source = crate::images::tests::png_bytes(2, 3, false);
    let (normalized, _) = crate::images::normalize_private(&source).unwrap();
    std::fs::write(root.join("picture.png"), &source).unwrap();
    f.mock.replies.lock().unwrap().extend([
        calls(&[(
            "image",
            "root.image.read",
            json!({"root_id":grant.source.root_id,"path":"picture.png"}),
        )]),
        text("private image seen"),
    ]);
    f.runtime.activate();
    f.runtime
        .submit(
            f.session,
            Uuid::new_v4(),
            "inspect the attached image".into(),
        )
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let base64 = base64::engine::general_purpose::STANDARD.encode(&normalized);
    assert!(
        f.mock.requests.lock().unwrap()[1]
            .to_string()
            .contains(&base64)
    );
    assert_private_evidence(&f.runtime, f.session, &normalized);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let reads = crate::runtime::root_image_tools::private_reads(f.session);
    access
        .revoke_root(grant.created_by, grant.grant_id)
        .unwrap();
    assert!(f.runtime.replay(f.session).await.is_err());
    assert_eq!(
        crate::runtime::root_image_tools::private_reads(f.session),
        reads
    );
    f.runtime
        .submit(f.session, Uuid::new_v4(), "continue".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert_eq!(
        crate::runtime::root_image_tools::private_reads(f.session),
        reads
    );
    std::fs::remove_file(root.join("picture.png")).unwrap();
    reopen_fixture(&mut f).await;
    assert!(f.runtime.replay(f.session).await.is_err());
    assert_eq!(
        crate::runtime::root_image_tools::private_reads(f.session),
        reads
    );
    let (_, replacement) = attach(&f.runtime, f.session, &root);
    assert_eq!(replacement.source, grant.source);
    assert_ne!(replacement.grant_id, grant.grant_id);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    assert!(crate::runtime::root_image_tools::private_reads(f.session) > reads);

    f.mock
        .replies
        .lock()
        .unwrap()
        .push_back(text("private copy resumed"));
    f.runtime.activate();
    f.runtime
        .submit(
            f.session,
            Uuid::new_v4(),
            "continue from private copy".into(),
        )
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    assert!(
        f.mock.requests.lock().unwrap()[2]
            .to_string()
            .contains(&base64)
    );
    let resumed = events(&f).await;
    assert!(resumed.iter().any(|event| event.kind == "model.response"
        && message_from(&f.runtime.store.lock().unwrap(), event).unwrap()["content"]
            == "private copy resumed"));
}

#[tokio::test]
async fn root_image_context_failure_and_mixed_slots_publish_no_private_image_or_dependency() {
    // Give the text-only request ample room for the model-facing schema,
    // while the incompressible candidate still cannot fit its next request.
    let (f, root, access, grant) = image_fixture(65536).await;
    let side = 200;
    let mut pixels = vec![0u8; side * side * 3];
    let mut state = 0x5716_acdbu32;
    for byte in &mut pixels {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        *byte = state as u8;
    }
    let mut source = Vec::new();
    let mut encoder = png::Encoder::new(&mut source, side as u32, side as u32);
    encoder.set_color(png::ColorType::Rgb);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&pixels).unwrap();
    writer.finish().unwrap();
    std::fs::write(root.join("picture.png"), &source).unwrap();
    f.mock.replies.lock().unwrap().extend([
        calls(&[(
            "image",
            "root.image.read",
            json!({"root_id":grant.source.root_id,"path":"picture.png"}),
        )]),
        text("need smaller image"),
    ]);
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "inspect".into())
        .await
        .unwrap();
    done(&f).await;
    let history = events(&f).await;
    assert!(history.iter().any(|event| {
        event.kind == "tool.result"
            && event.payload["message"]["content"]
                .as_str()
                .is_some_and(|content| content.contains("root_image_context_limit"))
    }));
    assert!(!history.iter().any(|event| event.payload.get("root_image").is_some() || event.payload["version"]==7));
    assert!(!f._temp.path().join("data/root-images").exists());
    access
        .revoke_root(grant.created_by, grant.grant_id)
        .unwrap();
    let workspace = f
        .runtime
        .store
        .lock()
        .unwrap()
        .get_session(f.session)
        .unwrap()
        .workspace_id;
    access.check_consumer(workspace, f.session).unwrap();

    let (f, _root, _access, grant) = image_fixture(1_048_576).await;
    f.mock.replies.lock().unwrap().extend([
        calls(&[
            (
                "image",
                "root.image.read",
                json!({"root_id":grant.source.root_id,"path":"does-not-exist.png"}),
            ),
            ("plan", "task.plan.get", json!({})),
        ]),
        text("sole slot required"),
    ]);
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "inspect".into())
        .await
        .unwrap();
    done(&f).await;
    let history = events(&f).await;
    assert!(
        !history.iter().any(|event| event.kind == "tool.intent"
            && event.payload["plan"]["name"] == "root.image.read")
    );
    assert!(history.iter().any(|event| {
        event.kind == "tool.result"
            && event.payload["message"]["content"]
                .as_str()
                .is_some_and(|content| content.contains("root_image_requires_sole_slot"))
    }));
}

#[tokio::test]
async fn root_image_typed_projection_preserves_ordinary_bytes_and_rejects_the_experimental_boundary()
 {
    let (f, _root, _access, grant) = image_fixture(1_048_576).await;
    let raw = crate::images::tests::png_bytes(2, 3, false);
    let (png, info) = crate::images::normalize_private(&raw).unwrap();
    let record = record(
        &f,
        &grant,
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        &raw,
        &png,
        info,
    );
    let outcome =
        json!({"status":"completed","effect":"read","result":record.result(),"artifacts":[]});
    let messages = vec![
        json!({"role":"system","content":"system"}),
        json!({"role":"user","content":"inspect"}),
        json!({"role":"assistant","content":null,"tool_calls":[{"id":"image","type":"function",
            "function":{"name":"root_image_read","arguments":json!({"root_id":grant.source.root_id,"path":"picture.png"}).to_string()}}]}),
        json!({"role":"tool","tool_call_id":"image","content":outcome.to_string()}),
    ];
    let images = crate::projection::RootImageProjection::default()
        .with_candidate(record, "image".into(), png)
        .unwrap();
    for profile in [
        chat::Profile::OpenAi,
        chat::Profile::OpenAiResponses,
        chat::Profile::AnthropicMessages,
    ] {
        let config = ProviderConfig {
            profile,
            vision_enabled: true,
            ..Default::default()
        };
        let ordinary = &messages[..2];
        assert_eq!(
            chat::build_request(&config, ordinary, &[]).unwrap(),
            chat::build_request_with_root_images(&config, ordinary, &[], &Default::default())
                .unwrap()
        );
        let body = chat::build_request_with_root_images(&config, &messages, &[], &images).unwrap();
        assert!(body.to_string().contains("base64") || body.to_string().contains("data:image/png"));
        let raw = serde_json::to_string(&messages).unwrap();
        assert!(!raw.contains("data_base64"));
        let config = ProviderConfig {
            responses_configuration_updates: true,
            ..config
        };
        assert!(chat::build_request_with_root_images(&config, &messages, &[], &images).is_err());
    }
    assert!(
        crate::compaction::plan_l2_coverage(
            &messages,
            &[],
            2,
            &[],
            crate::compaction::L2_SUMMARY_INPUT_MAX_BYTES,
        )
        .unwrap()
        .is_none()
    );
}

#[tokio::test]
async fn root_image_later_settings_and_history_growth_recheck_the_final_request_gate() {
    let (f, root, _access, grant) = image_fixture(1_048_576).await;
    std::fs::write(
        root.join("picture.png"),
        crate::images::tests::png_bytes(2, 3, false),
    )
    .unwrap();
    f.mock.replies.lock().unwrap().extend([
        calls(&[(
            "image",
            "root.image.read",
            json!({"root_id":grant.source.root_id,"path":"picture.png"}),
        )]),
        text("private image seen"),
    ]);
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "inspect".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let mut settings = f.runtime.live_settings();
    settings.context_budget_tokens = Some(32768);
    settings.compaction.enabled = true;
    f.runtime.install_runtime_settings(settings);
    f.runtime
        .submit(f.session, Uuid::new_v4(), "new context ".repeat(4000))
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let after = events(&f).await;
    // Root-image history deliberately bypasses compaction. The actual final
    // request gate must stop the Run rather than synthesize a compaction audit.
    assert!(controls(&f).await.budget_exhausted);
    assert!(
        !after.iter().any(|event| event.kind == "request.snapshot"
            && event.payload["purpose"] == "context_summary")
    );
    assert_eq!(
        after
            .iter()
            .filter(|event| event.payload.get("root_image").is_some())
            .count(),
        1
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn root_image_real_history_full_backup_is_verified_by_the_offline_rust_reader() {
    let (f, root, _access, grant) = image_fixture(1_048_576).await;
    std::fs::write(
        root.join("picture.png"),
        crate::images::tests::png_bytes(2, 3, false),
    )
    .unwrap();
    f.mock.replies.lock().unwrap().extend([
        calls(&[(
            "image",
            "root.image.read",
            json!({"root_id":grant.source.root_id,"path":"picture.png"}),
        )]),
        text("private image seen"),
    ]);
    f.runtime.activate();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "inspect".into())
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    f.runtime.shutdown();
    f.runtime.drain(Duration::from_secs(5)).await;
    assert_eq!(f.runtime.leaders.load(Ordering::SeqCst), 0);
    let data = f._temp.path().join("data");
    let backup = f._temp.path().join("full-backup");
    let scratch = f._temp.path().join("offline-scratch");
    let store = f.runtime.store.clone();
    let workspace = f.workspace.clone();
    let session = f.session;
    tokio::task::spawn_blocking(move || {
        let replacement = Storage::open(&scratch, &workspace).unwrap();
        drop(std::mem::replace(&mut *store.lock().unwrap(), replacement));
        let python =
            std::env::var_os("PA_ROOT_IMAGE_TEST_PYTHON").unwrap_or_else(|| "python3".into());
        let output = std::process::Command::new(python)
            .arg(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/offline_backup.py"))
            .args(["backup", "--data-dir"])
            .arg(&data)
            .arg("--output")
            .arg(&backup)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let proof =
            crate::storage::inspect_session_retention_with_backup(&data, session, &backup).unwrap();
        assert_eq!(proof["backup"]["private_root_images_verified"], 1);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn root_image_fifth_aggregate_image_includes_ordinary_history_and_is_actionable() {
    let (f, root, _access, grant) = image_fixture(1_048_576).await;
    let source = crate::images::tests::png_bytes(2, 3, false);
    std::fs::write(root.join("picture.png"), &source).unwrap();
    std::fs::write(f.workspace.join("ordinary.png"), &source).unwrap();
    for index in 0..4 {
        f.mock.replies.lock().unwrap().push_back(calls(&[(
            &format!("image-{index}"),
            "root.image.read",
            json!({"root_id":grant.source.root_id,"path":"picture.png"}),
        )]));
    }
    f.mock
        .replies
        .lock()
        .unwrap()
        .push_back(text("use fewer images or a new session"));
    f.runtime.activate();
    f.runtime
        .submit_with_images(
            f.session,
            Uuid::new_v4(),
            "compare".into(),
            vec![crate::images::ImageSource {
                path: "ordinary.png".into(),
            }],
        )
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 5);
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|event| event.payload.get("root_image").is_some())
            .count(),
        3
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "audit.note" && event.payload["version"] == 7)
            .count(),
        3
    );
    assert!(history.iter().any(|event| {
        event.kind == "tool.result"
            && event.payload["message"]["content"]
                .as_str()
                .is_some_and(|content| content.contains("root_image_context_limit"))
    }));
    assert!(!controls(&f).await.budget_exhausted);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}
