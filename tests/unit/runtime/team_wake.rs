use super::*;
use crate::runtime::auto_continue_tools::ControlAction;
use crate::runtime::state::AutoContinueStatus;

pub(super) async fn install_coordinator(f: &Fixture) -> Arc<TeamCoordinator> {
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
async fn team_wait_tracks_spawn_and_followup_without_repeating_other_members_reports() {
    let f = fixture(
        vec![text("first report"), text("second report")],
        RuntimeSettings::default(),
    )
    .await;
    let coordinator = install_coordinator(&f).await;
    let session = f.session;
    f.runtime
        .db(move |store| {
            store.set_team_mode(session, true)?;
            store.ensure_team(session)?;
            store.create_member(session, "unrelated", None, "")?;
            Ok(())
        })
        .await
        .unwrap();
    let (run, step) = admission_owner(&f).await;
    let invoke = async |name: &str, args: Value| {
        let slot = CallSlot {
            index: 0,
            call_id: Uuid::new_v4(),
            primary_result_event_id: Uuid::new_v4(),
            provider_tool_id: Uuid::new_v4().to_string(),
            name: name.into(),
            provider_tool_name: wire_tool_name(name).into(),
            raw_arguments: args.to_string(),
        };
        let snapshot = record_artifact_call(&f, run, &step, &slot).await;
        f.runtime
            .call_from_snapshot(session, run, &step, &slot, Some((snapshot, false)))
            .await
            .unwrap();
        let h = events(&f).await;
        let event = h
            .iter()
            .find(|e| e.event_id == slot.primary_result_event_id)
            .unwrap();
        let receipt = crate::projection::message_from_reader(
            &|asset| f.runtime.store.lock().unwrap().read_asset(asset),
            event,
        )
        .unwrap();
        let mut outcome: Value =
            serde_json::from_str(receipt["content"].as_str().unwrap()).unwrap();
        assert_eq!(outcome["status"], "completed", "{outcome}");
        outcome["result"].take()
    };

    let poll = json!({"scope":"current_run","timeout_ms":0});
    assert_eq!(
        invoke("team.wait", poll.clone()).await["members"],
        json!([])
    );
    let spawn = invoke("team.spawn", json!({"name":"reviewer","task":"first"})).await;
    let wait = json!({"scope":"current_run","mode":"all","timeout_ms":5000});
    let first = invoke("team.wait", wait.clone()).await;
    assert_eq!(first["status"], "settled", "{first}");
    assert_eq!(first["members"].as_array().unwrap().len(), 1);
    assert_eq!(first["members"][0]["message_id"], spawn["message_id"]);
    assert_eq!(first["members"][0]["untrusted_text"], "first report");
    let roster = invoke("team.wait", json!({"timeout_ms":0})).await;
    assert_eq!(roster["members"].as_array().unwrap().len(), 2);
    assert!(
        roster["members"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row.get("untrusted_text").is_none())
    );
    let followup = invoke(
        "team.message",
        json!({"member_id":spawn["member_id"],"content":"second"}),
    )
    .await;
    let second = invoke("team.wait", wait).await;
    assert_eq!(second["members"][0]["message_id"], followup["message_id"]);
    assert_eq!(second["members"][0]["untrusted_text"], "second report");
    assert!(coordinator.shutdown(Duration::from_secs(2)).await);
}

#[tokio::test]
async fn auto_continue_wait_is_reported_only_after_yield_and_tracks_busy_members() {
    let f = fixture(
        vec![
            calls(&[("start", "auto.continue", json!({"action":"start"}))]),
            text("waiting for workers"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let session = f.session;
    // No coordinator: deliveries remain pending until explicitly settled.
    let worker = f
        .runtime
        .db(move |store| {
            store.ensure_team(session)?;
            let worker = store.create_member(session, "worker", None, "")?;
            store.create_member(session, "idle", None, "")?;
            store.send_message(session, None, Some(worker.id), "queued")?;
            Ok(worker.id)
        })
        .await
        .unwrap();
    let mut notices = f.runtime.events.subscribe();
    submit(&f).await;
    done(&f).await;
    let mut saw_running = false;
    let mut saw_wait = false;
    while let Ok(event) = notices.try_recv() {
        let state = &event["params"];
        if event["method"] == "session.state" && state["auto_continue"]["status"] == "active" {
            if !state["active_run_id"].is_null() {
                assert!(state["auto_continue_waiting_members"].is_null());
                saw_running = true;
            } else if state["auto_continue_waiting_members"] == json!(["worker"]) {
                saw_wait = true;
            }
        }
    }
    assert!(saw_running && saw_wait);
    assert_eq!(
        f.runtime.state(session).await.unwrap()["auto_continue_waiting_members"],
        json!(["worker"])
    );
    f.runtime
        .set_auto_continue(session, ControlAction::Pause)
        .await
        .unwrap();
    assert!(
        f.runtime.state_window(session).await.unwrap()["auto_continue_waiting_members"].is_null()
    );
    f.runtime
        .set_auto_continue(session, ControlAction::Resume)
        .await
        .unwrap();
    let waiting = f.runtime.state_window(session).await.unwrap();
    assert_eq!(waiting["auto_continue_waiting_members"], json!(["worker"]));
    assert_eq!(waiting["auto_continue"]["rounds_used"], 0);
    f.runtime
        .db(move |store| store.stop_member(session, worker))
        .await
        .unwrap();
    let cleared = f.runtime.state_window(session).await.unwrap();
    assert!(cleared["auto_continue_waiting_members"].is_null());
    assert_eq!(cleared["auto_continue"]["status"], "active");
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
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

async fn send_review(f: &Fixture) -> (Uuid, Uuid) {
    let session = f.session;
    f.runtime
        .db(move |store| {
            store.ensure_team(session)?;
            let worker = store.create_member(session, "reviewer", None, "")?;
            let request = store.send_message(session, None, Some(worker.id), "review-change-42")?;
            Ok((worker.id, request.id))
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn member_retry_settles_once_and_wakes_idle_leader_with_terminal_outcome() {
    for failures in 0..=2 {
        let mut replies = vec![(503, Value::Null); failures];
        let succeeded = failures < 2;
        if succeeded {
            replies.push(text("review-report-42"));
        }
        let attempts = replies.len();
        replies.push(text("leader acknowledged"));
        let f = fixture(
            replies,
            RuntimeSettings {
                model_retry_limit: 1,
                ..RuntimeSettings::default()
            },
        )
        .await;
        let coordinator = install_coordinator(&f).await;
        let session = f.session;
        let (member, message) = send_review(&f).await;
        coordinator.notify(session);
        wait_for_requests(&f, attempts + 1).await;
        assert!(coordinator.shutdown(Duration::from_secs(2)).await);
        // A delayed duplicate wake cannot consume the outcome twice.
        f.runtime.notify_team_input(session).await.unwrap();
        done(&f).await;
        let (run, notice) = f
            .runtime
            .db(move |store| {
                let mut runs = store.member_runs(session, member)?;
                let mut completions = store.completion_list(session, 10)?;
                assert_eq!(runs.len(), 1);
                assert_eq!(completions.len(), 1);
                let run = runs.pop().unwrap();
                let completion = completions.pop().unwrap();
                assert_eq!(completion.run_id, run.id);
                assert_eq!(completion.status, run.status);
                assert_eq!(completion.error_code, run.error_code);
                let receipt = store
                    .member_wait_result(session, crate::team::MemberWaitTarget::Message(message))?;
                assert_eq!(receipt["run_id"], json!(run.id));
                assert_eq!(receipt["status"], run.status);
                assert!(!store.has_pending_inputs(session)?);
                assert!(store.busy_member_ids(session)?.is_empty());
                Ok((run, completion.id))
            })
            .await
            .unwrap();
        assert_eq!(run.requests_used, attempts as u64);
        assert_eq!(run.status, if succeeded { "completed" } else { "failed" });
        let history = events(&f).await;
        assert_eq!(
            history
                .iter()
                .filter(|e| e.kind == "user.message" && e.payload["input_id"] == json!(notice))
                .count(),
            1
        );
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), attempts + 1);
        assert!(
            requests[0]["messages"]
                .to_string()
                .contains("review-change-42")
        );
        if attempts > 1 {
            assert_eq!(requests[0], requests[1]);
        }
        let leader = requests[attempts]["messages"].to_string();
        assert!(leader.contains(&run.id.to_string()));
        if succeeded {
            assert!(leader.contains("review-report-42"));
        } else {
            assert!(leader.contains(run.error_code.as_deref().unwrap()));
        }
    }
}

#[tokio::test]
async fn stop_during_member_retry_defers_failure_until_leader_resume_after_reopen() {
    let mut f = fixture(
        vec![
            (503, Value::Null),
            (503, Value::Null),
            text("failure noted"),
        ],
        RuntimeSettings {
            model_retry_limit: 1,
            ..RuntimeSettings::default()
        },
    )
    .await;
    let session = f.session;
    f.runtime.hydrate(session).await.unwrap();
    f.runtime.bind_session_model(session).await.unwrap();
    let coordinator = install_coordinator(&f).await;
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.mock.hold_reply.lock().unwrap() = Some((2, gate.clone()));
    let mut notices = f.runtime.events.subscribe();
    let (member, _) = send_review(&f).await;
    coordinator.notify(session);
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    f.runtime.stop(session, StopMode::Immediate).await.unwrap();
    gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notice = notices.recv().await.unwrap();
            if notice["method"] == "team.activity"
                && notice["params"]["kind"] == "completion"
                && notice["params"]["member_id"] == json!(member)
            {
                assert_eq!(notice["params"]["status"], "failed");
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(coordinator.shutdown(Duration::from_secs(2)).await);
    reopen_fixture(&mut f).await;
    f.runtime.activate();
    done(&f).await;
    assert!(controls(&f).await.user_stopped);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let report = f
        .runtime
        .db(move |store| {
            let reports = store.completion_list(session, 10)?;
            assert_eq!(reports.len(), 1);
            assert!(store.has_pending_inputs(session)?);
            Ok(reports.into_iter().next().unwrap())
        })
        .await
        .unwrap();
    f.runtime.resume(session, false).await.unwrap();
    wait_for_requests(&f, 3).await;
    assert!(
        !f.runtime
            .db(move |store| store.has_pending_inputs(session))
            .await
            .unwrap()
    );
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let leader = requests[2]["messages"].to_string();
    assert!(leader.contains(&report.run_id.to_string()));
    assert!(leader.contains(report.error_code.as_deref().unwrap()));
}

#[tokio::test]
async fn one_startup_wake_settles_both_messages_when_member_model_is_unavailable() {
    let mut f = fixture(
        vec![text("acknowledged"), text("acknowledged again")],
        RuntimeSettings::default(),
    )
    .await;
    let session = f.session;
    f.runtime.hydrate(session).await.unwrap();
    f.runtime.bind_session_model(session).await.unwrap();
    let (member, a, b) = f
        .runtime
        .db(move |store| {
            store.ensure_team(session)?;
            // Simulate an existing member pinned to a model removed before restart.
            let old = crate::storage::ModelSelection {
                provider_id: "removed".into(),
                model_id: "stale".into(),
            };
            let member = store.create_member(session, "reviewer", Some(&old), "")?.id;
            let a = store
                .send_message(session, None, Some(member), "inspect changes")?
                .id;
            let b = store
                .send_message(session, None, Some(member), "also check tests")?
                .id;
            Ok((member, a, b))
        })
        .await
        .unwrap();
    reopen_fixture(&mut f).await;
    let coordinator = install_coordinator(&f).await;
    // Mirror Core readiness, which notifies once per pending session.
    let pending = f
        .runtime
        .db(|store| store.pending_member_delivery_sessions())
        .await
        .unwrap();
    assert_eq!(pending, vec![session]);
    let mut notices = f.runtime.events.subscribe();
    coordinator.notify(session);
    // The leader may receive both notices in one turn or in separate turns.
    // Wait for the two terminal writes, not a particular number of model calls.
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut settled = 0;
        while settled < 2 {
            let event = notices.recv().await.unwrap();
            let params = &event["params"];
            if event["method"] == "team.activity"
                && params["kind"] == "run"
                && params["member_id"] == json!(member)
                && params["status"] == "failed"
            {
                settled += 1;
            }
        }
    })
    .await
    .expect("one startup wake must settle both queued messages");
    assert!(coordinator.shutdown(Duration::from_secs(2)).await);
    done(&f).await;
    f.runtime
        .db(move |store| {
            let mut ids = std::collections::BTreeSet::new();
            for message in [a, b] {
                let receipt = store
                    .member_wait_result(session, crate::team::MemberWaitTarget::Message(message))?;
                assert_eq!(receipt["status"], "failed");
                assert_eq!(receipt["error_code"], "member_model_unavailable");
                assert!(
                    ids.insert(serde_json::from_value::<Uuid>(receipt["run_id"].clone()).unwrap())
                );
            }
            let completions = store.completion_list(session, 10)?;
            assert_eq!(completions.len(), 2);
            for completion in completions {
                assert!(ids.remove(&completion.run_id));
            }
            assert!(store.busy_member_ids(session)?.is_empty());
            assert!(!store.has_pending_inputs(session)?);
            Ok(())
        })
        .await
        .unwrap();
}
