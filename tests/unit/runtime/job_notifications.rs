//! Exercise the durable notice through the same scheduler, journal and loopback
//! provider as an ordinary turn. The job fixture only commits storage records.
use super::*;
use crate::journal::{InputOrigin, InputRecord, RunRecord};

#[tokio::test]
async fn foreground_runtime_promotes_at_ten_seconds_and_wakes_without_replay() {
    let mut f = fixture(vec![
        calls(&[("long-command","command.execute",json!({"description":"Verify one long command",
            "scripts":[{"executor":"sh","args":["-c","printf x >> once; printf prefix; sleep 11; printf suffix"]}],
            "timeout_ms":20000}))]),
        text("Track the accepted job, do not rerun."), text("Completion notice received."),
    ],RuntimeSettings::default()).await;
    let jobs = install_foreground_jobs(&mut f).await;
    submit(&f).await;
    let approval = waiting(&f, None).await;
    let start = std::time::Instant::now();
    f.runtime
        .approve(f.session, approval, true, "bounded fixture".into())
        .await
        .unwrap();
    f.runtime.drain(Duration::from_secs(20)).await;
    let history = events(&f).await;
    let result = history
        .iter()
        .find(|event| event.kind == "tool.result")
        .expect("command result");
    let message = message_from(&f.runtime.store.lock().unwrap(), result).unwrap();
    let result: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["result"]["code"], "job_accepted", "{result:?}");
    assert_eq!(result["result"]["foreground_wait_ms"], 10000);
    assert!(start.elapsed() >= Duration::from_secs(10));
    let id: Uuid = serde_json::from_value(result["result"]["job"]["id"].clone()).unwrap();
    let terminal = jobs
        .read(f.session, id, 0, 32, Duration::from_secs(5), false)
        .await
        .unwrap();
    assert_eq!(terminal["job"]["status"], "completed");
    // Observe the actual safe-boundary wake, not only the durable notice.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if f.mock.requests.lock().unwrap().len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("completion did not wake the model");
    assert!(jobs.drain(Duration::from_secs(5)).await);
    done(&f).await;
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("once")).unwrap(),
        "x"
    );
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "tool.started")
            .count(),
        1
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "tool.result")
            .count(),
        1
    );
    let (inputs, _) = inputs_and_runs(&f).await;
    assert_eq!(
        inputs
            .iter()
            .filter(|input| input.origin == InputOrigin::JobCompletion)
            .count(),
        1
    );
    assert!(!f.runtime.lock().sessions[&f.session].controls.needs_review);
}

async fn install_foreground_jobs(f: &mut Fixture) -> Arc<crate::jobs::JobService> {
    let mut settings = ToolSettings::default();
    settings.executors.insert(
        "sh".into(),
        crate::tools::ExecutorSpec {
            program: "/bin/sh".into(),
            env_allowlist: vec!["PATH".into()],
        },
    );
    let tools = Arc::new(ToolHost::new(&f.workspace, settings).unwrap());
    f.runtime = RuntimeService::new(
        f.runtime.store.clone(),
        tools.clone(),
        f.runtime.provider.clone(),
        f.runtime.provider_config.clone(),
        f.runtime.live_settings(),
        f.runtime.events.clone(),
    );
    let jobs = crate::jobs::JobService::new(
        f.runtime.store.clone(),
        tools,
        f.runtime.events.clone(),
        Arc::new(|| {}),
    );
    f.runtime.install_jobs(jobs.clone());
    jobs.install_runtime(Arc::downgrade(&f.runtime));
    f.runtime.recover().await.unwrap();
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .force_manual = true;
    jobs
}

