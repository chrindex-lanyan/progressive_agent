use super::*;
use super::{record_artifact_call, result};
use crate::sandbox_launch_fds::{BASH_VIEW_MISSING_TARGET, BASH_VIEW_MISSING_TARGET_PATH};

async fn install_bash_host(f: &mut Fixture, host: ToolHost) {
    let runtime = RuntimeService::new(
        f.runtime.store.clone(),
        Arc::new(host),
        f.runtime.provider.clone(),
        f.runtime.provider_config.clone(),
        f.runtime.live_settings(),
        f.runtime.events.clone(),
    );
    runtime.recover().await.unwrap();
    f.runtime = runtime;
}

fn fixture_bash_host(root: &std::path::Path) -> ToolHost {
    let mut settings = ToolSettings::default();
    settings.executors.insert(
        "bash-fixture".into(),
        crate::tools::ExecutorSpec {
            program: "/usr/bin/bash".into(),
            env_allowlist: Vec::new(),
        },
    );
    ToolHost::new(root, settings).unwrap()
}

#[tokio::test]
async fn bash_writable_preflight_names_the_rejected_script_without_approving_or_running() {
    use crate::permission::PermissionMode;
    for (name, code) in [
        (
            "command.execute",
            "workspace_sandbox_protected_workspace_overlap",
        ),
        ("job.start", "workspace_sandbox_sensitive_workspace_path"),
    ] {
        let mut f = fixture(Vec::new(), RuntimeSettings::default()).await;
        if f.runtime.tools.context_info()["local_command_os_sandbox_available"] != true {
            eprintln!("Bubblewrap runtime unavailable: skipping Bash preflight Core test");
            return;
        }
        std::fs::create_dir(f.workspace.join("src")).unwrap();
        let mut host = fixture_bash_host(&f.workspace);
        if name == "command.execute" {
            let protected = f.workspace.join(".progressive-agent");
            std::fs::create_dir(&protected).unwrap();
            host.protect(&protected).unwrap();
        } else {
            std::fs::create_dir_all(f.workspace.join("nested/.git")).unwrap();
            std::os::unix::fs::symlink("target", f.workspace.join("nested/.git/.env")).unwrap();
        }
        install_bash_host(&mut f, host).await;
        let config = f.runtime.session_configuration(f.session).await.unwrap();
        f.runtime
            .set_permission_mode(
                f.session,
                Uuid::new_v4(),
                config["revision"].as_u64().unwrap(),
                PermissionMode::WorkspaceWrite,
                false,
            )
            .await
            .unwrap();
        f.mock.replies.lock().unwrap().push_back(text("ready"));
        submit(&f).await;
        done(&f).await;
        let (run, step) = admission_owner(&f).await;
        let slot = CallSlot {
            index: 0,
            provider_tool_id: "bash-fixture".into(),
            call_id: Uuid::new_v4(),
            primary_result_event_id: Uuid::new_v4(),
            name: name.into(),
            provider_tool_name: wire_tool_name(name).into(),
            raw_arguments: json!({
                "description":"Check an isolated synthetic batch",
                "scripts":[
                    {"executor":"bash-fixture","args":["-c","printf child > child.txt"],"cwd":"src"},
                    {"executor":"bash-fixture","args":["-c","printf root > root.txt"]}
                ]
            }).to_string(),
        };
        record_artifact_call(&f, run, &step, &slot).await;
        tokio::time::timeout(
            Duration::from_secs(5),
            f.runtime.call(f.session, run, &step, &slot),
        )
        .await
        .expect("a failed scope has no approval to wait for")
        .unwrap();
        let history = events(&f).await;
        let outcome = result(&history, slot.call_id);
        assert_eq!(outcome["status"], "failed", "{outcome}");
        assert_eq!(outcome["effect"], "none");
        assert_eq!(outcome["result"]["code"], code);
        assert_eq!(outcome["result"]["format_error"], false);
        assert_eq!(outcome["result"]["preflight"]["ordinal"], 1);
        let hint = outcome["result"]["preflight"]["hint"].as_str().unwrap();
        assert!(
            hint.contains("No approval is pending")
                && hint.contains("read-only")
                && hint.contains("cwd")
                && hint.contains("escalate=\"host\"")
                && hint.contains("justification")
        );
        assert!(history.iter().all(|event| !matches!(
            event.kind.as_str(),
            "tool.intent" | "tool.started" | "approval.requested"
        )));
        let member = member_command(&f, step, "printf root > root.txt").await;
        assert_eq!(member["result"]["code"], code, "{member}");
        assert_eq!(member["result"]["preflight"]["ordinal"], 0, "{member}");
        let guidance = member["result"]["preflight"]["hint"].as_str().unwrap();
        assert!(
            guidance.contains("escalate=\"host_once\"")
                && guidance.contains("justification")
                && !guidance.contains("escalate=\"host\""),
            "{guidance}"
        );
        assert!(!f.workspace.join("src/child.txt").exists());
        assert!(!f.workspace.join("root.txt").exists());
    }
}

