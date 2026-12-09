use super::*;
use crate::journal::SessionAction;
use rusqlite::{Connection, params};

const METHOD: &str = "team.member.observe";
const AT: &str = "2026-11-24T00:00:00Z";

struct Fixture {
    core: Arc<Core>,
    db: Connection,
    bridge: Uuid,
    client: Value,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let core = Core::new(Storage::open(&data, dir.path()).unwrap(), 2);
        core.initialized();
        assert!(core.runtime.get().is_none());
        let bridge = Uuid::new_v4();
        let client = core
            .handle(bridge, "client.open", json!({"key":"test-client"}))
            .await
            .unwrap()["client_ref"]
            .clone();
        let db = Connection::open(data.join("storage.sqlite3")).unwrap();
        Self {
            core,
            db,
            bridge,
            client,
            _dir: dir,
        }
    }

    fn seed_team(&self) -> (Uuid, Uuid, Uuid, Uuid, Uuid) {
        let mut store = self.core.storage.lock().unwrap();
        let parent = store.create_session(Uuid::new_v4(), "main").unwrap().id;
        let first = store
            .create_member(parent, "first", None, "private context")
            .unwrap()
            .id;
        let second = store.create_member(parent, "second", None, "").unwrap().id;
        let team = store.team(parent).unwrap().unwrap();
        (parent, team.id, team.leader_member_id, first, second)
    }

    fn request(&self, method: &str, args: Value) -> Value {
        json!({"client_ref":self.client,"request":wire::request(1, method, args)})
    }

    async fn call(&self, method: &str, args: Value, operator: bool) -> Value {
        self.core
            .handle_from_ingress(
                self.bridge,
                "rpc.dispatch",
                self.request(method, args),
                operator,
            )
            .await
            .unwrap()["response"]
            .clone()
    }

    async fn observe(&self, session: Uuid, member: Uuid) -> Value {
        self.call(
            METHOD,
            json!({"session_id":session,"member_id":member}),
            true,
        )
        .await
    }

    fn message(&self, team: Uuid, member: Uuid, id: Uuid, role: &str, content: &str) {
        self.db
            .execute(
                "INSERT INTO team_messages(id,team_id,member_id,role,content,status,created_at)
             VALUES(?1,?2,?3,?4,?5,'delivered',?6)",
                params![
                    id.to_string(),
                    team.to_string(),
                    member.to_string(),
                    role,
                    content,
                    AT
                ],
            )
            .unwrap();
    }
}

