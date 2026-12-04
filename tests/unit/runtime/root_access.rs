use super::history_access_tests::{record_artifact_call, result};
use super::*;
use crate::history_access::{HistoryAccess, SourcePermission};

fn slot(name: &str, args: Value) -> CallSlot {
    CallSlot {
        index: 0,
        provider_tool_id: Uuid::new_v4().to_string(),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: name.into(),
        provider_tool_name: wire_tool_name(name).into(),
        raw_arguments: args.to_string(),
    }
}

async fn effect_fixture(
    scope: crate::workspace_roots::RootScope,
) -> (
    Fixture,
    std::path::PathBuf,
    Arc<HistoryAccess>,
    crate::workspace_roots::RootGrant,
) {
    let settings = RuntimeSettings {
        context_budget_tokens: Some(500_000),
        max_steps: 30,
        ..Default::default()
    };
    let mut f = fixture(Vec::new(), settings.clone()).await;
    let mut tool_settings = ToolSettings::default();
    // "sh" stays the unconfined baseline; the other three exercise the
    // verified OS-sandbox candidates of an attached root's command tool.
    for (name, program) in [
        ("sh", "/bin/sh"),
        ("printf", "/usr/bin/printf"),
        ("pwd", "/usr/bin/pwd"),
        ("make", "/usr/bin/make"),
    ] {
        tool_settings.executors.insert(
            name.into(),
            crate::tools::ExecutorSpec {
                program: program.into(),
                env_allowlist: Vec::new(),
            },
        );
    }
    let tools = Arc::new(ToolHost::new(&f.workspace, tool_settings).unwrap());
    let runtime = RuntimeService::new(
        f.runtime.store.clone(),
        tools,
        f.runtime.provider.clone(),
        f.runtime.provider_config.clone(),
        settings,
        f.runtime.events.clone(),
    );
    runtime.recover().await.unwrap();
    f.runtime = runtime;
    let root = f.workspace.parent().unwrap().join("effect-root");
    std::fs::create_dir(&root).unwrap();
    let (sender, _) = broadcast::channel(256);
    let access = Arc::new(HistoryAccess::new(sender));
    access.install_roots(f.runtime.tools.clone());
    f.runtime.install_history_access(access.clone());
    let workspace = f
        .runtime
        .store
        .lock()
        .unwrap()
        .get_session(f.session)
        .unwrap()
        .workspace_id;
    let prepared = access
        .roots()
        .unwrap()
        .prepare_scoped(workspace, root.to_str().unwrap(), scope)
        .unwrap();
    let grant = access
        .grant_root(
            Uuid::new_v4(),
            workspace,
            f.session,
            prepared,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    (f, root, access, grant)
}

async fn approved_root_call(f: &Fixture, run: Uuid, step: &Step, call: &CallSlot) {
    record_artifact_call(f, run, step, call).await;
    let runtime = f.runtime.clone();
    let session = f.session;
    let step = step.clone();
    let call = call.clone();
    let running = tokio::spawn(async move { runtime.call(session, run, &step, &call).await });
    let approval = waiting(f, None).await;
    f.runtime
        .approve(
            f.session,
            approval,
            true,
            "explicit attached-root test approval".into(),
        )
        .await
        .unwrap();
    running.await.unwrap().unwrap();
}

#[tokio::test]
async fn root_effects_write_gate_cas_and_frozen_replay() {
    let (f, root, _, grant) = effect_fixture(crate::workspace_roots::RootScope::ReadWrite).await;
    std::fs::write(f.workspace.join("AGENTS.md"), "Primary rule only\n").unwrap();
    std::fs::write(root.join("AGENTS.md"), "Attached root rule V1\n").unwrap();
    std::fs::create_dir(root.join("nested")).unwrap();
    std::fs::write(root.join("nested/AGENTS.md"), "Nested attached rule\n").unwrap();
    let (run, step) = admission_owner(&f).await;
    assert!(step.root_write);
    assert!(!step.root_execute);
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    assert!(prefix.system.contains("Attached root rule V1"));
    assert!(!prefix.system.contains("Nested attached rule"));
    assert!(!step.instructions.prompt_suffix().contains("Attached root"));
    let args = json!({"root_id":grant.source.root_id,"path":"nested/out.txt","content":"alpha","create_new":true});
    let denied = slot("root.file.write", args.clone());
    record_artifact_call(&f, run, &step, &denied).await;
    f.runtime
        .call(f.session, run, &step, &denied)
        .await
        .unwrap();
    let history = events(&f).await;
    assert_eq!(
        result(&history, denied.call_id)["result"]["code"],
        "root_instructions_required"
    );
    assert!(
        !history
            .iter()
            .any(|e| e.kind == "tool.intent" && e.payload["call_id"] == json!(denied.call_id))
    );
    assert!(!root.join("nested/out.txt").exists());
    let step = f.runtime.begin_step(f.session, run).await.unwrap();
    assert!(
        step.root_instructions
            .as_ref()
            .unwrap()
            .prompt_suffix()
            .contains("Nested attached rule")
    );
    let writing = slot("root.file.write", args);
    approved_root_call(&f, run, &step, &writing).await;
    let history = events(&f).await;
    assert_eq!(result(&history, writing.call_id)["status"], "completed");
    assert_eq!(
        std::fs::read_to_string(root.join("nested/out.txt")).unwrap(),
        "alpha"
    );
    assert!(!f.workspace.join("nested/out.txt").exists());
    let edit = slot(
        "root.file.edit",
        json!({"root_id":grant.source.root_id,"path":"nested/out.txt","expected_sha256":digest(b"alpha"),"edits":[{"old":"alpha","new":"beta"}]}),
    );
    approved_root_call(&f, run, &step, &edit).await;
    assert_eq!(
        result(&events(&f).await, edit.call_id)["status"],
        "completed"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("nested/out.txt")).unwrap(),
        "beta"
    );
    let conflict = slot(
        "root.file.edit",
        json!({"root_id":grant.source.root_id,"path":"nested/out.txt","expected_sha256":digest(b"alpha"),"edits":[{"old":"alpha","new":"lost"}]}),
    );
    approved_root_call(&f, run, &step, &conflict).await;
    assert_eq!(
        result(&events(&f).await, conflict.call_id)["effect"],
        "none"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("nested/out.txt")).unwrap(),
        "beta"
    );
    let snapshot = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    f.runtime
        .model(f.session, run, &step, &snapshot)
        .await
        .unwrap();
    let body = f.mock.requests.lock().unwrap()[0].to_string();
    assert!(body.contains("Attached root rule V1") && body.contains("Nested attached rule"));
    std::fs::write(root.join("AGENTS.md"), "Changed root rule\n").unwrap();
    let changed = slot(
        "root.file.write",
        json!({"root_id":grant.source.root_id,"path":"changed.txt","content":"no","create_new":true}),
    );
    record_artifact_call(&f, run, &step, &changed).await;
    f.runtime
        .call(f.session, run, &step, &changed)
        .await
        .unwrap();
    assert_eq!(
        result(&events(&f).await, changed.call_id)["result"]["code"],
        "root_instructions_required"
    );
    assert!(!root.join("changed.txt").exists());
    let history = events(&f).await;
    let audit = history
        .iter()
        .find(|e| e.kind == "audit.note" && e.payload["method"] == "root.file.write")
        .unwrap();
    let result_event = history
        .iter()
        .find(|e| e.kind == "tool.result" && e.payload["call_id"] == audit.payload["call_id"])
        .unwrap();
    assert!(audit.seq.parse::<u64>().unwrap() < result_event.seq.parse::<u64>().unwrap());
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let bundle = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
    let snapshot = history
        .iter()
        .find(|e| {
            e.kind == "request.snapshot" && e.payload.get("root_instructions_asset").is_some()
        })
        .unwrap();
    let store = f.runtime.store.lock().unwrap();
    let read = |asset: &crate::storage::AssetRef| store.read_asset(asset);
    let system_asset: crate::storage::AssetRef =
        serde_json::from_value(snapshot.payload["system_asset"].clone()).unwrap();
    let system = String::from_utf8(read(&system_asset).unwrap()).unwrap();
    crate::projection::validate_root_instructions(&read, snapshot, &system, &history).unwrap();
    let without_audit: Vec<_> = history
        .iter()
        .filter(|e| e.payload["method"] != "root.instructions")
        .cloned()
        .collect();
    assert!(
        crate::projection::validate_root_instructions(&read, snapshot, &system, &without_audit)
            .is_err()
    );
    for key in [
        "root_instructions_version",
        "root_instructions_asset",
        "root_instructions_sha256",
        "root_instructions_offset",
    ] {
        let mut bad = snapshot.clone();
        bad.payload.as_object_mut().unwrap().remove(key);
        assert!(
            crate::projection::validate_root_instructions(&read, &bad, &system, &history).is_err()
        );
    }
}

