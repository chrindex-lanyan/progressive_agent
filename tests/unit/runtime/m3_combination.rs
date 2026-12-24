//! S3 combinations: frozen context survives interactive waits, retries and stops.
use super::*;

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
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .manual_compact = ManualCompact::Queued;
    f
}

async fn assert_frozen(f: &Fixture, expected_requests: usize) {
    let bodies = f.mock.requests.lock().unwrap().clone();
    assert_eq!(bodies.len(), expected_requests);
    assert_eq!(
        bodies[1], bodies[2],
        "retry must reuse complete request and clocks"
    );
    assert!(!bodies[0].to_string().contains("Context scenario guidance"));
    for body in &bodies[1..] {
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
