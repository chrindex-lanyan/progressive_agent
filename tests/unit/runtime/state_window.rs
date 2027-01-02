use super::*;

#[test]
fn runtime_full_history_verifies_one_snapshot_and_rejects_changed_prefix() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let mut store = Storage::open(&data, root.path()).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "runtime history")
        .unwrap()
        .id;
    let mut expected = Vec::new();
    for n in 2..=65 {
        let event_id = Uuid::new_v4();
        assert!(matches!(
            store.append(EventDraft {
                session_id: session,
                event_id,
                kind: "audit.note".into(),
                created_at: now(),
                payload: json!({"n":n,"text":"original-fixture","action":if n == 65 { "approval_started" } else { "fixture" }}),
            }),
            AppendOutcome::Committed(_)
        ));
        expected.push(event_id);
    }
    let before = crate::storage::journal_scan_count_for_test();
    let history = all_events(&store, session).unwrap();
    assert_eq!(crate::storage::journal_scan_count_for_test() - before, 1);
    assert_eq!(history[0].kind, "session.created");
    assert_eq!(
        history
            .iter()
            .skip(1)
            .map(|event| event.event_id)
            .collect::<Vec<_>>(),
        expected
    );

    let path = data
        .join("sessions")
        .join(session.to_string())
        .join("events.jsonl");

    #[cfg(target_os = "linux")]
    let serialized = std::fs::metadata(&path).unwrap().len() as usize;

    #[cfg(target_os = "linux")]
    {
        // The serialized history fits the budget, but its decoded records do not.
        // A cold state window needs only its own small projection.
        drop(store);
        store = Storage::open_with_settings(
            &data,
            root.path(),
            crate::storage::StorageSettings {
                journal_cache_max_bytes: serialized,
                ..Default::default()
            },
        )
        .unwrap();
        let (facts, _) = RuntimeService::state_history(&mut store, session, true).unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(Some(&facts[0].event_id), expected.last());

        let db = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
        let set_title = |title: &str| {
            db.execute(
                "UPDATE sessions SET title=?1 WHERE id=?2",
                (title, session.to_string()),
            )
            .unwrap();
        };
        set_title("out of sync");
        assert!(RuntimeService::state_history(&mut store, session, true).is_err());
        set_title("runtime history");
        RuntimeService::state_history(&mut store, session, true).unwrap();
    }

    // A changed prefix outside the state window invalidates its cached facts.
    let good = std::fs::read_to_string(&path).unwrap();
    std::fs::write(
        &path,
        good.replacen("original-fixture", "modified-fixture", 1),
    )
    .unwrap();
    assert!(all_events(&store, session).is_err());
    assert!(RuntimeService::state_history(&mut store, session, true).is_err());

    #[cfg(target_os = "linux")]
    {
        std::fs::write(&path, good).unwrap();
        let latest = Uuid::new_v4();
        assert!(matches!(
            store.append(EventDraft {
                session_id: session,
                event_id: latest,
                kind: "audit.note".into(),
                created_at: now(),
                payload: json!({"action":"approval_evaluation","risk_reasons":["a".repeat(serialized + 1)]}),
            }),
            AppendOutcome::Committed(_)
        ));
        let updated = RuntimeService::state_history(&mut store, session, true).unwrap();
        assert_eq!(updated.0.last().unwrap().event_id, latest);
        std::thread::sleep(Duration::from_millis(1100));
        let scans = crate::storage::journal_scan_count_for_test();
        for _ in 0..2 {
            let (facts, _) = RuntimeService::state_history(&mut store, session, true).unwrap();
            assert_eq!(facts.last().unwrap().event_id, latest);
        }
        assert_eq!(crate::storage::journal_scan_count_for_test() - scans, 2);
    }
}