#[tokio::test]
async fn foreground_runtime_stop_respects_current_step() {
    for mode in [StopMode::Boundary, StopMode::Immediate] {
        let mut f = fixture(vec![
            calls(&[("short-command", "command.execute", json!({"description":"Verify step stops",
                "scripts":[
                    {"executor":"sh","args":["-c","printf start > entered; sleep 2; printf finished > finished"]},
                    {"executor":"sh","args":["-c","printf next > next_script"]}], "timeout_ms": 20000})),
                ("next-command", "command.execute", json!({"description":"Run next tool in same step",
                    "scripts":[{"executor":"sh","args":["-c","printf next > next_tool"]}], "timeout_ms": 20000}))]),
            text("Must not run a new model step."),
        ], RuntimeSettings::default()).await;
        let jobs = install_foreground_jobs(&mut f).await;
        submit(&f).await;
        let approval = waiting(&f, None).await;
        f.runtime
            .approve(f.session, approval, true, "bounded fixture".into())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !f.workspace.join("entered").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        f.runtime.stop(f.session, mode).await.unwrap();
        if mode == StopMode::Boundary {
            let approval = waiting(&f, Some(approval)).await;
            f.runtime
                .approve(f.session, approval, true, "same-step fixture".into())
                .await
                .unwrap();
        }
        f.runtime.drain(Duration::from_secs(5)).await;
        let boundary = mode == StopMode::Boundary;
        for marker in ["finished", "next_script", "next_tool"] {
            assert_eq!(
                f.workspace.join(marker).exists(),
                boundary,
                "{mode:?}: {marker}"
            );
        }
        assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
        assert!(jobs.drain(Duration::from_secs(5)).await);
        assert!(
            f.runtime
                .store
                .lock()
                .unwrap()
                .list_background_jobs(f.session)
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn foreground_runtime_boundary_cancels_durable_promotion() {
    let mut f = fixture(
        vec![
            calls(&[(
                "long-command",
                "command.execute",
                json!({"description":"Stop promoted command",
            "scripts":[{"executor":"sh","args":["-c","sleep 18; printf late > after_stop"]}],
            "timeout_ms": 20000}),
            )]),
            text("Track the accepted job."),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let jobs = install_foreground_jobs(&mut f).await;
    let mut notices = f.runtime.events.subscribe();
    submit(&f).await;
    let approval = waiting(&f, None).await;
    f.runtime
        .approve(f.session, approval, true, "promotion fixture".into())
        .await
        .unwrap();
    let id = tokio::time::timeout(Duration::from_secs(16), async {
        loop {
            let event = notices.recv().await.unwrap();
            if event["method"] == "job.started" {
                break serde_json::from_value::<Uuid>(event["params"]["id"].clone()).unwrap();
            }
        }
    })
    .await
    .unwrap();
    f.runtime.stop(f.session, StopMode::Boundary).await.unwrap();
    let terminal = jobs
        .read(f.session, id, 0, 8, Duration::ZERO, false)
        .await
        .unwrap();
    assert_eq!(terminal["job"]["status"], "cancelled", "{terminal}");
    assert_eq!(terminal["job"]["reason"], "session_stopped", "{terminal}");
    assert!(!f.workspace.join("after_stop").exists());
    f.runtime.drain(Duration::from_secs(5)).await;
    assert!(jobs.drain(Duration::from_secs(5)).await);
}

async fn finish_job(f: &Fixture, status: &'static str, effect: &'static str) -> Uuid {
    let session = f.session;
    f.runtime
        .db(move |store| {
            let id = Uuid::new_v4();
            store.create_background_job(id, session, json!({"name":"notification fixture"}))?;
            let job = store.finish_background_job(id, status, effect, None, json!({}), false)?;
            Ok(job.id)
        })
        .await
        .unwrap()
}

async fn enqueue_direct(f: &Fixture) -> Uuid {
    let session = f.session;
    f.runtime
        .db(move |s| {
            Ok(
                s.enqueue_input(session, Uuid::new_v4(), "direct instruction")?
                    .id,
            )
        })
        .await
        .unwrap()
}

async fn inputs_and_runs(f: &Fixture) -> (Vec<InputRecord>, Vec<RunRecord>) {
    let session = f.session;
    f.runtime
        .db(move |s| Ok((s.list_inputs(session)?, s.list_runs(session)?)))
        .await
        .unwrap()
}

// Each input is consumed by one committed snapshot. Members of a mixed batch
// must actually have shared that snapshot, not just appeared in separate runs.
fn assert_batch(history: &[JournalEvent], inputs: &[Uuid]) -> Uuid {
    let mut snapshots = history.iter().filter(|event| {
        event.kind == "request.snapshot"
            && event.payload["input_ids"]
                .as_array()
                .is_some_and(|ids| ids.contains(&json!(inputs[0])))
    });
    let snapshot = snapshots.next().expect("missing input snapshot");
    assert!(snapshots.next().is_none(), "input was included twice");
    let ids = snapshot.payload["input_ids"].as_array().unwrap();
    assert_eq!(ids.len(), inputs.len());
    assert!(inputs.iter().all(|id| ids.contains(&json!(id))));
    snapshot.event_id
}

fn offers(request: &Value, name: &str) -> bool {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == name)
}

async fn assert_live_and_recovered_lock(f: &mut Fixture, locked: bool) {
    assert_eq!(
        f.runtime.lock().sessions[&f.session].team_read_only,
        locked,
        "live boundary"
    );
    reopen_fixture(f).await;
    assert_eq!(
        f.runtime.lock().sessions[&f.session].team_read_only,
        locked,
        "recovered boundary"
    );
}

fn assert_goal_change_denied(history: &[JournalEvent]) {
    assert!(history.iter().any(|e| {
        e.kind == "tool.result"
            && e.payload["effect"] == "none"
            && e.payload
                .to_string()
                .contains("goal change needs direct human authority")
    }));
    assert!(
        history
            .iter()
            .all(|e| !matches!(e.kind.as_str(), "goal.changed" | "goal.round"))
    );
}

async fn entered(signal: &Notify) {
    tokio::time::timeout(Duration::from_secs(8), signal.notified())
        .await
        .expect("runner did not reach the test boundary");
}

#[tokio::test]
async fn job_notifications_pure_job_inherits_team_lock_and_denies_write() {
    let mut f = fixture(
        vec![
            text("Team message received"),
            calls(&[(
                "forbidden",
                "file.write",
                json!({"path":"forbidden.txt","content":"no"}),
            )]),
            text("Notice received without writing"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    seed_leader_message(&f).await;
    f.runtime.activate();
    done(&f).await;
    assert!(f.runtime.lock().sessions[&f.session].team_read_only);

    let job = finish_job(&f, "completed", "none").await;
    f.runtime.notify_job_input(f.session).await.unwrap();
    done(&f).await;
    let history = events(&f).await;
    assert_batch(&history, &[job]);
    let result = history.iter().find(|e| e.kind == "tool.result").unwrap();
    assert_eq!(result.payload["status"], "denied");
    assert_eq!(result.payload["effect"], "none");
    assert!(
        result
            .payload
            .to_string()
            .contains("team_message_read_only")
    );
    assert!(!f.workspace.join("forbidden.txt").exists());
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(!offers(&requests[1], "file_write"));
    }
    assert_live_and_recovered_lock(&mut f, true).await;
}

#[tokio::test]
async fn job_notifications_after_direct_stay_unlocked_but_unattended_without_goal_authority() {
    let mut f = fixture(
        vec![
            text("Direct turn complete"),
            calls(&[(
                "no-human-grant",
                "goal.create",
                json!({"objective":"Unrequested goal"}),
            )]),
            text("Notice handled without creating a goal"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let job = finish_job(&f, "completed", "none").await;
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
    f.runtime.notify_job_input(f.session).await.unwrap();

    let mut observations = Vec::new();
    let caps = |s: &RuntimeSettings| (s.max_steps, s.max_requests, s.max_tool_calls);
    for step in 1..=2 {
        // This is after goal-authority selection and durable request admission;
        // the second request has no new inputs to reapply the unattended caps.
        entered(&gate.entered).await;
        {
            let c = f.runtime.lock();
            let session = &c.sessions[&f.session];
            let owner = session.owner.as_ref().unwrap();
            observations.push((
                session.team_read_only,
                owner.human_goal_authority,
                caps(&owner.settings),
            ));
        }
        if step == 2 {
            *f.runtime.model_admission_gate.lock().unwrap() = None;
        }
        gate.release.notify_one();
    }
    done(&f).await;
    let expected = (
        false,
        false,
        caps(&RuntimeSettings::default().unattended_limits()),
    );
    assert_eq!(
        observations, [expected; 2],
        "both requests are unlocked but non-human and bounded"
    );
    let history = events(&f).await;
    assert_batch(&history, &[job]);
    assert_goal_change_denied(&history);
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(offers(&requests[1], "file_write"));
    }
    assert_live_and_recovered_lock(&mut f, false).await;
}

#[tokio::test]
async fn job_notifications_mixed_batches_grant_direct_before_team_in_live_and_recovery() {
    let mut f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let first_job = finish_job(&f, "completed", "none").await;
    let first_team = seed_leader_message(&f).await;
    f.runtime.activate();
    done(&f).await;
    assert_batch(&events(&f).await, &[first_job, first_team]);
    assert!(!offers(&f.mock.requests.lock().unwrap()[0], "file_write"));
    assert_live_and_recovered_lock(&mut f, true).await;

    let second_team = seed_leader_completion(&f).await;
    let second_job = finish_job(&f, "completed", "none").await;
    let direct = enqueue_direct(&f).await;
    f.runtime.activate();
    done(&f).await;
    assert_batch(&events(&f).await, &[second_job, second_team, direct]);
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(offers(&requests[1], "file_write"));
    }
    assert_live_and_recovered_lock(&mut f, false).await;
}

#[tokio::test]
async fn job_notifications_unknown_wakes_once_without_review_or_duplicate_injection() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    f.runtime.activate();
    done(&f).await; // exclude the activation sweep as a source of this wake
    let job = finish_job(&f, "failed", "unknown").await;
    assert!(f.mock.requests.lock().unwrap().is_empty());
    f.runtime.notify_job_input(f.session).await.unwrap();
    done(&f).await;
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        1,
        "notify must request a real turn"
    );
    for _ in 0..2 {
        f.runtime.notify_job_input(f.session).await.unwrap();
        done(&f).await;
    }
    assert!(!controls(&f).await.needs_review);
    assert!(!f.runtime.lock().sessions[&f.session].controls.needs_review);
    let (inputs, runs) = inputs_and_runs(&f).await;
    let history = events(&f).await;
    let snapshot = assert_batch(&history, &[job]);
    assert_eq!(runs.len(), 1);
    assert_eq!(
        (runs[0].status.as_str(), runs[0].requests),
        ("completed", 1)
    );
    assert_eq!(inputs.len(), 1);
    let input = &inputs[0];
    assert_eq!(
        (input.id, input.operation_id, input.consumed_by),
        (job, job, Some(snapshot))
    );
    assert_eq!(input.origin, InputOrigin::JobCompletion);
    assert!(!input.origin.is_direct() && !input.origin.is_team());
    let notices: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "user.message")
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].event_id, job);
    assert_eq!(notices[0].payload["origin"], "job_completion");
    let content: Value = serde_json::from_str(&input.content).unwrap();
    assert_eq!(content["effect"], "unknown");
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0]["messages"].as_array().unwrap().iter().any(|m| {
        m["role"] == "user"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.contains("source=job_completion") && s.contains(&input.content))
    }));
}