#[tokio::test]
async fn root_effects_revocation_during_approval_cannot_be_replaced_by_read_permission() {
    let (f, root, access, grant) =
        effect_fixture(crate::workspace_roots::RootScope::ReadWrite).await;
    let prepared = access
        .roots()
        .unwrap()
        .prepare(grant.workspace_id, root.to_str().unwrap())
        .unwrap();
    access
        .grant_root(
            grant.created_by,
            grant.workspace_id,
            f.session,
            prepared,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let (run, step) = admission_owner(&f).await;
    let call = slot(
        "root.file.write",
        json!({"root_id":grant.source.root_id,"path":"blocked","content":"no","create_new":true}),
    );
    record_artifact_call(&f, run, &step, &call).await;
    let runtime = f.runtime.clone();
    let session = f.session;
    let task_step = step.clone();
    let task_call = call.clone();
    let running =
        tokio::spawn(async move { runtime.call(session, run, &task_step, &task_call).await });
    let approval = waiting(&f, None).await;
    access
        .revoke_root(grant.created_by, grant.grant_id)
        .unwrap();
    access
        .check_consumer(grant.workspace_id, f.session)
        .unwrap();
    f.runtime
        .approve(
            f.session,
            approval,
            true,
            "read alone cannot authorize a write".into(),
        )
        .await
        .unwrap();
    running.await.unwrap().unwrap();
    let outcome = result(&events(&f).await, call.call_id);
    assert_eq!(outcome["effect"], "none");
    assert!(outcome.to_string().contains("workspace_root_scope_revoked"));
    assert!(!root.join("blocked").exists());
    let next = f.runtime.begin_step(f.session, run).await.unwrap();
    assert!(!next.root_write);
    assert!(next.root_read);
    assert!(next.root_instructions.is_none());
}

#[tokio::test]
async fn root_effects_execute_permission_is_independent_and_preserves_primary_rules() {
    let (f, root, _, grant) = effect_fixture(crate::workspace_roots::RootScope::ReadExecute).await;
    std::fs::write(f.workspace.join("AGENTS.md"), "primary-v1").unwrap();
    let (run, step) = admission_owner(&f).await;
    assert!(step.root_execute);
    assert!(!step.root_write);
    let writing = slot(
        "root.file.write",
        json!({"root_id":grant.source.root_id,"path":"not-granted","content":"no","create_new":true}),
    );
    record_artifact_call(&f, run, &step, &writing).await;
    f.runtime
        .call(f.session, run, &step, &writing)
        .await
        .unwrap();
    assert_eq!(
        result(&events(&f).await, writing.call_id)["status"],
        "denied"
    );
    let command = slot(
        "root.command.execute",
        json!({"root_id":grant.source.root_id,"scripts":[{"executor":"sh","args":["-c","pwd; printf root-command > command.txt"],"cwd":"."}]}),
    );
    approved_root_call(&f, run, &step, &command).await;
    let outcome = result(&events(&f).await, command.call_id);
    assert_eq!(outcome["status"], "completed", "{outcome}");
    assert!(outcome.to_string().contains(root.to_str().unwrap()));
    assert_eq!(
        std::fs::read_to_string(root.join("command.txt")).unwrap(),
        "root-command"
    );
    assert!(!f.workspace.join("command.txt").exists());
    std::fs::write(f.workspace.join("AGENTS.md"), "primary-v2").unwrap();
    let denied = slot(
        "root.command.execute",
        json!({"root_id":grant.source.root_id,"scripts":[{"executor":"sh","args":["-c","touch should-not-exist"]}]}),
    );
    record_artifact_call(&f, run, &step, &denied).await;
    f.runtime
        .call(f.session, run, &step, &denied)
        .await
        .unwrap();
    assert_eq!(
        result(&events(&f).await, denied.call_id)["result"]["code"],
        "project_instructions_required"
    );
    assert!(!root.join("should-not-exist").exists());
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let bundle = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
}

#[tokio::test]
async fn root_effect_attached_root_mounts_follow_the_verified_candidate() {
    let (f, root, _, grant) = effect_fixture(crate::workspace_roots::RootScope::ReadExecute).await;
    if f.runtime.tools.context_info()["local_command_os_sandbox_available"] != true {
        // No verified OS sandbox on this platform: the mount rule itself is
        // frozen by the sandbox profile tests, so this batch cannot be run.
        eprintln!("skipped: no verified local OS sandbox on this platform");
        return;
    }
    std::fs::write(root.join("Makefile"), "all:\n\tprintf made > built\n").unwrap();
    let (run, step) = admission_owner(&f).await;
    assert!(step.root_execute);
    let call = slot(
        "root.command.execute",
        json!({"root_id":grant.source.root_id,"scripts":[
            {"executor":"pwd","args":[],"cwd":"."},
            {"executor":"make","args":["all"],"cwd":"."}
        ]}),
    );
    approved_root_call(&f, run, &step, &call).await;
    let outcome = result(&events(&f).await, call.call_id);
    assert_eq!(outcome["status"], "completed", "{outcome}");
    // The read-only candidate keeps the read-only project mount while the
    // write candidate keeps the writable one, so the approval summary reports
    // exactly one writable mount instead of two.
    assert!(outcome.to_string().contains("/workspace"), "{outcome}");
    assert_eq!(std::fs::read_to_string(root.join("built")).unwrap(), "made");
    let trail = serde_json::to_string(&events(&f).await).unwrap();
    assert!(
        trail.contains("2 OS-isolated (1 with writable project mount)"),
        "{trail}"
    );
    assert!(
        trail.contains("os_sandboxed_read_only_workspace_command"),
        "{trail}"
    );
    assert!(trail.contains("os_sandboxed_workspace_command"), "{trail}");
}

#[tokio::test]
async fn root_effects_rule_changes_during_approval_require_a_new_request() {
    let (f, root, _, grant) = effect_fixture(crate::workspace_roots::RootScope::ReadWrite).await;
    std::fs::write(root.join("AGENTS.md"), "rule-v1").unwrap();
    let (run, step) = admission_owner(&f).await;
    let call = slot(
        "root.file.write",
        json!({"root_id":grant.source.root_id,"path":"blocked","content":"no","create_new":true}),
    );
    record_artifact_call(&f, run, &step, &call).await;
    let runtime = f.runtime.clone();
    let session = f.session;
    let task_step = step.clone();
    let task_call = call.clone();
    let running =
        tokio::spawn(async move { runtime.call(session, run, &task_step, &task_call).await });
    let approval = waiting(&f, None).await;
    std::fs::write(root.join("AGENTS.md"), "rule-v2").unwrap();
    f.runtime
        .approve(
            f.session,
            approval,
            true,
            "rules changed while waiting".into(),
        )
        .await
        .unwrap();
    running.await.unwrap().unwrap();
    let history = events(&f).await;
    assert_eq!(
        result(&history, call.call_id)["result"]["code"],
        "root_instructions_required"
    );
    assert!(
        !history
            .iter()
            .any(|e| e.kind == "tool.started" && e.payload["call_id"] == json!(call.call_id))
    );
    assert!(!root.join("blocked").exists());
    let next = f.runtime.begin_step(f.session, run).await.unwrap();
    assert!(
        next.root_instructions
            .as_ref()
            .unwrap()
            .prompt_suffix()
            .contains("rule-v2")
    );
}

#[tokio::test]
async fn root_effects_escaped_output_keeps_exit_failure_and_complete_artifacts() {
    let (f, _, _, grant) = effect_fixture(crate::workspace_roots::RootScope::ReadExecute).await;
    let (run, step) = admission_owner(&f).await;
    let command = slot(
        "root.command.execute",
        json!({"root_id":grant.source.root_id,"scripts":[{"executor":"sh","args":["-c",r"i=0; while [ $i -lt 8192 ]; do printf '\001'; printf '\002' >&2; i=$((i+1)); done; exit 7"]}]}),
    );
    approved_root_call(&f, run, &step, &command).await;
    let history = events(&f).await;
    let outcome = result(&history, command.call_id);
    assert_eq!(outcome["status"], "completed");
    assert_eq!(outcome["effect"], "confirmed");
    assert_eq!(outcome["result"]["business_success"], false);
    assert_eq!(outcome["result"]["scripts"][0]["exit_code"], 7);
    assert_eq!(outcome["result"]["scripts"][0]["reaped"], true);
    assert_eq!(outcome["result"]["result_preview_omitted"], true);
    assert!(encode(&outcome["result"]).unwrap().len() <= 65536);
    let assets = outcome["artifacts"].as_array().unwrap();
    assert_eq!(assets.len(), 2);
    for (index, asset) in assets.iter().enumerate() {
        let reference: crate::storage::AssetRef =
            serde_json::from_value(asset["asset"].clone()).unwrap();
        assert_eq!(
            f.runtime
                .store
                .lock()
                .unwrap()
                .read_asset(&reference)
                .unwrap(),
            vec![(index + 1) as u8; 8192]
        );
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let bundle = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
}

#[tokio::test]
async fn workspace_roots_runtime_reads_are_frozen_audited_replayable_and_revocable() {
    let f = fixture(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(200_000),
            ..Default::default()
        },
    )
    .await;
    let root = f.workspace.parent().unwrap().join("attached");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(
        root.join("evidence.txt"),
        "root-secret evidence\n".repeat(2000),
    )
    .unwrap();
    std::fs::write(f.workspace.join("evidence.txt"), "primary-file").unwrap();
    let (sender, _) = broadcast::channel(256);
    let access = Arc::new(HistoryAccess::new(sender));
    access.install_roots(f.runtime.tools.clone());
    f.runtime.install_history_access(access.clone());
    let workspace = f
        .runtime
        .store
        .lock()
        .unwrap()
        .get_session(f.session)
        .unwrap()
        .workspace_id;
    let (run, old) = admission_owner(&f).await;
    let prepared = access
        .roots()
        .unwrap()
        .prepare(workspace, root.to_str().unwrap())
        .unwrap();
    let grant = access
        .grant_root(
            Uuid::new_v4(),
            workspace,
            f.session,
            prepared,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    assert!(!old.root_read);
    let denied = slot("root.sources", json!({}));
    record_artifact_call(&f, run, &old, &denied).await;
    f.runtime.call(f.session, run, &old, &denied).await.unwrap();
    assert_eq!(
        result(&events(&f).await, denied.call_id)["status"],
        "denied"
    );
    let step = f.runtime.begin_step(f.session, run).await.unwrap();
    assert!(step.root_read);
    assert!(!step.history_read);
    assert!(!step.artifact_read);
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    let names: Vec<_> = prefix
        .tools
        .iter()
        .filter_map(|v| v["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"root_file_read"));
    assert!(!names.contains(&"root_file_write"));
    assert!(names.contains(&"history_search")); // The default owned-text view is independent of the root grant.
    assert!(!names.contains(&"history_artifact_get"));
    for (name, args, needle) in [
        ("root.sources", json!({}), root.to_str().unwrap()),
        (
            "help",
            json!({"names":["root_file_read"]}),
            "root_file_read",
        ),
        (
            "root.file.list",
            json!({"root_id":grant.source.root_id}),
            "evidence.txt",
        ),
        (
            "root.file.glob",
            json!({"root_id":grant.source.root_id,"pattern":"*.txt"}),
            "evidence.txt",
        ),
        (
            "root.file.search",
            json!({"root_id":grant.source.root_id,"query":"root-secret"}),
            "root-secret",
        ),
        (
            "root.file.read",
            json!({"root_id":grant.source.root_id,"path":"evidence.txt"}),
            "root-secret",
        ),
        ("file.read", json!({"path":"evidence.txt"}), "primary-file"),
    ] {
        let call = slot(name, args);
        record_artifact_call(&f, run, &step, &call).await;
        f.runtime.call(f.session, run, &step, &call).await.unwrap();
        let outcome = result(&events(&f).await, call.call_id);
        assert_eq!(outcome["status"], "completed", "{name}: {outcome}");
        assert!(outcome.to_string().contains(needle), "{name}: {outcome}");
    }
    let history = events(&f).await;
    let audit = history
        .iter()
        .find(|e| e.kind == "audit.note" && e.payload["method"] == "root.file.read")
        .unwrap();
    assert_eq!(audit.payload["version"], 3);
    assert_eq!(audit.payload["source_session_ids"], json!([]));
    let result_event = history
        .iter()
        .find(|e| e.kind == "tool.result" && e.payload["call_id"] == audit.payload["call_id"])
        .unwrap();
    assert!(audit.seq.parse::<u64>().unwrap() < result_event.seq.parse::<u64>().unwrap());
    let dependencies = f
        .runtime
        .store
        .lock()
        .unwrap()
        .history_dependencies(f.session)
        .unwrap();
    assert_eq!(
        dependencies,
        [SourcePermission::Root(grant.source.clone())].into()
    );
    assert!(!f.runtime.member_history_allowed(f.session));
    let snapshot = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    f.runtime
        .model(f.session, run, &step, &snapshot)
        .await
        .unwrap();
    assert!(
        f.mock.requests.lock().unwrap()[0]
            .to_string()
            .contains("root-secret")
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let bundle = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
    access
        .revoke_root(grant.created_by, grant.grant_id)
        .unwrap();
    assert!(
        f.runtime
            .model(f.session, run, &step, &snapshot)
            .await
            .is_err()
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert!(
        f.runtime
            .call(f.session, run, &step, &slot("file.list", json!({})))
            .await
            .is_err()
    );
    let (sender, _) = broadcast::channel(16);
    let restarted = HistoryAccess::new(sender);
    restarted.install_roots(f.runtime.tools.clone());
    restarted
        .load_dependencies(workspace, f.session, dependencies)
        .unwrap();
    assert!(restarted.check_consumer(workspace, f.session).is_err());
    let prepared = restarted
        .roots()
        .unwrap()
        .prepare(workspace, root.to_str().unwrap())
        .unwrap();
    let regrant = restarted
        .grant_root(
            Uuid::new_v4(),
            workspace,
            f.session,
            prepared,
            restarted.prepare_generation().unwrap(),
        )
        .unwrap();
    assert_eq!(regrant.source, grant.source);
    restarted.check_consumer(workspace, f.session).unwrap();
}

#[tokio::test]
async fn root_read_regrant_rejects_stale_host_before_prepare_and_execute_metadata() {
    use crate::runtime::root_tools::read_check_test_gate::{self, Boundary};
    use crate::workspace_roots::RootScope;

    for boundary in [Boundary::Prepare, Boundary::Execute] {
        let (f, root, access, grant) = effect_fixture(RootScope::Read).await;
        let (run, step) = admission_owner(&f).await;
        assert!(step.root_read);
        let (source, old_host) = access
            .roots()
            .unwrap()
            .tool_host(grant.workspace_id, f.session, grant.source.root_id)
            .unwrap();
        let leaf = root.join("candidate.txt");
        if boundary == Boundary::Execute {
            // Preparation must succeed first. Removing the entry later gives
            // a distinct error if the stale worker reaches filesystem lookup.
            std::fs::write(&leaf, "old read").unwrap();
        }
        let call = slot(
            "root.file.read",
            json!({"root_id":source.root_id,"path":"candidate.txt"}),
        );
        record_artifact_call(&f, run, &step, &call).await;
        let (reached, release) = read_check_test_gate::install(call.call_id, boundary);
        let runtime = f.runtime.clone();
        let worker_step = step.clone();
        let worker_call = call.clone();
        let session = f.session;
        let worker =
            tokio::spawn(
                async move { runtime.call(session, run, &worker_step, &worker_call).await },
            );
        tokio::time::timeout(Duration::from_secs(5), reached)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !access.has_dependencies(f.session),
            "preflight must not consume a grant"
        );
        access
            .revoke_root(grant.created_by, grant.grant_id)
            .unwrap();
        let prepared = access
            .roots()
            .unwrap()
            .prepare_scoped(grant.workspace_id, root.to_str().unwrap(), RootScope::Read)
            .unwrap();
        let renewed = access
            .grant_root(
                grant.created_by,
                grant.workspace_id,
                f.session,
                prepared,
                access.prepare_generation().unwrap(),
            )
            .unwrap();
        let (_, current_host) = access
            .roots()
            .unwrap()
            .tool_host(grant.workspace_id, f.session, renewed.source.root_id)
            .unwrap();
        assert_eq!(source, renewed.source);
        assert_ne!(grant.grant_id, renewed.grant_id);
        assert!(!Arc::ptr_eq(&old_host, &current_host));
        if boundary == Boundary::Execute {
            std::fs::remove_file(&leaf).unwrap();
        }
        release.send(()).unwrap();
        worker.await.unwrap().unwrap();

        let history = events(&f).await;
        let outcome = result(&history, call.call_id);
        assert_eq!(
            outcome["result"]["code"], "workspace_root_not_granted",
            "{outcome}"
        );
        assert_eq!(outcome["effect"], "none");
        assert!(
            !history
                .iter()
                .any(|e| e.kind == "audit.note" && e.payload["call_id"] == json!(call.call_id))
        );
        assert!(!access.has_dependencies(f.session));

        std::fs::write(&leaf, "current read").unwrap();
        let current = slot(
            "root.file.read",
            json!({"root_id":renewed.source.root_id,"path":"candidate.txt"}),
        );
        record_artifact_call(&f, run, &step, &current).await;
        f.runtime
            .call(f.session, run, &step, &current)
            .await
            .unwrap();
        let history = events(&f).await;
        assert_eq!(
            result(&history, current.call_id)["result"]["preview"],
            "current read"
        );
        assert!(history.iter().any(|e| e.kind == "audit.note"
            && e.payload["call_id"] == json!(current.call_id)
            && e.payload["grant_ids"] == json!([renewed.grant_id])));
        assert!(access.has_dependencies(f.session));
    }
}

#[tokio::test]
async fn root_document_step_and_help_require_frozen_and_current_permission() {
    let (f, root, access, plain) = effect_fixture(crate::workspace_roots::RootScope::Read).await;
    let (run, old) = admission_owner(&f).await;
    assert!(old.root_read);
    assert!(!old.root_document_read);
    let old_tools = f.runtime.main_prefix(f.session, &old).await.unwrap().tools;
    let prepared = access
        .roots()
        .unwrap()
        .prepare_scoped_with_document_read(
            plain.workspace_id,
            root.to_str().unwrap(),
            crate::workspace_roots::RootScope::Read,
            true,
        )
        .unwrap();
    let doc = access
        .grant_root(
            plain.created_by,
            plain.workspace_id,
            f.session,
            prepared,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    assert_eq!(
        f.runtime.main_prefix(f.session, &old).await.unwrap().tools,
        old_tools
    );
    let denied = slot(
        "root.document.inspect",
        json!({"root_id":doc.source.root_id,"path":"sample.pdf","format":"pdf"}),
    );
    record_artifact_call(&f, run, &old, &denied).await;
    f.runtime.call(f.session, run, &old, &denied).await.unwrap();
    assert_eq!(
        result(&events(&f).await, denied.call_id)["status"],
        "denied"
    );
    assert!(!access.has_dependencies(f.session));

    let current = f.runtime.begin_step(f.session, run).await.unwrap();
    assert!(current.root_document_read);
    let prefix = f.runtime.main_prefix(f.session, &current).await.unwrap();
    let function = prefix
        .tools
        .iter()
        .map(|tool| &tool["function"])
        .find(|function| function["name"] == "root_document_inspect")
        .unwrap();
    assert_eq!(
        function["parameters"]["required"],
        json!(["path", "format", "root_id"])
    );
    assert!(
        function["parameters"]["properties"]
            .get("description")
            .is_none()
    );
    assert_eq!(function["parameters"]["additionalProperties"], false);
    assert!(
        function["parameters"]["properties"]
            .get("document_id")
            .is_none()
    );
    assert_eq!(
        core_tool_name("root_document_inspect"),
        "root.document.inspect"
    );
    let help = slot("help", json!({"names":["root_document_inspect"]}));
    record_artifact_call(&f, run, &current, &help).await;
    f.runtime
        .call(f.session, run, &current, &help)
        .await
        .unwrap();
    assert!(
        result(&events(&f).await, help.call_id)
            .to_string()
            .contains("root_document_inspect")
    );
    for invalid in [
        Uuid::nil().to_string(),
        "AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA".to_owned(),
        "urn:uuid:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa".to_owned(),
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
    ] {
        let invalid_call = slot(
            "root.document.inspect",
            json!({"root_id":invalid,"path":"sample.pdf","format":"pdf"}),
        );
        record_artifact_call(&f, run, &current, &invalid_call).await;
        f.runtime
            .call(f.session, run, &current, &invalid_call)
            .await
            .unwrap();
        assert_eq!(
            result(&events(&f).await, invalid_call.call_id)["result"]["code"],
            "invalid_root_arguments"
        );
    }
    let sources = slot("root.sources", json!({}));
    record_artifact_call(&f, run, &current, &sources).await;
    f.runtime
        .call(f.session, run, &current, &sources)
        .await
        .unwrap();
    assert_eq!(
        result(&events(&f).await, sources.call_id)["result"]["roots"][0]["document_read"],
        true
    );
    assert!(
        crate::runtime::history_tools::Visibility::current(&f.runtime, f.session, &current)
            .root_allows("root.document.inspect")
    );
    access.revoke_root(doc.created_by, doc.grant_id).unwrap();
    access
        .check_consumer(plain.workspace_id, f.session)
        .unwrap();
    assert!(
        !crate::runtime::history_tools::Visibility::current(&f.runtime, f.session, &current)
            .root_allows("root.document.inspect")
    );
    assert!(
        crate::runtime::history_tools::Visibility::current(&f.runtime, f.session, &current)
            .root_allows("root.file.read")
    );
}

#[tokio::test]
async fn root_document_audit_rejection_poison_blocks_result_and_later_work() {
    let (f, _, _, _) = effect_fixture(crate::workspace_roots::RootScope::Read).await;
    let (run, _) = admission_owner(&f).await;
    let cancel = f.runtime.token(f.session, run).unwrap();
    let error = crate::runtime::root_tools::append_required_document_audit(
        &f.runtime,
        f.session,
        Ok(Value::Null),
        RootDocumentPublication {
            not_after: Instant::now() + Duration::from_secs(5),
            cancel: cancel.clone(),
            _workspace: Arc::new(f.runtime.workspace_gate.execute().unwrap()),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, -32602);
    assert!(f.runtime.is_poisoned());
    assert!(cancel.is_cancelled());
    // Runtime reads deliberately fail closed after poison. Inspect the existing
    // journal bytes here to verify that the rejected audit wrote no event.
    let journal = std::fs::read_to_string(
        f._temp
            .path()
            .join("data/sessions")
            .join(f.session.to_string())
            .join("events.jsonl"),
    )
    .unwrap();
    assert!(!journal.lines().any(|line| {
        let event: Value = serde_json::from_str(line).unwrap();
        matches!(event["type"].as_str(), Some("audit.note" | "tool.result"))
    }));
    assert!(f.runtime.history(f.session).await.is_err());
}

#[tokio::test]
async fn root_document_publication_rechecks_deadline_after_store_wait() {
    let (f, _, _, _) = effect_fixture(crate::workspace_roots::RootScope::Read).await;
    let (run, _) = admission_owner(&f).await;
    let (locked, wait_locked) = tokio::sync::oneshot::channel();
    let (release, wait_release) = std::sync::mpsc::channel();
    let store = f.runtime.store.clone();
    let blocker = tokio::task::spawn_blocking(move || {
        let _store = store.lock().unwrap();
        locked.send(()).unwrap();
        wait_release.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    wait_locked.await.unwrap();
    let deadline = Instant::now() + Duration::from_millis(50);
    let publication = RootDocumentPublication {
        not_after: deadline,
        cancel: f.runtime.token(f.session, run).unwrap(),
        _workspace: Arc::new(f.runtime.workspace_gate.execute().unwrap()),
    };
    let call = slot("root.document.inspect", json!({}));
    let result_id = call.primary_result_event_id;
    let runtime = f.runtime.clone();
    let session = f.session;
    let waiter = tokio::spawn(async move {
        runtime
            .settle_root_document(
                session,
                &call,
                ToolOutcome {
                    status: "completed".into(),
                    effect: "read".into(),
                    result: json!({"contents":"must not become durable"}),
                    artifacts: vec![],
                },
                publication,
            )
            .await
    });
    tokio::time::sleep_until(deadline.into()).await;
    release.send(()).unwrap();
    blocker.await.unwrap();
    let error = waiter.await.unwrap().unwrap_err();
    assert_eq!(error.message, "root document publication deadline");
    assert!(
        !events(&f)
            .await
            .iter()
            .any(|event| event.event_id == result_id)
    );
}

#[tokio::test]
async fn root_document_dropped_publication_keeps_lease_and_cancels_queued_append() {
    let (f, _, _, _) = effect_fixture(crate::workspace_roots::RootScope::Read).await;
    let (run, _) = admission_owner(&f).await;
    // Observe the worker's lease independently of the session owner's lease.
    let gate = crate::workspace_gate::WorkspaceGate::new(false);
    let cancel = f.runtime.token(f.session, run).unwrap().child_token();
    let cancel_on_drop = cancel.clone().drop_guard();
    let publication = RootDocumentPublication {
        not_after: Instant::now() + Duration::from_secs(5),
        cancel: cancel.clone(),
        _workspace: Arc::new(gate.execute().unwrap()),
    };
    let (locked, wait_locked) = tokio::sync::oneshot::channel();
    let (release, wait_release) = std::sync::mpsc::channel();
    let store = f.runtime.store.clone();
    let blocker = tokio::task::spawn_blocking(move || {
        let _store = store.lock().unwrap();
        locked.send(()).unwrap();
        wait_release.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    wait_locked.await.unwrap();
    let id = Uuid::new_v4();
    let runtime = f.runtime.clone();
    let session = f.session;
    let (queued, wait_queued) = tokio::sync::oneshot::channel();
    let waiter = tokio::spawn(async move {
        let _cancel_on_drop = cancel_on_drop;
        queued.send(()).unwrap();
        runtime
            .append_id_before(
                session,
                id,
                "audit.note",
                json!({"action":"must_not_append"}),
                Some(publication),
            )
            .await
    });
    // On the current-thread runtime the waiter reaches the actual blocking
    // Store worker before yielding back to this receiver.
    wait_queued.await.unwrap();
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    assert!(cancel.is_cancelled());
    assert_eq!(gate.begin_change().err().unwrap().code, crate::wire::BUSY);
    release.send(()).unwrap();
    blocker.await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while gate.begin_change().is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!events(&f).await.iter().any(|event| event.event_id == id));
}

#[tokio::test]
#[ignore = "requires PA_DOCUMENT_TEST_PYTHON and PA_DOCUMENT_TEST_FIXTURES"]
async fn root_document_runtime_loopback_reads_pdf_and_docx_and_preserves_typed_revocation() {
    use crate::history_access::AUDIT_ACTION;
    use crate::workspace_roots::RootScope;

    let python = std::path::PathBuf::from(
        std::env::var_os("PA_DOCUMENT_TEST_PYTHON").expect("document Python"),
    );
    let fixtures = std::path::PathBuf::from(
        std::env::var_os("PA_DOCUMENT_TEST_FIXTURES").expect("document fixtures"),
    );
    let mut f = fixture(
        Vec::new(),
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
    )
    .await;
    f.runtime.shutdown();
    let tools = Arc::new(
        ToolHost::new(
            &f.workspace,
            ToolSettings {
                document_python: Some(python),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let (events_tx, _) = broadcast::channel(256);
    f.runtime = RuntimeService::new(
        f.runtime.store.clone(),
        tools,
        f.runtime.provider.clone(),
        f.runtime.provider_config.clone(),
        f.runtime.live_settings(),
        events_tx,
    );
    f.runtime.recover().await.unwrap();

    let root = f._temp.path().join("attached-documents");
    std::fs::create_dir(&root).unwrap();
    let formats = [
        ("pdf", "application/pdf", "First PDF page"),
        (
            "docx",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "First paragraph",
        ),
    ];
    let originals: Vec<_> = formats
        .iter()
        .map(|(format, _, _)| {
            let name = format!("sample.{format}");
            let bytes = std::fs::read(fixtures.join(&name)).unwrap();
            let sha = crate::compaction::digest(&bytes);
            std::fs::write(root.join(&name), &bytes).unwrap();
            (name, bytes, sha)
        })
        .collect();

    let workspace = f
        .runtime
        .store
        .lock()
        .unwrap()
        .get_session(f.session)
        .unwrap()
        .workspace_id;
    let session = f.session;
    let creator = Uuid::new_v4();
    let grant = |access: &HistoryAccess, document_read| {
        let prepared = access
            .roots()
            .unwrap()
            .prepare_scoped_with_document_read(
                workspace,
                root.to_str().unwrap(),
                RootScope::Read,
                document_read,
            )
            .unwrap();
        access
            .grant_root(
                creator,
                workspace,
                session,
                prepared,
                access.prepare_generation().unwrap(),
            )
            .unwrap()
    };
    let (notifications, _) = tokio::sync::broadcast::channel(32);
    let access = Arc::new(HistoryAccess::new(notifications.clone()));
    access.install_roots(f.runtime.tools.clone());
    f.runtime.install_history_access(access.clone());
    let plain = grant(&access, false);
    let document = grant(&access, true);
    assert_ne!(plain.grant_id, document.grant_id);
    assert_eq!(plain.source, document.source);
    let root_id = document.source.root_id;
    let typed = SourcePermission::root_document(document.source.clone());
    let calls_for_formats: Vec<_> = formats
        .iter()
        .zip(&originals)
        .map(|((format, _, _), (name, _, sha))| {
            (
                *format,
                "root.document.inspect",
                json!({"root_id":root_id,"path":name,"format":format,
            "limit":1,"expected_sha256":sha}),
            )
        })
        .collect();
    f.mock.replies.lock().unwrap().extend([
        calls(&calls_for_formats),
        text("Both attached documents were inspected."),
    ]);
    submit(&f).await;
    done(&f).await;

    let observed = f.mock.requests.lock().unwrap().clone();
    assert_eq!(observed.len(), 2);
    let definition = observed[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| &tool["function"])
        .find(|function| function["name"] == "root_document_inspect")
        .unwrap();
    assert_eq!(
        definition["parameters"]["required"],
        json!(["path", "format", "root_id", "description"])
    );
    assert_eq!(definition["parameters"]["additionalProperties"], false);
    assert!(
        definition["parameters"]["properties"]
            .get("document_id")
            .is_none()
    );

    let history = events(&f).await;
    let audits: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "audit.note" && event.payload["action"] == AUDIT_ACTION)
        .collect();
    assert_eq!(audits.len(), 2);
    let stored_results: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "tool.result")
        .collect();
    assert_eq!(stored_results.len(), 2);
    let returned: Vec<_> = observed[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(returned.len(), 2);
    for ((((format, mime, snippet), (name, bytes, sha)), persisted), returned) in formats
        .iter()
        .zip(&originals)
        .zip(stored_results)
        .zip(returned)
    {
        let audit: Vec<_> = audits
            .iter()
            .filter(|note| note.payload["call_id"] == persisted.payload["call_id"])
            .collect();
        let [audit] = audit.as_slice() else {
            panic!("expected one source audit per call")
        };
        assert!(audit.seq.parse::<u64>().unwrap() < persisted.seq.parse::<u64>().unwrap());
        assert_eq!(audit.payload["method"], "root.document.inspect");
        assert_eq!(audit.payload["version"], 3);
        assert_eq!(audit.payload["source_session_ids"], json!([]));
        assert_eq!(audit.payload["source_permissions"], json!([typed]));
        assert_eq!(audit.payload["grant_ids"], json!([document.grant_id]));
        assert_eq!(persisted.payload["message"]["content"], returned["content"]);
        assert!(persisted.payload.get("message_asset").is_none());
        let outcome: Value = serde_json::from_str(returned["content"].as_str().unwrap()).unwrap();
        assert_eq!(outcome["status"], "completed", "{outcome}");
        assert_eq!(outcome["effect"], "read");
        assert_eq!(outcome["artifacts"], json!([]));
        let parsed = &outcome["result"];
        assert_eq!(parsed["format"], *format);
        assert_eq!(
            parsed["source"],
            json!({"root_id":root_id,"path":name,
            "sha256":sha,"bytes":bytes.len(),"media_type":mime})
        );
        assert!(
            parsed["units"][0]["text"]
                .as_str()
                .unwrap()
                .contains(*snippet)
        );
        let encoded = encode(parsed).unwrap();
        assert_eq!(audit.payload["result_bytes"], encoded.len() as u64);
        assert_eq!(
            audit.payload["result_sha256"],
            crate::compaction::digest(&encoded)
        );
        assert_eq!(std::fs::read(root.join(name)).unwrap(), *bytes);
        let asset = f
            ._temp
            .path()
            .join("data/assets")
            .join(workspace.to_string())
            .join(sha);
        assert!(
            !asset.exists(),
            "complete attached original must not be stored"
        );
        std::fs::remove_file(root.join(name)).unwrap();
    }
    assert_eq!(
        f.runtime
            .store
            .lock()
            .unwrap()
            .history_dependencies(session)
            .unwrap(),
        [typed.clone()].into()
    );
    assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);

    access.revoke_root(creator, document.grant_id).unwrap();
    assert!(access.roots_available(session));
    assert!(access.check_consumer(workspace, session).is_err());
    f.runtime
        .submit(
            session,
            Uuid::new_v4(),
            "Use the inspected history again.".into(),
        )
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    assert!(
        events(&f)
            .await
            .iter()
            .any(|event| event.payload["action"] == "model_not_sent"
                && event.payload["reason"] == "transport_admission_refused")
    );

    reopen_fixture(&mut f).await;
    let restarted = Arc::new(HistoryAccess::new(notifications));
    restarted.install_roots(f.runtime.tools.clone());
    f.runtime.install_history_access(restarted.clone());
    let current_plain = grant(&restarted, false);
    assert_eq!(current_plain.source, plain.source);
    assert_eq!(
        f.runtime
            .ensure_history_dependencies(session)
            .await
            .unwrap(),
        Some(workspace)
    );
    assert!(restarted.check_consumer(workspace, session).is_err());
    assert_eq!(
        f.runtime
            .store
            .lock()
            .unwrap()
            .history_dependencies(session)
            .unwrap(),
        [typed].into()
    );

    let (run, step) = admission_owner(&f).await;
    assert!(step.root_read);
    assert!(!step.root_document_read);
    let main = f
        .runtime
        .snapshot(session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    let summary = f.runtime.snapshot(session, run, &step, "context_summary", Vec::new(),
        Some(vec![json!({"role":"user","content":"Summarize First PDF page and First paragraph from the inspected history."})]))
        .await.unwrap();
    for (snapshot, summary_only) in [(&main, false), (&summary, true)] {
        let outcome = if summary_only {
            f.runtime
                .auxiliary_model(session, run, &step, snapshot)
                .await
        } else {
            f.runtime.model(session, run, &step, snapshot).await
        };
        let Err(error) = outcome else {
            panic!("revoked document context reached Provider admission")
        };
        assert_eq!(error.message, "model request authority revoked");
        assert!(
            events(&f)
                .await
                .iter()
                .any(|event| event.payload["action"] == "model_not_sent"
                    && event.payload["snapshot_event_id"] == json!(snapshot.0))
        );
    }
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);

    let current_document = grant(&restarted, true);
    assert_ne!(current_document.grant_id, document.grant_id);
    assert_eq!(current_document.source, document.source);
    restarted.check_consumer(workspace, session).unwrap();
    f.mock
        .replies
        .lock()
        .unwrap()
        .push_back(text("Retained parsed history."));
    let resumed = f.runtime.model(session, run, &step, &main).await.unwrap();
    assert_eq!(resumed.message["content"], "Retained parsed history.");
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].to_string().contains("First PDF page"));
    assert!(requests[2].to_string().contains("First paragraph"));
}
