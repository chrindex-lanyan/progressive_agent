use super::*;

#[tokio::test]
async fn approval_format_streak_resets_after_valid_automatic_decision_before_escalation() {
    let malformed = text(r#"{"decision":"deny","reason":"malformed","category":"format_error"}"#);
    let mut f = fixture_with_ai_review(
        vec![
            malformed.clone(),
            malformed.clone(),
            text(r#"{"decision":"deny","reason":"policy","category":"policy_denied"}"#),
            malformed,
        ],
        RuntimeSettings::default(),
    )
    .await;
    let (run, step) = admission_owner(&f).await;
    for expected in [1, 2, 0, 1] {
        assert!(
            f.runtime
                .automatic_approval(f.session, run, &step, &judge_plan())
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            f.runtime.lock().sessions[&f.session].format_failures,
            expected
        );
        assert_eq!(
            f.runtime.state(f.session).await.unwrap()["approval_state"]["format_failures"],
            expected
        );
    }
    restart(&mut f).await;
    assert_eq!(f.runtime.lock().sessions[&f.session].format_failures, 1);
    assert!(!f.runtime.lock().sessions[&f.session].force_manual);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    let mut legacy = events(&f).await;
    for event in &mut legacy {
        event
            .payload
            .as_object_mut()
            .unwrap()
            .remove("format_streak_reset");
    }
    assert_eq!(approval_projection(&legacy)["format_failures"], 3);
    assert_eq!(approval_projection(&legacy)["force_manual"], true);
    // A reset must never unlock an already escalated legacy session.
    let reset = events(&f)
        .await
        .into_iter()
        .find(|event| event.payload["format_streak_reset"] == true)
        .unwrap();
    legacy.push(reset);
    assert_eq!(approval_projection(&legacy)["format_failures"], 3);
    assert_eq!(approval_projection(&legacy)["force_manual"], true);
}

#[tokio::test]
async fn approval_format_rejections_count_once_as_tool_layer_failures() {
    let malformed =
        text(r#"{"decision":"deny","reason":"malformed plan","category":"format_error"}"#);
    let f = fixture_with_ai_review(
        vec![
            calls(&[review_call("judge-bad-1"), review_call("judge-bad-2")]),
            malformed.clone(),
            malformed,
            text("read help next"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(100_000),
            tool_failure_help_threshold: 2,
            ..RuntimeSettings::default()
        },
    )
    .await;
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.runtime.lock().sessions[&f.session].failures, 2);
    assert_eq!(f.runtime.lock().sessions[&f.session].format_failures, 2);
    assert!(!f.runtime.lock().sessions[&f.session].force_manual);
    assert!(events(&f).await.iter().all(|e| e.kind != "tool.started"));
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    assert!(
        requests[3]
            .to_string()
            .contains("Consecutive tool-layer failures: 2")
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

fn bad_calls(tag: &str, count: usize) -> (u16, Value) {
    let ids: Vec<_> = (0..count).map(|i| format!("{tag}-{i}")).collect();
    let calls: Vec<_> = ids
        .iter()
        .map(|id| (id.as_str(), "file.read", json!({"path":"missing-file"})))
        .collect();
    super::calls(&calls)
}

async fn restart(f: &mut Fixture) {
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
}

#[test]
fn failure_reminder_threshold_bounds_and_legacy_defaults() {
    let legacy: RuntimeSettings = serde_json::from_value(json!({})).unwrap();
    assert_eq!(legacy.tool_failure_help_threshold, 5);
    for threshold in [0, 101, u32::MAX] {
        let settings = RuntimeSettings {
            tool_failure_help_threshold: threshold,
            ..Default::default()
        };
        assert!(settings.validate().is_err());
    }
    for threshold in [1, 5, 100] {
        let settings = RuntimeSettings {
            tool_failure_help_threshold: threshold,
            ..Default::default()
        };
        settings.validate().unwrap();
        assert!(crate::failure_reminder::eligible(threshold, 0, threshold));
        assert!(!crate::failure_reminder::eligible(
            threshold, threshold, threshold
        ));
        assert!(!crate::failure_reminder::eligible(
            2 * threshold - 1,
            threshold,
            threshold
        ));
        assert!(crate::failure_reminder::eligible(
            2 * threshold,
            threshold,
            threshold
        ));
    }
}

#[tokio::test]
async fn failure_reminder_real_turns_retry_restart_rate_limit_and_success_reset() {
    let mut f = fixture(
        vec![
            bad_calls("initial", 5),
            (503, Value::Null),
            text("first finished"),
            bad_calls("four-more", 4),
            bad_calls("fifth-more", 1),
            text("second finished"),
            calls(&[("success", "file.read", json!({"path":"existing.txt"}))]),
            text("streak cleared"),
            bad_calls("fresh-streak", 5),
            text("fresh reminder"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(200_000),
            ..Default::default()
        },
    )
    .await;
    std::fs::write(f.workspace.join("existing.txt"), "ok").unwrap();
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    assert_eq!(
        f.runtime.lock().sessions[&f.session].help_reminded_failures,
        5
    );
    restart(&mut f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    assert_eq!(
        f.runtime.lock().sessions[&f.session].help_reminded_failures,
        5
    );
    for _ in 0..3 {
        submit(&f).await;
        done(&f).await;
    }
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 10);
    assert_eq!(requests[1], requests[2]);
    for (index, body) in requests.iter().enumerate() {
        assert_eq!(
            body.to_string()
                .contains("Consecutive tool-layer failures:"),
            [1, 2, 5, 9].contains(&index),
            "request {index}"
        );
    }
    let history = events(&f).await;
    let reminders: Vec<_> = history
        .iter()
        .filter(|e| {
            e.kind == "request.snapshot" && e.payload.get("tool_failure_reminder").is_some()
        })
        .collect();
    assert_eq!(reminders.len(), 3);
    assert_eq!(
        reminders
            .iter()
            .map(
                |e| e.payload["tool_failure_reminder"]["consecutive_failures"]
                    .as_u64()
                    .unwrap()
            )
            .collect::<Vec<_>>(),
        vec![5, 10, 5]
    );
    let read = |r: &AssetRef| f.runtime.store.lock().unwrap().read_asset(r);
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
    for (field, value) in [
        ("version", json!(2)),
        ("threshold", json!(0)),
        ("consecutive_failures", json!(6)),
        ("system_offset", json!(0)),
        ("injected_at", json!("invalid")),
    ] {
        let mut forged = reminders[0].clone();
        forged.payload["tool_failure_reminder"][field] = value;
        assert!(project_snapshot(&read, &forged, &history).is_err());
    }
    assert_eq!(f.mock.requests.lock().unwrap().len(), 10);
}

#[tokio::test]
async fn failure_reminder_not_sent_does_not_consume_rate_limit_after_recovery() {
    let mut f = fixture(
        vec![bad_calls("before-stop", 5)],
        RuntimeSettings {
            context_budget_tokens: Some(100_000),
            ..Default::default()
        },
    )
    .await;
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    gate.release.notify_one();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let history = events(&f).await;
    assert!(
        history
            .iter()
            .any(|e| e.kind == "request.snapshot"
                && e.payload.get("tool_failure_reminder").is_some())
    );
    assert!(
        history
            .iter()
            .any(|e| e.kind == "audit.note" && e.payload["action"] == "model_not_sent")
    );
    assert_eq!(crate::failure_reminder::state(&history).unwrap(), (5, 0));
    // A never-admitted prepared snapshot also does not consume the allowance.
    let prepared_only: Vec<_> = history
        .iter()
        .filter(|e| e.kind != "model.request.started")
        .cloned()
        .collect();
    assert_eq!(
        crate::failure_reminder::state(&prepared_only).unwrap(),
        (5, 0)
    );
    restart(&mut f).await;
    assert_eq!(
        f.runtime.lock().sessions[&f.session].help_reminded_failures,
        0
    );
    assert_eq!(f.runtime.lock().sessions[&f.session].failures, 5);
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
}