#[tokio::test]
async fn job_notifications_preserve_each_existing_control_gate_and_pending_notice() {
    for flag in [
        ControlFlag::UserStopped,
        ControlFlag::BudgetExhausted,
        ControlFlag::NeedsReview,
    ] {
        let f = fixture(Vec::new(), RuntimeSettings::default()).await;
        f.runtime.activate();
        done(&f).await;
        let session = f.session;
        match flag {
            ControlFlag::UserStopped => {
                f.runtime.stop(session, StopMode::Immediate).await.unwrap();
            }
            _ => f.runtime.flag(session, flag).await.unwrap(),
        }
        let before = f
            .runtime
            .db(move |s| s.controls_versioned(session))
            .await
            .unwrap();
        let job = finish_job(&f, "failed", "unknown").await;
        f.runtime.notify_job_input(session).await.unwrap();
        done(&f).await;
        let after = f
            .runtime
            .db(move |s| s.controls_versioned(session))
            .await
            .unwrap();
        assert_eq!(
            after.revision, before.revision,
            "notify rewrote {flag:?} controls"
        );
        assert_eq!(json!(after.controls), json!(before.controls));
        let (inputs, runs) = inputs_and_runs(&f).await;
        assert!(runs.is_empty(), "{flag:?} admitted a durable run");
        assert!(
            f.mock.requests.lock().unwrap().is_empty(),
            "{flag:?} admitted a provider request"
        );
        assert_eq!(inputs.len(), 1);
        assert_eq!(
            (inputs[0].id, inputs[0].origin, inputs[0].consumed_by),
            (job, InputOrigin::JobCompletion, None)
        );
        assert!(
            !events(&f)
                .await
                .iter()
                .any(|event| event.kind == "user.message")
        );
    }
}

