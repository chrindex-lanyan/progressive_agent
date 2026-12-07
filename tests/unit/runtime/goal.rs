use super::*;
use crate::goal::{Action, Create, Goal, Phase, Update};
use crate::storage::GoalChange;

async fn saved(f: &Fixture) -> Goal {
    let session = f.session;
    f.runtime
        .db(move |s| s.session_goal(session))
        .await
        .unwrap()
        .unwrap()
}

async fn seed(f: &Fixture, cap: u32) -> Goal {
    let session = f.session;
    f.runtime
        .db(move |s| {
            s.change_goal(
                session,
                Uuid::new_v4(),
                GoalChange::Create(Create {
                    objective: "Verify release evidence".into(),
                    max_rounds: Some(cap),
                }),
            )
        })
        .await
        .unwrap()
        .unwrap()
        .0
}

fn update(goal: &Goal, revision: u64, action: &str) -> Value {
    json!({"goal_id":goal.id,"revision":revision,"action":action})
}

async fn submit_armed(f: &Fixture, goal: &Goal) {
    // Inject the in-memory grant in this runtime test; the human management
    // API is responsible for granting it, never the model tool.
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .goal_armed = Some(goal.id);
    submit(f).await;
}

#[tokio::test]
async fn model_goal_proposal_does_not_grant_automatic_rounds() {
    let f = fixture(
        vec![
            calls(&[(
                "create",
                "goal.create",
                json!({"objective":"Verify the release","max_rounds":2}),
            )]),
            text("Recorded the goal for human approval."),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.runtime.activate();
    f.runtime
        .submit(
            f.session,
            Uuid::new_v4(),
            "Record a long-term goal to verify the release.".into(),
        )
        .await
        .unwrap();
    done(&f).await;
    let goal = saved(&f).await;
    assert_eq!(goal.phase, Phase::Paused);
    assert_eq!(goal.rounds_started, 0);
    assert!(!f.runtime.goal_is_armed(f.session, Some(&goal)));
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert!(
        !events(&f)
            .await
            .iter()
            .any(|event| event.kind == "goal.round")
    );
}

#[tokio::test]
async fn natural_goal_rounds_count_once_and_stop_at_cap() {
    let f = fixture(
        vec![
            text("Starting the goal."),
            calls(&[
                ("read-one", "goal.get", json!({})),
                ("read-two", "goal.get", json!({})),
            ]),
            text("Round one completed without a final result."),
            text("Round two finished, without claiming success."),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let goal = seed(&f, 2).await;
    submit_armed(&f, &goal).await;
    done(&f).await;
    let goal = saved(&f).await;
    assert_eq!(goal.phase, Phase::Exhausted);
    assert_eq!(goal.rounds_started, 2);
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["goal"]["phase"], "exhausted");
    assert_eq!(state["goal_armed"], false);
    let events = events(&f).await;
    let rounds = events
        .iter()
        .filter(|ev| ev.kind == "goal.round")
        .collect::<Vec<_>>();
    assert_eq!(rounds.len(), 2);
    assert_ne!(rounds[0].payload["run_id"], rounds[1].payload["run_id"]);
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    assert!(
        requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "goal_create")
    );
    assert!(
        requests[1]
            .to_string()
            .contains("continuation round 1 of 2")
    );
    assert!(
        requests[3]
            .to_string()
            .contains("continuation round 2 of 2")
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn admitted_goal_reports_completion_but_cannot_raise_its_cap() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let goal = seed(&f, 1).await;
    let mut raise = update(&goal, 2, "edit");
    raise["max_rounds"] = json!(50);
    let mut edit = update(&goal, 2, "edit");
    edit["objective"] = json!("Verify release evidence\nUse the recorded checklist.");
    let mut replacement = update(&goal, 2, "edit");
    replacement["objective"] = json!("Start an unrelated task");
    f.mock.replies.lock().unwrap().extend([
        text("Continuing the recorded goal."),
        calls(&[
            ("raise", "goal.update", raise),
            ("replace", "goal.update", replacement),
            ("edit", "goal.update", edit),
            ("complete", "goal.update", update(&goal, 3, "complete")),
        ]),
        text("Verified the objective."),
    ]);
    submit_armed(&f, &goal).await;
    done(&f).await;
    let goal = saved(&f).await;
    assert_eq!(
        goal.objective,
        "Verify release evidence\nUse the recorded checklist."
    );
    assert_eq!(goal.phase, Phase::Completed);
    assert_eq!(goal.rounds_started, 1);
    assert_eq!(goal.max_rounds, 1);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    assert!(events(&f).await.iter().any(|event| {
        event.kind == "tool.result"
            && event
                .payload
                .to_string()
                .contains("only human session controls")
    }));
    assert!(events(&f).await.iter().any(|event| {
        event.kind == "tool.result"
            && event
                .payload
                .to_string()
                .contains("must preserve the recorded objective")
    }));
}

#[tokio::test]
async fn goal_stop_and_recovery_require_explicit_rearm() {
    let mut f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let goal = seed(&f, 3).await;
    f.mock.replies.lock().unwrap().extend([
        text("Preparing to continue."),
        text("Do not continue automatically after stop."),
    ]);
    *f.mock.delay.lock().unwrap() = Some(Duration::from_millis(250));
    submit_armed(&f, &goal).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.mock.requests.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    f.runtime
        .stop(f.session, StopMode::Immediate)
        .await
        .unwrap();
    done(&f).await;
    assert!(controls(&f).await.user_stopped);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert_eq!(saved(&f).await.rounds_started, 1);
    assert!(f.runtime.lock().sessions[&f.session].goal_armed.is_none());
    reopen_fixture(&mut f).await;
    assert_eq!(saved(&f).await.id, goal.id);
    assert_eq!(saved(&f).await.rounds_started, 1);
    assert!(f.runtime.lock().sessions[&f.session].goal_armed.is_none());
}

#[tokio::test]
async fn admitted_goal_can_report_a_concrete_blocker() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let goal = seed(&f, 4).await;
    let mut block = update(&goal, 2, "block");
    block["blocked_reason"] = json!("Required fixture is missing from the approved workspace");
    f.mock.replies.lock().unwrap().extend([
        text("Continuing the recorded goal."),
        calls(&[("block", "goal.update", block)]),
        text("Blocked on missing fixture."),
    ]);
    submit_armed(&f, &goal).await;
    done(&f).await;
    let result = saved(&f).await;
    assert_eq!(result.phase, Phase::Blocked);
    assert_eq!(result.rounds_started, 1);
    assert!(result.blocked_reason.unwrap().contains("fixture"));
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn admitted_goal_can_pause_but_neither_turn_can_resume_through_model_tools() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let goal = seed(&f, 2).await;
    f.mock.replies.lock().unwrap().extend([
        calls(&[("resume-human", "goal.update", update(&goal, 1, "resume"))]),
        text("Arming is handled by the session controls."),
        calls(&[("pause", "goal.update", update(&goal, 2, "pause"))]),
        calls(&[("resume-round", "goal.update", update(&goal, 3, "resume"))]),
        text("Paused for human review."),
    ]);
    submit_armed(&f, &goal).await;
    done(&f).await;
    let goal = saved(&f).await;
    assert_eq!(goal.phase, Phase::Paused);
    assert_eq!(goal.rounds_started, 1);
    assert_eq!(goal.revision, 3);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 5);
    assert_eq!(
        events(&f)
            .await
            .iter()
            .filter(|event| event.kind == "tool.result"
                && event
                    .payload
                    .to_string()
                    .contains("only human session controls"))
            .count(),
        2
    );
}

#[tokio::test]
async fn admitted_goal_cannot_adopt_an_independent_human_revision() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let goal = seed(&f, 3).await;
    f.mock.replies.lock().unwrap().extend([
        text("Continuing the recorded goal."),
        calls(&[("read-human-pause", "goal.get", json!({}))]),
        calls(&[(
            "override-human-pause",
            "goal.update",
            update(&goal, 3, "complete"),
        )]),
        text("The human paused the goal."),
    ]);
    *f.mock.delay.lock().unwrap() = Some(Duration::from_millis(250));
    submit_armed(&f, &goal).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.mock.requests.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let session = f.session;
    let id = goal.id;
    // Change via the persistence boundary without adopting a model revision.
    // Keep the volatile grant in place to prove the round's own CAS is needed.
    f.runtime
        .db(move |store| {
            store.change_goal(
                session,
                Uuid::new_v4(),
                GoalChange::Update(Update {
                    goal_id: id,
                    revision: 2,
                    action: Action::Pause,
                    objective: None,
                    max_rounds: None,
                    blocked_reason: None,
                }),
            )
        })
        .await
        .unwrap()
        .unwrap();
    done(&f).await;
    let goal = saved(&f).await;
    assert_eq!(
        (goal.phase, goal.revision, goal.rounds_started),
        (Phase::Paused, 3, 1)
    );
    let results = events(&f).await;
    assert!(results.iter().any(|e| {
        e.kind == "tool.result"
            && e.payload
                .to_string()
                .contains("goal change needs direct human authority")
    }));
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn human_input_after_goal_snapshot_keeps_the_round_available() {
    let f = fixture(
        vec![text("Answering the human input.")],
        RuntimeSettings::default(),
    )
    .await;
    let goal = seed(&f, 1).await;
    let session = f.session;
    f.runtime.activate();
    f.runtime
        .lock()
        .sessions
        .get_mut(&session)
        .unwrap()
        .goal_armed = Some(goal.id);
    let gate = Arc::new(InputBatchGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.pending_input_fence_gate.lock().unwrap() = Some(gate.clone());
    f.runtime.kick_with_goal(session, Some(goal));
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    let admitted = saved(&f).await;
    assert_eq!(admitted.rounds_started, 1);
    f.runtime
        .db(move |s| {
            s.change_goal(
                session,
                Uuid::new_v4(),
                GoalChange::Update(Update {
                    goal_id: admitted.id,
                    revision: admitted.revision,
                    action: Action::Pause,
                    objective: None,
                    max_rounds: None,
                    blocked_reason: None,
                }),
            )?;
            s.enqueue_input(session, Uuid::new_v4(), "Handle my new input first")
        })
        .await
        .unwrap();
    *f.runtime.pending_input_fence_gate.lock().unwrap() = None;
    gate.release.notify_one();
    done(&f).await;
    let actual = saved(&f).await;
    assert_eq!((actual.phase, actual.rounds_started), (Phase::Paused, 0));
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let human_request = requests[0]["messages"].to_string();
    assert!(human_request.contains("Handle my new input first"));
    assert!(!human_request.contains("continuation round 1 of 1"));
}

#[tokio::test]
async fn goal_admission_does_not_count_stale_or_pending_candidates() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let goal = seed(&f, 3).await;
    let session = f.session;
    let mut stale = goal.clone();
    stale.revision += 1;
    let change = |expected| GoalChange::Round {
        expected,
        run: Uuid::new_v4(),
        step: Uuid::new_v4(),
    };
    assert!(
        f.runtime
            .db(move |s| s.change_goal(session, Uuid::new_v4(), change(stale)))
            .await
            .unwrap()
            .is_none()
    );
    f.runtime
        .submit(session, Uuid::new_v4(), "Pending user input".into())
        .await
        .unwrap();
    assert!(
        f.runtime
            .db(move |s| s.change_goal(session, Uuid::new_v4(), change(goal)))
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(saved(&f).await.rounds_started, 0);
}
