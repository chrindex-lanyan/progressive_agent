use super::*;
use crate::progress::{Document, Generator, Update};

fn update(view: &Value, text: &str) -> Update {
    Update {
        expected_revision: view["revision"].as_u64().unwrap(),
        source_cutoff: view["source_cutoff"].as_str().unwrap().into(),
        source_digest: view["source_digest"].as_str().unwrap().into(),
        enabled: true,
        document: Document {
            pending: vec![text.into()],
            ..Default::default()
        },
    }
}
fn slot(name: &str, args: Value) -> CallSlot {
    CallSlot {
        index: 0,
        provider_tool_id: format!("p-{}", Uuid::new_v4()),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: name.into(),
        provider_tool_name: wire_tool_name(name).into(),
        raw_arguments: args.to_string(),
    }
}

#[tokio::test]
async fn progress_real_model_tool_call_exports_with_canonical_wire_mapping() {
    let f = fixture(
        vec![
            calls(&[("progress-model-get", "progress.get", json!({}))]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.runtime.activate();
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let bundle = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
}

#[tokio::test]
async fn progress_real_request_freezes_old_revision_and_export_replays_without_model() {
    let f = fixture(
        vec![text("first"), text("second")],
        RuntimeSettings::default(),
    )
    .await;
    f.runtime.activate();
    let original = update(
        &f.runtime.progress(f.session).await.unwrap(),
        "Original checkpoint",
    );
    f.runtime
        .save_progress(f.session, Uuid::new_v4(), original)
        .await
        .unwrap();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "Continue".into())
        .await
        .unwrap();
    f.runtime.drain(Duration::from_secs(8)).await;
    let next = update(
        &f.runtime.progress(f.session).await.unwrap(),
        "New checkpoint",
    );
    f.runtime
        .save_progress(f.session, Uuid::new_v4(), next)
        .await
        .unwrap();
    f.runtime
        .submit(f.session, Uuid::new_v4(), "Continue again".into())
        .await
        .unwrap();
    f.runtime.drain(Duration::from_secs(8)).await;
    let bodies = f.mock.requests.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].to_string().contains("Original checkpoint"));
    assert!(!bodies[0].to_string().contains("New checkpoint"));
    assert!(bodies[1].to_string().contains("New checkpoint"));
    let history = f.runtime.history(f.session).await.unwrap();
    let snapshots = history
        .iter()
        .filter(|e| e.kind == "request.snapshot")
        .collect::<Vec<_>>();
    assert!(
        snapshots
            .iter()
            .all(|e| e.payload.get("progress_summary_asset").is_some())
    );
    let first = snapshots[0];
    let read = |r: &AssetRef| f.runtime.store.lock().unwrap().read_asset(r);
    let message = crate::progress::frozen_message(&read, first, &history)
        .unwrap()
        .unwrap();
    assert!(
        message["content"]
            .as_str()
            .unwrap()
            .contains("\"stale\":true")
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let built = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let report = crate::bundle::verify_bundle(&built.bytes).unwrap();
    assert_eq!(report["verified"], true);
    assert_eq!(report["execution_authority"], false);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let mut forged = (*first).clone();
    forged.payload["purpose"] = json!("auto_approval");
    assert!(crate::progress::frozen_message(&read, &forged, &history).is_err());
}

#[test]
fn progress_schema_budget_covers_actual_request_and_help_growth() {
    let temp = tempfile::tempdir().unwrap();
    let host = ToolHost::new(temp.path(), ToolSettings::default()).unwrap();
    let mut previous = host.definitions();
    previous.extend(crate::runtime::plan_tools::definitions());
    previous.extend(crate::runtime::questions::definitions());
    crate::runtime::plan_tools::extend_help_schema(&mut previous);
    crate::runtime::questions::extend_help_schema(&mut previous);
    let mut current = previous.clone();
    current.extend(crate::runtime::progress::definitions());
    crate::runtime::extend_help_names(&mut current, &crate::runtime::progress::NAMES);
    let tools = wire_definitions(current);
    let previous = wire_definitions(previous);
    let with =
        prompts::compose_system(prompts::DEFAULT_SYSTEM_PROMPT, &host.context_info(), &tools);
    let without = prompts::compose_system(
        prompts::DEFAULT_SYSTEM_PROMPT,
        &host.context_info(),
        &previous,
    );
    let tools_delta = encode(&tools).unwrap().len() - encode(&previous).unwrap().len();
    let prompt_delta = encode(&with).unwrap().len() - encode(&without).unwrap().len();
    let help_delta = tools_delta * 2 + prompt_delta + 2;
    println!(
        "R-01 schema delta main={} generic_help={help_delta}",
        tools_delta + prompt_delta + 2
    );
    assert!(help_delta > 0 && help_delta <= R01_TOOL_SCHEMA_BUDGET_DELTA);
    assert_eq!(tools_delta + prompt_delta + 2, R01_MAIN_SCHEMA_BUDGET_DELTA);
}

#[tokio::test]
async fn progress_and_l2_are_separate_frozen_artifacts_and_replay_together() {
    let f = fixture(
        vec![l2_reply("compressed evidence"), text("done")],
        RuntimeSettings {
            context_budget_tokens: Some(60000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for _ in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("old".repeat(16000)),
            )
            .await
            .unwrap();
    }
    let args = update(
        &f.runtime.progress(f.session).await.unwrap(),
        "INDEPENDENT PROGRESS CHECKPOINT",
    );
    f.runtime
        .save_progress(f.session, Uuid::new_v4(), args)
        .await
        .unwrap();
    f.runtime.activate();
    f.runtime.request_compact(f.session).await.unwrap();
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let main = history
        .iter()
        .find(|e| e.kind == "request.snapshot" && e.payload["projection_version"] == 4)
        .unwrap();
    assert!(main.payload.get("progress_summary_asset").is_some());
    let summary = history
        .iter()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "context_summary")
        .unwrap();
    assert!(summary.payload.get("progress_summary_asset").is_none());
    let bodies = f.mock.requests.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    assert!(
        bodies[1]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| { tool["function"]["name"] == "progress_get" }),
        "the model must still be able to read the independent checkpoint after L2"
    );
    assert!(
        !bodies[0]
            .to_string()
            .contains("INDEPENDENT PROGRESS CHECKPOINT")
    );
    assert_eq!(
        bodies[1]
            .to_string()
            .matches("INDEPENDENT PROGRESS CHECKPOINT")
            .count(),
        1
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let bundle = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
}

#[tokio::test]
async fn progress_tools_are_scoped_and_cannot_stale_their_own_update() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let before = f.runtime.progress(f.session).await.unwrap();
    let get = slot("progress.get", json!({}));
    f.runtime.call(f.session, run, &step, &get).await.unwrap();
    let set = slot(
        "progress.update",
        json!(update(&before, "Check next operation")),
    );
    f.runtime.call(f.session, run, &step, &set).await.unwrap();
    let after = f.runtime.progress(f.session).await.unwrap();
    assert_eq!(after["revision"], 1);
    assert_eq!(after["source_digest"], before["source_digest"]);
    assert_eq!(after["summary"]["generated_by"]["kind"], "model");
    assert_eq!(
        after["summary"]["generated_by"]["call_id"],
        json!(set.call_id)
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .team_read_only = true;
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    assert!(!prefix.registry.iter().any(|d| {
        d["function"]["name"]
            .as_str()
            .unwrap()
            .starts_with("progress.")
    }));
    let denied = slot("progress.update", json!(update(&after, "Must not persist")));
    f.runtime
        .call(f.session, run, &step, &denied)
        .await
        .unwrap();
    assert_eq!(f.runtime.progress(f.session).await.unwrap()["revision"], 1);
}

#[tokio::test]
async fn progress_stop_before_data_admission_and_budget_prevent_updates() {
    for budget in [false, true] {
        let f = fixture(
            Vec::new(),
            RuntimeSettings {
                max_tool_calls: 1,
                ..Default::default()
            },
        )
        .await;
        let (run, step) = admission_owner(&f).await;
        let args = update(&f.runtime.progress(f.session).await.unwrap(), "Forbidden");
        if budget {
            f.runtime
                .lock()
                .sessions
                .get_mut(&f.session)
                .unwrap()
                .owner
                .as_mut()
                .unwrap()
                .tools = u64::from(step.settings.max_tool_calls);
        } else {
            f.runtime
                .stop(f.session, StopMode::Immediate)
                .await
                .unwrap();
        }
        assert!(
            f.runtime
                .call(f.session, run, &step, &slot("progress.update", json!(args)))
                .await
                .is_err()
        );
        assert_eq!(f.runtime.progress(f.session).await.unwrap()["revision"], 0);
        assert!(f.mock.requests.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn progress_freeze_is_bounded_and_approval_does_not_observe_it() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let args = update(
        &f.runtime.progress(f.session).await.unwrap(),
        "Private leader summary",
    );
    f.runtime
        .save_progress(f.session, Uuid::new_v4(), args)
        .await
        .unwrap();
    let (run, mut step) = admission_owner(&f).await;
    let session = f.session;
    let at = step.clock["utc"].as_str().unwrap().to_owned();
    step.progress = f
        .runtime
        .db(move |s| s.progress_frozen(session, at))
        .await
        .unwrap();
    let (_, body) = f
        .runtime
        .snapshot(
            session,
            run,
            &step,
            "auto_approval",
            Vec::new(),
            Some(vec![
                json!({"role":"user","content":"Judge this operation"}),
            ]),
        )
        .await
        .unwrap();
    assert!(!body.to_string().contains("Private leader summary"));
    assert!(f.mock.requests.lock().unwrap().is_empty());
    let disabled = Update {
        enabled: false,
        ..update(&f.runtime.progress(session).await.unwrap(), "Do not inject")
    };
    f.runtime
        .save_progress(session, Uuid::new_v4(), disabled)
        .await
        .unwrap();
    assert!(
        f.runtime
            .db(move |s| s.progress_frozen(session, now()))
            .await
            .unwrap()
            .is_none()
    );
    // A user edit changes only the artifact, even while the session is stopped.
    f.runtime
        .flag(session, ControlFlag::UserStopped)
        .await
        .unwrap();
    let current = update(&f.runtime.progress(session).await.unwrap(), "User edit");
    f.runtime
        .db(move |s| s.progress_save(session, Uuid::new_v4(), current, Generator::User))
        .await
        .unwrap();
    assert!(
        f.runtime
            .store
            .lock()
            .unwrap()
            .controls(session)
            .unwrap()
            .user_stopped
    );
}