#[tokio::test]
async fn job_notifications_after_frozen_snapshot_wait_for_safe_boundary_without_preempting() {
    // Cover both safe boundaries: the busy owner's next tool-loop step, or a
    // single follow-up run when the frozen request ends the old owner's turn.
    for continues in [true, false] {
        let mut replies = if continues {
            vec![
                calls(&[("read-goal", "goal.get", json!({}))]),
                // The same owner had a real direct grant for the first step;
                // its next JOB-only batch must not borrow that grant.
                calls(&[(
                    "stale-grant",
                    "goal.create",
                    json!({"objective":"Borrowed authority"}),
                )]),
            ]
        } else {
            vec![text("Initial turn complete")]
        };
        replies.push(text("Job notice received"));
        let f = fixture(replies, RuntimeSettings::default()).await;
        let direct = enqueue_direct(&f).await;
        let gate = Arc::new(InputBatchGate {
            entered: Notify::new(),
            release: Notify::new(),
        });
        *f.runtime.pending_input_fence_gate.lock().unwrap() = Some(gate.clone());
        f.runtime.activate();
        entered(&gate.entered).await;
        let owner = f.runtime.lock().sessions[&f.session]
            .owner
            .as_ref()
            .unwrap()
            .run;
        let job = finish_job(&f, "completed", "none").await;
        for _ in 0..2 {
            f.runtime.notify_job_input(f.session).await.unwrap();
        }
        assert_eq!(
            f.runtime.lock().sessions[&f.session]
                .owner
                .as_ref()
                .unwrap()
                .run,
            owner
        );
        assert!(f.mock.requests.lock().unwrap().is_empty());
        let (inputs, runs) = inputs_and_runs(&f).await;
        assert_eq!(
            runs.len(),
            1,
            "another owner admitted a run while the first was frozen"
        );
        assert!(
            inputs
                .iter()
                .any(|input| input.id == job && input.consumed_by.is_none())
        );
        *f.runtime.pending_input_fence_gate.lock().unwrap() = None;
        gate.release.notify_one();
        done(&f).await;

        let history = events(&f).await;
        assert_batch(&history, &[direct]);
        let next_snapshot = assert_batch(&history, &[job]);
        let (inputs, runs) = inputs_and_runs(&f).await;
        assert!(
            inputs
                .iter()
                .any(|input| input.id == job && input.consumed_by == Some(next_snapshot))
        );
        assert!(runs.iter().all(|r| r.status == "completed"));
        assert_eq!(runs[0].id, owner);
        let counts: Vec<_> = runs.iter().map(|r| r.requests).collect();
        assert_eq!(counts, if continues { vec![3] } else { vec![1, 1] });
        if continues {
            assert_goal_change_denied(&history);
        }
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), if continues { 3 } else { 2 });
        let id = job.to_string();
        assert!(!requests[0]["messages"].to_string().contains(&id));
        assert!(requests[1]["messages"].to_string().contains(&id));
    }
}