#[tokio::test]
async fn explicit_network_grant_is_reused_without_changing_the_offline_default() {
    let mut f = fixture(vec![text("ready")], RuntimeSettings::default()).await;
    if f.runtime.tools.context_info()["local_command_os_sandbox_available"] != true {
        return;
    }
    let host = fixture_bash_host(&f.workspace);
    install_bash_host(&mut f, host).await;
    submit(&f).await;
    done(&f).await;
    let session = f.session;
    let (run, step) = admission_owner(&f).await;
    // Confirm that the process actually joins the requested namespace, in
    // addition to checking the runtime receipt. No connections are made.
    let host_network = std::fs::read_link("/proc/self/ns/net").unwrap();
    let script = r#"set -e
        id -un >/dev/null
        id -gn >/dev/null
        test "$(getent passwd "$(id -u)" | cut -d: -f6)" = "$HOME"
        test "$HOME" = /tmp/home
        test ! -e /run/docker.sock
        if command -v ssh >/dev/null; then ssh -G -F /dev/null localhost >/dev/null; fi
        readlink /proc/self/ns/net
        exit 3"#;
    for i in 0..4 {
        let mut args = json!({"description":"Check network scope",
            "scripts":[{"executor":"bash-fixture","args":["-c",script]}]});
        if i != 3 {
            args["escalate"] = json!("network");
            args["justification"] = json!("Verify sandbox network policy");
        }
        let slot = CallSlot {
            index: 0,
            provider_tool_id: format!("network-{i}"),
            call_id: Uuid::new_v4(),
            primary_result_event_id: Uuid::new_v4(),
            name: "command.execute".into(),
            provider_tool_name: wire_tool_name("command.execute").into(),
            raw_arguments: args.to_string(),
        };
        record_artifact_call(&f, run, &step, &slot).await;
        let operator = async {
            if i < 2 {
                let id = waiting(&f, None).await;
                let detail = f.runtime.inspect_approval(session, id).await.unwrap();
                assert_eq!(detail["can_remember_session"], true, "{detail}");
                let decision = f
                    .runtime
                    .approve_with_options(session, id, true, String::new(), true, i == 1)
                    .await
                    .unwrap();
                assert_eq!(decision["remembered"], i == 1);
            }
        };
        let (call, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(f.runtime.call(session, run, &step, &slot), operator)
        })
        .await
        .expect("no extra approval");
        call.unwrap();
        let history = events(&f).await;
        let data = result(&history, slot.call_id);
        assert_eq!(data["result"]["network"]["isolated"], i == 3, "{data}");
        let row = &data["result"]["scripts"][0];
        assert_eq!(row["exit_code"], 3, "{data}");
        let ns = row["stdout"]["preview"].as_str().unwrap().trim();
        assert_eq!(ns == host_network.to_str().unwrap(), i != 3, "{data}");
    }
    let network = json!({"executor":"bash-fixture","args":["-c","readlink /proc/self/ns/net"],
        "escalate":"network","justification":"Check sandbox network scope"});
    let shared = tokio::time::timeout(
        Duration::from_secs(5),
        member_command_args(&f, step.clone(), network.clone()),
    )
    .await
    .expect("member reuses leader grant");
    assert_eq!(
        shared["result"]["scripts"][0]["stdout"]["preview"]
            .as_str()
            .unwrap()
            .trim(),
        host_network.to_str().unwrap()
    );
    let isolated = member_command(&f, step.clone(), "readlink /proc/self/ns/net").await;
    assert_ne!(
        isolated["result"]["scripts"][0]["stdout"]["preview"]
            .as_str()
            .unwrap()
            .trim(),
        host_network.to_str().unwrap()
    );
    let mut host = network;
    host["escalate"] = json!("host");
    let refused = member_command_args(&f, step.clone(), host).await;
    assert_eq!(refused["result"]["code"], "member_tool_requires_approval");
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "approval.requested")
            .count(),
        2
    );
    assert!(history.iter().any(|e|e.kind=="audit.note"&&e.payload["reason"]=="session_remembered_approval"));
    check_member_host_once_after_grant(&f, step, "bash-fixture").await;
}

// Exercise the same decision path for the leader and a member.
async fn decide_host_once_pair(f: &Fixture, mut last: Option<Uuid>) -> Vec<Value> {
    let session = f.session;
    let remote = !f.runtime.backend.location().is_local();
    let mut displays = Vec::new();
    for allow in [true, false] {
        let id = waiting(f, last).await;
        let detail = f.runtime.inspect_approval(session, id).await.unwrap();
        assert_eq!(detail["can_allow"], true, "{detail}");
        assert_eq!(detail["can_remember_session"], false);
        let display = &detail["display"];
        assert_eq!(
            display["tool_source"]["location"],
            if remote { "remote" } else { "local" }
        );
        assert_eq!(
            display["tool_source"]["id"],
            if remote { "ssh:dev-box" } else { "local" }
        );
        assert_eq!(display["escalation"]["scope"], "host_once");
        assert_eq!(display["escalation"]["timeout_ms"], 3500);
        let uid = if remote {
            1001
        } else {
            pa_linux_sandbox::host_env::effective_uid()
        };
        assert_eq!(display["escalation"]["host_uid"], uid);
        assert_eq!(
            display["commands"][0]["execution_boundary"],
            "host_no_os_sandbox"
        );
        assert!(
            f.runtime
                .approve_with_options(session, id, true, String::new(), true, true)
                .await
                .is_err()
        );
        assert!(f.runtime.inspect_approval(session, id).await.unwrap()["can_allow"] == true);
        f.runtime
            .approve(session, id, allow, String::new())
            .await
            .unwrap();
        let repeated = f
            .runtime
            .approve(session, id, allow, String::new())
            .await
            .unwrap();
        assert_eq!(repeated["effective"], false);
        last = Some(id);
        displays.push(display.clone());
    }
    displays
}

