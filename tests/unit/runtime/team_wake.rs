use super::*;
use crate::runtime::auto_continue_tools::ControlAction;
use crate::runtime::state::AutoContinueStatus;

async fn install_coordinator(f: &Fixture) -> Arc<TeamCoordinator> {
    f.runtime.activate();
    // Finish the activation sweep first. Only the notification under test may
    // wake an idle leader after a member completion.
    done(f).await;
    let runs = ActiveRunRegistry::new();
    f.runtime.install_team_member_runs(runs.clone());
    let coordinator = TeamCoordinator::start(
        f.runtime.store.clone(),
        Some(f.runtime.clone()),
        runs,
        f.runtime.events.clone(),
        "test".into(),
    )
    .await
    .unwrap();
    f.runtime.install_team_coordinator(&coordinator);
    coordinator.set_readiness(true, true);
    coordinator
}

async fn wait_for_requests(f: &Fixture, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.mock.requests.lock().unwrap().len() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("queued work must reach the model without further user input");
    done(f).await;
}

#[tokio::test]
async fn auto_continue_resume_rechecks_member_delivery_blocked_by_user_stop() {
    let f = fixture(
        vec![text("member report"), text("received report")],
        RuntimeSettings::default(),
    )
    .await;
    let coordinator = install_coordinator(&f).await;
    let session = f.session;
    {
        let mut c = f.runtime.lock();
        let state = c.sessions.get_mut(&session).unwrap();
        state.auto_continue.status = AutoContinueStatus::Active;
        state.auto_continue.max_rounds = 1;
    }
    f.runtime.stop(session, StopMode::Immediate).await.unwrap();
    f.runtime
        .db(move |store| {
            store.ensure_team(session)?;
            let member = store.create_member(session, "worker", None, "")?;
            store.send_message(session, None, Some(member.id), "queued while stopped")?;
            // Simulate the original dispatch check completing while stopped.
            assert!(
                store
                    .pending_member_delivery(session, &Default::default())?
                    .is_none()
            );
            assert!(store.busy_member_ids(session)?.contains(&member.id));
            Ok(())
        })
        .await
        .unwrap();
    f.runtime
        .set_auto_continue(session, ControlAction::Resume)
        .await
        .unwrap();
    wait_for_requests(&f, 2).await;
    assert!(coordinator.shutdown(Duration::from_secs(2)).await);
    let requests = f.mock.requests.lock().unwrap();
    assert!(requests[0].to_string().contains("queued while stopped"));
    assert!(requests[1].to_string().contains("member report"));
}

#[tokio::test]
async fn unavailable_member_model_notifies_idle_leader_once() {
    let f = fixture(vec![text("acknowledged")], RuntimeSettings::default()).await;
    let coordinator = install_coordinator(&f).await;
    let session = f.session;
    f.runtime
        .db(move |store| {
            store.ensure_team(session)?;
            let missing = crate::storage::ModelSelection {
                provider_id: "removed".into(),
                model_id: "missing".into(),
            };
            let member = store.create_member(session, "worker", Some(&missing), "")?;
            store.send_message(session, None, Some(member.id), "follow up")?;
            Ok(())
        })
        .await
        .unwrap();
    coordinator.notify(session);
    wait_for_requests(&f, 1).await;
    assert!(coordinator.shutdown(Duration::from_secs(2)).await);
    f.runtime
        .db(move |store| {
            let completions = store.completion_list(session, 10)?;
            assert_eq!(completions.len(), 1);
            assert_eq!(
                completions[0].error_code.as_deref(),
                Some("member_model_unavailable")
            );
            assert!(!store.has_pending_inputs(session)?);
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
}
