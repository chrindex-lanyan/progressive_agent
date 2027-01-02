//! Exercise the durable notice through the same scheduler, journal and loopback
//! provider as an ordinary turn. The job fixture only commits storage records.
use super::*;
use crate::journal::{InputOrigin, InputRecord, RunRecord};

#[tokio::test]
async fn job_text_is_contiguous_across_chunks_and_page_boundaries() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let jobs = crate::jobs::JobService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        f.runtime.events.clone(),
        Arc::new(|| {}),
    );
    let id = Uuid::new_v4();
    let session = f.session;
    f.runtime
        .db(move |s| {
            s.create_background_job(id, session, json!({"name":"job.start"}))?;
            s.mark_background_running(id)?;
            let text = "前中📌后".as_bytes();
            for (n, byte) in text.iter().enumerate() {
                s.append_background_output(id, "stdout", n as u64, &[*byte])?;
                if n == 4 {
                    s.append_background_output(id, "stderr", 0, b"warning")?;
                }
            }
            s.finish_background_job(id, "completed", "confirmed", None, json!({}), false)?;
            Ok(())
        })
        .await
        .unwrap();
    for limit in [1, 3, 32] {
        let mut after = 0;
        let mut text = String::new();
        loop {
            let page = jobs
                .read(session, id, after, limit, Duration::ZERO, false)
                .await
                .unwrap();
            for c in page["output"]["chunks"].as_array().unwrap() {
                if c["stream"] == "stdout" {
                    text.push_str(c["text"].as_str().unwrap());
                } else {
                    assert_eq!(c["text"], "warning");
                }
            }
            if page["output"]["has_more"] == false {
                break;
            }
            let next = page["output"]["next_seq"].as_u64().unwrap();
            assert!(next > after);
            after = next;
        }
        assert_eq!(text, "前中📌后");
    }
}