/// Synthetic over-budget history. Only the scan count is a correctness gate.
#[tokio::test]
#[ignore = "long window timing; run explicitly with --nocapture"]
async fn state_window_beyond_the_decoded_journal_budget() {
    use std::io::{BufWriter, Write};
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "long window")
        .unwrap()
        .id;
    drop(store);
    let path = data
        .join("sessions")
        .join(session.to_string())
        .join("events.jsonl");
    let mut fixture = BufWriter::new(
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap(),
    );
    let stamp = now();
    let payload = json!({"action":"approval_started","risk_reasons":["example".repeat(40)],
        "text":"x".repeat(2700)});
    for seq in 2..=22_000 {
        let mut row = json!({"created_at":stamp,"event_id":Uuid::new_v4(),"payload":payload,
            "schema_version":crate::storage::SCHEMA_VERSION,"seq":seq.to_string(),"session_id":session,
            "type":"audit.note"});
        row.sort_all_objects();
        row["checksum"] = json!(digest(&encode(&row).unwrap()));
        serde_json::to_writer(&mut fixture, &row).unwrap();
        fixture.write_all(b"\n").unwrap();
    }
    fixture.flush().unwrap();
    drop(fixture);
    let bytes = path.metadata().unwrap().len();
    assert!(bytes > 64 * 1024 * 1024);
    let store = Storage::open(&data, &workspace).unwrap();
    let runtime = RuntimeService::new(
        Arc::new(Mutex::new(store)),
        Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
        broadcast::channel(16).0,
    );
    runtime.recover().await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let scans = || runtime.db(|_| Ok(crate::storage::journal_scan_count_for_test()));
    let start = Instant::now();
    let first = runtime.state_window(session).await.unwrap();
    let cold = start.elapsed();
    let before = scans().await.unwrap();
    let start = Instant::now();
    for _ in 0..5 {
        let next = runtime.state_window(session).await.unwrap();
        assert_eq!(first["approval_state"], next["approval_state"]);
        assert_eq!(first["usage"], next["usage"]);
    }
    let warm = start.elapsed();
    let repeated = scans().await.unwrap() - before;
    println!("events=22000 bytes={bytes} cold={cold:?} warm_5={warm:?} warm_scans={repeated}");
    assert_eq!(repeated, 0);
}

#[tokio::test]
async fn state_window_reuses_final_summary_when_journal_facts_exceed_four_mib() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store.create_session(Uuid::new_v4(), "summary").unwrap().id;
    // Many old approval observations, only the latest state remains relevant.
    for n in 0..18 {
        let reason = if n == 17 {
            "last".into()
        } else {
            "a".repeat(256 * 1024)
        };
        assert!(matches!(
            store.append(EventDraft {
                session_id: session,
                event_id: Uuid::new_v4(),
                kind: "audit.note".into(),
                created_at: now(),
                payload: json!({"action":"approval_started","risk_reasons":[reason]}),
            }),
            AppendOutcome::Committed(_)
        ));
    }
    drop(store);
    let store = Storage::open_with_settings(
        &data,
        &workspace,
        crate::storage::StorageSettings {
            journal_cache_max_bytes: 512 * 1024,
            ..Default::default()
        },
    )
    .unwrap();
    let runtime = RuntimeService::new(
        Arc::new(Mutex::new(store)),
        Arc::new(ToolHost::new(&workspace, ToolSettings::default()).unwrap()),
        None,
        None,
        RuntimeSettings::default(),
        broadcast::channel(16).0,
    );
    runtime.recover().await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let scans = || runtime.db(|_| Ok(crate::storage::journal_scan_count_for_test()));
    let before = scans().await.unwrap();
    let first = runtime.state_window(session).await.unwrap();
    assert_eq!(first["approval_state"]["risk_reasons"], json!(["last"]));
    let cached = runtime.state_window_cache.lock().unwrap().clone().unwrap();
    runtime
        .db(move |store| {
            store.enqueue_input(session, Uuid::new_v4(), "dynamic input")?;
            Ok(())
        })
        .await
        .unwrap();
    let next = runtime.state_window(session).await.unwrap();
    assert_eq!(next["approval_state"], first["approval_state"]);
    assert_eq!(next["window"]["pending_inputs"], 1);
    assert_eq!(scans().await.unwrap() - before, 1);
    assert!(Arc::ptr_eq(
        &cached,
        runtime.state_window_cache.lock().unwrap().as_ref().unwrap()
    ));
    runtime.state(session).await.unwrap();
    assert_eq!(scans().await.unwrap() - before, 2);
    runtime
        .append(
            session,
            "audit.note",
            json!({"action":"approval_started","risk_reasons":["new"]}),
        )
        .await
        .unwrap();
    let updated = runtime.state_window(session).await.unwrap();
    assert_eq!(updated["approval_state"]["risk_reasons"], json!(["new"]));
    tokio::time::sleep(Duration::from_millis(1100)).await;
    runtime.state_window(session).await.unwrap();
    let db = rusqlite::Connection::open(data.join("storage.sqlite3")).unwrap();
    db.execute(
        "UPDATE sessions SET title='wrong' WHERE id=?1",
        [session.to_string()],
    )
    .unwrap();
    assert!(runtime.state_window(session).await.is_err());
}

