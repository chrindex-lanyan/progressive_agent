use super::*;
use crate::storage::SaveAutomation;

fn definition(session: Uuid) -> SaveAutomation {
    SaveAutomation {
        id: Uuid::new_v4(),
        session_id: session,
        expected_revision: 0,
        title: "scheduled".into(),
        prompt: "Perform the scheduled check".into(),
        due_at: (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339(),
        interval_seconds: None,
        timezone: "Asia/Shanghai".into(),
        enabled: true,
    }
}
async fn fire(f: &Fixture) -> Uuid {
    let args = definition(f.session);
    let id = args.id;
    f.runtime.save_automation(args).await.unwrap();
    f.runtime.ready.store(true, Ordering::SeqCst);
    f.runtime.automation_tick(chrono::Utc::now()).await.unwrap();
    id
}
async fn result(f: &Fixture, id: Uuid) -> Value {
    f.runtime
        .automation_results(f.session, id, 0, 20)
        .await
        .unwrap()["runs"][0]
        .clone()
}

#[tokio::test]
async fn automation_tick_to_real_model_and_replay_has_one_input_and_result() {
    let f = fixture(vec![text("schedule done")], RuntimeSettings::default()).await;
    let id = fire(&f).await;
    f.runtime.drain(Duration::from_secs(10)).await;
    assert_eq!(result(&f, id).await["status"], "completed");
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    f.runtime
        .automation_tick(chrono::Utc::now() + chrono::Duration::hours(2))
        .await
        .unwrap();
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["network_called"], false);
    let session = f.session;
    assert_eq!(
        f.runtime
            .db(move |s| Ok(s.list_inputs(session)?.len()))
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn automation_recovery_distinguishes_unstarted_from_started_without_reexecution() {
    for started in [false, true] {
        let f = fixture(vec![text("once")], RuntimeSettings::default()).await;
        let args = definition(f.session);
        let id = args.id;
        let session = f.session;
        f.runtime.save_automation(args).await.unwrap();
        let run = Uuid::new_v4();
        f.runtime
            .db(move |s| {
                assert!(s.automation_claim(session, id, 1, chrono::Utc::now(), None)?);
                if started {
                    let input = s.pending_inputs(session)?[0].id;
                    s.automation_start_inputs(session, &[input], run)?;
                }
                Ok(())
            })
            .await
            .unwrap();
        f.runtime.recover().await.unwrap();
        if started {
            assert_eq!(result(&f, id).await["status"], "needs_attention");
            assert_eq!(
                f.runtime.state(session).await.unwrap()["controls"]["user_stopped"],
                true
            );
        }
        f.runtime.activate();
        f.runtime.drain(Duration::from_secs(10)).await;
        assert_eq!(f.mock.requests.lock().unwrap().len(), usize::from(!started));
        assert_eq!(
            result(&f, id).await["status"],
            if started {
                "needs_attention"
            } else {
                "completed"
            }
        );
    }
}

#[tokio::test]
async fn automation_does_not_bypass_manual_approval() {
    let f = fixture(
        vec![
            calls(&[(
                "write",
                "file.write",
                json!({"path":"scheduled.txt","content":"never","create_new":true}),
            )]),
            text("denied"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    set_fixture_read_only(&f).await;
    let id = fire(&f).await;
    let approval = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let list = f.runtime.approvals(f.session).await.unwrap();
            if let Some(a) = list["approvals"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["status"] == "pending")
            {
                break a.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!f.workspace.join("scheduled.txt").exists());
    assert_eq!(result(&f, id).await["status"], "running");
    f.runtime
        .approve(
            f.session,
            Uuid::parse_str(approval["id"].as_str().unwrap()).unwrap(),
            false,
            "deny scheduled write".into(),
        )
        .await
        .unwrap();
    f.runtime.drain(Duration::from_secs(10)).await;
    assert!(!f.workspace.join("scheduled.txt").exists());
    assert_ne!(result(&f, id).await["status"], "running");
}

#[tokio::test]
async fn automation_noninteractive_question_stops_and_records_attention() {
    let mut f = fixture(
        vec![calls(&[(
            "question",
            "user.question",
            json!({"question":"Choose","kind":"text","timeout_seconds":30}),
        )])],
        RuntimeSettings::default(),
    )
    .await;
    f.session = f
        .runtime
        .db(|s| {
            Ok(
                s.create_session_with_options(Uuid::new_v4(), "offline", None, false)?
                    .id,
            )
        })
        .await
        .unwrap();
    let id = fire(&f).await;
    f.runtime.drain(Duration::from_secs(10)).await;
    assert_eq!(result(&f, id).await["status"], "needs_attention");
    assert_eq!(
        f.runtime.questions(f.session, 20).await.unwrap()["questions"][0]["status"],
        "needs_input"
    );
    assert_eq!(
        f.runtime.state(f.session).await.unwrap()["controls"]["user_stopped"],
        true
    );
}

#[tokio::test]
async fn automation_cumulative_budget_is_shared_across_occurrences() {
    let f = fixture(
        vec![text("first"), text("must not send")],
        RuntimeSettings {
            cumulative: crate::budget::BudgetSettings {
                max_requests: Some(1),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    let first = fire(&f).await;
    f.runtime.drain(Duration::from_secs(10)).await;
    assert_eq!(result(&f, first).await["status"], "completed");
    let second = fire(&f).await;
    f.runtime.drain(Duration::from_secs(10)).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert_eq!(result(&f, second).await["status"], "needs_attention");
    assert_eq!(
        f.runtime.state(f.session).await.unwrap()["controls"]["budget_exhausted"],
        true
    );
}