#[tokio::test]
async fn team_observation_activity_for_committed_message_and_stop_without_readiness() {
    let f = Fixture::new().await;
    let (session, team, leader, member, _) = f.seed_team();
    let team_revision = || {
        f.db.query_row(
            "SELECT revision FROM teams WHERE id=?1",
            [team.to_string()],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert!(!f.core.team_recovery_ok());
    assert!(!f.core.completion_read_ready());
    let mut events = f.core.events();
    let args = json!({"session_id":session,"sender_member_id":leader,"recipient_member_id":member,
        "operation_id":Uuid::new_v4(),"content":"synthetic private message"});
    let failed = f
        .call(
            "team.message.send",
            json!({"session_id":session,
        "recipient_member_id":Uuid::new_v4(),"content":"not committed"}),
            true,
        )
        .await;
    assert_eq!(failed["error"]["code"], wire::NOT_FOUND);
    assert!(events.try_recv().is_err());

    let first = f.call("team.message.send", args.clone(), true).await;
    assert_eq!(first["result"]["status"], "delivered");
    assert_eq!(
        events.try_recv().unwrap(),
        wire::notification(
            "team.activity",
            json!({
                "session_id":session,"member_id":member,"kind":"message","status":"delivered",
                "run_id":null,"task_id":null,"dispatch_id":null
            })
        )
    );
    assert_eq!(
        f.observe(session, member).await["result"]["history"]["messages"][0]["content"],
        "synthetic private message"
    );
    assert_eq!(f.call("team.message.send", args, true).await, first);
    assert!(events.try_recv().is_err());

    let revision = team_revision();
    let stop_args = json!({"session_id":session,"member_id":member});
    let stopped = f.call("team.member.stop", stop_args.clone(), true).await;
    assert_eq!(stopped["result"]["status"], "stopped");
    assert_eq!(team_revision(), revision + 1);
    assert_eq!(
        events.try_recv().unwrap(),
        wire::notification(
            "team.activity",
            json!({
                "session_id":session,"member_id":member,"kind":"completion","status":"stopped",
                "run_id":null,"task_id":null,"dispatch_id":null
            })
        )
    );
    // A no-op stop still cancels an invocation registered before its DB start.
    let pending = tokio_util::sync::CancellationToken::new();
    let pending_id = Uuid::new_v4();
    assert!(
        f.core
            .team_runs
            .register(pending_id, session, member, None, pending.clone())
    );
    assert_eq!(
        f.call("team.member.stop", stop_args.clone(), true).await,
        stopped
    );
    assert!(pending.is_cancelled());
    f.core.team_runs.unregister(pending_id);
    assert_eq!(f.call("team.member.stop", stop_args, true).await, stopped);
    assert_eq!(team_revision(), revision + 1);
    assert_eq!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    );

    let observed = f.observe(session, member).await;
    assert_eq!(observed["result"]["member"]["status"], "stopped");
    assert_eq!(observed["result"]["runs"], json!([]));
}

#[tokio::test]
async fn team_observation_core_scope_and_authorization() {
    let f = Fixture::new().await;
    let (session, _, leader, member, _) = f.seed_team();
    let (other, _, _, other_member, _) = f.seed_team();
    let args = json!({"session_id":session,"member_id":member});
    for operator in [false, true] {
        let info = f.call("system.info", json!({}), operator).await;
        for capability in [METHOD, "team.member.observe.steps"] {
            assert_eq!(
                info["result"]["capabilities"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(capability)),
                operator
            );
        }
    }
    let no_client = f
        .core
        .business_with_access(METHOD, args.clone(), "operator", true)
        .await
        .unwrap_err();
    assert_eq!(no_client.code, wire::CLIENT_CLOSED);
    assert_eq!(
        f.call(METHOD, args.clone(), false).await["error"]["code"],
        wire::NOT_READY
    );
    let wrong_instance = f
        .core
        .handle_from_ingress(
            Uuid::new_v4(),
            "rpc.dispatch",
            f.request(METHOD, args.clone()),
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(wrong_instance.code, wire::CLIENT_CLOSED);

    assert_eq!(
        f.observe(session, member).await["result"],
        json!({
            "session_id":session, "member":{"id":member,"name":"first","status":"active"},
            "history":{"messages":[],"before_message_id":null},"runs":[],"tools":[]
        })
    );
    for (parent, target) in [
        (session, leader),
        (session, other_member),
        (other, member),
        (session, Uuid::new_v4()),
        (Uuid::new_v4(), member),
    ] {
        assert_eq!(
            f.observe(parent, target).await["error"]["code"],
            wire::NOT_FOUND
        );
    }
    for invalid in [
        json!({"session_id":session,"member_id":"bad"}),
        json!({"session_id":session,"member_id":Uuid::nil()}),
        json!({"session_id":session,"member_id":member,"limit":0}),
        json!({"session_id":session,"member_id":member,"limit":65}),
        json!({"session_id":session,"member_id":member,"limit":null}),
        json!({"session_id":session,"member_id":member,"limit":"1"}),
        json!({"session_id":session,"member_id":member,"before_message_id":null}),
        json!({"session_id":session,"member_id":member,"after_step":1}),
        json!({"session_id":session,"member_id":member,"run_id":Uuid::nil()}),
        json!({"session_id":session,"member_id":member,"run_id":Uuid::new_v4(),"after_step":0}),
        json!({"session_id":session,"member_id":member,"run_id":Uuid::new_v4(),"before_message_id":Uuid::new_v4()}),
        json!({"session_id":session,"member_id":member,"workspace_id":Uuid::new_v4()}),
    ] {
        assert_eq!(f.call(METHOD, invalid, true).await["error"]["code"], -32602);
    }
    let workspace = Uuid::new_v4().to_string();
    f.db.execute(
        "INSERT INTO workspaces(id,canonical_path) VALUES(?1,'isolated')",
        [&workspace],
    )
    .unwrap();
    f.db.execute(
        "UPDATE sessions SET workspace_id=?1 WHERE id=?2",
        params![workspace, other.to_string()],
    )
    .unwrap();
    assert_eq!(
        f.observe(other, other_member).await["error"]["code"],
        wire::NOT_FOUND
    );

    f.core
        .storage
        .lock()
        .unwrap()
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    assert_eq!(
        f.observe(session, member).await["result"]["member"]["id"],
        json!(member)
    );
    f.core
        .storage
        .lock()
        .unwrap()
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    assert_eq!(
        f.observe(session, member).await["error"]["data"]["code"],
        "team_observe_session_deleted"
    );
    // A retired ID has a receipt but no canonical session row.
    let retired = Uuid::new_v4();
    f.db.execute("INSERT INTO session_retirements(session_id,workspace_id,operation_id,plan_id,evidence_kind,evidence_sha256,audit_sha256,state,created_at,completed_at)
        SELECT ?1,workspace_id,?2,?3,'full_backup',?3,?3,'completed',?4,?4 FROM sessions WHERE id=?5",
        params![retired.to_string(),Uuid::new_v4().to_string(),"f".repeat(64),AT,session.to_string()]).unwrap();
    assert_eq!(
        f.observe(retired, member).await["error"]["code"],
        wire::NOT_FOUND
    );
    f.core
        .handle(f.bridge, "client.close", json!({"client_ref":f.client}))
        .await
        .unwrap();
    assert_eq!(
        f.core
            .handle_from_ingress(f.bridge, "rpc.dispatch", f.request(METHOD, args), true)
            .await
            .unwrap_err()
            .code,
        wire::CLIENT_CLOSED
    );
}

#[tokio::test]
async fn team_observation_core_keyset_and_utf8_budgets() {
    let f = Fixture::new().await;
    let (session, team, _, first, second) = f.seed_team();
    let (_, other_team, _, other_first, _) = f.seed_team();
    // Reverse insert order, identical timestamp: keyset uses UUID, not rowid.
    for n in (1..=70).rev() {
        f.message(team, first, Uuid::from_u128(n), "user", "first");
    }
    let foreign_ids = [
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    ];
    f.message(team, second, foreign_ids[0], "user", "only second");
    f.message(team, first, foreign_ids[1], "system", "private system");
    f.message(
        other_team,
        other_first,
        foreign_ids[2],
        "assistant",
        "other parent",
    );
    for id in foreign_ids {
        let invalid = f
            .call(
                METHOD,
                json!({"session_id":session,"member_id":first,"before_message_id":id}),
                true,
            )
            .await;
        assert_eq!(
            invalid["error"]["data"]["code"],
            "team_observe_invalid_cursor"
        );
    }
    let initial = f.observe(session, first).await;
    assert_eq!(
        initial["result"]["history"]["messages"]
            .as_array()
            .unwrap()
            .len(),
        30
    );
    let page = f
        .call(
            METHOD,
            json!({"session_id":session,"member_id":first,"limit":64}),
            true,
        )
        .await;
    let page = &page["result"]["history"];
    let ids = |history: &Value| {
        history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(page),
        (7..=70)
            .map(|n| json!(Uuid::from_u128(n)))
            .collect::<Vec<_>>()
    );
    assert_eq!(page["before_message_id"], json!(Uuid::from_u128(7)));
    let earlier = f.call(METHOD,json!({"session_id":session,"member_id":first,"before_message_id":page["before_message_id"]}),true).await;
    let earlier = &earlier["result"]["history"];
    assert_eq!(
        ids(earlier),
        (1..=6)
            .map(|n| json!(Uuid::from_u128(n)))
            .collect::<Vec<_>>()
    );
    assert!(earlier["before_message_id"].is_null());
    assert_eq!(
        f.observe(session, second).await["result"]["history"]["messages"][0]["content"],
        "only second"
    );

    let large = format!("a\0{}🦀end", "x".repeat(32765));
    for n in 71..=74 {
        f.message(team, first, Uuid::from_u128(n), "assistant", &large);
    }
    let page = f.observe(session, first).await;
    let page = &page["result"]["history"];
    assert_eq!(ids(page), [72, 73, 74].map(|n| json!(Uuid::from_u128(n))));
    assert_eq!(page["before_message_id"], json!(Uuid::from_u128(72)));
    for message in page["messages"].as_array().unwrap() {
        assert_eq!(message["truncated"], true);
        assert_eq!(message["content"].as_str().unwrap(), &large[..32767]);
    }
    let older = f.call(METHOD,json!({"session_id":session,"member_id":first,"before_message_id":page["before_message_id"]}),true).await;
    assert_eq!(
        ids(&older["result"]["history"]).last(),
        Some(&json!(Uuid::from_u128(71)))
    );
}

#[tokio::test]
async fn team_observation_core_safe_metadata_and_no_run_side_effects() {
    const FINAL_STEP_USAGE: &str = r#"{"total_tokens":731,"prompt_tokens":700,"completion_tokens":31,"prompt_tokens_details":{"cached_tokens":0},"prompt_cache_hit_tokens":52,"private":"REDACT-ME"}"#;

    let f = Fixture::new().await;
    let (session, team, _, member, other) = f.seed_team();
    let message = Uuid::new_v4();
    f.message(team, member, message, "user", "readable");
    let task = Uuid::new_v4();
    let dispatch = Uuid::new_v4();
    for n in 1..=12 {
        let run = Uuid::from_u128(n).to_string();
        let newer_running = n == 12;
        let usage = if n == 11 {
            Some(FINAL_STEP_USAGE)
        } else {
            Some(r#"{"completion_tokens":0,"private":"REDACT-ME"}"#)
        };
        f.db.execute("INSERT INTO team_member_runs(id,team_id,member_id,status,input,output,usage_json,user_message_id,created_at,finished_at,steps_used,requests_used,tools_used,active_ms,limits_json,tools)
            VALUES(?1,?2,?3,?4,'REDACT-ME','REDACT-ME',?5,?6,?7,?8,?9,?9,?9,?10,?11,?12)",
            params![run,team.to_string(),member.to_string(),if newer_running {"running"} else {"completed"},usage,message.to_string(),AT,(!newer_running).then_some(AT),if n >= 11 {2} else {0},if n == 11 {345} else {0},(n >= 11).then_some("{}"),n>=11]).unwrap();
        f.db.execute("INSERT INTO team_member_tool_calls(id,team_id,member_id,run_id,step_index,provider_tool_id,tool_name,arguments_raw,status,result_json,created_at,finished_at)
            VALUES(?1,?2,?3,?1,1,'REDACT-ME','test_tool','REDACT-ME','result','{\"x\":\"REDACT-ME\"}',?4,?4)",
            params![run,team.to_string(),member.to_string(),AT]).unwrap();
    }
    f.db.execute("UPDATE team_member_runs SET status='failed',error_kind='http',error_code='http_status',http_status=429 WHERE id=?1",
        [Uuid::from_u128(10).to_string()]).unwrap();
    let finished_run = Uuid::from_u128(11).to_string();
    f.db.execute(
        "INSERT INTO team_tasks(id,team_id,subject,status,created_at,updated_at)
        VALUES(?1,?2,'test','completed',?3,?3)",
        params![task.to_string(), team.to_string(), AT],
    )
    .unwrap();
    f.db.execute(
        "UPDATE team_member_runs SET task_id=?1,dispatch_id=?2,attempt=2 WHERE id=?3",
        params![task.to_string(), dispatch.to_string(), finished_run],
    )
    .unwrap();
    f.db.execute(
        "INSERT INTO team_task_dispatches(id,team_id,task_id,member_id,run_id,status,
        process_epoch,owner_generation,attempt,created_at,updated_at)
        VALUES(?1,?2,?3,?4,?5,'completed','test',1,2,?6,?6)",
        params![
            dispatch.to_string(),
            team.to_string(),
            task.to_string(),
            member.to_string(),
            finished_run,
            AT
        ],
    )
    .unwrap();

    // The settled run's last 731-token report is also its final step receipt.
    // The next run has one zero-token report and one prepared step awaiting a receipt.
    for (run, step, usage, completed) in [
        (
            11,
            1_u32,
            Some(r#"{"total_tokens":-1,"prompt_tokens":"12","completion_tokens":-1}"#),
            true,
        ),
        (11, 2, Some(FINAL_STEP_USAGE), true),
        (
            12,
            1,
            Some(
                r#"{"total_tokens":0,"completion_tokens":0,"prompt_cache_hit_tokens":18446744073709551615}"#,
            ),
            true,
        ),
        (12, 2, None, false),
    ] {
        f.db.execute(
            "INSERT INTO team_member_steps(id,team_id,member_id,run_id,step_index,request_json,
            request_sha256,model_selection_json,tools_json,usage_json,created_at,completed_at,response_json,error_kind,error_code,http_status)
            VALUES(?1,?2,?3,?4,?5,'REDACT-ME',?6,'{}','[]',?7,?8,?9,?10,?11,?12,?13)",
            params![
                Uuid::from_u128(run * 100 + u128::from(step)).to_string(),
                team.to_string(),
                member.to_string(),
                Uuid::from_u128(run).to_string(),
                step,
                "0".repeat(64),
                usage,
                AT,
                completed.then_some(AT),
                (completed && (run, step) != (11, 1)).then_some("REDACT-ME"),
                ((run, step) == (11, 1)).then_some("REDACT-ME"),
                ((run, step) == (11, 1)).then_some("provider_rate_limit"),
                ((run, step) == (11, 1)).then_some(429)
            ],
        )
        .unwrap();
    }
    let version = || {
        f.db.pragma_query_value(None, "data_version", |row| row.get::<_, u64>(0))
            .unwrap()
    };
    let before = version();
    let mut events = f.core.events();
    let result = &f.observe(session, member).await["result"];
    let runs = result["runs"].as_array().unwrap();
    let calls = result["tools"].as_array().unwrap();
    assert_eq!(runs.len(), 10);
    assert_eq!(calls.len(), 10);
    assert_eq!(runs[0]["run_id"], json!(Uuid::from_u128(12)));
    assert_eq!(runs[0]["status"], "running");
    assert!(runs[0]["active_ms"].is_null());
    assert!(runs[0]["usage_tokens"].is_null());
    assert_eq!(runs[0]["step_usage"], json!({"prepared":2,"reported":1}));
    assert!(runs[0]["dispatch_attempt"].is_null());
    assert_eq!(
        runs[1],
        json!({"run_id":Uuid::from_u128(11),"status":"completed","task_id":task,"dispatch_id":dispatch,
        "dispatch_attempt":2,"step_usage":{"prepared":2,"reported":1},
        "steps":2,"requests":2,"tool_calls":2,"active_ms":345,"usage_tokens":731,"created_at":AT,"finished_at":AT})
    );
    assert!(runs[2]["usage_tokens"].is_null());
    assert!(runs[2]["step_usage"].is_null());
    assert!(runs[2]["steps"].is_null());
    assert_eq!(
        calls[0],
        json!({"run_id":Uuid::from_u128(12),"name":"test_tool","status":"result","created_at":AT,"finished_at":AT})
    );
    assert!(!result.to_string().contains("REDACT-ME"));
    let details = |member_id, run, after: Option<u32>| {
        let mut query = json!({"session_id":session, "member_id":member_id,
            "run_id":Uuid::from_u128(run), "limit":1});
        if let Some(index) = after {
            query["after_step"] = json!(index);
        }
        f.call(METHOD, query, true)
    };
    for (run, after, index, status, tokens, next, completed) in [
        (11, None, 1, "failed", None, Some(1), Some(AT)),
        (11, Some(1), 2, "responded", Some("731"), None, Some(AT)),
        (12, None, 1, "responded", Some("0"), Some(1), Some(AT)),
        (12, Some(1), 2, "prepared", None, None, None),
    ] {
        let detail = &details(member, run, after).await["result"];
        let mut step = json!({"index":index,"status":status,"reported_total_tokens":tokens,
                             "reported_prompt_tokens":null,"reported_completion_tokens":null,
                             "reported_cached_tokens":null,"created_at":AT,"completed_at":completed});
        if (run, index) == (11, 2) {
            step["reported_prompt_tokens"] = json!("700");
            step["reported_completion_tokens"] = json!("31");
            step["reported_cached_tokens"] = json!("0");
        } else if (run, index) == (12, 1) {
            step["reported_completion_tokens"] = json!("0");
            step["reported_cached_tokens"] = json!(u64::MAX.to_string());
        }
        if status == "failed" {
            step["failure"] = json!({"record_id":Uuid::from_u128(1101),"kind":null,
                "code":"provider_rate_limit","http_status":429});
        }
        assert_eq!(detail["steps"], json!([step]));
        assert_eq!(detail["next_after_step"], json!(next));
        assert!(detail["record"]["failure"].is_null());
        assert!(!detail.to_string().contains("REDACT-ME"));
    }
    let completed = &details(member, 11, None).await["result"]["record"];
    assert_eq!(
        completed,
        &json!({"status":"completed","task_id":task,"dispatch_id":dispatch,
        "created_at":AT,"finished_at":AT,"completion_id":null,"failure":null})
    );
    let legacy = &details(member, 10, None).await["result"];
    assert!(legacy["steps"].is_null());
    assert_eq!(legacy["record"]["status"], "failed");
    assert_eq!(
        legacy["record"]["failure"],
        json!({"record_id":Uuid::from_u128(10),
        "kind":"http","code":"http_status","http_status":429})
    );
    for (target, run) in [(member, 1), (other, 12)] {
        assert_eq!(
            details(target, run, None).await["error"]["code"],
            wire::NOT_FOUND
        );
    }
    let empty = &f.observe(session, other).await["result"];
    assert_eq!(empty["runs"], json!([]));
    assert_eq!(empty["tools"], json!([]));
    assert_eq!(version(), before);
    assert!(matches!(
        events.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    assert!(f.core.runtime.get().is_none());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn team_observation_cold_backup_restores_history_outside_recent_window() {
    const OLD_ARGS: &str = r#"{"path":"synthetic-cold-history.txt"}"#;
    const RECENT_RESULT: &str = r#"{"items":[]}"#;
    let f = Fixture::new().await;
    let (session, team, _, member, _) = f.seed_team();
    let old_run = Uuid::from_u128(1);
    let old_tool = Uuid::from_u128(101);
    let old_completion = Uuid::from_u128(201);
    let workspace: String =
        f.db.query_row(
            "SELECT workspace_id FROM sessions WHERE id=?1",
            [session.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    f.db.pragma_update(None, "foreign_keys", true).unwrap();

    // Synthetic post-settlement history: startup can leave a started file read
    // unknown alongside a failed run, without inventing a result.
    for n in 1..=11 {
        let old = n == 1;
        let at = if old { AT } else { "2026-11-25T00:00:00Z" };
        let run = Uuid::from_u128(n).to_string();
        let message = Uuid::new_v4();
        f.message(team, member, message, "user", "synthetic input");
        f.db.execute(
            "INSERT INTO team_member_runs(id,team_id,member_id,status,input,user_message_id,
                created_at,finished_at,error_kind,error_code,tools,steps_used,requests_used,tools_used)
             VALUES(?1,?2,?3,'failed','synthetic input',?4,?5,?5,?6,?7,1,?8,?8,1)",
            params![run, team.to_string(), member.to_string(), message.to_string(), at,
                if old { "orphaned" } else { "provider" },
                if old { "startup_recovery" } else { "provider_error" },
                if old { 1 } else { 2 }],
        ).unwrap();
        f.db.execute(
            "INSERT INTO team_member_tool_calls(id,team_id,member_id,run_id,step_index,
                provider_tool_id,tool_name,arguments_raw,plan_hash,risk,status,effect,result_json,
                created_at,started_at,finished_at)
             VALUES(?1,?2,?3,?4,1,'synthetic-call',?5,?6,?7,'allow',?8,?9,?10,?11,?11,?11)",
            params![
                Uuid::from_u128(100 + n).to_string(),
                team.to_string(),
                member.to_string(),
                run,
                if old { "file.read" } else { "kb.search" },
                if old { OLD_ARGS } else { "{}" },
                "a".repeat(64),
                if old { "unknown" } else { "result" },
                if old { "unknown" } else { "read" },
                (!old).then_some(RECENT_RESULT),
                at
            ],
        )
        .unwrap();
        f.db.execute(
            "INSERT INTO team_completions(id,team_id,member_id,run_id,status,summary,created_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![
                Uuid::from_u128(200 + n).to_string(),
                team.to_string(),
                member.to_string(),
                run,
                if old { "orphaned" } else { "failed" },
                if old {
                    "member run orphaned at startup"
                } else {
                    "synthetic completion"
                },
                at
            ],
        )
        .unwrap();
    }

    let observed = f.observe(session, member).await;
    let result = &observed["result"];
    assert_eq!(result["session_id"], json!(session));
    assert_eq!(
        result["member"],
        json!({"id":member,"name":"first","status":"active"})
    );
    let recent = (2..=11)
        .rev()
        .map(|n| json!(Uuid::from_u128(n)))
        .collect::<Vec<_>>();
    for key in ["runs", "tools"] {
        let rows = result[key].as_array().unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row["run_id"].clone())
                .collect::<Vec<_>>(),
            recent
        );
    }
    for tool in result["tools"].as_array().unwrap() {
        assert_eq!(tool["status"], "result");
        for key in ["effect", "result", "result_json", "arguments_raw"] {
            assert!(
                tool.get(key).is_none(),
                "unexpected observation field: {key}"
            );
        }
    }

    let old_row = |db: &Connection| {
        db.query_row(
            "SELECT r.status,k.status,c.status,c.effect,c.arguments_raw,c.result_json
             FROM sessions s JOIN teams t ON t.root_session_id=s.id
             JOIN team_members m ON m.team_id=t.id
             JOIN team_member_runs r ON r.team_id=t.id AND r.member_id=m.id
             JOIN team_completions k ON k.team_id=t.id AND k.member_id=m.id AND k.run_id=r.id
             JOIN team_member_tool_calls c ON c.team_id=t.id AND c.member_id=m.id AND c.run_id=r.id
             WHERE s.workspace_id=?1 AND s.id=?2 AND t.id=?3 AND m.id=?4
               AND r.id=?5 AND k.id=?6 AND c.id=?7",
            params![
                workspace,
                session.to_string(),
                team.to_string(),
                member.to_string(),
                old_run.to_string(),
                old_completion.to_string(),
                old_tool.to_string()
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .unwrap()
    };
    let before = old_row(&f.db);
    assert_eq!(
        before,
        (
            "failed".to_owned(),
            "orphaned".to_owned(),
            "unknown".to_owned(),
            "unknown".to_owned(),
            OLD_ARGS.to_owned(),
            None
        )
    );

    let (_dir, db) = restore_cold_fixture(f);
    assert_eq!(old_row(&db), before);
}

#[cfg(target_os = "linux")]
fn restore_cold_fixture(f: Fixture) -> (tempfile::TempDir, Connection) {
    // Keep only the temporary root; close both writable connections and the
    // Storage-owned process lock before the offline script acquires its lock.
    let Fixture {
        core,
        db,
        _dir: dir,
        ..
    } = f;
    db.close().unwrap();
    drop(core);
    let data = dir.path().join("data");
    let backup = dir.path().join("backup");
    let restored = dir.path().join("restored");
    for args in [
        [
            "backup",
            "--data-dir",
            data.to_str().unwrap(),
            "--output",
            backup.to_str().unwrap(),
        ],
        [
            "restore",
            "--backup",
            backup.to_str().unwrap(),
            "--output",
            restored.to_str().unwrap(),
        ],
    ] {
        let output = std::process::Command::new("python3")
            .args(["-B", "scripts/offline_backup.py"])
            .args(args)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let db = Connection::open_with_flags(
        restored.join("storage.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let version = db
        .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
        .unwrap();
    assert_eq!(version, crate::storage::DATABASE_SCHEMA_VERSION);
    (dir, db)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn team_observation_cold_backup_distinguishes_claim_from_explicit_assignment() {
    let f = Fixture::new().await;
    let (session, team, _, claimant, assignee) = f.seed_team();
    let pending = &f
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"queued manual task"}),
            true,
        )
        .await["result"];
    // Seed a legacy durable claim marker + claimed task state directly in SQL
    // to verify cold backup/restore preserves claim vs explicit assignment rows.
    let claimed_at = chrono::Utc::now().to_rfc3339();
    f.db.execute(
        "UPDATE team_tasks SET status='in_progress',owner_member_id=?1,revision=revision+1,updated_at=?2 WHERE id=?3",
        params![claimant.to_string(), claimed_at, pending["id"].as_str().unwrap()],
    )
    .unwrap();
    f.db.execute(
        "INSERT INTO team_task_claims(task_id,team_id,member_id,claimed_at) VALUES (?1,?2,?3,?4)",
        params![
            pending["id"].as_str().unwrap(),
            team.to_string(),
            claimant.to_string(),
            claimed_at
        ],
    )
    .unwrap();
    let listed = f
        .call("team.task.list", json!({"session_id":session}), true)
        .await["result"]
        .clone();
    let claim = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == pending["id"])
        .unwrap();
    let unassigned = &f
        .call(
            "team.task.save",
            json!({"session_id":session,"subject":"explicitly assigned task"}),
            true,
        )
        .await["result"];
    let assigned = &f
        .call(
            "team.task.save",
            json!({
                "session_id":session,"id":unassigned["id"],"expected_revision":unassigned["revision"],
                "subject":unassigned["subject"],"status":"in_progress","owner_member_id":assignee,
            }),
            true,
        )
        .await["result"];
    assert_eq!(assigned["id"], unassigned["id"]);
    assert_ne!(claim["id"], assigned["id"]);

    let workspace: String =
        f.db.query_row(
            "SELECT workspace_id FROM sessions WHERE id=?1",
            [session.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let snapshot = |db: &Connection, task_id: &str| {
        db.query_row(
            "SELECT q.status,q.assignment_mode,q.owner_member_id,q.revision,
                    c.team_id,c.member_id,c.claimed_at,
                    EXISTS(SELECT 1 FROM team_member_runs r WHERE r.task_id=q.id),
                    EXISTS(SELECT 1 FROM team_task_dispatches d WHERE d.task_id=q.id),
                    EXISTS(SELECT 1 FROM team_completions k WHERE k.task_id=q.id)
             FROM sessions s JOIN teams t ON t.root_session_id=s.id
             JOIN team_tasks q ON q.team_id=t.id
             LEFT JOIN team_task_claims c ON c.task_id=q.id
             WHERE s.workspace_id=?1 AND s.id=?2 AND t.id=?3 AND q.id=?4",
            params![workspace, session.to_string(), team.to_string(), task_id],
            |row| {
                Ok((
                    (
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, u64>(3)?,
                    ),
                    (
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                    ),
                    (
                        row.get::<_, bool>(7)?,
                        row.get::<_, bool>(8)?,
                        row.get::<_, bool>(9)?,
                    ),
                ))
            },
        )
        .unwrap()
    };
    let tasks = [(claim, claimant), (assigned, assignee)];
    let before = tasks.map(|(task, owner)| {
        let evidence = snapshot(&f.db, task["id"].as_str().unwrap());
        let ((status, mode, member, revision), _, execution) = &evidence;
        assert_eq!(task["status"], "in_progress");
        assert_eq!(task["assignment_mode"], "manual");
        assert_eq!(task["owner_member_id"], json!(owner));
        assert_eq!(task["status"], status.as_str());
        assert_eq!(task["assignment_mode"], mode.as_str());
        assert_eq!(member, &owner.to_string());
        assert_eq!(task["revision"], *revision);
        assert_eq!(*execution, (false, false, false));
        evidence
    });
    let (_, (claim_team, claim_member, claimed_at), _) = &before[0];
    assert_eq!(claim_team.as_deref(), Some(team.to_string().as_str()));
    assert_eq!(claim_member.as_deref(), Some(claimant.to_string().as_str()));
    assert!(claimed_at.as_ref().is_some_and(|at| !at.is_empty()));
    assert_eq!(before[1].1, (None, None, None));

    let (_dir, db) = restore_cold_fixture(f);
    for ((task, _), expected) in tasks.into_iter().zip(before) {
        assert_eq!(snapshot(&db, task["id"].as_str().unwrap()), expected);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn team_observation_cold_backup_keeps_uninjected_message_binding() {
    let f = Fixture::new().await;
    let (session, team, leader, member, _) = f.seed_team();
    let send = async |id| {
        let sent = f
            .call(
                "team.message.send",
                json!({
                    "session_id":session,"sender_member_id":leader,"recipient_member_id":member,
                    "operation_id":id,"content":"synthetic member message",
                }),
                true,
            )
            .await;
        assert_eq!(sent["result"]["id"], json!(id));
        assert_eq!(sent["result"]["status"], "delivered");
        sent["result"].clone()
    };
    let [bound_id, queued_id] = [Uuid::new_v4(), Uuid::new_v4()];
    let bound = send(bound_id).await;
    let queued = send(queued_id).await;
    let (workspace, run) = {
        let mut store = f.core.storage.lock().unwrap();
        let model = crate::journal::ModelSelection {
            provider_id: "fixture".into(),
            model_id: "fixture".into(),
        };
        let limits = crate::runtime::RuntimeSettings::default().unattended_limits();
        let run = store
            .start_member_message_run(
                session,
                Uuid::new_v4(),
                member,
                &model,
                &json!(limits),
                bound_id,
            )
            .unwrap();
        (store.get_session(session).unwrap().workspace_id, run.id)
    };
    // Stop the fixture at durable admission, before preparing any request.
    assert!(f.core.runtime.get().is_none());
    let listed = f
        .call(
            "team.message.list",
            json!({"session_id":session,"member_id":member}),
            true,
        )
        .await;
    let messages = listed["result"].as_array().unwrap();
    for accepted in [&bound, &queued] {
        let message = messages
            .iter()
            .find(|row| row["id"] == accepted["id"])
            .unwrap();
        assert_eq!(message, accepted);
        assert!(message.get("run_id").is_none());
        assert!(message.get("injected_at").is_none());
    }

    let snapshot = |db: &Connection, id: Uuid| {
        db.query_row(
            "SELECT msg.content,msg.status,msg.created_at,d.run_id,d.injected_at,r.status,r.requests_used,
                    EXISTS(SELECT 1 FROM team_member_steps p WHERE p.run_id=r.id),
                    EXISTS(SELECT 1 FROM team_completions c WHERE c.run_id=r.id),
                    (SELECT COUNT(*) FROM team_member_runs mr WHERE mr.team_id=t.id AND mr.member_id=m.id)
             FROM sessions s JOIN teams t ON t.root_session_id=s.id
             JOIN team_messages msg ON msg.team_id=t.id
             JOIN team_members m ON m.id=msg.recipient_member_id AND m.id=msg.member_id
                                 AND m.team_id=t.id AND m.role='member'
             JOIN team_member_deliveries d ON d.message_id=msg.id
             LEFT JOIN team_member_runs r ON r.id=d.run_id AND r.team_id=t.id AND r.member_id=m.id
             WHERE s.workspace_id=?1 AND s.id=?2 AND t.id=?3 AND m.id=?4
               AND msg.sender_member_id=?5 AND msg.id=?6 AND msg.role='user'",
            params![workspace.to_string(), session.to_string(), team.to_string(), member.to_string(),
                leader.to_string(), id.to_string()],
            |row| Ok((
                (row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?),
                (row.get::<_, Option<String>>(3)?, row.get::<_, Option<String>>(4)?),
                (row.get::<_, Option<String>>(5)?, row.get::<_, Option<u64>>(6)?,
                    row.get::<_, bool>(7)?, row.get::<_, bool>(8)?),
                row.get::<_, u64>(9)?,
            )),
        ).unwrap()
    };
    let before = [bound_id, queued_id].map(|id| snapshot(&f.db, id));
    assert_eq!(before[0].1, (Some(run.to_string()), None));
    assert_eq!(before[0].2, (Some("running".into()), Some(0), false, false));
    assert_eq!(before[1].1, (None, None));
    assert_eq!(before[1].2, (None, None, false, false));
    // Count all runs for this member, not just runs joined to either message.
    assert_eq!(before[0].3, 1);

    // The restored copy is opened read-only, with no startup recovery to turn
    // the original running row into an orphaned completion.
    let (_dir, db) = restore_cold_fixture(f);
    assert_eq!([bound_id, queued_id].map(|id| snapshot(&db, id)), before);
}