#[tokio::test]
async fn stopped_leader_does_not_hide_live_member_approvals() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let session = f.session;
    f.runtime.hydrate(session).await.unwrap();
    let ids = [Uuid::new_v4(), Uuid::new_v4()];
    let tokens = [CancellationToken::new(), CancellationToken::new()];
    {
        let mut coord = f.runtime.lock();
        let s = coord.sessions.get_mut(&session).unwrap();
        s.controls.user_stopped = true;
        s.ever_direct = true;
        let mode = s.permission_mode();
        for (id, token) in ids.into_iter().zip(&tokens) {
            s.member_approvals.push(state::MemberApproval {
                waiting: Waiting::new(id, Uuid::new_v4(), Instant::now() + Duration::from_secs(60)),
                mode,
                token: token.clone(),
            });
        }
    }
    assert_eq!(f.runtime.pending_approval_session_ids(), vec![session]);
    let state = f.runtime.state_window(session).await.unwrap();
    assert_eq!(state["pending_approval_count"], 2);
    assert_eq!(state["pending_approval_id"], json!(ids[0]));
    tokens[0].cancel();
    let state = f.runtime.state_window(session).await.unwrap();
    assert_eq!(state["pending_approval_count"], 1);
    assert_eq!(state["pending_approval_id"], json!(ids[1]));
    tokens[1].cancel();
    assert!(f.runtime.pending_approval_session_ids().is_empty());
}

#[tokio::test]
async fn leader_request_does_not_preempt_a_member_already_awaiting_review() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (run, _) = admission_owner(&f).await;
    let session = f.session;
    let member = Uuid::new_v4();
    let leader = Uuid::new_v4();
    let deadline = Instant::now() + Duration::from_secs(90);
    {
        let mut coord = f.runtime.lock();
        let s = coord.sessions.get_mut(&session).unwrap();
        s.ever_direct = true;
        s.member_approvals.push(state::MemberApproval {
            waiting: Waiting::new(member, Uuid::new_v4(), deadline),
            mode: s.permission_mode(),
            token: CancellationToken::new(),
        });
        assert_eq!(s.pending_approval_id(), Some(member));
        s.owner.as_mut().unwrap().waiting = Some(Waiting::new(
            leader,
            run,
            deadline - Duration::from_secs(30),
        ));
    }
    let state = f.runtime.state_window(session).await.unwrap();
    assert_eq!(state["pending_approval_count"], 2);
    assert_eq!(state["pending_approval_id"], json!(member));
    f.runtime
        .lock()
        .sessions
        .get_mut(&session)
        .unwrap()
        .member_approvals[0]
        .waiting
        .decision = Some(false);
    assert_eq!(
        f.runtime.state_window(session).await.unwrap()["pending_approval_id"],
        json!(leader)
    );
}

#[tokio::test]
async fn recovery_closes_pending_leader_approval_as_an_interruption() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let session = f.session;
    let id = Uuid::new_v4();
    let run = Uuid::new_v4();
    f.runtime
        .db(move |s| {
            s.create_run(session, run)?;
            s.create_approval(
                id,
                session,
                Uuid::new_v4(),
                json!({"run_id":run,"plan":{"name":"command.execute","risk":"ask"}}),
            )
        })
        .await
        .unwrap();
    f.runtime
        .append(
            session,
            "approval.requested",
            json!({"approval_id":id,"run_id":run}),
        )
        .await
        .unwrap();
    reopen_fixture(&mut f).await;
    for window in [true, false] {
        let state = f
            .runtime
            .state_for_client(session, window, true)
            .await
            .unwrap();
        assert!(state["pending_approval_id"].is_null());
        let approval = &state["approval_state"];
        assert_eq!(approval["phase"], "interrupted");
        assert_eq!(approval["source"], "system");
        assert_eq!(approval["fallback_reason"], "owner_generation_ended");
        assert_eq!(approval["last_decision"], "deny");
    }
}

