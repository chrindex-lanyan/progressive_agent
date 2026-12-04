use super::*;

fn delegation() -> (u16, Value) {
    calls(&[(
        "delegate",
        "subagent.run",
        json!({"task":"Classify this fixture", "description":"Classify fixture"}),
    )])
}

fn hold_reply(f: &Fixture, request: usize) -> Arc<ModelAdmissionGate> {
    let gate = Arc::new(ModelAdmissionGate {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *f.mock.hold_reply.lock().unwrap() = Some((request, gate.clone()));
    gate
}

async fn wait_for_reply_gate(gate: &ModelAdmissionGate) {
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .expect("mock did not receive the expected request");
}

#[tokio::test]
async fn immediate_stop_cancels_subagent_without_accepting_or_retrying_its_reply() {
    const LATE: &str = "subagent-reply-must-not-be-accepted";
    let f = fixture(vec![delegation(), text(LATE)], RuntimeSettings::default()).await;
    let gate = hold_reply(&f, 2);
    submit(&f).await;
    wait_for_reply_gate(&gate).await;

    let live = events(&f).await;
    let intent = live
        .iter()
        .find(|e| e.kind == "tool.intent" && e.payload["plan"]["name"] == "subagent.run")
        .unwrap();
    let id = &intent.payload["call_id"];
    let started = live
        .iter()
        .find(|e| e.kind == "tool.started" && e.payload["call_id"] == *id)
        .unwrap();
    let request = &started.payload["request_id"];
    assert!(request.is_string());
    assert!(!live.iter().any(|e| e.kind == "tool.result"));

    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    // The runner must finish without releasing the reply or waiting for the
    // loopback provider's 2s idle / 3s total timeout.
    tokio::time::timeout(Duration::from_millis(1500), done(&f))
        .await
        .expect("stopped runner still waits for the held subagent reply");
    gate.release.notify_one();

    assert!(controls(&f).await.user_stopped);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let history = events(&f).await;
    let results: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].payload["call_id"], *id);
    assert_eq!(results[0].payload["status"], "interrupted");
    let receipt: Value =
        serde_json::from_str(results[0].payload["message"]["content"].as_str().unwrap()).unwrap();
    assert_eq!(receipt["result"]["call_id"], *id);
    assert_eq!(receipt["result"]["code"], "subagent_interrupted");
    assert!(receipt["result"].get("untrusted_text").is_none());
    assert!(!serde_json::to_string(&history).unwrap().contains(LATE));
    assert!(history.iter().any(|e| e.kind == "budget.admitted"
        && e.payload["purpose"] == "subagent"
        && e.payload["request_id"] == *request));
    assert!(history.iter().any(|e| e.kind == "budget.settled"
        && e.payload["request_id"] == *request
        && e.payload["status"] == "failed"));
}

#[tokio::test]
async fn boundary_stop_refuses_a_new_subagent_from_the_current_parent_reply() {
    let f = fixture(vec![delegation()], RuntimeSettings::default()).await;
    let gate = hold_reply(&f, 1);
    submit(&f).await;
    wait_for_reply_gate(&gate).await;
    f.runtime.stop(f.session, StopMode::Boundary).await.unwrap();
    gate.release.notify_one();
    done(&f).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let history = events(&f).await;
    assert!(history.iter().any(|e| e.kind == "model.response"));
    assert!(!history.iter().any(|e| e.kind == "tool.started"
        || (e.kind == "budget.admitted" && e.payload["purpose"] == "subagent")));
    let results: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
    assert_eq!(results.len(), 1);
    assert_ne!(results[0].payload["status"], "completed");
    assert_eq!(results[0].payload["effect"], "none");
}