#[tokio::test]
async fn host_once_needs_fresh_consent_and_leaves_the_next_command_sandboxed() {
    for remote in [false, true] {
        let executor = if remote { "sh" } else { "bash-fixture" };
        let command = |id: &str, script: &str, scope: &str| {
            let mut args = json!({"description":"Check approval scope",
                "timeout_ms":5000,"scripts":[{"executor":executor,"args":["-c",script],"timeout_ms":3500}]});
            if !scope.is_empty() {
                args["escalate"] = json!(scope);
                args["justification"] = json!("Verify the execution account");
            }
            calls(&[(id, "command.execute", args)])
        };
        let mut f = fixture(
            vec![
                command("net", "pwd", "network"),
                command("once", "printf x >> approvals", "host_once"),
                command("again", "printf y >> approvals", "host_once"),
                command("ordinary", "pwd", ""),
                text("done"),
            ],
            RuntimeSettings::default(),
        )
        .await;
        let supervisor = if remote {
            let (backend, supervisor) =
                crate::workspace_backend::mock_remote_backend(&f._temp).await;
            Arc::get_mut(&mut f.runtime).unwrap().backend = backend;
            Some(supervisor)
        } else {
            let host = fixture_bash_host(&f.workspace);
            if host.context_info()["local_command_os_sandbox_available"] != true {
                continue;
            }
            install_bash_host(&mut f, host).await;
            None
        };
        let session = f.session;
        submit(&f).await;
        let net = waiting(&f, None).await;
        assert_eq!(
            f.runtime
                .approve_with_options(session, net, true, String::new(), true, true)
                .await
                .unwrap()["remembered"],
            true
        );
        decide_host_once_pair(&f, Some(net)).await;
        done(&f).await;
        let history = events(&f).await;
        let starts = history.iter().filter(|e| e.kind == "tool.started").count();
        assert_eq!(starts, 3);
        let results: Vec<Value> = history
            .iter()
            .filter(|e| e.kind == "tool.result")
            .map(|e| {
                serde_json::from_str(e.payload["message"]["content"].as_str().unwrap()).unwrap()
            })
            .collect();
        assert_eq!(results.len(), 4);
        assert_eq!(
            results[1]["result"]["scripts"][0]["execution_boundary"],
            "host_no_os_sandbox"
        );
        assert_eq!(
            results[1]["result"]["network"]["execution"],
            if remote { "ssh" } else { "local" }
        );
        assert_eq!(results[2]["result"]["code"], "approval_denied");
        assert!(
            results[3]["result"]["scripts"][0]["execution_boundary"]
                .as_str()
                .unwrap()
                .starts_with("bubblewrap_")
        );
        if let Some(supervisor) = supervisor {
            supervisor.shutdown().await;
        } else {
            assert_eq!(std::fs::read(f.workspace.join("approvals")).unwrap(), b"x");
        }
    }
}

#[tokio::test]
async fn ssh_member_approvals_share_only_the_requested_session_scope() {
    let mut f = fixture(vec![text("ready")], RuntimeSettings::default()).await;
    let (backend, supervisor) = crate::workspace_backend::mock_remote_backend(&f._temp).await;
    Arc::get_mut(&mut f.runtime).unwrap().backend = backend;
    submit(&f).await;
    done(&f).await;
    let (run, step) = admission_owner(&f).await;
    let session = f.session;
    for (index, args) in [
        json!({"executor":"sh","command":"pwd","escalate":"network","justification":"Fetch dependencies"}),
        json!({"executor":"sh","command":"pwd","cwd":"project_files_and_git"}),
    ].into_iter().enumerate() {
        let request = member_command_args(&f, step.clone(), args.clone());
        let approve = async {
            let id = waiting(&f, None).await;
            let detail = f.runtime.inspect_approval(session, id).await.unwrap();
            assert_eq!(detail["can_remember_session"], true, "{detail}");
            assert_eq!(detail["display"]["tool_source"]["id"], "ssh:dev-box");
            assert_eq!(detail["display"]["commands"][0]["execution_boundary"],
                if index==0 {"bubblewrap_writable_workspace"} else {"bubblewrap_project_files_and_git"});
            let decision = f.runtime.approve_with_options(session, id, true, String::new(), true, true).await.unwrap();
            assert_eq!(decision["remembered"], true);
        };
        let (first, ()) = tokio::join!(request, approve);
        assert_eq!(first["status"], "completed", "{first}");
        tokio::time::timeout(Duration::from_secs(5), async {
            let again=member_command_args(&f, step.clone(), args.clone()).await;
            assert_eq!(again["status"],"completed","{again}");
            let call=CallSlot {
                index:0, provider_tool_id:format!("leader-{index}"),
                call_id:Uuid::new_v4(),primary_result_event_id:Uuid::new_v4(),
                name:"command.execute".into(),provider_tool_name:"command_execute".into(),
                raw_arguments:args.to_string(),
            };
            record_artifact_call(&f,run,&step,&call).await;
            f.runtime.call(session, run,&step,&call).await.unwrap();
            let history=events(&f).await;
            assert_eq!(result(&history,call.call_id)["status"],"completed");
        }).await.expect("the same SSH session grant must also cover the leader");
    }
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "approval.requested")
            .count(),
        2
    );
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "audit.note" && e.payload["action"] == "member_session_grant")
            .count(),
        2
    );
    check_member_host_once_after_grant(&f, step, "sh").await;
    supervisor.shutdown().await;
}