#[tokio::test]
async fn recovery_denies_orphan_member_approval_without_changing_leader_phase() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let session = f.session;
    let id = Uuid::new_v4();
    let member = Uuid::new_v4();
    f.runtime
        .db(move |store| {
            store.create_approval(id,session,Uuid::new_v4(),json!({
        "member_id":member, "member_name":"build", "plan":{"name":"command.execute","risk":"ask"}
    }))
        })
        .await
        .unwrap();
    f.runtime
        .append(
            session,
            "approval.requested",
            json!({"approval_id":id,"member_id":member}),
        )
        .await
        .unwrap();
    let state = f.runtime.state_window(session).await.unwrap();
    assert_eq!(state["approval_state"]["phase"], "idle");
    reopen_fixture(&mut f).await;
    let history = f
        .runtime
        .approval_window(session, true, None)
        .await
        .unwrap();
    let row = &history["approvals"][0];
    assert_eq!(row["status"], "denied");
    assert_eq!(row["request"]["member_name"], "build");
    assert_eq!(row["request"]["member_id"], json!(member));
    let state = f.runtime.state_window(session).await.unwrap();
    assert_eq!(state["approval_state"]["phase"], "idle");
    assert!(state["pending_approval_id"].is_null());
}

#[tokio::test]
async fn member_host_once_recovery_preserves_decisions_without_replaying_commands() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let session = f.session;
    let limits = json!(f.runtime.live_settings());
    let cases = f.runtime.db(move |store| {
        let selection = crate::journal::ModelSelection {
            provider_id: "mock".into(), model_id: "mock".into(),
        };
        store.ensure_team(session)?;
        let mut cases = Vec::new();
        for stage in ["pending", "approved", "started", "finished"] {
            let run = Uuid::new_v4();
            let member = store.create_member(session, stage, Some(&selection), "test")?.id;
            store.start_member_tool_run_with_id(
                session, run, member, Some(&selection), "test", None, None, &limits,
            )?;
            store.prepare_member_step(session, run, member, 1,
                &json!({"model":"mock"}), &selection, &json!([]), None)?;
            let id = Uuid::new_v4();
            let call = Uuid::new_v4();
            let args = json!({"scripts":[{"executor":"sh","args":["-c","printf x >> once"]}],
                "escalate":"host_once","justification":"Check host path"});
            store.record_member_tool_intent(session, run, member, 1, call, stage,
                "command.execute", &args.to_string(), None)?;
            store.record_member_tool_prepared(session, run, member, 1, call, "hash",
                "manual", "unknown", None)?;
            store.create_approval(id, session, call, json!({
                "run_id":run, "member_id":member, "member_name":stage,
                "plan":{"name":"command.execute","risk":"manual","permission_mode":"workspace-write",
                    "tool_source":approval::tool_source_value("workspace","ssh:dev","remote"),
                    "arguments":args, "host_once":{"uid":1000,"timeout_ms":9000},
                    "command_execution_boundaries":["host_no_os_sandbox"],
                    "command_network_access":[true],"command_cwds":["/repo"],
                    "command_escalation":{"scope":"host_once","justification":"Check host path"}}
            }))?;
            if stage != "pending" {
                store.decide_approval(id, true, "accepted")?;
            }
            if matches!(stage, "started" | "finished") {
                store.record_member_tool_started(session, run, member, 1, call, None)?;
            }
            if stage == "finished" {
                store.record_member_tool_result(session, run, member, 1, call,
                    &json!({"status":"completed","effect":"confirmed"}), "confirmed", false, None)?;
            }
            cases.push((stage, id, run, member));
        }
        Ok(cases)
    }).await.unwrap();

    for _ in 0..2 {
        reopen_fixture(&mut f).await;
        f.runtime
            .db(|store| store.recover_team_dispatches("new-epoch"))
            .await
            .unwrap();
        let state = f.runtime.state_window(session).await.unwrap();
        assert!(state["pending_approval_id"].is_null());
        for &(stage, id, run, member) in &cases {
            let calls = f
                .runtime
                .db(move |store| store.member_tool_calls(session, run, member))
                .await
                .unwrap();
            assert_eq!(calls.len(), 1);
            let expected = match stage {
                "finished" => ("result", "confirmed"),
                "started" => ("unknown", "unknown"),
                _ => ("interrupted", "none"),
            };
            assert_eq!(
                (
                    calls[0].status.as_str(),
                    calls[0].effect.as_deref().unwrap()
                ),
                expected
            );
            let view = f.runtime.inspect_approval(session, id).await.unwrap();
            assert_eq!(view["can_allow"], false);
            assert_eq!(view["display"]["tool"], "command.execute");
            assert_eq!(view["display"]["member_id"], json!(member));
            assert_eq!(view["display"]["member_name"], stage);
            let repeat = f
                .runtime
                .approve(session, id, stage != "pending", "repeat".into())
                .await
                .unwrap();
            assert_eq!(repeat["already_decided"], true);
            assert_eq!(repeat["effective"], false);
        }
        assert!(!f.workspace.join("once").exists());
    }
}