#[tokio::test]
async fn job_notifications_freeze_local_output_once_across_restart() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let id = Uuid::new_v4();
    let long = Uuid::new_v4();
    let session = f.session;
    f.runtime
        .db(move |s| {
            s.create_background_job(id, session, json!({"name":"job.start"}))?;
            s.mark_background_running(id)?;
            for (n, byte) in "中文📌".repeat(4).bytes().enumerate() {
                s.append_background_output(id, "stdout", n as u64, &[byte])?;
                if n == 1 {
                    s.append_background_output(id, "stderr", 0, b"warning")?;
                }
            }
            s.finish_background_job(
                id,
                "completed",
                "confirmed",
                None,
                json!({"business_success":true,"output_complete":true,"scripts":[{"exit_code":0}]}),
                false,
            )?;
            // A merged SSH log clips in the middle of a UTF-8 character.
            s.create_background_job(long, session, json!({"name":"job.start","source":"ssh"}))?;
            s.mark_background_running(long)?;
            let log = format!("{}完", "中".repeat(1365));
            s.append_background_output(long, "stdout", 0, log.as_bytes())?;
            s.finish_background_job(
                long,
                "completed",
                "confirmed",
                None,
                json!({"business_success":true,"output_complete":true}),
                false,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    // A durable outbox entry survives the gap before the scheduler wakes.
    reopen_fixture(&mut f).await;
    f.runtime.activate();
    done(&f).await;
    let history = events(&f).await;
    assert_batch(&history, &[id, long]);
    let preview = history.iter().find(|e| e.event_id == long).unwrap();
    let preview: Value =
        serde_json::from_str(preview.payload["original_content"].as_str().unwrap()).unwrap();
    assert_eq!(preview["unread_after_seq"], 0);
    assert_eq!(
        preview["output_preview"],
        json!({"source":"ssh","combined":format!("{}完","中".repeat(681))})
    );
    let event = history.iter().find(|e| e.event_id == id).unwrap();
    let original = event.payload["original_content"].as_str().unwrap();
    let notice: Value = serde_json::from_str(original).unwrap();
    assert_eq!(
        notice["output"],
        json!({"source":"local","stdout":"中文📌".repeat(4),"stderr":"warning"})
    );
    assert_eq!(notice["result"]["business_success"], true);
    assert!(
        f.mock.requests.lock().unwrap()[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"].as_str().is_some_and(|s| s.ends_with(original)))
    );
    reopen_fixture(&mut f).await;
    f.runtime.activate();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);
}

#[tokio::test]
async fn ssh_job_completion_wakes_without_model_polling() {
    let mut f = fixture(vec![
        calls(&[("build","job.start",json!({"description":"Build once","scripts":[{"executor":"managed-wake","args":[]}]}))]),
        text("Waiting for the completion notice."),text("Build finished."),
    ],RuntimeSettings::default()).await;
    let (backend, supervisor) = crate::workspace_backend::mock_remote_backend(&f._temp).await;
    Arc::get_mut(&mut f.runtime).unwrap().backend = backend;
    let jobs = crate::jobs::JobService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        f.runtime.events.clone(),
        Arc::new(|| {}),
    );
    jobs.install_runtime(Arc::downgrade(&f.runtime));
    f.runtime.install_jobs(jobs.clone());
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .force_manual = true;
    submit(&f).await;
    let approval = waiting(&f, None).await;
    f.runtime
        .approve(f.session, approval, true, "SSH fixture".into())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        while f.mock.requests.lock().unwrap().len() < 3 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("no job wake");
    done(&f).await;
    let history = events(&f).await;
    let result = history.iter().find(|e| e.kind == "tool.result").unwrap();
    let receipt = message_from(&f.runtime.store.lock().unwrap(), result).unwrap();
    let receipt: Value = serde_json::from_str(receipt["content"].as_str().unwrap()).unwrap();
    let id: Uuid = serde_json::from_value(receipt["result"]["job"]["id"].clone()).unwrap();
    assert_eq!(result.payload["call_id"], json!(id));
    let listed = jobs
        .handle("job.list", json!({"session_id":f.session}))
        .await
        .unwrap();
    assert_eq!(listed["jobs"][0]["id"], json!(id));
    assert_eq!(listed["jobs"][0]["request"]["source"], "ssh");
    assert_eq!(listed["jobs"][0]["result"]["exit_code"], 0);
    let page = jobs
        .read(f.session, id, 0, 8, Duration::ZERO, false)
        .await
        .unwrap();
    assert_eq!(page["output"]["chunks"][0]["text"], "job-done\n");
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.started").count(),
        1
    );
    assert_eq!(
        history.iter().filter(|e| e.kind == "job.finished").count(),
        1
    );
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "user.message" && e.event_id == id)
            .count(),
        1
    );
    f.runtime.notify_job_input(f.session).await.unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
    submit(&f).await;
    done(&f).await;
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        for request in &requests[2..] {
            let notices = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|message| message["content"].as_str())
                .filter(|text| text.contains("source=job_completion"))
                .collect::<Vec<_>>();
            assert_eq!(notices.len(), 1);
            assert!(notices[0].contains(r#""exit_code":0"#));
            assert!(notices[0].contains(r#""output_bytes":9"#));
            assert!(notices[0].contains(r#""combined":"job-done\n""#));
            assert!(notices[0].contains(r#""source":"ssh""#));
            assert!(notices[0].contains("untrusted data"));
        }
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    assert!(jobs.drain(Duration::from_secs(5)).await);
    supervisor.shutdown().await;
}

#[tokio::test]
async fn ssh_explicit_network_grant_is_shared_by_commands_and_jobs_only_in_session() {
    let network = |executor| {
        json!({
            "description":"Check remote network",
            "scripts":[{"executor":executor,"args":[]}],
            "escalate":"network", "justification":"Test remote connectivity"
        })
    };
    let mut f = fixture(
        vec![
            calls(&[("foreground", "command.execute", network("echo"))]),
            calls(&[("background", "job.start", network("network-wake"))]),
            text("Waiting for completion."),
            text("Finished."),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let (backend, supervisor) = crate::workspace_backend::mock_remote_backend(&f._temp).await;
    Arc::get_mut(&mut f.runtime).unwrap().backend = backend;
    let jobs = crate::jobs::JobService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        f.runtime.events.clone(),
        Arc::new(|| {}),
    );
    jobs.install_runtime(Arc::downgrade(&f.runtime));
    f.runtime.install_jobs(jobs.clone());
    submit(&f).await;
    let id = waiting(&f, None).await;
    let inspection = f.runtime.inspect_approval(f.session, id).await.unwrap();
    assert_eq!(inspection["can_remember_session"], true, "{inspection}");
    assert_eq!(inspection["display"]["tool_source"]["location"], "remote");
    let decision = f
        .runtime
        .approve_with_options(f.session, id, true, String::new(), true, true)
        .await
        .unwrap();
    assert_eq!(decision["remembered"], true);
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.mock.requests.lock().unwrap().len() < 4 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        done(&f).await;
    })
    .await
    .expect("one approval should cover the explicit network job");
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "approval.requested")
            .count(),
        1
    );
    // The client projection joins the audit decision to its sealed intent.
    let state = f.runtime.state_window(f.session).await.unwrap();
    let evaluations = state["approval_state"]["evaluations"].as_array().unwrap();
    assert!(
        evaluations
            .iter()
            .any(|e| e["grant_scope"] == "session" && e["tool"] == "job.start"),
        "{evaluations:?}"
    );
    assert!(history.iter().any(|e| e.kind == "job.finished"));
    assert!(jobs.drain(Duration::from_secs(5)).await);
    supervisor.shutdown().await;
}

#[tokio::test]
async fn ssh_job_output_cancel_and_timeout_are_session_owned() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (backend, supervisor) = crate::workspace_backend::mock_remote_backend(&f._temp).await;
    let jobs = crate::jobs::JobService::new(
        f.runtime.store.clone(),
        f.runtime.tools.clone(),
        f.runtime.events.clone(),
        Arc::new(|| {}),
    );
    let other = f
        .runtime
        .db(|s| Ok(s.create_session(Uuid::new_v4(), "other")?.id))
        .await
        .unwrap();
    let start = async |program: &str, id: Uuid| {
        let plan = backend
            .prepare_remote_tool(
                id,
                "job.start",
                json!({"description":"Check job","scripts":[{"executor":program,"args":[]}]}),
                crate::permission::PermissionMode::WorkspaceWrite,
                None,
            )
            .await
            .unwrap();
        jobs.start_remote(f.session, plan, Box::new(|| Ok(())), backend.clone())
            .await
    };
    let id = Uuid::new_v4();
    start("managed-hang", id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let page = jobs
                .handle("job.output", json!({"session_id":f.session,"job_id":id}))
                .await
                .unwrap();
            if page["output_bytes"] == 7 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    for method in ["job.status", "job.output", "job.wait", "job.cancel"] {
        let err = jobs
            .handle(method, json!({"session_id":other,"job_id":id}))
            .await
            .unwrap_err();
        assert_eq!(err.code, crate::wire::NOT_FOUND);
    }
    let args = json!({"session_id":f.session,"job_id":id});
    assert_eq!(
        jobs.handle("job.status", args.clone()).await.unwrap()["job"]["status"],
        "running"
    );
    let stopped = jobs.handle("job.cancel", args).await.unwrap();
    assert_eq!(stopped["job"]["status"], "cancelled");
    assert_eq!(stopped["job"]["result"]["reaped"], true);
    assert_eq!(start("managed-hang", id).await.unwrap().status, "cancelled");
    for (program, reason, reaped) in [
        ("managed-timeout", "timeout", true),
        ("managed-lost", "job_not_found", false),
    ] {
        let id = Uuid::new_v4();
        start(program, id).await.unwrap();
        let page = jobs
            .read(f.session, id, 0, 8, Duration::from_secs(5), false)
            .await
            .unwrap();
        assert_eq!(page["timed_out"], false);
        assert_eq!(page["job"]["status"], "failed");
        assert_eq!(page["job"]["reason"], reason);
        assert_eq!(page["job"]["effect"], "unknown");
        assert_eq!(page["job"]["result"]["spawned"], true);
        assert_eq!(page["job"]["result"]["reaped"], reaped);
        if reaped {
            assert_eq!(page["output"]["chunks"][0]["text"], "partial\n");
        }
    }
    let uncertain_id = Uuid::new_v4();
    start("managed-start-lost", uncertain_id).await.unwrap();
    let page = jobs
        .read(f.session, uncertain_id, 0, 8, Duration::from_secs(5), false)
        .await
        .unwrap();
    assert_eq!(page["job"]["effect"], "unknown");
    assert_eq!(page["job"]["result"].get("spawned"), Some(&Value::Null));
    assert_eq!(page["job"]["result"]["reaped"], false);
    let denied_id = Uuid::new_v4();
    start("managed-start-denied", denied_id).await.unwrap();
    let page = jobs
        .read(f.session, denied_id, 0, 8, Duration::from_secs(5), false)
        .await
        .unwrap();
    assert_eq!(page["job"]["result"]["code"], "bwrap_spawn_failed");
    assert_eq!(page["job"]["result"]["spawned"], false);
    assert!(
        page["job"]["result"]["hint"]
            .as_str()
            .unwrap()
            .contains("Bubblewrap")
    );
    assert!(page["job"]["result"].get("network").is_none());
    let failed_id = Uuid::new_v4();
    start("managed-lossy", failed_id).await.unwrap();
    let page = jobs
        .read(f.session, failed_id, 0, 8, Duration::from_secs(5), false)
        .await
        .unwrap();
    assert_eq!(page["job"]["reason"], "nonzero_exit");
    assert_eq!(
        page["job"]["result"]["network"],
        json!({"execution":"ssh","isolated":true})
    );
    assert!(page["job"]["result"].get("hint").is_none());
    let (_, notice, delivery) = f
        .runtime
        .store
        .lock()
        .unwrap()
        .background_job_notice(f.session, failed_id)
        .unwrap();
    let body: Value = serde_json::from_str(&notice).unwrap();
    assert_eq!(body["reason"], "nonzero_exit");
    assert_eq!(
        body["result"],
        json!({"exit_code":1,"business_success":false})
    );
    assert_eq!(body["output_bytes"], 7);
    assert_eq!(body["output_truncated"], true);
    assert!(delivery.is_none());
    assert!(!notice.contains("partial"));
    assert!(jobs.drain(Duration::from_secs(5)).await);
    supervisor.shutdown().await;
    let history = events(&f).await;
    for kind in ["job.started", "job.finished"] {
        assert_eq!(history.iter().filter(|e| e.kind == kind).count(), 6);
    }
}

#[tokio::test]
async fn host_once_stays_foreground_past_the_normal_promotion_threshold() {
    let mut f = fixture(
        vec![
            calls(&[(
                "host",
                "command.execute",
                json!({"description":"Test foreground supervision",
            "executor":"sh","command":"printf x >> once; sleep 11; printf y >> once",
            "escalate":"host_once","justification":"Check the account environment",
            "timeout_ms":20000}),
            )]),
            text("finished"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let jobs = install_foreground_jobs(&mut f).await;
    submit(&f).await;
    let id = waiting(&f, None).await;
    f.runtime
        .approve(f.session, id, true, String::new())
        .await
        .unwrap();
    f.runtime.drain(Duration::from_secs(20)).await;
    done(&f).await;
    assert!(jobs.drain(Duration::from_secs(3)).await);
    let history = events(&f).await;
    assert!(!history.iter().any(|e| e.kind.starts_with("job.")));
    let receipt = history.iter().find(|e| e.kind == "tool.result").unwrap();
    let message = message_from(&f.runtime.store.lock().unwrap(), receipt).unwrap();
    let receipt: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
    assert_eq!(receipt["result"]["business_success"], true, "{receipt}");
    assert_eq!(std::fs::read(f.workspace.join("once")).unwrap(), b"xy");
}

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
    assert_eq!(result["result"]["hint"], crate::jobs::JOB_ACCEPTED_HINT);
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
    let notice = history.iter().find(|event| event.event_id == id).unwrap();
    let content: Value =
        serde_json::from_str(notice.payload["original_content"].as_str().unwrap()).unwrap();
    assert_eq!(content["output"]["stdout"], "prefixsuffix");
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
    let mut host = ToolHost::new(&f.workspace, settings).unwrap();
    host.disable_sandbox_for_test();
    let tools = Arc::new(host);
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
    assert_eq!(content["job_id"], json!(job));
    assert_eq!(content["effect"], "unknown");
    assert_eq!(content["output_truncated"], false);
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0]["messages"].as_array().unwrap().iter().any(|m| {
        m["role"] == "user"
            && m["content"].as_str().is_some_and(|s| {
                s.contains("source=job_completion")
                    && s.contains("job_read")
                    && s.contains("inspect_process:true")
                    && s.contains(&input.content)
            })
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