#[tokio::test]
async fn nested_git_access_is_confirmed_once_and_reused_inside_the_sandbox() {
    let mut f = fixture(vec![text("ready")], RuntimeSettings::default()).await;
    if f.runtime.tools.context_info()["local_command_os_sandbox_available"] != true {
        eprintln!("Bubblewrap unavailable");
        return;
    }
    std::fs::create_dir_all(f.workspace.join("module/.git")).unwrap();
    let host = fixture_bash_host(&f.workspace);
    install_bash_host(&mut f, host).await;
    submit(&f).await;
    done(&f).await;
    let session = f.session;
    let (run, step) = admission_owner(&f).await;
    for (i, script) in [
        "git init -q && git status --short",
        "git switch -c topic && git branch --show-current",
        "test -r .env.example",
        "test -r .env.example && echo approved > marker",
        "test -r .env.example && test -f marker",
    ]
    .iter()
    .enumerate()
    {
        if i == 2 {
            std::fs::write(f.workspace.join(".env.example"), "EXAMPLE=demo").unwrap();
        }
        let slot = CallSlot {
            index: 0,
            provider_tool_id: format!("git-{i}"),
            call_id: Uuid::new_v4(),
            primary_result_event_id: Uuid::new_v4(),
            name: "command.execute".into(),
            provider_tool_name: wire_tool_name("command.execute").into(),
            raw_arguments: json!({"description":"Inspect repository and create a branch",
                "scripts":[{"executor":"bash-fixture","args":["-c",script]}]})
            .to_string(),
        };
        record_artifact_call(&f, run, &step, &slot).await;
        let rt = f.runtime.clone();
        let call_step = step.clone();
        let id = slot.call_id;
        let call = tokio::spawn(async move { rt.call(session, run, &call_step, &slot).await });
        if matches!(i, 0 | 2 | 3) {
            let pending = waiting(&f, None).await;
            let detail = f.runtime.inspect_approval(session, pending).await.unwrap();
            assert_eq!(detail["can_remember_session"], true, "{detail}");
            if i == 0 {
                assert!(!f.workspace.join(".git").exists());
            } else {
                assert!(!f.workspace.join("marker").exists());
                assert!(
                    detail
                        .to_string()
                        .contains("bubblewrap_project_files_and_git")
                );
            }
            let remember = i != 2;
            let decision = f
                .runtime
                .approve_with_options(
                    session,
                    pending,
                    true,
                    "workspace repos".into(),
                    true,
                    remember,
                )
                .await
                .unwrap();
            assert_eq!(decision["remembered"], remember);
        }
        tokio::time::timeout(Duration::from_secs(10), call)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let history = events(&f).await;
        let outcome = result(&history, id);
        assert_eq!(outcome["result"]["business_success"], true, "{outcome}");
        if i == 2 {
            // The operator approved project files just once. The remembered
            // nested Git grant alone cannot authorize this combined scope.
            let command = member_command(&f, step.clone(), "echo denied > forbidden");
            let operator = async {
                let id = waiting(&f, None).await;
                let detail = f.runtime.inspect_approval(session, id).await.unwrap();
                assert_eq!(detail["can_remember_session"], true, "{detail}");
                assert!(detail.to_string().contains("echo denied > forbidden"));
                assert_eq!(
                    f.runtime.lock().sessions[&session]
                        .owner
                        .as_ref()
                        .unwrap()
                        .run,
                    run
                );
                let decision = f
                    .runtime
                    .approve(session, id, false, "not needed".into())
                    .await
                    .unwrap();
                assert_eq!(decision["effective"], true);
            };
            let (denied, ()) = tokio::join!(command, operator);
            assert_eq!(denied["result"]["code"], "approval_denied");
            assert_eq!(denied["result"]["not_executed"], true);
            assert!(!f.workspace.join("forbidden").exists());
        }
    }
    assert_eq!(
        std::fs::read_to_string(f.workspace.join(".git/HEAD"))
            .unwrap()
            .trim(),
        "ref: refs/heads/topic"
    );
    assert_eq!(
        events(&f)
            .await
            .iter()
            .filter(|e| e.kind == "approval.requested")
            .count(),
        4
    );
    let other = f
        .runtime
        .db(|store| Ok(store.create_session(Uuid::new_v4(), "other scope")?.id))
        .await
        .unwrap();
    f.runtime.hydrate(other).await.unwrap();
    {
        let state = f.runtime.lock();
        assert_eq!(state.sessions[&session].session_grants.len(), 2);
        assert!(state.sessions[&other].session_grants.is_empty());
    }
    let outcome = member_command(&f, step.clone(), "test -r .env.example && test -f marker").await;
    assert_eq!(outcome["result"]["business_success"], true, "{outcome}");
    assert!(events(&f).await.iter().any(|e| e.kind == "audit.note"
        && e.payload["member_id"].is_string()
        && e.payload["run_id"].is_string()
        && e.payload["call_id"].is_string()
        && e.payload["grant_scope"] == "session"
        && e.payload["reason"] == "session_remembered_approval"));
    revoked_member_command(&f, step.clone(), false, async {
        f.runtime
            .lock()
            .sessions
            .get_mut(&session)
            .unwrap()
            .session_grants
            .clear();
    })
    .await;
    f.runtime
        .lock()
        .sessions
        .get_mut(&session)
        .unwrap()
        .force_manual = true;
    let denied = member_command(&f, step, "echo blocked > forbidden").await;
    assert_eq!(denied["result"]["code"], "member_tool_requires_approval");
    assert!(
        denied["result"]["hint"]
            .as_str()
            .unwrap()
            .contains("leader")
    );
    assert!(!f.workspace.join("forbidden").exists());
}