#[tokio::test]
async fn state_window_never_returns_approval_command_or_freeform_reason() {
    let f = fixture(vec![text("finished")], RuntimeSettings::default()).await;
    let run = Uuid::new_v4();
    let step = Uuid::new_v4();
    let call = Uuid::new_v4();
    let session = f.session;
    f.runtime
        .append(
            session,
            "tool.intent",
            json!({"run_id":run,"step_id":step,"call_id":call,
            "plan":{"call_id":call,"name":"command.execute","risk":"ask","arguments":{
                "scripts":[{"executor":"sh","args":["-c","printf audit-fixture"]}]
            }}}),
        )
        .await
        .unwrap();
    f.runtime.append(session, "audit.note", json!({"action":"approval_evaluation","run_id":run,"step_id":step,
        "call_id":call,"tool":"command.execute","risk":"ask","decision":"allow","reason":"printf audit-fixture"})).await.unwrap();
    for window in [false, true] {
        for operator in [false, true] {
            let state = f
                .runtime
                .state_for_client(session, window, operator)
                .await
                .unwrap();
            assert_eq!(
                state["approval_state"]["evaluations"][0]["outcome"],
                "allowed"
            );
            assert!(state["approval_state"]["evaluations"][0]["display"].is_null());
            assert!(!state.to_string().contains("printf audit-fixture"));
        }
    }
    let broadcast = f.runtime.state_window(session).await.unwrap();
    assert!(!broadcast.to_string().contains("printf audit-fixture"));
}

