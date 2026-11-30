//! S3 combinations: frozen context survives interactive waits, retries and stops.
use super::*;

fn read_slot(path: &str) -> CallSlot {
    CallSlot {
        index: 0,
        provider_tool_id: format!("streak-{}", Uuid::new_v4()),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: "file.read".into(),
        provider_tool_name: "file_read".into(),
        raw_arguments: json!({"path":path}).to_string(),
    }
}

#[tokio::test]
async fn m3_failure_streak_resets_on_success_and_recovers_consecutive_count() {
    let mut f = fixture(Vec::new(), RuntimeSettings::default()).await;
    std::fs::write(f.workspace.join("existing.txt"), "ok").unwrap();
    let (run, step) = admission_owner(&f).await;
    for path in [
        "missing-1",
        "missing-2",
        "missing-3",
        "missing-4",
        "existing.txt",
        "missing-5",
    ] {
        f.runtime
            .call(f.session, run, &step, &read_slot(path))
            .await
            .unwrap();
    }
    assert_eq!(f.runtime.lock().sessions[&f.session].failures, 1);
    assert!(
        !f.runtime
            .main_prefix(f.session, &step)
            .await
            .unwrap()
            .system
            .contains("Consecutive tool-layer failures:")
    );
    f.runtime.shutdown();
    let restarted = RuntimeService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        f.runtime.provider.clone(),
        f.runtime.provider_config.clone(),
        RuntimeSettings::default(),
        f.runtime.events.clone(),
    );
    restarted.recover().await.unwrap();
    restarted.recover().await.unwrap();
    f.runtime = restarted;
    assert_eq!(f.runtime.lock().sessions[&f.session].failures, 1);
    let (run, step) = admission_owner(&f).await;
    for _ in 0..4 {
        f.runtime
            .call(f.session, run, &step, &read_slot("still-missing"))
            .await
            .unwrap();
    }
    assert_eq!(f.runtime.lock().sessions[&f.session].failures, 5);
    let step = f.runtime.begin_step(f.session, run).await.unwrap();
    assert!(
        f.runtime
            .main_prefix(f.session, &step)
            .await
            .unwrap()
            .system
            .contains("Consecutive tool-layer failures:")
    );
    for status in ["denied", "cancelled"] {
        f.runtime
            .settle(
                f.session,
                &read_slot("neutral"),
                ToolOutcome {
                    status: status.into(),
                    effect: "none".into(),
                    result: json!({}),
                    artifacts: Vec::new(),
                },
                false,
                false,
            )
            .await
            .unwrap();
        assert_eq!(f.runtime.lock().sessions[&f.session].failures, 5);
    }
    // ToolHost's real nonzero-exit test verifies this completed/confirmed
    // classification. Runtime must treat its business result as layer success.
    f.runtime
        .settle(
            f.session,
            &read_slot("business-result"),
            ToolOutcome {
                status: "completed".into(),
                effect: "confirmed".into(),
                result: json!({"business_success":false,"scripts":[{"exit_code":7}]}),
                artifacts: Vec::new(),
            },
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(f.runtime.lock().sessions[&f.session].failures, 0);
    let step = f.runtime.begin_step(f.session, run).await.unwrap();
    assert!(
        !f.runtime
            .main_prefix(f.session, &step)
            .await
            .unwrap()
            .system
            .contains("Consecutive tool-layer failures:")
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

pub(super) async fn checkpoint(f: &Fixture) {
    let view = f.runtime.progress(f.session).await.unwrap();
    f.runtime
        .save_progress(
            f.session,
            Uuid::new_v4(),
            crate::progress::Update {
                expected_revision: view["revision"].as_u64().unwrap(),
                source_cutoff: view["source_cutoff"].as_str().unwrap().into(),
                source_digest: view["source_digest"].as_str().unwrap().into(),
                enabled: true,
                document: crate::progress::Document {
                    pending: vec!["M3 independent checkpoint".into()],
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
}

async fn pending(f: &Fixture) -> Uuid {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let list = f.runtime.questions(f.session, 50).await.unwrap();
            if let Some(question) = list["questions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|q| q["status"] == "pending")
            {
                return Uuid::parse_str(question["id"].as_str().unwrap()).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

async fn fixture_with_question() -> Fixture {
    let f = fixture(
        vec![
            l2_reply("M3 old evidence summary"),
            (503, Value::Null),
            calls(&[(
                "m3-question",
                "user.question",
                json!({"question":"Choose next action","kind":"text","timeout_seconds":30}),
            )]),
            text("question answered"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(100_000),
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                l1_enabled: false,
                l1_keep_recent_messages: 2,
                ..Default::default()
            },
            context_policy: crate::context_policy::ContextPolicy {
                scenario: crate::context_policy::Scenario::Document,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for n in 0..5 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload(format!("old-{n}:{}", "evidence ".repeat(600))),
            )
            .await
            .unwrap();
    }
    checkpoint(&f).await;
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .manual_compact = true;
    f
}

async fn assert_frozen(f: &Fixture, expected_requests: usize) {
    let bodies = f.mock.requests.lock().unwrap().clone();
    assert_eq!(bodies.len(), expected_requests);
    assert_eq!(
        bodies[1], bodies[2],
        "retry must reuse complete request and clocks"
    );
    assert!(!bodies[0].to_string().contains("M3 independent checkpoint"));
    assert!(!bodies[0].to_string().contains("Context scenario guidance"));
    for body in &bodies[1..] {
        assert_eq!(
            body.to_string()
                .matches("M3 independent checkpoint")
                .count(),
            1
        );
        assert_eq!(
            body.to_string()
                .matches("Context scenario guidance")
                .count(),
            1
        );
    }
    let h = events(f).await;
    assert!(
        h.iter()
            .any(|e| e.kind == "request.snapshot" && e.payload["projection_version"] == 4)
    );
    assert_eq!(
        h.iter()
            .filter(|e| e.kind == "user.message"
                && e.payload["message"]["content"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("old-")))
            .count(),
        5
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
    assert_eq!(f.mock.requests.lock().unwrap().len(), expected_requests);
}

#[tokio::test]
async fn m3_l2_progress_policy_retry_question_answer_preserves_sources_and_order() {
    let f = fixture_with_question().await;
    submit(&f).await;
    let question = pending(&f).await;
    let answer = f
        .runtime
        .answer_question(
            f.session,
            question,
            Uuid::new_v4(),
            json!({"text":"continue with local edit"}),
        )
        .await
        .unwrap();
    assert_eq!(answer["accepted"], true);
    done(&f).await;
    assert_frozen(&f, 4).await;
    let bodies = f.mock.requests.lock().unwrap().clone();
    let messages = bodies.last().unwrap()["messages"].as_array().unwrap();
    let tool = messages
        .iter()
        .position(|m| m["role"] == "tool" && m["tool_call_id"] == "m3-question")
        .unwrap();
    assert_eq!(messages[tool - 1]["role"], "assistant");
    assert!(
        messages[tool]
            .to_string()
            .contains("continue with local edit")
    );
}

#[tokio::test]
async fn m3_l2_progress_question_stop_recovery_cannot_resume_or_accept_late_answer() {
    for mode in [StopMode::Immediate, StopMode::Boundary] {
        let mut f = fixture_with_question().await;
        submit(&f).await;
        let question = pending(&f).await;
        f.runtime.stop(f.session, mode).await.unwrap();
        done(&f).await;
        f.runtime.shutdown();
        let restarted = RuntimeService::new(
            f.runtime.store.clone(),
            f.runtime.tools.clone(),
            f.runtime.provider.clone(),
            f.runtime.provider_config.clone(),
            f.runtime.runtime_settings(),
            f.runtime.events.clone(),
        );
        restarted.recover().await.unwrap();
        restarted.recover().await.unwrap();
        f.runtime = restarted;
        let late = f
            .runtime
            .answer_question(
                f.session,
                question,
                Uuid::new_v4(),
                json!({"text":"too late"}),
            )
            .await
            .unwrap();
        assert_eq!(late["accepted"], false);
        assert_eq!(late["late"], true);
        assert!(controls(&f).await.user_stopped);
        assert!(!controls(&f).await.needs_review);
        let h = events(&f).await;
        assert_eq!(
            h.iter()
                .filter(
                    |e| e.kind == "tool.result" && e.payload["provider_tool_id"] == "m3-question"
                )
                .count(),
            1
        );
        assert_frozen(&f, 3).await;
    }
}