// Pause after the original policy decision and durable start record, before
// ToolHost consumes the one-shot permit. No timing assumptions or sleeps.
async fn revoked_member_command(
    f: &Fixture,
    step: Step,
    host_once: bool,
    revoke: impl std::future::Future<Output = ()>,
) {
    let gate = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    let mut args = json!({"executor":"bash-fixture","args":["-c","echo blocked > forbidden"]});
    if host_once {
        args["escalate"] = json!("host_once");
        args["justification"] = json!("Verify one-time permission revocation");
    }
    let command = crate::runtime::team_tools::MEMBER_START_GATE
        .scope(gate.clone(), member_command_args(f, step, args));
    let operator = async {
        if host_once {
            let id = waiting(f, None).await;
            f.runtime
                .approve(f.session, id, true, String::new())
                .await
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(10), gate.0.notified())
            .await
            .unwrap();
        revoke.await;
        gate.1.notify_one();
    };
    let (result, ()) = tokio::join!(command, operator);
    assert_eq!(result["result"]["code"], "admission_revoked", "{result}");
    assert_eq!(result["result"]["not_executed"], true);
    assert_eq!(result["effect"], "none");
    assert!(!f.workspace.join("forbidden").exists());
}

// Run the member through real model projection, admission and the sandbox.
async fn member_command(f: &Fixture, step: Step, script: &str) -> Value {
    member_command_args(
        f,
        step,
        json!({"executor":"bash-fixture","args":["-c",script]}),
    )
    .await
}

async fn member_command_args(f: &Fixture, step: Step, args: Value) -> Value {
    let (_, _, mut results) =
        member_command_batch(f, step, &[("cmd", "command.execute", args)]).await;
    assert_eq!(results.len(), 1);
    results.pop().unwrap()
}

async fn member_command_batch(
    f: &Fixture,
    step: Step,
    commands: &[(&str, &str, Value)],
) -> (Uuid, Uuid, Vec<Value>) {
    let session = f.session;
    let run = Uuid::new_v4();
    let selection = step.model.selection.clone();
    let limits = json!(step.settings);
    let member = f
        .runtime
        .db(move |store| {
            store.ensure_team(session)?;
            let member =
                store.create_member(session, &format!("worker-{run}"), Some(&selection), "test")?;
            store.start_member_tool_run_with_id(
                session,
                run,
                member.id,
                Some(&selection),
                "test",
                None,
                None,
                &limits,
            )?;
            Ok(member)
        })
        .await
        .unwrap();
    let runs = ActiveRunRegistry::new();
    let token = CancellationToken::new();
    assert!(runs.register(run, session, member.id, None, token.clone()));
    f.mock
        .replies
        .lock()
        .unwrap()
        .extend([calls(commands), text("done")]);
    f.runtime
        .member_tool_loop_with_cancel(
            runs,
            session,
            run,
            &member,
            step.model,
            step.settings,
            vec![json!({"role":"user","content":"test"})],
            step.instructions,
            token,
            None,
        )
        .await
        .map_err(|err| err.error)
        .unwrap();
    let requests = f.mock.requests.lock().unwrap();
    let messages = requests.last().unwrap()["messages"].as_array().unwrap();
    let results = commands
        .iter()
        .map(|(id, _, _)| {
            let reply = messages.iter().find(|m| m["tool_call_id"] == *id).unwrap();
            serde_json::from_str(reply["content"].as_str().unwrap()).unwrap()
        })
        .collect();
    (run, member.id, results)
}

fn member_command_scopes(f: &Fixture) -> Value {
    let requests = f.mock.requests.lock().unwrap();
    let tools = requests.last().unwrap()["tools"].as_array().unwrap();
    let command = tools
        .iter()
        .find(|d| d["function"]["name"] == "command_execute")
        .unwrap();
    command["function"]["parameters"]["properties"]["escalate"]["enum"].clone()
}

fn member_host_args(executor: &str) -> Value {
    json!({"executor":executor,"args":["-c","printf x >> member-once"],
        "escalate":"host_once","justification":"Check the execution account","timeout_ms":3500})
}