#[tokio::test]
async fn state_window_matches_legacy_projections_and_counts_all_durable_rows() {
    let f = fixture(vec![text("finished")], RuntimeSettings::default()).await;
    submit(&f).await;
    done(&f).await;
    let session = f.session;
    f.runtime
        .append(
            session,
            "audit.note",
            json!({"action":"window_fixture", "body":"large narrative".repeat(8000)}),
        )
        .await
        .unwrap();
    f.runtime
        .db(move |store| {
            let oldest = store.list_runs(session)?[0].id;
            for n in 1..=60 {
                let run = Uuid::new_v4();
                store.create_run(session, run)?;
                store.update_run(run, "completed", n, 0, None)?;
                let content = if n == 1 {
                    "界".repeat(40_000)
                } else {
                    format!("queued {n}")
                };
                store.enqueue_input(session, Uuid::new_v4(), &content)?;
            }
            let (runs, rounds, steps) = store.state_run_window(session, 50, Some(oldest))?;
            assert_eq!(rounds, 61);
            assert_eq!(steps, 1831);
            assert_eq!(runs.len(), 50);
            assert_eq!(runs[0].id, oldest);
            assert_eq!(runs[1].steps, 12);
            assert_eq!(runs[49].steps, 60);
            Ok(())
        })
        .await
        .unwrap();
    let (full, lean, snapshots) = f
        .runtime
        .db(move |store| {
            let full = all_events(store, session)?;
            let (lean, snapshots) = RuntimeService::state_history(store, session, false)?;
            Ok((full, lean, snapshots))
        })
        .await
        .unwrap();
    assert!(
        full.iter()
            .any(|event| event.payload["action"] == "window_fixture")
    );
    assert!(
        !lean
            .iter()
            .any(|event| event.payload["action"] == "window_fixture")
    );
    assert_eq!(approval_projection(&full), approval_projection(&lean));
    assert_eq!(
        approval::approval_evaluations(&full),
        approval::approval_evaluations(&lean)
    );
    assert_eq!(
        instructions::projection(&f.runtime, &full).await.unwrap(),
        instructions::projection(&f.runtime, &snapshots)
            .await
            .unwrap()
    );
    assert_eq!(
        skills::projection(&f.runtime, &full).await.unwrap(),
        skills::projection(&f.runtime, &snapshots).await.unwrap()
    );

    let legacy = f.runtime.state(session).await.unwrap();
    let window = f.runtime.state_window(session).await.unwrap();
    assert_eq!(legacy["inputs"].as_array().unwrap().len(), 61);
    assert_eq!(legacy["runs"].as_array().unwrap().len(), 61);
    assert!(legacy.get("window").is_none());
    assert_eq!(
        window["window"],
        json!({"rounds":61,"steps":1831,"pending_inputs":60,"omitted_inputs":10,"omitted_runs":11})
    );
    let inputs = window["inputs"].as_array().unwrap();
    let legacy_inputs = legacy["inputs"].as_array().unwrap();
    assert_eq!(inputs[0]["id"], legacy_inputs[1]["id"]);
    assert_eq!(inputs[0]["content"], "界".repeat(241));
    assert_eq!(legacy_inputs[1]["content"], "界".repeat(40_000));
    assert_eq!(&inputs[1..], &legacy_inputs[2..51]);
    assert_eq!(
        window["runs"].as_array().unwrap(),
        &legacy["runs"].as_array().unwrap()[11..]
    );
    assert_eq!(window["usage"], legacy["usage"]);
    assert_eq!(window["usage"]["requests"], 1);
    let settings = f.runtime.live_settings();
    let mut usage = usage::project(&full, &window["configuration"], &settings);
    // The pending command belongs to live session state, outside the journal.
    usage["compaction"]["manual_pending"] = json!(false);
    usage["compaction"]["manual_running"] = json!(false);
    usage["cumulative"] = f
        .runtime
        .budget_projection(session, &full, &settings.cumulative)
        .unwrap();
    assert_eq!(window["usage"], usage);
}

#[tokio::test]
async fn state_window_notification_keeps_live_command_approval() {
    let (id, name, mut args) = printf_call("window-command");
    // The path is a literal printed by printf, but it makes the plan manual
    // regardless of whether the host supports the workspace sandbox.
    args["scripts"][0]["args"] = json!(["../fixture-only"]);
    let f = fixture_with_printf(
        vec![calls(&[(id, name, args)]), text("done")],
        RuntimeSettings::default(),
    )
    .await;
    // Nested .git metadata keeps the command on the core_manual_policy path even with bwrap.
    std::fs::create_dir_all(f.workspace.join("nested/.git")).unwrap();
    let mut events = f.runtime.events.subscribe();
    submit(&f).await;
    let pending = waiting(&f, None).await;
    let notification = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let event = events.recv().await.unwrap();
            if event["method"] == "session.state"
                && event["params"]["pending_approval_id"] == json!(pending)
            {
                break event["params"].clone();
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(notification["window"]["rounds"], 1);
    assert_eq!(notification["approval_state"]["phase"], "human");
    assert_ne!(notification["active_run_id"], Value::Null);
    assert_eq!(notification["active_run_id"], notification["runs"][0]["id"]);
    assert_eq!(notification["runs"][0]["status"], "waiting_approval");
    let session = f.session;
    let (full, lean) = f
        .runtime
        .db(move |store| {
            let full = all_events(store, session)?;
            let (lean, _) = RuntimeService::state_history(store, session, true)?;
            Ok((full, lean))
        })
        .await
        .unwrap();
    assert_eq!(
        approval::approval_evaluations(&full),
        approval::approval_evaluations(&lean)
    );
    let evaluations = approval::approval_evaluations(&full);
    assert_eq!(evaluations[0]["source"], "human");
    assert_eq!(evaluations[0]["fallback_reason"], "core_manual_policy");
    assert_eq!(approval_projection(&full), approval_projection(&lean));
    f.runtime
        .approve(session, pending, false, "offline observation only".into())
        .await
        .unwrap();
    done(&f).await;
}
