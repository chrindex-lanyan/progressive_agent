use super::*;
use crate::goal::{Action, Create, Goal, Phase, Update};
use crate::storage::GoalChange;

fn goal(view: &Value) -> Goal {
    serde_json::from_value(view["goal"].clone()).unwrap()
}

fn change(goal: &Goal, action: Action, objective: Option<&str>) -> GoalChange {
    GoalChange::Update(Update {
        goal_id: goal.id,
        revision: goal.revision,
        action,
        objective: objective.map(str::to_owned),
        max_rounds: None,
        blocked_reason: None,
    })
}

#[tokio::test]
async fn toolbar_goal_edit_resume_and_natural_notification_with_revision_fence() {
    let f = fixture(
        vec![text("first goal round"), text("second goal round")],
        RuntimeSettings::default(),
    )
    .await;
    f.runtime.activate();
    let pending = f
        .runtime
        .db({
            let session = f.session;
            move |s| {
                s.change_goal(
                    session,
                    Uuid::new_v4(),
                    GoalChange::Propose(Create {
                        objective: "Review old evidence".into(),
                        max_rounds: Some(2),
                    }),
                )
            }
        })
        .await
        .unwrap()
        .unwrap()
        .0;
    assert_eq!(pending.phase, Phase::Paused);
    let latest = f.runtime.session_goal(f.session).await.unwrap();
    assert!(!latest["armed"].as_bool().unwrap());
    let edited = goal(
        &f.runtime
            .manage_session_goal(
                f.session,
                change(
                    &pending,
                    Action::Edit,
                    Some("Review the current project evidence"),
                ),
            )
            .await
            .unwrap(),
    );
    assert!(
        f.runtime
            .manage_session_goal(f.session, change(&pending, Action::Resume, None))
            .await
            .is_err()
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
    f.runtime
        .manage_session_goal(f.session, change(&edited, Action::Resume, None))
        .await
        .unwrap();
    done(&f).await;
    let current = f.runtime.session_goal(f.session).await.unwrap();
    assert_eq!(goal(&current).phase, Phase::Exhausted);
    assert_eq!(goal(&current).rounds_started, 2);
    assert_eq!(current["armed"], false);
    let h = events(&f).await;
    assert_eq!(h.iter().filter(|e| e.kind == "goal.round").count(), 2);
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]
            .to_string()
            .contains("Review the current project evidence")
    );
    assert!(
        requests[1]
            .to_string()
            .contains("continuation round 2 of 2")
    );
}

#[tokio::test]
async fn toolbar_goal_extension_during_last_round_preserves_arming() {
    let f = fixture(
        vec![text("last original round"), text("extended round")],
        RuntimeSettings::default(),
    )
    .await;
    f.runtime.activate();
    *f.mock.delay.lock().unwrap() = Some(Duration::from_millis(350));
    f.runtime
        .manage_session_goal(
            f.session,
            GoalChange::Create(Create {
                objective: "Check the evidence".into(),
                max_rounds: Some(1),
            }),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.mock.requests.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let active = goal(&f.runtime.session_goal(f.session).await.unwrap());
    assert_eq!(active.rounds_started, 1);
    f.runtime
        .manage_session_goal(
            f.session,
            GoalChange::Update(Update {
                goal_id: active.id,
                revision: active.revision,
                action: Action::Edit,
                max_rounds: Some(2),
                objective: None,
                blocked_reason: None,
            }),
        )
        .await
        .unwrap();
    done(&f).await;
    let current = goal(&f.runtime.session_goal(f.session).await.unwrap());
    assert_eq!(current.phase, Phase::Exhausted);
    assert_eq!(current.rounds_started, 2);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn toolbar_goal_pause_and_manual_stop_do_not_grant_a_new_round() {
    let f = fixture(
        vec![text("bounded work in progress")],
        RuntimeSettings::default(),
    )
    .await;
    f.runtime.activate();
    *f.mock.delay.lock().unwrap() = Some(Duration::from_millis(350));
    f.runtime
        .manage_session_goal(
            f.session,
            GoalChange::Create(Create {
                objective: "Inspect the project".into(),
                max_rounds: Some(4),
            }),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.mock.requests.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let active = goal(&f.runtime.session_goal(f.session).await.unwrap());
    let paused = goal(
        &f.runtime
            .manage_session_goal(f.session, change(&active, Action::Pause, None))
            .await
            .unwrap(),
    );
    assert_eq!(paused.phase, Phase::Paused);
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    let error = f
        .runtime
        .manage_session_goal(f.session, change(&paused, Action::Resume, None))
        .await
        .unwrap_err();
    assert_eq!(error.code, crate::wire::CONFLICT);
    let latest = f.runtime.session_goal(f.session).await.unwrap();
    assert_eq!(goal(&latest), paused);
    assert_eq!(latest["armed"], false);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
}