// The leader and member have already reused a network grant in this session.
// Issue the same request twice in one member turn, then run an ordinary command.
async fn check_member_host_once_after_grant(f: &Fixture, step: Step, executor: &str) {
    let session = f.session;
    let remote = !f.runtime.backend.location().is_local();
    let commands = [
        ("once", "command.execute", member_host_args(executor)),
        ("again", "command.execute", member_host_args(executor)),
        (
            "ordinary",
            "command.execute",
            json!({"executor":executor,"args":["-c","pwd"]}),
        ),
    ];
    let ((run, member, results), displays) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(
            member_command_batch(f, step, &commands),
            decide_host_once_pair(f, None)
        )
    })
    .await
    .expect("only the two host commands need separate approval");
    for display in displays {
        assert_eq!(display["member_id"], json!(member));
        assert_eq!(display["member_name"], format!("worker-{run}"));
    }
    assert_eq!(member_command_scopes(f), json!(["network", "host_once"]));
    assert_eq!(
        results[0]["result"]["scripts"][0]["execution_boundary"],
        "host_no_os_sandbox"
    );
    assert_eq!(results[1]["result"]["code"], "approval_denied");
    assert_eq!(results[1]["result"]["not_executed"], true);
    assert!(
        results[2]["result"]["scripts"][0]["execution_boundary"]
            .as_str()
            .unwrap()
            .starts_with("bubblewrap_")
    );
    let calls = f
        .runtime
        .db(move |store| store.member_tool_calls(session, run, member))
        .await
        .unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls[0].started_at.is_some());
    assert_eq!(calls[0].effect.as_deref(), Some("confirmed"));
    assert!(calls[1].started_at.is_none());
    assert_eq!(calls[1].status, "denied");
    if !remote {
        assert_eq!(
            std::fs::read(f.workspace.join("member-once")).unwrap(),
            b"x"
        );
    }
}

