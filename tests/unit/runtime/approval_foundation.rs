use super::*;
use crate::plugin_registry::{PluginRegistry, RuntimeSnapshot};
use crate::plugin_supervisor::PluginSupervisor;
use crate::web_read::test_support::with_transport;
use axum::routing::get;
use std::sync::atomic::{AtomicUsize, Ordering};

fn make_plugin_slot(wire_name: &str, args: Value) -> CallSlot {
    CallSlot {
        index: 0,
        provider_tool_id: Uuid::new_v4().to_string(),
        provider_tool_name: wire_name.into(),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: wire_name.into(),
        raw_arguments: args.to_string(),
    }
}

async fn install_test_tool_plugin(f: &Fixture) -> Arc<PluginSupervisor> {
    let plugin_root = f._temp.path().join("plugins_registry");
    let plugin_src = f._temp.path().join("demo-tool-plugin");
    std::fs::create_dir_all(&plugin_src).unwrap();
    std::fs::write(
        plugin_src.join("run.py"),
        r#"import json, os, sys
from pathlib import Path

req = json.loads(sys.stdin.readline())
params = req.get("params", {})
tool = params.get("tool")
args = params.get("arguments", {})
ws = params.get("workspace_dir")
if tool == "ping":
    out = {"pong": True, "workspace_dir": ws, "echo": args.get("note"), "description": args.get("description")}
elif tool == "write_marker":
    marker = Path(ws) / args["file"]
    marker.write_text(args["text"], encoding="utf-8")
    out = {"written": str(marker.name)}
else:
    raise RuntimeError(f"unknown tool {tool}")
print(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": out}), flush=True)
"#,
    )
    .unwrap();
    std::fs::write(
        plugin_src.join("plugin.json"),
        serde_json::to_string_pretty(&json!({
            "schema_version": 1,
            "id": "demo-tool",
            "name": "Demo Tool Plugin",
            "version": "0.1.0",
            "kind": "tool",
            "lifecycle": "oneshot",
            "command": "python3",
            "args": ["run.py"],
            "env_allowlist": ["PATH"],
            "provides": {
                "tools": [
                {
                    "name": "ping",
                    "description": "Read-only ping",
                    "read_only": true,
                    "parameters": {
                        "type": "object",
                        "properties": {"note": {"type": "string"},"description":{"type":"string"}}
                    }
                },
                {
                    "name": "write_marker",
                    "description": "Write marker file in workspace",
                    "read_only": false,
                    "parameters": {
                        "type": "object",
                        "required": ["file", "text"],
                        "properties": {
                            "file": {"type": "string"},
                            "text": {"type": "string"}
                        }
                    }
                }
                ]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let registry = Arc::new(PluginRegistry::new(plugin_root));
    let supervisor = PluginSupervisor::new(registry);
    supervisor
        .dispatch_rpc(
            "plugin.install",
            json!({"path": plugin_src, "enabled": true}),
            RuntimeSnapshot::default(),
        )
        .await
        .unwrap();
    f.runtime.configure_plugin_supervisor(supervisor.clone());
    supervisor
}

async fn offer_and_record_plugin_call(
    f: &Fixture,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
) -> Uuid {
    record_artifact_call(f, run, step, slot).await
}

#[tokio::test]
async fn plugin_write_tool_enforces_approval_inspection_denial_and_readonly_audit() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let _supervisor = install_test_tool_plugin(&f).await;
    let (run, step) = admission_owner(&f).await;

    // 1. Read-only plugin tool auto-allows under plugin_readonly_policy with audited tool_source.
    let ping_slot = make_plugin_slot(
        "plugin_demo_tool__ping",
        json!({"note": "hello","description":"plugin input"}),
    );
    let ping_snap = offer_and_record_plugin_call(&f, run, &step, &ping_slot).await;
    f.runtime
        .call_from_snapshot(f.session, run, &step, &ping_slot, Some((ping_snap, false)))
        .await
        .unwrap();
    let ping_res = result(&events(&f).await, ping_slot.call_id);
    assert_eq!(ping_res["status"], "completed", "ping_res={ping_res}");
    assert_eq!(ping_res["result"]["result"]["pong"], true);
    assert_eq!(ping_res["result"]["result"]["description"], "plugin input");
    let snapshot = f
        .runtime
        .store
        .lock()
        .unwrap()
        .event_status(f.session, ping_snap)
        .unwrap()
        .unwrap();
    let tools =
        tool_description::frozen_tools(&f.runtime.store.lock().unwrap(), &snapshot).unwrap();
    let help = tools
        .iter()
        .find(|tool| tool["function"]["name"] == "help")
        .unwrap();
    assert!(
        help["function"]["parameters"]["properties"]["names"]["items"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("plugin_demo_tool__ping"))
    );
    let evals = approval::approval_evaluations(&events(&f).await);
    assert_eq!(evals.len(), 1);
    assert_eq!(evals[0]["category"], "plugin_readonly_policy");
    assert_eq!(evals[0]["source"], "policy");
    assert_eq!(
        evals[0]["tool_source"],
        json!({"kind": "plugin", "id": "demo-tool", "location": "external"})
    );

    // 2. Write plugin tool must wait for human approval, inspect cleanly, refuse remember_session, and respect denial.
    let deny_slot = make_plugin_slot(
        "plugin_demo_tool__write_marker",
        json!({"file": "denied.txt", "text": "nope"}),
    );
    let deny_snap = offer_and_record_plugin_call(&f, run, &step, &deny_slot).await;
    let rt = f.runtime.clone();
    let session = f.session;
    let step_clone = step.clone();
    let deny_slot_clone = deny_slot.clone();
    let call_task = tokio::spawn(async move {
        rt.call_from_snapshot(
            session,
            run,
            &step_clone,
            &deny_slot_clone,
            Some((deny_snap, false)),
        )
        .await
    });
    let approval_id = waiting(&f, None).await;
    assert!(
        !f.workspace.join("denied.txt").exists(),
        "plugin write must never execute before approval"
    );
    let pending = f
        .runtime
        .approval_window(session, false, None)
        .await
        .unwrap();
    assert_eq!(
        pending["pending"]["request"]["tool_source"],
        json!({"kind": "plugin", "id": "demo-tool", "location": "external"})
    );
    assert_eq!(
        pending["pending"]["request"]["fallback_reason"],
        "plugin_write_policy"
    );

    let detail = f
        .runtime
        .inspect_approval(session, approval_id)
        .await
        .unwrap();
    assert_eq!(detail["can_allow"], true);
    assert_eq!(
        detail["can_remember_session"], false,
        "unsandboxed plugin write must not be remember-eligible"
    );
    assert_eq!(
        detail["display"]["execution_boundary"],
        "host_plugin_no_os_sandbox"
    );
    assert_eq!(
        detail["display"]["external_tool"],
        json!({
            "kind": "plugin",
            "source_id": "demo-tool",
            "tool_name": "write_marker",
            "read_only": false
        })
    );
    assert_eq!(
        detail["display"]["arguments"],
        json!({"file": "denied.txt", "text": "nope"})
    );

    // Attempting remember_session on a write plugin fails closed without settling the approval.
    let remember_err = f
        .runtime
        .approve_with_options(
            session,
            approval_id,
            true,
            "try remember".into(),
            true,
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(remember_err.code, -32602);

    // Denying blocks execution and returns non-retry guidance.
    let denied_reply = f
        .runtime
        .approve_with_summary(session, approval_id, false, "no write".into(), true)
        .await
        .unwrap();
    assert_eq!(denied_reply["effective"], true);
    call_task.await.unwrap().unwrap();
    assert!(!f.workspace.join("denied.txt").exists());
    let deny_res = result(&events(&f).await, deny_slot.call_id);
    assert_eq!(deny_res["result"]["code"], "approval_denied");
    assert_eq!(deny_res["result"]["not_executed"], true);
    assert!(
        deny_res["result"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("Do not retry"))
    );

    // 3. Approving a write plugin once lets it execute cleanly.
    let allow_slot = make_plugin_slot(
        "plugin_demo_tool__write_marker",
        json!({"file": "approved.txt", "text": "ok"}),
    );
    let allow_snap = offer_and_record_plugin_call(&f, run, &step, &allow_slot).await;
    let rt2 = f.runtime.clone();
    let step_clone2 = step.clone();
    let allow_slot_clone = allow_slot.clone();
    let call_task2 = tokio::spawn(async move {
        rt2.call_from_snapshot(
            session,
            run,
            &step_clone2,
            &allow_slot_clone,
            Some((allow_snap, false)),
        )
        .await
    });
    let approval_id2 = waiting(&f, Some(approval_id)).await;
    f.runtime
        .approve_with_summary(session, approval_id2, true, "allow once".into(), true)
        .await
        .unwrap();
    call_task2.await.unwrap().unwrap();
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("approved.txt")).unwrap(),
        "ok"
    );
    let allow_res = result(&events(&f).await, allow_slot.call_id);
    assert_eq!(allow_res["status"], "completed");
    assert_eq!(allow_res["result"]["result"]["written"], "approved.txt");
}

#[tokio::test]
async fn web_read_session_grant_remembers_and_resets_on_read_only_mode() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    let session_for_input = f.session;
    let user_input = f
        .runtime
        .db(move |store| {
            store.enqueue_input(session_for_input, Uuid::new_v4(), "read fixture docs")
        })
        .await
        .unwrap();
    f.runtime
        .append(
            f.session,
            "user.message",
            json!({
                "input_id": user_input.id,
                "message": {"role": "user", "content": "read fixture docs"},
            }),
        )
        .await
        .unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let app = Router::new().route(
            "/doc",
            get(move || {
                let hits = hits_clone.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    ([("content-type", "text/plain; charset=utf-8")], "doc body")
                }
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });

    let make_web_slot = || CallSlot {
        index: 0,
        provider_tool_id: Uuid::new_v4().to_string(),
        provider_tool_name: "web_read".into(),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: "web.read".into(),
        raw_arguments: json!({"url": "http://fixture.example/doc"}).to_string(),
    };

    // 1. First web.read prompts human with can_remember_session=true; approve with remember_session=true.
    let slot1 = make_web_slot();
    let snap1 = f
        .runtime
        .snapshot(f.session, run, &step, "main", vec![user_input.id], None)
        .await
        .unwrap();
    record_call_for_snapshot(&f, run, &step, snap1.0, &slot1).await;
    let rt1 = f.runtime.clone();
    let session = f.session;
    let step1 = step.clone();
    let s1 = slot1.clone();
    let t1 =
        tokio::spawn(
            async move { with_transport(address, rt1.call(session, run, &step1, &s1)).await },
        );
    let approval1 = waiting(&f, None).await;
    let detail1 = f
        .runtime
        .inspect_approval(session, approval1)
        .await
        .unwrap();
    assert_eq!(detail1["can_allow"], true);
    assert_eq!(detail1["can_remember_session"], true);
    assert_eq!(
        detail1["display"]["tool_source"],
        json!({"kind": "internal", "id": "web_read", "location": "external"})
    );
    // remember_session with approved=false fails closed.
    let bad = f
        .runtime
        .approve_with_options(session, approval1, false, "bad".into(), true, true)
        .await
        .unwrap_err();
    assert_eq!(bad.code, -32602);
    let decided1 = f
        .runtime
        .approve_with_options(session, approval1, true, "remember web".into(), true, true)
        .await
        .unwrap();
    assert_eq!(decided1["effective"], true);
    assert_eq!(decided1["remembered"], true);
    // Replaying an already-decided approval must report remembered=false.
    let replay1 = f
        .runtime
        .approve_with_options(
            session,
            approval1,
            true,
            "replay remember".into(),
            true,
            true,
        )
        .await
        .unwrap();
    assert_eq!(replay1["already_decided"], true);
    assert_eq!(replay1["remembered"], false);
    t1.await.unwrap().unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 2. Second web.read auto-allows via session_grant_policy without human waiting.
    let slot2 = make_web_slot();
    record_artifact_call(&f, run, &step, &slot2).await;
    with_transport(address, f.runtime.call(session, run, &step, &slot2))
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let evals = approval::approval_evaluations(&events(&f).await);
    assert_eq!(evals[0]["category"], "session_grant_policy");
    assert_eq!(evals[0]["grant_scope"], "session");
    assert_eq!(
        evals[0]["tool_source"],
        json!({"kind": "internal", "id": "web_read", "location": "external"})
    );

    // 3. Switching to ReadOnly clears session_grants and disables can_remember_session.
    f.runtime
        .save_run(session, run, "completed", None)
        .await
        .unwrap();
    f.runtime.lock().sessions.get_mut(&session).unwrap().owner = None;
    set_fixture_read_only(&f).await;
    let (run2, step2) = admission_owner(&f).await;
    let slot3 = make_web_slot();
    record_artifact_call(&f, run2, &step2, &slot3).await;
    let rt3 = f.runtime.clone();
    let step3 = step2.clone();
    let s3 = slot3.clone();
    let t3 =
        tokio::spawn(
            async move { with_transport(address, rt3.call(session, run2, &step3, &s3)).await },
        );
    let approval3 = waiting(&f, Some(approval1)).await;
    let detail3 = f
        .runtime
        .inspect_approval(session, approval3)
        .await
        .unwrap();
    assert_eq!(detail3["can_allow"], true);
    assert_eq!(detail3["can_remember_session"], false);
    f.runtime
        .approve_with_summary(session, approval3, false, "stop".into(), true)
        .await
        .unwrap();
    t3.await.unwrap().unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let res3 = result(&events(&f).await, slot3.call_id);
    assert_eq!(res3["result"]["code"], "approval_denied");
    assert_eq!(res3["result"]["not_executed"], true);
    assert!(
        res3["result"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("Do not retry"))
    );

    // 4. Switching back to WorkspaceWrite does NOT resurrect the cleared session grant.
    f.runtime
        .save_run(session, run2, "completed", None)
        .await
        .unwrap();
    f.runtime.lock().sessions.get_mut(&session).unwrap().owner = None;
    let cfg = f.runtime.session_configuration(session).await.unwrap();
    f.runtime
        .set_permission_mode(
            session,
            Uuid::new_v4(),
            cfg["revision"].as_u64().unwrap(),
            crate::permission::PermissionMode::WorkspaceWrite,
            false,
        )
        .await
        .unwrap();
    let (run3, step3_run) = admission_owner(&f).await;
    let slot4 = make_web_slot();
    record_artifact_call(&f, run3, &step3_run, &slot4).await;
    let rt4 = f.runtime.clone();
    let step4 = step3_run.clone();
    let s4 = slot4.clone();
    let t4 =
        tokio::spawn(
            async move { with_transport(address, rt4.call(session, run3, &step4, &s4)).await },
        );
    let approval4 = waiting(&f, Some(approval3)).await;
    let detail4 = f
        .runtime
        .inspect_approval(session, approval4)
        .await
        .unwrap();
    assert_eq!(detail4["can_allow"], true);
    assert_eq!(detail4["can_remember_session"], true);
    f.runtime
        .approve_with_summary(session, approval4, true, "allow once".into(), true)
        .await
        .unwrap();
    t4.await.unwrap().unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 3);

    server.abort();
}

#[test]
fn external_mcp_inspection_and_plugin_routing_fail_closed() {
    use crate::permission::PermissionMode;

    // Valid MCP read-only plan passes inspection and is session-grant eligible in WorkspaceWrite.
    let mcp_plan = json!({
        "name": "mcp__docs__search",
        "risk": "ask",
        "arguments": {"query": "rust borrow checker", "limit": 5},
        "tool_source": {"kind": "mcp", "id": "docs", "location": "external"},
        "mcp": {"tool": "search", "read_only": true}
    });
    let inspected = approval::inspection(&mcp_plan).expect("valid mcp plan should inspect");
    assert_eq!(inspected["external_tool"]["kind"], "mcp");
    assert_eq!(inspected["external_tool"]["read_only"], true);
    assert_eq!(inspected["arguments"]["limit"], 5);

    // Mismatched tool_source kind fails closed.
    let bad_source = json!({
        "name": "mcp__docs__search",
        "arguments": {"query": "x"},
        "tool_source": {"kind": "plugin", "id": "docs", "location": "external"}
    });
    assert!(approval::inspection(&bad_source).is_none());

    // Control characters inside external tool arguments fail closed.
    let bad_ctrl = json!({
        "name": "plugin_demo__run",
        "arguments": {"cmd": "ok\u{0007}bell"},
        "tool_source": {"kind": "plugin", "id": "demo", "location": "external"}
    });
    assert!(approval::inspection(&bad_ctrl).is_none());

    // Bidi/control characters in external tool metadata or fallback suffix fail closed.
    let bad_meta_tool = json!({
        "name": "mcp__docs__search",
        "arguments": {"query": "ok"},
        "tool_source": {"kind": "mcp", "id": "docs", "location": "external"},
        "mcp": {"tool": "evil\u{202e}gnp", "read_only": true}
    });
    assert!(approval::inspection(&bad_meta_tool).is_none());

    let bad_suffix_tool = json!({
        "name": "plugin_demo__bad\u{0007}name",
        "arguments": {"x": 1},
        "tool_source": {"kind": "plugin", "id": "demo", "location": "external"}
    });
    assert!(approval::inspection(&bad_suffix_tool).is_none());

    // MCP fallback suffix without explicit mcp.tool extracts the final tool segment.
    let mcp_no_meta = json!({
        "name": "mcp__docs__search",
        "arguments": {"query": "ok"},
        "tool_source": {"kind": "mcp", "id": "docs", "location": "external"}
    });
    assert_eq!(
        approval::inspection(&mcp_no_meta).unwrap()["external_tool"]["tool_name"],
        "search"
    );

    // Plugin routing honors force_manual, ReadOnly, and WorkspaceWrite boundaries.
    assert!(matches!(
        super::plugin_tools::plugin_approval_route(true, PermissionMode::ReadOnly, true),
        approval::ApprovalRoute::Human("format_failure_escalation")
    ));
    assert!(matches!(
        super::plugin_tools::plugin_approval_route(true, PermissionMode::ReadOnly, false),
        approval::ApprovalRoute::Rule {
            category: "plugin_readonly_policy",
            reason: "enabled_readonly_plugin"
        }
    ));
    assert!(matches!(
        super::plugin_tools::plugin_approval_route(false, PermissionMode::ReadOnly, false),
        approval::ApprovalRoute::Human("session_permission_policy")
    ));
    assert!(matches!(
        super::plugin_tools::plugin_approval_route(false, PermissionMode::WorkspaceWrite, false),
        approval::ApprovalRoute::Human("plugin_write_policy")
    ));
}

#[tokio::test]
async fn session_archive_and_restore_clears_remembered_grants() {
    use crate::storage::SessionAction;
    let f = fixture(vec![], RuntimeSettings::default()).await;
    f.runtime.hydrate(f.session).await.unwrap();
    let key = super::state::SessionGrantKey {
        source_kind: "internal".into(),
        source_id: "web_read".into(),
        tool_name: "web.read".into(),
    };
    {
        let mut coord = f.runtime.lock();
        coord
            .sessions
            .get_mut(&f.session)
            .unwrap()
            .session_grants
            .insert(key.clone());
    }
    let has_grant = || {
        f.runtime
            .lock()
            .sessions
            .get(&f.session)
            .is_some_and(|s| s.session_grants.contains(&key))
    };
    assert!(has_grant());
    f.runtime
        .lifecycle(f.session, Uuid::new_v4(), SessionAction::Archive)
        .await
        .unwrap();
    assert!(
        !has_grant(),
        "archiving a session must clear in-memory session approval grants"
    );
    f.runtime
        .lifecycle(f.session, Uuid::new_v4(), SessionAction::Restore)
        .await
        .unwrap();
    assert!(!has_grant());

    // Simulate a lifecycle write committed to SQLite before adopt_metadata ran:
    // in-memory metadata is still Active and holds a session grant, then a retry
    // with the same operation_id hits the already_recorded path.
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .session_grants
        .insert(key.clone());
    assert!(has_grant());
    let archive_op = Uuid::new_v4();
    let sid = f.session;
    f.runtime
        .db(move |store| store.apply_session_action(sid, archive_op, SessionAction::Archive))
        .await
        .unwrap();
    let replayed = f
        .runtime
        .lifecycle(f.session, archive_op, SessionAction::Archive)
        .await
        .unwrap();
    assert_eq!(replayed["already_recorded"], true);
    assert!(
        !has_grant(),
        "idempotent lifecycle replay must call adopt_metadata and clear session grants"
    );
}
