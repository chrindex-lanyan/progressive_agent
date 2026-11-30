use super::*;
use crate::context_policy::{ContextPolicy, Scenario};

fn settings(scenario: Scenario) -> RuntimeSettings {
    RuntimeSettings {
        context_policy: ContextPolicy {
            scenario,
            inspection_reasoning_bytes: Some(1024),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn context_policy_defaults_bounds_and_unknown_fields_are_strict() {
    let legacy: RuntimeSettings = serde_json::from_value(json!({})).unwrap();
    assert!(!legacy.context_policy.active());
    assert!(legacy.context_policy.suffix().is_empty());
    for n in [0, 1023, 16_777_217] {
        let mut policy = settings(Scenario::Coding);
        policy.context_policy.inspection_reasoning_bytes = Some(n);
        assert!(policy.validate().is_err());
    }
    for value in [
        json!({"scenario":"guess"}),
        json!({"delete_reasoning":true}),
        json!({"inspection_reasoning_bytes":1.5}),
    ] {
        assert!(serde_json::from_value::<ContextPolicy>(value).is_err());
    }
    let policy = settings(Scenario::Coding).context_policy;
    assert!(
        policy
            .candidate(&json!({"reasoning_content":"a".repeat(1023)}))
            .is_none()
    );
    assert_eq!(
        policy
            .candidate(&json!({"reasoning_content":"中".repeat(342)}))
            .unwrap()["reasoning_bytes"],
        1026
    );
    assert!(
        policy
            .candidate(&json!({"content":"a".repeat(2000),"usage":{"reasoning_tokens":50000}}))
            .is_none()
    );
    assert_eq!(
        crate::harness_settings::schema()["fields"]["runtime.context_policy.inspection_reasoning_bytes"]
            ["min"],
        1024
    );
}

#[tokio::test]
async fn context_policy_freezes_at_step_and_rejects_tampered_versions_offsets() {
    let f = fixture(Vec::new(), settings(Scenario::Document)).await;
    let (run, step) = admission_owner(&f).await;
    f.runtime
        .install_runtime_settings(settings(Scenario::Coding));
    let (_, body) = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    assert!(body.to_string().contains("Documents: inspect structure"));
    assert!(
        body.to_string()
            .contains("whole-document read is necessary")
    );
    assert!(!body.to_string().contains("Coding: locate"));
    let h = events(&f).await;
    let snapshot = h.iter().find(|e| e.kind == "request.snapshot").unwrap();
    let read = |r: &AssetRef| f.runtime.store.lock().unwrap().read_asset(r);
    assert_eq!(project_snapshot(&read, snapshot, &h).unwrap(), body);
    for (key, value) in [
        ("version", json!(2)),
        ("system_offset", json!(usize::MAX)),
        ("unknown", json!(true)),
    ] {
        let mut forged = snapshot.clone();
        forged.payload["context_policy"][key] = value;
        assert!(project_snapshot(&read, &forged, &h).is_err());
    }
    let next = f.runtime.begin_step(f.session, run).await.unwrap();
    assert!(
        f.runtime
            .main_prefix(f.session, &next)
            .await
            .unwrap()
            .system
            .contains("Coding: locate")
    );
    let (_, approval) = f
        .runtime
        .snapshot(
            f.session,
            run,
            &next,
            "auto_approval",
            Vec::new(),
            Some(vec![json!({"role":"user","content":"Judge"})]),
        )
        .await
        .unwrap();
    assert!(!approval.to_string().contains("Context scenario guidance"));
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn context_policy_candidate_keeps_reasoning_and_exports_without_new_requests() {
    let reasoning = "推理".repeat(12_000); // Exercises message_asset as well as UTF-8 byte counting.
    let mut reply = calls(&[("policy-help", "help", json!({"name":"file.read"}))]);
    reply.1["reasoning_content"] = json!(reasoning);
    let mut final_reply = text("done");
    final_reply.1["reasoning_content"] = json!("r".repeat(1024));
    let f = fixture_profile(
        vec![reply, final_reply],
        RuntimeSettings {
            context_budget_tokens: Some(200_000),
            ..settings(Scenario::Coding)
        },
        Profile::DeepSeek,
    )
    .await;
    f.runtime.activate();
    submit(&f).await;
    done(&f).await;
    let h = events(&f).await;
    let response = h.iter().find(|e| e.kind == "model.response").unwrap();
    assert!(response.payload.get("message_asset").is_some());
    assert_eq!(
        response.payload["inspection_candidate"]["reasoning_bytes"],
        reasoning.len()
    );
    let read = |r: &AssetRef| f.runtime.store.lock().unwrap().read_asset(r);
    let message = message_from_reader(&read, response).unwrap();
    assert_eq!(message["reasoning_content"], reasoning);
    crate::context_policy::validate_response(response, &message, &h).unwrap();
    let usage = f.runtime.state(f.session).await.unwrap()["usage"].clone();
    assert_eq!(
        usage["steps"][0]["inspection_candidate"],
        response.payload["inspection_candidate"]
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
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let mut forged_history = h.clone();
    let final_response = forged_history
        .iter_mut()
        .rev()
        .find(|e| e.kind == "model.response")
        .unwrap();
    final_response
        .payload
        .as_object_mut()
        .unwrap()
        .remove("inspection_candidate");
    assert!(replay_events(f.session, &forged_history, &read).is_err());
    for replacement in [Value::Null, json!({"version":1}), json!(false)] {
        let mut forged = response.clone();
        forged.payload["inspection_candidate"] = replacement;
        assert!(crate::context_policy::validate_response(&forged, &message, &h).is_err());
    }
    let mut missing = response.clone();
    missing
        .payload
        .as_object_mut()
        .unwrap()
        .remove("inspection_candidate");
    assert!(crate::context_policy::validate_response(&missing, &message, &h).is_err());
    let mut wrong_run = response.clone();
    wrong_run.payload["run_id"] = json!(Uuid::new_v4());
    assert!(crate::context_policy::validate_response(&wrong_run, &message, &h).is_err());
}

#[tokio::test]
async fn context_policy_off_keeps_prefix_and_snapshot_legacy_shape() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    assert!(!prefix.system.contains("Context scenario guidance"));
    let (_, body) = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    let h = events(&f).await;
    let snapshot = h.iter().find(|e| e.kind == "request.snapshot").unwrap();
    assert!(snapshot.payload.get("context_policy").is_none());
    assert_eq!(
        project_snapshot(
            &|r| f.runtime.store.lock().unwrap().read_asset(r),
            snapshot,
            &h
        )
        .unwrap(),
        body
    );
}
