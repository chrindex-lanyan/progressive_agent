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
async fn boundary_stop_refuses_a_retired_subagent_from_the_current_parent_reply() {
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