async fn set_member_test_mode(f: &Fixture, mode: crate::permission::PermissionMode) {
    let session = f.session;
    let config = f.runtime.session_configuration(session).await.unwrap();
    f.runtime
        .set_permission_mode(
            session,
            Uuid::new_v4(),
            config["revision"].as_u64().unwrap(),
            mode,
            mode == crate::permission::PermissionMode::DangerFullAccess,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn member_host_once_requires_fresh_human_approval_even_with_full_access() {
    let mut f = fixture(vec![text("ready")], RuntimeSettings::default()).await;
    let host = fixture_bash_host(&f.workspace);
    install_bash_host(&mut f, host).await;
    let session = f.session;
    set_member_test_mode(&f, crate::permission::PermissionMode::DangerFullAccess).await;
    submit(&f).await;
    done(&f).await;
    let (_, step) = admission_owner(&f).await;
    let deny = async {
        let id = waiting(&f, None).await;
        let window = f
            .runtime
            .approval_window(session, false, None)
            .await
            .unwrap();
        let request = &window["pending"]["request"];
        assert!(request["member_id"].is_string());
        assert!(
            request["member_name"]
                .as_str()
                .unwrap()
                .starts_with("worker-")
        );
        assert_eq!(request["risk"], "manual");
        assert!(!f.workspace.join("member-once").exists());
        f.runtime
            .approve(session, id, false, String::new())
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(
        member_command_args(&f, step, member_host_args("bash-fixture")),
        deny
    );
    assert_eq!(member_command_scopes(&f), json!(["host_once"]));
    assert_eq!(result["result"]["code"], "approval_denied");
    assert!(!f.workspace.join("member-once").exists());
}

async fn check_member_host_once_unavailable(f: &Fixture, step: Step) {
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        member_command_args(f, step, member_host_args("bash-fixture")),
    )
    .await
    .expect("an ineligible member must not prompt");
    assert!(!member_command_scopes(f).to_string().contains("host_once"));
    assert_eq!(result["result"]["code"], "member_tool_requires_approval");
    assert_eq!(result["result"]["not_executed"], true);
    assert!(!f.workspace.join("member-once").exists());
}

#[tokio::test]
async fn member_cannot_create_pa_notes_in_the_project_tree() {
    let f = fixture(vec![text("ready")], RuntimeSettings::default()).await;
    submit(&f).await;
    done(&f).await;
    let (_, step) = admission_owner(&f).await;
    let paths = ["@blackboard.md", "@workspace.md"];
    let (_, _, results) = member_command_batch(
        &f,
        step,
        &paths.map(|path| {
            (
                path,
                "file.write",
                json!({"path":path,"content":"wrong target"}),
            )
        }),
    )
    .await;
    for (path, result) in paths.into_iter().zip(results) {
        assert_eq!(
            result["result"]["code"], "member_note_unavailable",
            "{result}"
        );
        assert!(!f.workspace.join(path).exists());
    }
}

#[tokio::test]
async fn member_can_share_evidence_from_an_inherited_read_only_ssh_command() {
    let mut f = fixture(vec![text("ready")], RuntimeSettings::default()).await;
    let (backend, supervisor) = crate::workspace_backend::mock_remote_backend(&f._temp).await;
    Arc::get_mut(&mut f.runtime).unwrap().backend = backend;
    set_fixture_read_only(&f).await;
    f.runtime
        .set_session_team_mode(f.session, true)
        .await
        .unwrap();
    submit(&f).await;
    done(&f).await;
    let (_, step) = admission_owner(&f).await;
    let (run, member, results) = member_command_batch(
        &f,
        step,
        &[(
            "check",
            "command.execute",
            json!({"executor":"echo","args":["ok"]}),
        )],
    )
    .await;
    let outcome = &results[0];
    assert_eq!(outcome["status"], "completed", "{outcome}");
    assert_eq!(outcome["effect"], "read");
    assert_eq!(outcome["result"]["scripts"][0]["stdout"], "ran:echo ro\n");
    let reference = outcome["evidence_ref"].as_str().unwrap().to_owned();
    let session = f.session;
    let call = f
        .runtime
        .db(move |store| {
            let calls = store.member_tool_calls(session, run, member)?;
            Ok(calls[0].clone())
        })
        .await
        .unwrap();
    assert_eq!(call.status, "result");
    assert_eq!(call.effect.as_deref(), Some("read"));
    assert_eq!(reference, crate::team::evidence::reference(call.id));
    supervisor.shutdown().await;
}

#[tokio::test]
async fn member_runs_commands_in_the_leaders_read_only_sandbox() {
    let mut f = fixture(vec![text("ready")], RuntimeSettings::default()).await;
    if f.runtime.tools.context_info()["local_command_os_sandbox_available"] != true
        || !crate::sandbox_launch_fds::bwrap_advertises_read_only_fd_mounts()
    {
        return;
    }
    let host = fixture_bash_host(&f.workspace);
    install_bash_host(&mut f, host).await;
    set_fixture_read_only(&f).await;
    submit(&f).await;
    done(&f).await;
    let (_, step) = admission_owner(&f).await;
    check_member_host_once_unavailable(&f, step.clone()).await;
    f.runtime
        .set_web_read_proxy(Some("http://127.0.0.1:7834".into()));
    let failed = member_command(&f, step.clone(), "exit 7").await;
    assert_eq!(
        failed["result"]["network"],
        json!({"execution":"local","isolated":true,"pa_proxy":"both","pa_proxy_applied":false})
    );
    assert!(!failed.to_string().contains("7834"));
    let outcome = member_command(&f, step, "test ! -w . && printf readonly-ok").await;
    assert!(outcome["result"].get("network").is_none());
    assert_eq!(outcome["result"]["business_success"], true, "{outcome}");
    assert!(outcome.to_string().contains("readonly-ok"));
}

#[tokio::test]
async fn member_authority_requires_direct_input_and_survives_only_until_revocation() {
    let mut f = fixture(Vec::new(), RuntimeSettings::default()).await;
    if f.runtime.tools.context_info()["local_command_os_sandbox_available"] != true {
        return;
    }
    let host = fixture_bash_host(&f.workspace);
    install_bash_host(&mut f, host).await;
    f.runtime
        .set_session_team_mode(f.session, true)
        .await
        .unwrap();
    let (run, step) = admission_owner(&f).await;
    f.runtime
        .save_run(f.session, run, "completed", None)
        .await
        .unwrap();
    f.runtime.lock().sessions.get_mut(&f.session).unwrap().owner = None;
    check_member_host_once_unavailable(&f, step.clone()).await;
    let denied = member_command(&f, step.clone(), "echo blocked > forbidden").await;
    assert_eq!(denied["result"]["code"], "member_tool_requires_approval");
    assert!(!f.workspace.join("forbidden").exists());

    f.mock.replies.lock().unwrap().push_back(text("ready"));
    submit(&f).await;
    done(&f).await;
    let interactive = |enabled: bool| {
        let mut state = f.runtime.lock();
        state.sessions.get_mut(&f.session).unwrap().noninteractive = !enabled;
    };
    interactive(false);
    check_member_host_once_unavailable(&f, step.clone()).await;
    interactive(true);
    revoked_member_command(&f, step.clone(), false, async {
        f.runtime
            .lock()
            .sessions
            .get_mut(&f.session)
            .unwrap()
            .force_manual = true;
    })
    .await;
    check_member_host_once_unavailable(&f, step.clone()).await;
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .force_manual = false;
    // A round trip through read-only must not revive a consumed human decision.
    revoked_member_command(&f, step.clone(), true, async {
        set_fixture_read_only(&f).await;
        set_member_test_mode(&f, crate::permission::PermissionMode::WorkspaceWrite).await;
    })
    .await;
    revoked_member_command(&f, step, false, set_fixture_read_only(&f)).await;
}

#[tokio::test]
async fn bash_03_core_returns_ambiguous_exits_and_timeouts_for_model_inspection() {
    const UNCONFIRMED: &str = "workspace_sandbox_execution_unconfirmed";
    const AMBIGUOUS: &str = "workspace_sandbox_exit_status_ambiguous";
    for (flag, command, expected, expected_stdout, diagnostic) in [
        (
            "-lc",
            "grep -Fx 'fixture line' source.txt",
            Ok(0),
            "fixture line\n",
            "",
        ),
        ("-c", "grep -Fx absent source.txt", Ok(1), "", ""),
        (
            "-c",
            "cmake() { printf 'cmake ran'; }; cd missing-directory && cmake",
            Ok(1),
            "",
            "missing-directory: No such file or directory",
        ),
        ("-c", "((0))", Ok(1), "", ""),
        ("-c", "exit 126", Ok(126), "", ""),
        ("-c", "exit 127", Ok(127), "", ""),
        ("-c", "kill -TERM $$", Err(AMBIGUOUS), "", ""),
        (
            "-c",
            "printf started; sleep 4",
            Err("timeout"),
            "started",
            "",
        ),
        (
            "-c",
            "printf should-not-run",
            Err(UNCONFIRMED),
            "",
            BASH_VIEW_MISSING_TARGET_PATH,
        ),
    ] {
        let mut f = fixture(Vec::new(), RuntimeSettings::default()).await;
        if f.runtime.tools.context_info()["local_command_os_sandbox_available"] != true
            || !crate::sandbox_launch_fds::bwrap_advertises_read_only_fd_mounts()
        {
            eprintln!(
                "Bubblewrap runtime or --ro-bind-fd unavailable: skipping Bash view Core test"
            );
            return;
        }
        std::fs::write(f.workspace.join("source.txt"), "fixture line\n").unwrap();
        let host = fixture_bash_host(&f.workspace);
        install_bash_host(&mut f, host).await;
        set_fixture_read_only(&f).await;
        let (run, step) = admission_owner(&f).await;
        let scripts = if expected.is_ok_and(|code| code != 0) {
            json!([
                {"executor":"bash-fixture","args":[flag,command]},
                {"executor":"bash-fixture","args":["-c","printf should-not-run"]}
            ])
        } else {
            json!([{"executor":"bash-fixture","args":[flag,command]}])
        };
        let slot = CallSlot {
            index: 0,
            provider_tool_id: "bash-fixture".into(),
            call_id: Uuid::new_v4(),
            primary_result_event_id: Uuid::new_v4(),
            name: "command.execute".into(),
            provider_tool_name: "command_execute".into(),
            raw_arguments: json!({
                "description":"Check a synthetic Bash exit",
                "scripts":scripts,
                "timeout_ms":if expected == Err("timeout") { 800 } else { 5000 }
            })
            .to_string(),
        };
        record_artifact_call(&f, run, &step, &slot).await;
        let call = f.runtime.call(f.session, run, &step, &slot);
        tokio::time::timeout(Duration::from_secs(6), async {
            if expected == Err(UNCONFIRMED) {
                BASH_VIEW_MISSING_TARGET.scope((), call).await
            } else {
                call.await
            }
        })
        .await
        .expect("Bash view should not wait for human approval")
        .unwrap();
        let history = events(&f).await;
        let outcome = result(&history, slot.call_id);
        let data = &outcome["result"];
        let scripts = data["scripts"]
            .as_array()
            .unwrap_or_else(|| panic!("{outcome}"));
        assert_eq!(scripts.len(), 1, "{outcome}");
        let script = &scripts[0];
        assert_eq!(
            script["execution_boundary"],
            "bubblewrap_read_only_workspace_view"
        );
        assert_eq!(script["reaped"], true, "{outcome}");
        assert_eq!(script["stdout"]["preview"], expected_stdout, "{outcome}");
        assert_eq!(script["stdout"]["bytes"], expected_stdout.len());
        let stderr = script["stderr"]["preview"].as_str().unwrap();
        if diagnostic.is_empty() {
            assert!(stderr.is_empty(), "{outcome}");
        } else {
            assert!(stderr.contains(diagnostic), "{outcome}");
        }
        assert_eq!(data["business_success"], expected == Ok(0));
        if matches!(expected, Ok(code) if code != 0) {
            assert_eq!(
                data["network"],
                json!({"execution":"local","isolated":true})
            );
        } else {
            assert!(data.get("network").is_none());
        }
        assert_eq!(data["output_complete"], expected.is_ok());
        if let Ok(code) = expected {
            assert_eq!(outcome["status"], "completed", "{outcome}");
            assert_eq!(outcome["effect"], "confirmed", "{outcome}");
            assert_eq!(script["exit_code"], code, "{outcome}");
            assert!(script["code"].is_null(), "{outcome}");
            if code != 0 {
                assert_eq!(
                    data["not_started"],
                    json!([
                        {"ordinal":1,"status":"not_started","code":"previous_business_failure"}
                    ])
                );
            }
        } else {
            assert_eq!(outcome["status"], "unknown", "{outcome}");
            assert_eq!(outcome["effect"], "unknown", "{outcome}");
            assert_eq!(data["code"], expected.unwrap_err(), "{outcome}");
            if expected == Err(UNCONFIRMED) {
                assert!(
                    script["exit_code"].as_i64().is_some_and(|code| code != 0),
                    "{outcome}"
                );
            }
        }
        assert!(!f.runtime.lock().sessions[&f.session].controls.needs_review);
        assert_eq!(data["hint"].is_string(), expected.is_err());
        if expected == Err("timeout") {
            assert!(data["hint"].as_str().unwrap().contains("fresh /tmp"));
        }
        assert!(
            !history
                .iter()
                .any(|event| event.kind == "approval.requested")
        );
        assert!(f.mock.requests.lock().unwrap().is_empty());
    }
}
