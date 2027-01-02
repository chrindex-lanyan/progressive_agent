use super::*;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;
use tempfile::TempDir;

#[test]
fn command_guidance_distinguishes_unknown_effects_from_incomplete_previews() {
    let mut result = json!({"scripts":[{"stdout":{
        "preview_truncated":true,"complete":true,"artifact":{"sha256":"digest"}
    }}]});
    assert!(!annotate_command_result(
        "command.execute",
        "completed",
        "confirmed",
        &mut result
    ));
    assert!(result["hint"].as_str().unwrap().contains("artifact"));
    for (tool, code) in [
        ("file.edit", "timeout"),
        ("command.execute", "output_persistence_failed"),
        ("command.execute", "artifact_persistence_failed"),
    ] {
        let mut result = json!({"code":code});
        assert!(!annotate_command_result(
            tool,
            "failed",
            "unknown",
            &mut result
        ));
        assert!(result.get("hint").is_none());
    }
    let mut result = json!({"scripts":[{"reaped":true,"cancelled":true}]});
    assert!(annotate_command_result(
        "command.execute",
        "cancelled",
        "unknown",
        &mut result
    ));
    assert!(result["hint"].as_str().unwrap().contains("was reaped"));
}

fn settings() -> ToolSettings {
    let mut s = ToolSettings::default();
    s.executors.insert(
        "sh".into(),
        ExecutorSpec {
            program: "/bin/sh".into(),
            env_allowlist: vec![],
        },
    );
    s.executors.insert(
        "printf".into(),
        ExecutorSpec {
            program: "/usr/bin/printf".into(),
            env_allowlist: vec![],
        },
    );
    s.executors.insert(
        "env".into(),
        ExecutorSpec {
            program: "/usr/bin/env".into(),
            env_allowlist: vec![],
        },
    );
    s.timeout_ms = 5_000;
    s
}
fn fixture() -> (TempDir, ToolHost) {
    let d = tempfile::tempdir().unwrap();
    let host = ToolHost::new(d.path(), settings()).unwrap();
    (d, host)
}
fn allow() -> StartFn {
    Box::new(|| Ok(()))
}
fn counted(counter: &Arc<AtomicUsize>, reject: bool) -> StartFn {
    let counter = counter.clone();
    Box::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        if reject {
            Err(ToolError::new("admission_rejected", false))
        } else {
            Ok(())
        }
    })
}
async fn execute(host: &ToolHost, name: &str, arguments: Value) -> ToolOutcome {
    let p = host.prepare(Uuid::new_v4(), name, arguments).unwrap();
    host.execute(p, CancellationToken::new(), allow()).await
}
fn shell(code: &str) -> Value {
    json!({"scripts":[{"executor":"sh","args":["-c",code]}]})
}
async fn wait_for(path: &Path) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("fixture process did not reach its marker");
}
fn assert_assets(outcome: &ToolOutcome) {
    for asset in &outcome.artifacts {
        assert_eq!(asset.sha256, hash(&asset.bytes));
        assert!(!asset.media_type.is_empty());
    }
}
fn entries(path: &Path) -> usize {
    fs::read_dir(path).unwrap().count()
}

#[tokio::test]
async fn system_time_tool_requires_empty_args_and_reads_one_admitted_instant() {
    let (_dir, host) = fixture();
    let definitions = host.definitions();
    let definition = definitions
        .iter()
        .find(|tool| tool["function"]["name"] == SYSTEM_TIME_TOOL)
        .unwrap();
    assert_eq!(
        definition["function"]["parameters"],
        json!({"type":"object","additionalProperties":false,"properties":{}})
    );
    let prepare = |args| host.prepare(Uuid::new_v4(), SYSTEM_TIME_TOOL, args);
    for args in [json!(null), json!([]), json!({"timezone":"UTC"})] {
        assert_eq!(prepare(args).unwrap_err().code, "invalid_arguments");
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let plan = prepare(json!({})).unwrap();
    assert_eq!(plan.risk, Risk::Allow);
    assert!(plan.instruction_scopes.is_empty());
    let rejected = host
        .execute(plan, CancellationToken::new(), counted(&calls, true))
        .await;
    assert_eq!(
        rejected.result,
        json!({"code":"admission_rejected","format_error":false})
    );
    assert_eq!(rejected.effect, "none");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let outcome = host
        .execute(
            prepare(json!({})).unwrap(),
            CancellationToken::new(),
            counted(&calls, false),
        )
        .await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.effect, "none");
    assert!(outcome.artifacts.is_empty());
    let utc = outcome.result["utc"].as_str().unwrap();
    assert!(utc.ends_with('Z'));
    let utc = chrono::DateTime::parse_from_rfc3339(utc).unwrap();
    let local =
        chrono::DateTime::parse_from_rfc3339(outcome.result["local"].as_str().unwrap()).unwrap();
    assert_eq!(utc, local);
    let offset = local.offset().local_minus_utc();
    assert_eq!(outcome.result["utc_offset_seconds"], json!(offset));
    assert_eq!(
        offset,
        utc.with_timezone(&chrono::Local).offset().local_minus_utc()
    );
}

#[tokio::test]
async fn file_read_line_ranges_and_metadata_stay_on_read_only_path() {
    let (d, host) = fixture();
    let content = "first\r\n第二行\nlast";
    fs::write(d.path().join("sample.txt"), content).unwrap();
    let read = |arguments| host.prepare(Uuid::new_v4(), "file.read", arguments);
    let plan = read(json!({"path":"sample.txt","start_line":2,"end_line":2})).unwrap();
    assert_eq!(plan.risk, Risk::Allow);
    let selected = host.execute(plan, CancellationToken::new(), allow()).await;
    assert_eq!(selected.result["preview"], "第二行\n");
    assert_eq!(selected.result["offset"], 7);
    assert_eq!(selected.result["line_count"], 3);
    assert_eq!(selected.result["start_line"], 2);
    assert_eq!(selected.result["end_line"], 2);
    assert_eq!(selected.effect, "none");
    let meta = execute(
        &host,
        "file.read",
        json!({"path":"sample.txt","metadata_only":true}),
    )
    .await;
    assert_eq!(meta.result["line_count"], 3);
    assert_eq!(meta.result["size"], content.len());
    assert_eq!(meta.result["sha256"], selected.result["sha256"]);
    assert!(meta.result.get("preview").is_none() && meta.artifacts.is_empty());
    for input in [
        json!({"path":"sample.txt","start_line":0}),
        json!({"path":"sample.txt","start_line":2,"end_line":1}),
        json!({"path":"sample.txt","start_line":2,"offset":0}),
        json!({"path":"sample.txt","metadata_only":true,"end_line":1}),
        json!({"path":"../sample.txt","metadata_only":true}),
    ] {
        assert!(read(input).is_err());
    }
    let past_eof = execute(
        &host,
        "file.read",
        json!({"path":"sample.txt","start_line":4}),
    )
    .await;
    assert_eq!(past_eof.result["code"], "invalid_range");
}

#[tokio::test]
async fn file_read_preview_continues_at_utf8_boundary_inside_selection() {
    let d = tempfile::tempdir().unwrap();
    let host = ToolHost::new(
        d.path(),
        ToolSettings {
            preview_bytes: 4,
            ..settings()
        },
    )
    .unwrap();
    fs::write(d.path().join("sample.txt"), "before\nä界\nafter").unwrap();
    let first = execute(
        &host,
        "file.read",
        json!({"path":"sample.txt","start_line":2,"end_line":2}),
    )
    .await;
    assert_eq!(first.result["preview"], "ä");
    assert_eq!(first.result["next_offset"], 9);
    assert_eq!(first.result["end"], 13);
    assert_eq!(first.artifacts[0].bytes, "ä界\n".as_bytes());
    let rest = execute(
        &host,
        "file.read",
        json!({"path":"sample.txt","offset":first.result["next_offset"],"limit":4}),
    )
    .await;
    assert_eq!(rest.result["preview"], "界\n");
    assert_eq!(rest.result["sha256"], first.result["sha256"]);
    assert!(rest.result.get("next_offset").is_none());
    assert!(rest.artifacts.is_empty());

    // A preview budget smaller than the first scalar can't make progress.
    let tiny = ToolHost::new(
        d.path(),
        ToolSettings {
            preview_bytes: 1,
            ..settings()
        },
    )
    .unwrap();
    let stalled = execute(&tiny, "file.read", json!({"path":"sample.txt","offset":7})).await;
    assert_eq!(stalled.result["preview_truncated"], true);
    assert!(stalled.result.get("next_offset").is_none());
}

#[tokio::test]
async fn host_owned_paths_and_symlink_aliases_are_not_tool_resources() {
    let d = tempfile::tempdir().unwrap();
    fs::create_dir(d.path().join("internal-state")).unwrap();
    fs::write(d.path().join("internal-state/record"), "private state").unwrap();
    fs::write(d.path().join("agent.toml"), "config").unwrap();
    fs::write(d.path().join("public"), "ordinary").unwrap();
    let mut host = ToolHost::new(d.path(), ToolSettings::default()).unwrap();
    let pending = host
        .prepare(Uuid::new_v4(), "file.read", json!({"path":"agent.toml"}))
        .unwrap();
    host.protect(&d.path().join("internal-state")).unwrap();
    host.protect(&d.path().join("agent.toml")).unwrap();
    let started = Arc::new(AtomicUsize::new(0));
    let counter = started.clone();
    let denied = host
        .execute(
            pending,
            CancellationToken::new(),
            Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
        )
        .await;
    assert_eq!(denied.result["code"], "harness_path_protected");
    assert_eq!(started.load(Ordering::SeqCst), 0);
    std::os::unix::fs::symlink("internal-state", d.path().join("alias")).unwrap();
    for path in ["internal-state/record", "alias/record", "agent.toml"] {
        assert!(
            host.prepare(Uuid::new_v4(), "file.read", json!({"path":path}))
                .is_err()
        );
    }
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"alias/new","content":"no","create_new":true})
        )
        .is_err()
    );
    let allowed = execute(&host, "file.read", json!({"path":"public"})).await;
    assert_eq!(allowed.status, "completed");
}

#[tokio::test]
async fn native_tools_apply_current_credential_protection() {
    let (workspace, host) = fixture();
    let catalog = tempfile::tempdir().unwrap();
    let original = catalog.path().join("original");
    let reference = catalog.path().join("reference");
    fs::write(&original, "fixture").unwrap();
    symlink(&original, &reference).unwrap();
    host.protect_credentials([reference.as_path()]).unwrap();

    let report = workspace.path().join("report.pdf");
    fs::write(&report, "fixture line").unwrap();
    fs::write(workspace.path().join("ordinary.txt"), "fixture line").unwrap();
    let path = json!({"path":"report.pdf"});
    let pending = host
        .prepare(Uuid::new_v4(), "file.read", path.clone())
        .unwrap();

    let updated = catalog.path().join("updated");
    symlink(&report, &updated).unwrap();
    fs::rename(&updated, &reference).unwrap();

    let starts = Arc::new(AtomicUsize::new(0));
    let denied = host
        .execute(pending, CancellationToken::new(), counted(&starts, false))
        .await;
    assert_eq!(denied.result["code"], "harness_path_protected");
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert_eq!(host.content_read_count(), 0);
    let error = host.prepare(Uuid::new_v4(), "file.read", path).unwrap_err();
    assert_eq!(error.code, "harness_path_protected", "file.read");
    for (tool, args, field, key) in [
        ("file.list", json!({}), "entries", "name"),
        ("file.glob", json!({"pattern":"*"}), "entries", "path"),
        ("file.search", json!({"query":"fixture"}), "matches", "path"),
    ] {
        let out = execute(&host, tool, args).await;
        assert_eq!(out.status, "completed", "{tool}");
        let hits = out.result[field].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{tool}");
        assert_eq!(hits[0][key], "ordinary.txt", "{tool}");
    }
    assert_eq!(host.content_read_count(), 1);
}

#[tokio::test]
async fn directory_scan_checks_current_credential_protection_after_admission() {
    let (workspace, host) = fixture();
    let catalog = tempfile::tempdir().unwrap();
    let original = catalog.path().join("original");
    let reference = catalog.path().join("reference");
    fs::write(&original, "fixture").unwrap();
    symlink(&original, &reference).unwrap();
    host.protect_credentials([reference.as_path()]).unwrap();

    let reports = workspace.path().join("reports");
    fs::create_dir(&reports).unwrap();
    let pending = host
        .prepare(Uuid::new_v4(), "file.list", json!({"path":"reports"}))
        .unwrap();
    let updated = catalog.path().join("updated");
    symlink(&reports, &updated).unwrap();
    let denied = host
        .execute(
            pending,
            CancellationToken::new(),
            Box::new(move || {
                fs::rename(updated, reference).unwrap();
                Ok(())
            }),
        )
        .await;
    assert_eq!(denied.result["code"], "harness_path_protected");
    assert_eq!(host.list_read_count(), 0);
}

#[tokio::test]
async fn list_is_bounded_paginated_and_omits_hidden_sensitive_protected_and_links() {
    let d = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    for name in [
        "a",
        "b",
        "c",
        ".hidden",
        ".env",
        "credentials.json",
        "agent.toml",
    ] {
        fs::write(d.path().join(name), "not returned").unwrap();
    }
    fs::create_dir(d.path().join("state")).unwrap();
    fs::write(d.path().join("state/private"), "private").unwrap();
    symlink(outside.path(), d.path().join("escape")).unwrap();
    symlink("state", d.path().join("alias")).unwrap();
    let mut host = ToolHost::new(d.path(), settings()).unwrap();
    host.protect(&d.path().join("state")).unwrap();
    host.protect(&d.path().join("agent.toml")).unwrap();
    for path in ["..", "escape", "state", "alias", "a"] {
        assert!(
            host.prepare(Uuid::new_v4(), "file.list", json!({"path":path}))
                .is_err()
        );
    }
    let p = host
        .prepare(Uuid::new_v4(), "file.list", json!({"limit":2}))
        .unwrap();
    assert_eq!(p.risk, Risk::Allow);
    assert_eq!(host.list_read_count(), 0);
    let result = host.execute(p, CancellationToken::new(), allow()).await;
    assert_eq!(result.status, "completed");
    assert_eq!(
        result.result["entries"],
        json!([
            {"name":"a","type":"file","size":12}, {"name":"b","type":"file","size":12}])
    );
    assert_eq!(result.result["next_offset"], 2);
    let next = execute(&host, "file.list", json!({"offset":2,"limit":2})).await;
    assert_eq!(next.result["entries"].as_array().unwrap().len(), 1);
    assert_eq!(next.result["entries"][0]["name"], "c");
    assert_eq!(next.result["has_more"], false);
    assert!(!next.result.to_string().contains("private"));
    assert!(
        host.prepare(Uuid::new_v4(), "file.list", json!({"limit":257}))
            .is_ok()
    );
    for args in [
        json!({"limit":0}),
        json!({"offset":10001}),
        json!({"path":null}),
        json!({"recursive":true}),
    ] {
        assert!(host.prepare(Uuid::new_v4(), "file.list", args).is_err());
    }
}

#[tokio::test]
async fn list_cancel_reject_and_shared_revocation_have_zero_enumerations() {
    let (_d, host) = fixture();
    let count = Arc::new(AtomicUsize::new(0));
    let p = host
        .prepare(Uuid::new_v4(), "file.list", json!({}))
        .unwrap();
    let token = CancellationToken::new();
    token.cancel();
    let out = host.execute(p, token, counted(&count, false)).await;
    assert_eq!(out.status, "cancelled");
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(host.list_read_count(), 0);
    let p = host
        .prepare(Uuid::new_v4(), "file.list", json!({}))
        .unwrap();
    let out = host
        .execute(p, CancellationToken::new(), counted(&count, true))
        .await;
    assert_eq!(out.result["code"], "admission_rejected");
    assert_eq!(host.list_read_count(), 0);
    let p = host
        .prepare(Uuid::new_v4(), "file.list", json!({}))
        .unwrap();
    let out = host
        .execute_with_deadline_and_revocation(
            p,
            CancellationToken::new(),
            allow(),
            std::time::Instant::now() + Duration::from_secs(1),
            Arc::new(AtomicBool::new(true)),
        )
        .await;
    assert_eq!(out.result["code"], "admission_revoked");
    assert_eq!(host.list_read_count(), 0);
}

fn edits(path: &str, original: &str, edits: Value) -> Value {
    json!({"path":path,"expected_sha256":hash(original.as_bytes()),"edits":edits})
}

#[tokio::test]
async fn edit_validates_all_matches_before_single_conditional_publication() {
    let (d, host) = fixture();
    let original = "alpha\nbeta\nprivate untouched text";
    fs::write(d.path().join("doc"), original).unwrap();
    let before = entries(d.path());
    for (version, changes, code, edit_number) in [
        (
            "wrong",
            json!([{"old":"alpha","new":"A"}]),
            "conflict",
            None,
        ),
        (
            original,
            json!([{"old":"alpha","new":"A"},{"old":"missing","new":"B"}]),
            "edit_match_missing",
            Some(2),
        ),
        (
            original,
            json!([{"old":"a","new":"A"}]),
            "edit_match_not_unique",
            Some(1),
        ),
    ] {
        let out = execute(&host, "file.edit", edits("doc", version, changes)).await;
        assert_eq!(out.result["code"], code);
        assert_eq!(out.result["format_error"], false);
        assert_eq!(out.status, "failed");
        assert_eq!(out.effect, "none");
        assert!(out.artifacts.is_empty());
        if let Some(number) = edit_number {
            assert_eq!(out.result["edit_number"], number);
            assert_eq!(out.result["published"], false);
            let hint = out.result["hint"].as_str().unwrap();
            assert!(hint.contains("file_read") && hint.contains("file_edit"));
            assert_eq!(out.result.as_object().unwrap().len(), 5);
            assert!(!out.result.to_string().contains("alpha"));
            assert!(!out.result.to_string().contains("private untouched text"));
        } else {
            assert_eq!(out.result["hint"], crate::tools::FILE_CONFLICT_HINT);
        }
        assert_eq!(fs::read_to_string(d.path().join("doc")).unwrap(), original);
        assert_eq!(entries(d.path()), before);
    }
    let p = host.prepare(Uuid::new_v4(), "file.edit", edits("doc", original,
            json!([{"old":"alpha","new":"ALPHA"},{"old":"ALPHA","new":"A"},{"old":"beta","new":"B"}]))).unwrap();
    assert_eq!(p.risk, Risk::Ask);
    assert_eq!(fs::read_to_string(d.path().join("doc")).unwrap(), original);
    let count = Arc::new(AtomicUsize::new(0));
    let out = host
        .execute(p, CancellationToken::new(), counted(&count, false))
        .await;
    assert_eq!(out.status, "completed");
    assert_eq!(out.result["change_count"], 3);
    assert_eq!(out.result["sha256"], hash(b"A\nB\nprivate untouched text"));
    assert_eq!(out.result["changes"][2]["line"], 2);
    assert!(!out.result.to_string().contains("private untouched text"));
    assert!(out.artifacts.is_empty());
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(entries(d.path()), before);
    fs::write(d.path().join("overlap"), "aaa").unwrap();
    let out = execute(
        &host,
        "file.edit",
        edits("overlap", "aaa", json!([{"old":"aa","new":"x"}])),
    )
    .await;
    assert_eq!(out.result["code"], "edit_match_not_unique");
    assert_eq!(fs::read_to_string(d.path().join("overlap")).unwrap(), "aaa");
}

#[tokio::test]
async fn edit_rejection_cancellation_and_stale_concurrent_versions_preserve_original() {
    let (d, host) = fixture();
    fs::write(d.path().join("doc"), "original").unwrap();
    let args = edits(
        "doc",
        "original",
        json!([{"old":"original","new":"changed"}]),
    );
    let p = host
        .prepare(Uuid::new_v4(), "file.edit", args.clone())
        .unwrap();
    assert_eq!(host.content_read_count(), 0);
    let root = d.path().to_path_buf();
    let out = host
        .execute(
            p,
            CancellationToken::new(),
            Box::new(move || {
                assert_eq!(fs::read_to_string(root.join("doc")).unwrap(), "original");
                assert_eq!(entries(&root), 1);
                Err(err("admission_rejected"))
            }),
        )
        .await;
    assert_eq!(out.effect, "none");
    let p = host
        .prepare(Uuid::new_v4(), "file.edit", args.clone())
        .unwrap();
    let token = CancellationToken::new();
    token.cancel();
    let out = host
        .execute(
            p,
            token,
            Box::new(|| panic!("cancelled edit consumed Start")),
        )
        .await;
    assert_eq!(out.status, "cancelled");
    let p = host
        .prepare(Uuid::new_v4(), "file.edit", args.clone())
        .unwrap();
    let out = host
        .execute_with_deadline_and_revocation(
            p,
            CancellationToken::new(),
            Box::new(|| panic!("revoked edit consumed Start")),
            std::time::Instant::now() + Duration::from_secs(1),
            Arc::new(AtomicBool::new(true)),
        )
        .await;
    assert_eq!(out.result["code"], "admission_revoked");
    assert_eq!(
        fs::read_to_string(d.path().join("doc")).unwrap(),
        "original"
    );
    assert_eq!(host.content_read_count(), 0);
    let a = host
        .prepare(Uuid::new_v4(), "file.edit", args.clone())
        .unwrap();
    let b = host.prepare(Uuid::new_v4(), "file.edit", args).unwrap();
    let (a, b) = tokio::join!(
        host.execute(a, CancellationToken::new(), allow()),
        host.execute(b, CancellationToken::new(), allow())
    );
    assert_eq!(
        [&a, &b].iter().filter(|o| o.status == "completed").count(),
        1
    );
    assert_eq!(
        [&a, &b]
            .iter()
            .filter(|o| o.result["code"] == "conflict")
            .count(),
        1
    );
    assert_eq!(fs::read_to_string(d.path().join("doc")).unwrap(), "changed");
}

#[test]
fn edit_protection_and_strict_contract_are_preserved() {
    let d = tempfile::tempdir().unwrap();
    fs::write(d.path().join("doc"), "original").unwrap();
    fs::write(d.path().join("protected"), "original").unwrap();
    fs::write(d.path().join("readonly"), "original").unwrap();
    fs::set_permissions(d.path().join("readonly"), fs::Permissions::from_mode(0o400)).unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("doc"), "original").unwrap();
    symlink(outside.path(), d.path().join("escape")).unwrap();
    let mut host = ToolHost::new(d.path(), settings()).unwrap();
    host.protect(&d.path().join("protected")).unwrap();
    for path in ["../doc", "escape/doc", ".env", "protected", "readonly"] {
        assert!(
            host.prepare(
                Uuid::new_v4(),
                "file.edit",
                edits(path, "original", json!([{"old":"original","new":"x"}]))
            )
            .is_err()
        );
    }
    for changes in [
        json!([]),
        json!([{"old":"","new":"x"}]),
        json!([{"old":"original","new":"x","count":1}]),
        json!([{"old":"original"}]),
        json!(vec![json!({"old":"a","new":"b"}); MAX_EDITS + 1]),
    ] {
        assert!(
            host.prepare(
                Uuid::new_v4(),
                "file.edit",
                edits("doc", "original", changes)
            )
            .is_err()
        );
    }
    assert_eq!(
        fs::read_to_string(d.path().join("doc")).unwrap(),
        "original"
    );
}

#[test]
fn single_command_uses_batch_validation_and_approval_plan() {
    let (_dir, host) = fixture();
    let id = Uuid::new_v4();
    let single = json!({"executor":"printf","args":["ok"],"cwd":".","env":{}});
    let batch = json!({"scripts":[single],"timeout_ms":5000});
    let mut direct = single.clone();
    direct["timeout_ms"] = json!(5000);
    let plan = host.prepare(id, "command.execute", direct).unwrap();
    let previous = host.prepare(id, "command.execute", batch.clone()).unwrap();
    assert_eq!(plan.arguments, batch);
    assert_eq!(plan.digest, previous.digest);
    assert_eq!(plan.risk, previous.risk);
    assert_eq!(plan.risk_reasons, previous.risk_reasons);
    assert!(host.prepare(id, "job.start", single).is_ok());
    for tool in ["command.execute", "job.start"] {
        let compact = host
            .prepare(id, tool, json!({"executor":"sh","command":"pwd","cwd":"."}))
            .unwrap();
        let original = host
            .prepare(
                id,
                tool,
                json!({"scripts":[{"executor":"sh","args":["-c","pwd"],"cwd":"."}]}),
            )
            .unwrap();
        let batch = host
            .prepare(
                id,
                tool,
                json!({"scripts":[{"executor":"sh","command":"pwd","cwd":"."}]}),
            )
            .unwrap();
        assert_eq!(batch.digest, original.digest);
        assert_eq!(batch.arguments, original.arguments);
        assert_eq!(batch.risk, original.risk);
        assert_eq!(batch.risk_reasons, original.risk_reasons);
        assert_eq!(compact.digest, original.digest);
        assert_eq!(compact.arguments, original.arguments);
        assert_eq!(compact.risk, original.risk);
    }
    let no_args = host
        .prepare(id, "command.execute", json!({"executor":"printf"}))
        .unwrap();
    assert_eq!(no_args.arguments["scripts"][0]["args"], json!([]));
    for invalid in [
        json!({"executor":"printf","args":null}),
        json!({"args":["-lc"]}),
        json!({"executor":"printf","args":[],"env":null}),
        json!({"executor":"printf","args":[],"cwd":".."}),
        json!({"executor":"printf","args":[],"timeout_ms":0}),
        json!({"executor":"printf","args":[],"env":{"NOT_ALLOWED":"value"}}),
        json!({"scripts":["-lc"]}),
        json!({"scripts":batch["scripts"],"cwd":"."}),
    ] {
        assert!(
            host.prepare(id, "command.execute", invalid.clone())
                .is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn command_description_is_required_on_wire_but_legacy_calls_keep_the_same_plan() {
    let (_dir, host) = fixture();
    for name in ["command.execute", "job.start"] {
        let definitions = host.definitions();
        let tool = definitions
            .iter()
            .find(|definition| definition["function"]["name"] == name)
            .unwrap();
        let schema = &tool["function"]["parameters"];
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("description"))
        );

        let mut args = json!({"scripts":[{"executor":"printf","args":["ok"]}]});
        let legacy = host.prepare(Uuid::new_v4(), name, args.clone()).unwrap();
        args["description"] = json!("Print a test marker");
        let titled = host.prepare(Uuid::new_v4(), name, args.clone()).unwrap();
        assert_eq!(titled.risk, legacy.risk);
        assert_eq!(titled.risk_reasons, legacy.risk_reasons);
        for invalid in [
            json!(null),
            json!("\n"),
            json!("a\nb"),
            json!("x".repeat(81)),
        ] {
            args["description"] = invalid;
            assert!(host.prepare(Uuid::new_v4(), name, args.clone()).is_err());
        }
    }
}

fn isolated_command_risk() -> Risk {
    if fixture().1.context_info()["local_command_os_sandbox_available"] == true {
        Risk::Ask
    } else {
        Risk::Manual
    }
}

#[test]
fn ordinary_registered_commands_ask_and_high_risk_batches_are_manual() {
    let d = tempfile::tempdir().unwrap();
    let mut configured = settings();
    for name in ["echo", "pwd", "true", "false"] {
        configured.executors.insert(
            name.into(),
            ExecutorSpec {
                program: Path::new("/usr/bin").join(name),
                env_allowlist: vec![],
            },
        );
    }
    let host = ToolHost::new(d.path(), configured).unwrap();
    for name in ["echo", "pwd", "true", "false"] {
        let plan = host
            .prepare(
                Uuid::new_v4(),
                "command.execute",
                json!({"scripts":[{"executor":name,"args":[]}]}),
            )
            .unwrap();
        assert_eq!(plan.risk, isolated_command_risk(), "{name}");
    }
    let p = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"printf","args":["%s","hello"]}]}),
        )
        .unwrap();
    assert_eq!(p.risk, isolated_command_risk());
    let builtin = host
        .prepare(Uuid::new_v4(), "command.execute", shell("printf hello"))
        .unwrap();
    assert_eq!(builtin.risk, isolated_command_risk());
    for code in [
        "printf hello > report",
        "echo $HOME",
        "echo x; pwd",
        "git status",
    ] {
        let plan = host
            .prepare(Uuid::new_v4(), "command.execute", shell(code))
            .unwrap();
        assert_eq!(plan.risk, Risk::Manual, "{code}");
        assert!(
            plan.risk_reasons
                .iter()
                .any(|reason| reason == "command_without_os_sandbox")
        );
    }
    for (code, reason) in [
        ("rm doc", "command_deletion"),
        ("sudo true", "command_privilege_or_permissions"),
        ("curl https://example.invalid", "command_network_or_url"),
        ("cat .env", "command_credentials"),
        ("printf x > /tmp/out", "command_cross_workspace"),
        ("eval x", "command_indirect_execution"),
    ] {
        let p = host
            .prepare(
                Uuid::new_v4(),
                "command.execute",
                json!({"scripts":[
                {"executor":"printf","args":["ordinary"]},{"executor":"sh","args":["-c",code]}]}),
            )
            .unwrap();
        assert_eq!(p.risk, Risk::Manual);
        assert!(p.risk_reasons.iter().any(|r| r == reason));
        assert!(!p.risk_reasons.join(" ").contains(code));
    }
    // Actual registered program identity, not the operator alias, drives scanning.
    let d = tempfile::tempdir().unwrap();
    let mut s = settings();
    s.executors.insert(
        "ordinary-name".into(),
        ExecutorSpec {
            program: "/bin/rm".into(),
            env_allowlist: vec![],
        },
    );
    let host = ToolHost::new(d.path(), s).unwrap();
    let p = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"ordinary-name","args":[]}]}),
        )
        .unwrap();
    assert_eq!(p.risk, Risk::Manual);
    assert!(p.risk_reasons.contains(&"command_deletion".into()));
}

#[tokio::test]
async fn workspace_sandbox_git_build_and_process_boundaries() {
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let sentinel = outside.path().join("sentinel");
    fs::write(&sentinel, "outside").unwrap();
    symlink(&sentinel, project.path().join("outside-link")).unwrap();
    let mut configuration = settings();
    for program in ["git", "make"] {
        configuration.executors.insert(
            program.into(),
            ExecutorSpec {
                program: Path::new("/usr/bin").join(program),
                env_allowlist: vec![],
            },
        );
    }
    let mut host = ToolHost::new(project.path(), configuration).unwrap();
    host.protect(outside.path()).unwrap();
    let git = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"git","args":["status","--short"]}]}),
        )
        .unwrap();
    assert_eq!(git.risk, isolated_command_risk());
    // A root checkout .git directory is allowed inside the writable workspace sandbox,
    // while nested repository metadata still requires explicit human approval.
    fs::create_dir(project.path().join(".git")).unwrap();
    let with_root_git = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"git","args":["status","--short"]}]}),
        )
        .unwrap();
    assert_eq!(with_root_git.risk, isolated_command_risk());
    fs::create_dir_all(project.path().join("nested/.git")).unwrap();
    let with_nested_git = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"git","args":["status","--short"]}]}),
        )
        .unwrap();
    assert_eq!(with_nested_git.risk, Risk::Manual);
    assert!(
        with_nested_git
            .risk_reasons
            .iter()
            .any(|reason| { reason == "workspace_sandbox_git_metadata_requires_approval" })
    );
    fs::remove_dir_all(project.path().join("nested")).unwrap();
    fs::remove_dir(project.path().join(".git")).unwrap();
    if git.risk == Risk::Manual {
        return;
    }
    let status = host.execute(git, CancellationToken::new(), allow()).await;
    assert_eq!(status.status, "unknown");
    assert_eq!(status.effect, "unknown");
    assert_eq!(
        status.result["code"],
        "workspace_sandbox_execution_unconfirmed"
    );

    // All resources are local test fixtures, with no external target.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    fs::write(
        project.path().join("probe.py"),
        format!(
            r#"
import os, pathlib, socket
outside = pathlib.Path({:?})
assert not outside.exists() and not pathlib.Path('outside-link').exists()
try:
    pathlib.Path('outside-link').write_text('must not reach host')
    raise AssertionError('outside symlink was writable')
except OSError:
    pass
# The private PID-namespace procfs is intentional: PATH-invoked tools use
# /proc/self/exe to find their install prefix. It must expose only this
# process and the cleared environment, never host credentials.
assert pathlib.Path('/proc/self/exe').exists()
environ = pathlib.Path('/proc/self/environ').read_bytes()
assert b'OPENAI_API_KEY' not in environ and b'SSH_AUTH_SOCK' not in environ
assert os.environ['HOME'] == '/tmp/home'
assert os.environ['PATH'].endswith('/usr/bin:/bin')
assert not any(k in os.environ for k in ('SSH_AUTH_SOCK', 'OPENAI_API_KEY', 'HTTP_PROXY'))
try:
    with socket.create_connection(('127.0.0.1', {port}), timeout=0.3):
        raise AssertionError('host listener visible')
except OSError:
    pass
pathlib.Path('built').write_text('workspace write')
"#,
            sentinel.to_str().unwrap()
        ),
    )
    .unwrap();
    fs::write(
        project.path().join("Makefile"),
        "all:\n\tpython3 probe.py\n\t(sleep 1; echo late > leaked) >/dev/null 2>&1 &\n",
    )
    .unwrap();
    let build = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"make","args":["all"]}]}),
        )
        .unwrap();
    assert_eq!(build.risk, Risk::Ask);
    let result = host.execute(build, CancellationToken::new(), allow()).await;
    assert_eq!(
        result.result["business_success"], true,
        "{:?}",
        result.result
    );
    assert_eq!(
        fs::read_to_string(project.path().join("built")).unwrap(),
        "workspace write"
    );
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "outside");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(!project.path().join("leaked").exists());
}

#[tokio::test]
async fn workspace_sandbox_runtime_only_commands_do_not_mount_the_checkout() {
    let project = tempfile::tempdir().unwrap();
    let private = project.path().join(".progressive-agent");
    fs::create_dir(&private).unwrap();
    fs::create_dir(project.path().join(".git")).unwrap();
    let marker = private.join("marker");
    fs::write(&marker, "synthetic-private-content").unwrap();
    let mut configuration = settings();
    for program in ["git", "make", "uname"] {
        configuration.executors.insert(
            program.into(),
            ExecutorSpec {
                program: Path::new("/usr/bin").join(program),
                env_allowlist: vec![],
            },
        );
    }
    let mut host = ToolHost::new(project.path(), configuration).unwrap();
    host.protect(&private).unwrap();
    let version = json!({"executor":"git","args":["--version"]});
    let uname = json!({"executor":"uname","args":["-s"]});
    let make = json!({"executor":"make","args":["all"]});
    let status = json!({"executor":"git","args":["status"]});
    let prepare = |scripts| {
        host.prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":scripts}),
        )
        .unwrap()
    };
    for scripts in [
        vec![version.clone(), make.clone()],
        vec![make, version.clone()],
        vec![status],
    ] {
        let plan = prepare(scripts);
        assert_eq!(plan.risk, Risk::Manual);
        assert!(
            plan.risk_reasons
                .iter()
                .any(|value| value == "workspace_sandbox_protected_workspace_overlap")
        );
    }
    let plan = prepare(vec![version, uname]);
    assert_eq!(plan.risk, isolated_command_risk());
    if plan.risk == Risk::Ask {
        assert_eq!(plan.risk_reasons, ["os_sandboxed_runtime_only_command"]);
        assert!(plan.confined_builtin_mutation_reason().is_none());
        assert!(
            plan.summary
                .contains("2 OS-isolated (0 with writable project mount)")
        );
        assert_eq!(
            host.approval_command_cwds(&plan).unwrap(),
            [Path::new("/"), Path::new("/")]
        );
        let outcome = host.execute(plan, CancellationToken::new(), allow()).await;
        assert_eq!(
            outcome.result["business_success"], true,
            "{:?}",
            outcome.result
        );
        assert_eq!(
            fs::read_to_string(marker).unwrap(),
            "synthetic-private-content"
        );
    }
}

#[tokio::test]
async fn workspace_sandbox_build_in_checkout_mounts_only_explicit_cwd() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let selected = root.join("packages/local");
    let private = root.join("private");
    fs::create_dir_all(&selected).unwrap();
    fs::create_dir(&private).unwrap();
    fs::create_dir(root.join(".git")).unwrap();
    fs::write(private.join("fixture"), "private synthetic marker").unwrap();
    fs::write(root.join(".git/fixture"), "private repository metadata").unwrap();
    fs::write(
        selected.join("Makefile"),
        concat!(
            "all:\n",
            "\ttest ! -e /.git && test ! -e ../.git && test ! -e ../../.git\n",
            "\ttest ! -e /workspace/private/fixture && test ! -e ../../private/fixture\n",
            "\tprintf scoped > built\n",
            "\tprintf 'int main(void) { return 0; }\\n' > example.c\n",
            "\tif command -v cc >/dev/null; then cc example.c -o example && ./example; fi\n",
        ),
    )
    .unwrap();
    let mut configuration = settings();
    for program in ["git", "make"] {
        configuration.executors.insert(
            program.into(),
            ExecutorSpec {
                program: Path::new("/usr/bin").join(program),
                env_allowlist: vec![],
            },
        );
    }
    let mut host = ToolHost::new(root, configuration).unwrap();
    host.protect(&private).unwrap();
    let prepare = |executor, arg, cwd| {
        host.prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{
                "executor":executor,"args":[arg],"cwd":cwd,
            }]}),
        )
        .unwrap()
    };
    assert_eq!(prepare("make", "all", ".").risk, Risk::Manual);
    assert_eq!(
        prepare("git", "status", "packages/local").risk,
        Risk::Manual
    );
    let plan = prepare("make", "all", "packages/local");
    assert_eq!(plan.risk, isolated_command_risk());
    if plan.risk != Risk::Ask {
        return;
    }
    assert_eq!(
        plan.risk_reasons,
        ["os_sandboxed_working_directory_command"]
    );
    assert_eq!(
        host.approval_command_cwds(&plan).unwrap(),
        std::slice::from_ref(&selected)
    );
    assert!(plan.summary.contains("limited to the working directory"));
    let outcome = host.execute(plan, CancellationToken::new(), allow()).await;
    assert_eq!(
        outcome.result["business_success"], true,
        "{:?}",
        outcome.result
    );
    assert_eq!(
        fs::read_to_string(selected.join("built")).unwrap(),
        "scoped"
    );
    assert!(!root.join("built").exists());
    assert_eq!(
        fs::read_to_string(private.join("fixture")).unwrap(),
        "private synthetic marker"
    );

    let waiting = prepare("make", "all", "packages/local");
    fs::create_dir(selected.join(".git")).unwrap();
    let outcome = host
        .execute(waiting, CancellationToken::new(), allow())
        .await;
    assert_eq!(outcome.effect, "none");
    assert!(
        outcome
            .result
            .to_string()
            .contains("workspace_sandbox_git_metadata_requires_approval")
    );
    assert_eq!(prepare("make", "all", "packages/local").risk, Risk::Manual);
}

#[tokio::test]
async fn workspace_sandbox_protected_project_data_is_manual_but_sibling_data_is_hidden() {
    let parent = tempfile::tempdir().unwrap();
    let project = parent.path().join("project");
    let in_project = project.join(".progressive-agent");
    let private = parent.path().join("private");
    fs::create_dir_all(&in_project).unwrap();
    let config = settings();
    let command = || json!({"scripts":[{"executor":"printf","args":["ok"]}]});
    let mut overlapping = ToolHost::new(&project, config.clone()).unwrap();
    overlapping.protect(&in_project).unwrap();
    let plan = overlapping
        .prepare(Uuid::new_v4(), "command.execute", command())
        .unwrap();
    let reason = "workspace_sandbox_protected_workspace_overlap";
    assert_eq!(plan.risk, Risk::Manual);
    assert!(plan.risk_reasons.iter().any(|value| value == reason));
    assert_eq!(
        overlapping.context_info()["local_command_os_sandbox_protection_issue"],
        reason
    );

    fs::rename(&in_project, &private).unwrap();
    fs::write(private.join("marker"), "private").unwrap();
    symlink(private.join("marker"), project.join("private-link")).unwrap();
    let mut separated = ToolHost::new(&project, config).unwrap();
    separated.protect(&private).unwrap();
    let plan = separated
        .prepare(Uuid::new_v4(), "command.execute", command())
        .unwrap();
    assert!(separated.context_info()["local_command_os_sandbox_protection_issue"].is_null());
    assert_eq!(plan.risk, isolated_command_risk());
    if plan.risk == Risk::Ask {
        fs::rename(&private, parent.path().join("moved-private")).unwrap();
        symlink(&project, &private).unwrap();
        let outcome = separated
            .execute(plan, CancellationToken::new(), allow())
            .await;
        assert_eq!(outcome.effect, "none");
        assert_eq!(outcome.result["code"], reason);
    }
}

#[tokio::test]
async fn workspace_sandbox_builtin_sensitive_file_requires_manual_approval() {
    let (project, host) = fixture();
    let prepare = || {
        host.prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"printf","args":["ordinary"]}]}),
        )
        .unwrap()
    };
    let initial = prepare();
    fs::create_dir(project.path().join("nested")).unwrap();
    fs::write(
        project.path().join("nested/.ENV.local"),
        "synthetic fixture",
    )
    .unwrap();
    let blocked = prepare();
    let reason = "workspace_sandbox_sensitive_workspace_path";
    assert_eq!(blocked.risk, Risk::Manual);
    assert!(blocked.risk_reasons.iter().any(|value| value == reason));
    if initial.risk == Risk::Ask {
        let result = host
            .execute(initial, CancellationToken::new(), allow())
            .await;
        assert_eq!(result.effect, "none");
        assert_eq!(result.result["code"], reason);
    }
}

#[tokio::test]
async fn workspace_sandbox_scope_changed_after_admission_does_not_fallback() {
    let (project, host) = fixture();
    let outside = tempfile::tempdir().unwrap();
    let sentinel = outside.path().join("outside");
    let prepare = || {
        host.prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"printf","args":["ok"]}]}),
        )
        .unwrap()
    };
    let plan = prepare();
    fs::write(&sentinel, "outside").unwrap();
    fs::hard_link(&sentinel, project.path().join("alias")).unwrap();
    assert_eq!(prepare().risk, Risk::Manual);
    if plan.risk == Risk::Ask {
        let result = host.execute(plan, CancellationToken::new(), allow()).await;
        assert_eq!(result.effect, "none");
        assert_eq!(result.result["code"], "workspace_sandbox_scope_unsupported");
        assert_eq!(result.result["not_started"][0]["status"], "not_started");
    }
}

#[test]
fn absolute_registered_programs_and_ambiguous_policies_are_checked() {
    let (d, host) = fixture();
    let args = json!({"scripts":[{"executor":"/usr/bin/printf","args":["hello"]}]});
    assert_eq!(
        host.prepare(Uuid::new_v4(), "command.execute", args.clone())
            .unwrap()
            .risk,
        isolated_command_risk()
    );
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"/unregistered","args":[]}]})
        )
        .is_err()
    );
    let mut s = settings();
    s.executors.insert(
        "other".into(),
        ExecutorSpec {
            program: "/usr/bin/printf".into(),
            env_allowlist: vec!["LANG".into()],
        },
    );
    let host = ToolHost::new(d.path(), s).unwrap();
    assert_eq!(
        host.prepare(Uuid::new_v4(), "command.execute", args)
            .unwrap_err()
            .code,
        "ambiguous_executor"
    );
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"printf","args":[]}]})
        )
        .is_ok()
    );
}

#[test]
fn script_item_validation_is_all_or_nothing_and_context_never_exposes_values() {
    let (d, host) = fixture();
    fs::write(d.path().join("file"), "x").unwrap();
    for item in [
        json!({"executor":"sh","args":[],"cwd":".."}),
        json!({"executor":"sh","args":[],"cwd":"file"}),
        json!({"executor":"sh","args":[],"timeout_ms":0}),
        json!({"executor":"sh","args":[],"timeout_ms":300_001}),
        json!({"executor":"sh","args":[],"env":{"LANG":"not-allowlisted"}}),
        json!({"executor":"sh","args":[],"cwd":null}),
    ] {
        let args = json!({"scripts":[{"executor":"sh","args":["-c","touch marker"]},item]});
        assert!(
            host.prepare(Uuid::new_v4(), "command.execute", args)
                .is_err()
        );
        assert!(!d.path().join("marker").exists());
    }
    for name in [
        "LD_PRELOAD",
        "PYTHONPATH",
        "BASH_ENV",
        "API_TOKEN",
        "SSLKEYLOGFILE",
    ] {
        let mut s = settings();
        s.executors
            .get_mut("sh")
            .unwrap()
            .env_allowlist
            .push(name.into());
        assert!(ToolHost::new(d.path(), s).is_err());
    }
    let context = host.context_info();
    assert_eq!(context["os_sandbox"], false);
    assert_eq!(context["supported"], true);
    assert_eq!(
        context["workspace_root"],
        json!(fs::canonicalize(d.path()).unwrap())
    );
    assert!(
        context["executors"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e.get("env_allowlist").is_some())
    );
    assert!(context.get("env").is_none());
}

#[test]
fn allowed_inheritance_is_frozen_but_model_cannot_override_path_or_read_other_names() {
    let spec = ExecutorSpec {
        program: "/usr/bin/env".into(),
        env_allowlist: vec!["PATH".into(), "LANG".into(), "UNSET".into()],
    };
    let queried = std::sync::Mutex::new(Vec::new());
    let inherited = backend::freeze_environment(
        &spec,
        BTreeMap::from([("LANG".into(), "C".into())]),
        |name| {
            queried.lock().unwrap().push(name.to_owned());
            Ok(match name {
                "PATH" => Some("/trusted/bin".into()),
                "LANG" => Some("original".into()),
                "UNSET" => None,
                _ => panic!("unlisted environment queried"),
            })
        },
    )
    .unwrap();
    assert_eq!(
        inherited,
        BTreeMap::from([
            ("PATH".into(), "/trusted/bin".into()),
            ("LANG".into(), "C".into())
        ])
    );
    assert_eq!(*queried.lock().unwrap(), spec.env_allowlist);
    assert!(
        backend::freeze_environment(
            &spec,
            BTreeMap::from([("PATH".into(), "/untrusted".into())]),
            |_| Ok(None)
        )
        .is_err()
    );
    let empty = ExecutorSpec {
        program: "/usr/bin/env".into(),
        env_allowlist: vec![],
    };
    assert!(
        backend::freeze_environment(&empty, BTreeMap::new(), |_| panic!(
            "unlisted environment queried"
        ))
        .unwrap()
        .is_empty()
    );
    let d = tempfile::tempdir().unwrap();
    let mut configured = settings();
    configured.executors.get_mut("sh").unwrap().env_allowlist = vec!["PATH".into()];
    let host = ToolHost::new(d.path(), configured).unwrap();
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"sh","args":[],"env":{"PATH":"/untrusted"}}]})
        )
        .is_err()
    );
}

#[tokio::test]
async fn script_items_use_frozen_cwd_explicit_env_and_one_root_start() {
    let d = tempfile::tempdir().unwrap();
    fs::create_dir(d.path().join("sub")).unwrap();
    let mut s = settings();
    s.executors.get_mut("env").unwrap().env_allowlist = vec!["TEST_VALUE".into()];
    let host = ToolHost::new(d.path(), s).unwrap();
    let p = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[
                {"executor":"sh","args":["-c","pwd"],"cwd":"sub","timeout_ms":1000},
                {"executor":"env","args":[],"env":{"TEST_VALUE":"literal spaces ; $value"}},
                {"executor":"env","args":[]}
            ]}),
        )
        .unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let out = host
        .execute(p, CancellationToken::new(), counted(&count, false))
        .await;
    assert_eq!(out.status, "completed");
    // An isolated script sees its virtual working directory, not the host path.
    let cwd = if isolated_command_risk() == Risk::Ask {
        PathBuf::from("/workspace/sub")
    } else {
        fs::canonicalize(d.path().join("sub")).unwrap()
    };
    assert_eq!(
        out.result["scripts"][0]["stdout"]["preview"],
        format!("{}\n", cwd.display())
    );
    assert_eq!(
        out.result["scripts"][1]["stdout"]["preview"],
        "TEST_VALUE=literal spaces ; $value\n"
    );
    assert_eq!(out.result["scripts"][2]["stdout"]["bytes"], 0);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn short_item_timeout_preserves_a_and_does_not_start_later_items() {
    let (d, mut host) = fixture();
    let hook = Arc::new(backend::SpawnHook {
        before: Box::new(|ordinal| {
            if ordinal == 1 {
                std::thread::sleep(Duration::from_millis(30));
            }
        }),
        spawned: std::sync::Mutex::new(Vec::new()),
    });
    host.set_spawn_hook(hook.clone());
    let p = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"timeout_ms":1000,"scripts":[
                {"executor":"printf","args":["A"]},
                {"executor":"sh","args":["-c","touch marker"],"timeout_ms":1},
                {"executor":"printf","args":["C"]}
            ]}),
        )
        .unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let out = host
        .execute(p, CancellationToken::new(), counted(&count, false))
        .await;
    assert_eq!(out.result["code"], "timeout");
    assert_eq!(out.effect, "confirmed");
    assert_eq!(out.result["scripts"][0]["stdout"]["preview"], "A");
    assert_eq!(out.result["scripts"].as_array().unwrap().len(), 1);
    assert_eq!(out.result["not_started"].as_array().unwrap().len(), 2);
    assert_eq!(*hook.spawned.lock().unwrap(), vec![0]);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(!d.path().join("marker").exists());
}

#[tokio::test]
async fn running_item_timeout_stops_remaining_batch() {
    let (d, host) = deadline_fixture();
    let p = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"timeout_ms":1000,"scripts":[
                {"executor":"sleep","args":["1"],"timeout_ms":20,"continue_on_error":true},
                {"executor":"touch","args":["must-not-start"]}
            ]}),
        )
        .unwrap();
    let out = host.execute(p, CancellationToken::new(), allow()).await;
    assert_eq!(out.result["code"], "timeout");
    assert_eq!(out.effect, "unknown");
    assert!(!d.path().join("must-not-start").exists());
    assert_eq!(out.result["scripts"][0]["batch_timeout_ms"], 1000);
    assert_eq!(out.result["scripts"][0]["timeout_ms"], 20);
    assert_eq!(
        out.result["not_started"],
        json!([{
            "ordinal":1,"status":"not_started","code":"timeout"}])
    );
}

#[tokio::test]
async fn changed_script_cwd_and_public_policy_metadata_cannot_authorize() {
    let (d, host) = fixture();
    fs::create_dir(d.path().join("sub")).unwrap();
    let p = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[
            {"executor":"sh","args":["-c","touch marker"],"cwd":"sub"}]}),
        )
        .unwrap();
    fs::rename(d.path().join("sub"), d.path().join("moved")).unwrap();
    fs::create_dir(d.path().join("sub")).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let out = host
        .execute(p, CancellationToken::new(), counted(&count, false))
        .await;
    assert_eq!(out.effect, "none");
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(!d.path().join("moved/marker").exists());
    for alter_reason in [false, true] {
        let mut p = host
            .prepare(Uuid::new_v4(), "command.execute", shell("rm marker"))
            .unwrap();
        if alter_reason {
            p.risk_reasons.clear();
        } else {
            p.risk = Risk::Ask;
        }
        let out = host
            .execute(p, CancellationToken::new(), counted(&count, false))
            .await;
        assert_eq!(out.result["code"], "prepared_plan_changed");
    }
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[test]
fn cwd_env_timeout_and_real_policy_are_bound_into_plan_digest() {
    let d = tempfile::tempdir().unwrap();
    fs::create_dir(d.path().join("sub")).unwrap();
    let mut s = settings();
    s.executors
        .get_mut("printf")
        .unwrap()
        .env_allowlist
        .push("LANG".into());
    let host = ToolHost::new(d.path(), s).unwrap();
    let id = Uuid::new_v4();
    let base = json!({"scripts":[{"executor":"printf","args":["hello"]}]});
    let digest = host
        .prepare(id, "command.execute", base.clone())
        .unwrap()
        .digest;
    for (key, value) in [
        ("cwd", json!("sub")),
        ("env", json!({"LANG":"C"})),
        ("timeout_ms", json!(50)),
    ] {
        let mut args = base.clone();
        args["scripts"][0][key] = value;
        assert_ne!(
            host.prepare(id, "command.execute", args).unwrap().digest,
            digest
        );
    }
    // Preparation only: these fixtures never run an interpreter or git.
    for (program, argv) in [
        ("/usr/bin/git", vec!["status"]),
        ("/usr/bin/python3", vec!["-c", "print(1 + 2)"]),
    ] {
        if !Path::new(program).exists() {
            continue;
        }
        let mut s = settings();
        s.executors.insert(
            "ordinary".into(),
            ExecutorSpec {
                program: program.into(),
                env_allowlist: vec![],
            },
        );
        let host = ToolHost::new(d.path(), s).unwrap();
        let p = host
            .prepare(
                Uuid::new_v4(),
                "command.execute",
                json!({"scripts":[{"executor":"ordinary","args":argv}]}),
            )
            .unwrap();
        let expected = if program == "/usr/bin/git" {
            isolated_command_risk()
        } else {
            Risk::Manual
        };
        assert_eq!(p.risk, expected);
        let reason = if expected == Risk::Ask {
            "os_sandboxed_workspace_command"
        } else {
            "command_without_os_sandbox"
        };
        assert!(p.risk_reasons.contains(&reason.into()));
    }
}

#[tokio::test]
async fn script_admission_cwd_swap_is_rejected_before_spawn() {
    let (d, host) = fixture();
    fs::create_dir(d.path().join("sub")).unwrap();
    let p = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[
            {"executor":"sh","args":["-c","touch marker"],"cwd":"sub"}]}),
        )
        .unwrap();
    let root = d.path().to_path_buf();
    let out = host
        .execute(
            p,
            CancellationToken::new(),
            Box::new(move || {
                fs::rename(root.join("sub"), root.join("moved")).unwrap();
                fs::create_dir(root.join("sub")).unwrap();
                Ok(())
            }),
        )
        .await;
    assert_eq!(out.effect, "none");
    assert_eq!(out.result["code"], "conflict");
    assert!(!d.path().join("sub/marker").exists());
    assert!(!d.path().join("moved/marker").exists());
}

#[test]
fn settings_defaults_and_send_sync_contract() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<ToolHost>();
    let s: ToolSettings = serde_json::from_value(json!({})).unwrap();
    assert!(s.executors.is_empty());
    assert_eq!(
        (
            s.timeout_ms,
            s.preview_bytes,
            s.max_output_bytes,
            s.max_file_bytes
        ),
        (30_000, 65_536, 1_048_576, 8_388_608)
    );
    let executor: ExecutorSpec = serde_json::from_value(json!({"program":"/bin/sh"})).unwrap();
    assert!(executor.env_allowlist.is_empty());
    assert_eq!(serde_json::to_value(Risk::Manual).unwrap(), "manual");
    let (_, host) = fixture();
    let definitions = host.definitions();
    assert_eq!(definitions.len(), NAMES.len());
    for (definition, name) in definitions.iter().zip(NAMES) {
        assert_eq!(definition["function"]["name"], name);
        assert_eq!(definition["type"], "function");
        assert_eq!(
            definition["function"]["parameters"]["additionalProperties"],
            false
        );
    }
}

#[test]
fn entire_batch_and_structured_arguments_validate_before_any_effect() {
    let (d, host) = fixture();
    let attempts = [
        json!({"scripts":[{"executor":"sh","args":["-c","printf marker > marker"]},{"executor":"missing","args":[]}]}),
        json!({"scripts":[{"executor":"sh","args":["-c","printf marker > marker"]},{"executor":"sh","args":"echo bad"}]}),
        json!({"scripts":[{"executor":"sh","args":["a\0b"]}]}),
        json!({"scripts":[{"executor":"sh","args":[],"env":{"TOKEN":"fake-key"}}]}),
        json!({"scripts":[]}),
        json!({"scripts":[{"executor":"sh","args":[]}],"timeout_ms":0}),
        json!({"scripts":[{"executor":"sh","args":[]}],"timeout_ms":null}),
        json!({"scripts":[{"executor":"sh","args":[]}],"cwd":"/tmp"}),
    ];
    for args in attempts {
        assert!(
            host.prepare(Uuid::new_v4(), "command.execute", args)
                .is_err()
        );
        assert!(!d.path().join("marker").exists());
        assert_eq!(entries(d.path()), 0);
    }
    let p = host
        .prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"new","content":"ok","create_new":true}),
        )
        .unwrap();
    assert_eq!(p.risk, Risk::Ask);
    assert_eq!(entries(d.path()), 0);
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"new","content":"ok"})
        )
        .is_err()
    );
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "file.read",
            json!({"path":"new","offset":null})
        )
        .is_err()
    );
    assert!(
        host.prepare(Uuid::new_v4(), "help", json!({"names":["not_registered"]}))
            .is_err()
    );
}

#[test]
fn limits_and_environment_policy_fail_closed() {
    let d = tempfile::tempdir().unwrap();
    let mut s = settings();
    s.max_file_bytes = 4;
    s.max_output_bytes = 32;
    s.preview_bytes = 8;
    let host = ToolHost::new(d.path(), s).unwrap();
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"new","content":"12345","create_new":true})
        )
        .is_err()
    );
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"sh","args":["x".repeat(MAX_ARG+1)]}]})
        )
        .is_err()
    );
    fs::write(d.path().join("big"), b"12345").unwrap();
    assert!(
        host.prepare(Uuid::new_v4(), "file.read", json!({"path":"big"}))
            .is_err()
    );
    let mut bad = settings();
    bad.executors.get_mut("sh").unwrap().env_allowlist = vec!["PROVIDER_API_TOKEN".into()];
    assert!(ToolHost::new(d.path(), bad).is_err());
}

#[tokio::test]
async fn workspace_paths_and_symlink_escape_are_rejected() {
    let (d, host) = fixture();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("fixture"), "not a real credential").unwrap();
    symlink(outside.path(), d.path().join("escape")).unwrap();
    for path in [
        "../fixture".into(),
        "sub/../../fixture".into(),
        outside.path().join("fixture").to_str().unwrap().to_owned(),
        "escape/fixture".into(),
    ] {
        assert!(
            host.prepare(Uuid::new_v4(), "file.read", json!({"path":path}))
                .is_err()
        );
    }
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"escape/new","content":"no","create_new":true})
        )
        .is_err()
    );
    assert!(!outside.path().join("new").exists());
    fs::create_dir(d.path().join("sub")).unwrap();
    fs::write(d.path().join("inside"), "hello").unwrap();
    for path in [
        "sub/../inside".into(),
        d.path().join("inside").to_str().unwrap().to_owned(),
    ] {
        let outcome = execute(&host, "file.read", json!({"path":path})).await;
        assert_eq!(outcome.status, "completed");
        assert_eq!(outcome.result["preview"], "hello");
    }
    symlink("inside", d.path().join("alias")).unwrap();
    let outcome = execute(&host, "file.read", json!({"path":"alias"})).await;
    assert_eq!(outcome.result["preview"], "hello");
}

#[test]
fn fake_secrets_and_hard_link_aliases_are_denied() {
    let (d, host) = fixture();
    fs::write(d.path().join(".env"), "FAKE_KEY=not-a-real-key").unwrap();
    symlink(".env", d.path().join("ordinary-name")).unwrap();
    fs::create_dir(d.path().join(".ssh")).unwrap();
    fs::create_dir_all(d.path().join(".git/hooks")).unwrap();
    for path in [
        ".env",
        "ordinary-name",
        ".ssh/new",
        "fixture.key",
        ".git/hooks/new",
    ] {
        let name = if path == ".env" || path == "ordinary-name" {
            "file.read"
        } else {
            "file.write"
        };
        let args = if name == "file.read" {
            json!({"path":path})
        } else {
            json!({"path":path,"content":"fake","create_new":true})
        };
        assert!(host.prepare(Uuid::new_v4(), name, args).is_err());
    }
    fs::write(d.path().join("normal"), "normal").unwrap();
    fs::hard_link(d.path().join("normal"), d.path().join("hard-alias")).unwrap();
    assert_eq!(
        host.prepare(Uuid::new_v4(), "file.read", json!({"path":"hard-alias"}))
            .unwrap_err()
            .code,
        "hard_link_unsupported"
    );
}

#[tokio::test]
async fn rejected_start_and_precancel_never_read_write_or_spawn() {
    let (d, host) = fixture();
    fs::write(d.path().join("binary"), [255, 254]).unwrap();
    let counter = Arc::new(AtomicUsize::new(0));
    for (name, args) in [
        (
            "file.write",
            json!({"path":"new","content":"no","create_new":true}),
        ),
        ("file.read", json!({"path":"binary"})),
        ("command.execute", shell("printf no > marker")),
    ] {
        let p = host.prepare(Uuid::new_v4(), name, args.clone()).unwrap();
        let outcome = host
            .execute(p, CancellationToken::new(), counted(&counter, true))
            .await;
        assert_eq!(outcome.result["code"], "admission_rejected");
        assert_eq!(outcome.effect, "none");
        let before = counter.load(Ordering::SeqCst);
        let p = host.prepare(Uuid::new_v4(), name, args).unwrap();
        let token = CancellationToken::new();
        token.cancel();
        let outcome = host.execute(p, token, counted(&counter, false)).await;
        assert_eq!(outcome.status, "cancelled");
        assert_eq!(outcome.effect, "none");
        assert_eq!(counter.load(Ordering::SeqCst), before);
    }
    assert_eq!(counter.load(Ordering::SeqCst), 3);
    assert!(!d.path().join("new").exists());
    assert!(!d.path().join("marker").exists());
    assert_eq!(entries(d.path()), 1);
}

#[tokio::test]
async fn public_plan_mutation_and_cross_host_use_are_rejected() {
    let (d, host) = fixture();
    let counter = Arc::new(AtomicUsize::new(0));
    let mut p = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            shell("printf no > marker"),
        )
        .unwrap();
    p.arguments["scripts"][0]["args"] = json!(["-c", "printf different > marker"]);
    let outcome = host
        .execute(p, CancellationToken::new(), counted(&counter, false))
        .await;
    assert_eq!(outcome.result["code"], "prepared_plan_changed");
    let p = host
        .prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"new","content":"no","create_new":true}),
        )
        .unwrap();
    let other = ToolHost::new(d.path(), settings()).unwrap();
    let outcome = other
        .execute(p, CancellationToken::new(), counted(&counter, false))
        .await;
    assert_eq!(outcome.result["code"], "prepared_plan_changed");
    assert_eq!(counter.load(Ordering::SeqCst), 0);
    assert_eq!(entries(d.path()), 0);
}

#[tokio::test]
async fn read_version_update_and_new_file_publication() {
    let (d, host) = fixture();
    fs::write(d.path().join("doc"), "before").unwrap();
    let read = execute(&host, "file.read", json!({"path":"doc"})).await;
    assert_eq!(read.result["sha256"], hash(b"before"));
    assert_eq!(read.result["size"], 6);
    let outcome = execute(
        &host,
        "file.write",
        json!({"path":"doc","content":"after","expected_sha256":read.result["sha256"]}),
    )
    .await;
    assert_eq!(
        (outcome.status.as_str(), outcome.effect.as_str()),
        ("completed", "confirmed")
    );
    assert_eq!(
        outcome.result["condition_scope"],
        "coordinated_harness_writers"
    );
    assert_eq!(fs::read(d.path().join("doc")).unwrap(), b"after");
    assert_eq!(
        fs::metadata(d.path().join("doc"))
            .unwrap()
            .permissions()
            .mode()
            & 0o077,
        0
    );
    let conflict = execute(
        &host,
        "file.write",
        json!({"path":"doc","content":"no","expected_sha256":hash(b"before")}),
    )
    .await;
    assert_eq!(conflict.result["code"], "conflict");
    assert_eq!(fs::read(d.path().join("doc")).unwrap(), b"after");
    let create = execute(
        &host,
        "file.write",
        json!({"path":"new","content":"created","create_new":true}),
    )
    .await;
    assert_eq!(
        create.status, "completed",
        "create outcome: {}",
        create.result
    );
    assert!(
        host.prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"new","content":"overwrite","create_new":true})
        )
        .is_err()
    );
    assert_eq!(entries(d.path()), 2); // No private staging files left behind.
}

#[tokio::test]
async fn concurrent_hosts_and_symlink_aliases_share_target_coordination() {
    let (d, first) = fixture();
    fs::create_dir(d.path().join("real")).unwrap();
    fs::write(d.path().join("real/doc"), "old").unwrap();
    symlink("real", d.path().join("alias")).unwrap();
    let second = ToolHost::new(d.path(), settings()).unwrap();
    let one = first
        .prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"real/doc","content":"one","expected_sha256":hash(b"old")}),
        )
        .unwrap();
    let two = second
        .prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"alias/doc","content":"two","expected_sha256":hash(b"old")}),
        )
        .unwrap();
    let (a, b) = tokio::join!(
        first.execute(one, CancellationToken::new(), allow()),
        second.execute(two, CancellationToken::new(), allow())
    );
    assert_eq!(
        [&a, &b].iter().filter(|o| o.status == "completed").count(),
        1
    );
    assert_eq!(
        [&a, &b]
            .iter()
            .filter(|o| o.result["code"] == "conflict")
            .count(),
        1
    );
    let final_bytes = fs::read(d.path().join("real/doc")).unwrap();
    assert!(final_bytes == b"one" || final_bytes == b"two");
    assert_eq!(entries(&d.path().join("real")), 1);
}

#[tokio::test]
async fn competing_creates_cannot_clobber() {
    let (d, host) = fixture();
    let one = host
        .prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"new","content":"one","create_new":true}),
        )
        .unwrap();
    let two = host
        .prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"new","content":"two","create_new":true}),
        )
        .unwrap();
    let (a, b) = tokio::join!(
        host.execute(one, CancellationToken::new(), allow()),
        host.execute(two, CancellationToken::new(), allow())
    );
    assert_eq!(
        [&a, &b].iter().filter(|o| o.status == "completed").count(),
        1
    );
    assert_eq!(
        [&a, &b]
            .iter()
            .filter(|o| o.result["code"] == "conflict")
            .count(),
        1
    );
    assert_eq!(entries(d.path()), 1);
}

#[tokio::test]
async fn target_replacement_after_prepare_is_rejected_before_admission() {
    let (d, host) = fixture();
    fs::write(d.path().join("doc"), "old").unwrap();
    let p = host
        .prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"doc","content":"no","expected_sha256":hash(b"old")}),
        )
        .unwrap();
    fs::rename(d.path().join("doc"), d.path().join("old")).unwrap();
    fs::write(d.path().join("doc"), "external").unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let outcome = host
        .execute(p, CancellationToken::new(), counted(&count, false))
        .await;
    assert_eq!(outcome.result["code"], "conflict");
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(fs::read(d.path().join("doc")).unwrap(), b"external");
}

#[tokio::test]
async fn symlink_swapped_after_prepare_cannot_escape_or_read_a_fake_secret() {
    let (d, host) = fixture();
    let outside = tempfile::tempdir().unwrap();
    fs::write(d.path().join("normal"), "safe").unwrap();
    fs::write(outside.path().join("fake-key"), "FAKE-only").unwrap();
    symlink("normal", d.path().join("alias")).unwrap();
    let p = host
        .prepare(Uuid::new_v4(), "file.read", json!({"path":"alias"}))
        .unwrap();
    fs::remove_file(d.path().join("alias")).unwrap();
    symlink(outside.path().join("fake-key"), d.path().join("alias")).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let outcome = host
        .execute(p, CancellationToken::new(), counted(&count, false))
        .await;
    assert_eq!(outcome.status, "failed");
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(!outcome.result.to_string().contains("FAKE-only"));
}

#[tokio::test]
async fn read_utf8_ranges_preview_assets_and_binary_error() {
    let d = tempfile::tempdir().unwrap();
    let mut s = settings();
    s.preview_bytes = 4;
    let host = ToolHost::new(d.path(), s).unwrap();
    fs::write(d.path().join("doc"), "ab中文cdef").unwrap();
    let outcome = execute(
        &host,
        "file.read",
        json!({"path":"doc","offset":2,"limit":8}),
    )
    .await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.result["preview"], "中");
    assert_eq!(outcome.result["offset"], 2);
    assert_eq!(outcome.result["end"], 10);
    assert_eq!(outcome.artifacts.len(), 1);
    assert_eq!(outcome.artifacts[0].bytes, "中文cd".as_bytes());
    assert_eq!(
        outcome.result["artifact"]["sha256"],
        outcome.artifacts[0].sha256
    );
    assert!(outcome.result["artifact"].get("path").is_none());
    assert_assets(&outcome);
    let cut = execute(&host, "file.read", json!({"path":"doc","offset":3})).await;
    assert_eq!(cut.result["code"], "invalid_range");
    fs::write(d.path().join("binary"), [0xff, 0]).unwrap();
    let binary = execute(&host, "file.read", json!({"path":"binary"})).await;
    assert_eq!(binary.result["code"], "not_utf8");
}

#[tokio::test]
async fn literal_argv_no_implicit_shell_and_empty_environment() {
    let (d, host) = fixture();
    let literal = "$(touch marker); spaces ' quotes \" and 中文";
    let args = json!({"scripts":[{"executor":"printf","args":["%s",literal]}]});
    let p = host
        .prepare(Uuid::new_v4(), "command.execute", args)
        .unwrap();
    assert_eq!(p.risk, Risk::Manual); // Explicit substitution pattern, not all commands.
    assert!(
        p.risk_reasons
            .contains(&"command_indirect_execution".into())
    );
    let outcome = host.execute(p, CancellationToken::new(), allow()).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.result["scripts"][0]["stdout"]["preview"], literal);
    assert_eq!(outcome.result["scripts"][0]["exit_code"], 0);
    assert!(!d.path().join("marker").exists());
    let env = execute(
        &host,
        "command.execute",
        json!({"scripts":[{"executor":"env","args":[]}]}),
    )
    .await;
    assert_eq!(env.result["scripts"][0]["stdout"]["bytes"], 0);
}

#[tokio::test]
async fn exit_nonzero_is_completed_business_failure_and_stops_batch() {
    let (d, host) = fixture();
    let args = json!({"scripts":[
            {"executor":"sh","args":["-c","printf first; printf diagnostic >&2; exit 7"]},
            {"executor":"sh","args":["-c","printf no > marker"]}]});
    let p = host
        .prepare(Uuid::new_v4(), "command.execute", args)
        .unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let outcome = host
        .execute(p, CancellationToken::new(), counted(&count, false))
        .await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.effect, "confirmed");
    assert_eq!(outcome.result["business_success"], false);
    assert_eq!(outcome.result["scripts"].as_array().unwrap().len(), 1);
    assert_eq!(outcome.result["scripts"][0]["exit_code"], 7);
    assert_eq!(
        outcome.result["scripts"][0]["stderr"]["preview"],
        "diagnostic"
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(!d.path().join("marker").exists());
}

// These fixtures use literal argv only; no shell, credentials, or global hooks.
fn deadline_fixture() -> (TempDir, ToolHost) {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = ToolSettings {
        timeout_ms: 5_000,
        ..ToolSettings::default()
    };
    for (name, program) in [("touch", "/usr/bin/touch"), ("sleep", "/bin/sleep")] {
        settings.executors.insert(
            name.into(),
            ExecutorSpec {
                program: program.into(),
                env_allowlist: vec![],
            },
        );
    }
    let host = ToolHost::new(dir.path(), settings).unwrap();
    (dir, host)
}

fn spawn_gate(
    host: &mut ToolHost,
    pause_ordinal: usize,
) -> (
    Arc<backend::SpawnHook>,
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let reached = std::sync::Mutex::new(Some(reached_tx));
    let release = std::sync::Mutex::new(release_rx);
    let hook = Arc::new(backend::SpawnHook {
        before: Box::new(move |ordinal| {
            if ordinal == pause_ordinal {
                // The gate intentionally blocks this execution branch, not
                // Tokio's timer driver needed by the controlling test task.
                tokio::task::block_in_place(|| {
                    reached.lock().unwrap().take().unwrap().send(()).unwrap();
                    release
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10))
                        .expect("test must release the final spawn guard");
                });
            }
        }),
        spawned: std::sync::Mutex::new(Vec::new()),
    });
    host.set_spawn_hook(hook.clone());
    (hook, reached_rx, release_tx)
}

async fn revocation_at_b_gate(revoke: bool, cancel_at_gate: bool) {
    let (dir, mut host) = deadline_fixture();
    let (hook, reached, release) = spawn_gate(&mut host, 1);
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[
                    {"executor":"touch","args":["a-marker"]},
                    {"executor":"touch","args":["b-marker"]}]}),
        )
        .unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let start = counted(&starts, false);
    let token = CancellationToken::new();
    let worker_token = token.clone();
    let revoked = Arc::new(AtomicBool::new(false));
    let worker_revoked = revoked.clone();
    let not_after = std::time::Instant::now() + Duration::from_secs(5);
    let job = tokio::spawn(async move {
        host.execute_with_deadline_and_revocation(
            prepared,
            worker_token,
            start,
            not_after,
            worker_revoked,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), reached)
        .await
        .unwrap()
        .unwrap();
    // B is reached only after A has been reaped and appended to results.
    assert!(dir.path().join("a-marker").exists());
    assert!(!dir.path().join("b-marker").exists());
    assert_eq!(*hook.spawned.lock().unwrap(), vec![0]);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(!token.is_cancelled());
    assert!(std::time::Instant::now() < not_after);
    if revoke {
        revoked.store(true, Ordering::Release);
    }
    if cancel_at_gate {
        token.cancel();
    }
    release.send(()).unwrap();
    let outcome = job.await.unwrap();
    assert_eq!(token.is_cancelled(), cancel_at_gate);
    assert_eq!(revoked.load(Ordering::Acquire), revoke);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.effect, "confirmed");
    assert_eq!(outcome.result["output_complete"], true);
    let results = outcome.result["scripts"].as_array().unwrap();
    assert_eq!(results[0]["ordinal"], 0);
    assert_eq!(results[0]["exit_code"], 0);
    assert_eq!(results[0]["business_success"], true);
    assert_eq!(results[0]["reaped"], true);
    if revoke || cancel_at_gate {
        let code = if cancel_at_gate {
            "cancelled"
        } else {
            "admission_revoked"
        };
        assert_eq!(
            outcome.status,
            if cancel_at_gate {
                "cancelled"
            } else {
                "failed"
            }
        );
        assert_eq!(outcome.result["code"], code);
        assert_eq!(outcome.result["format_error"], false);
        assert_eq!(results.len(), 1);
        assert_eq!(*hook.spawned.lock().unwrap(), vec![0]);
        assert!(!dir.path().join("b-marker").exists());
        assert_eq!(
            outcome.result["not_started"],
            json!([
                {"ordinal":1,"status":"not_started","code":code}])
        );
    } else {
        assert_eq!(outcome.status, "completed");
        assert_eq!(outcome.result["business_success"], true);
        assert_eq!(results.len(), 2);
        assert_eq!(results[1]["ordinal"], 1);
        assert_eq!(results[1]["exit_code"], 0);
        assert_eq!(results[1]["business_success"], true);
        assert_eq!(results[1]["reaped"], true);
        assert_eq!(*hook.spawned.lock().unwrap(), vec![0, 1]);
        assert!(dir.path().join("b-marker").exists());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revocation_between_scripts_keeps_a_and_never_spawns_b() {
    revocation_at_b_gate(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn healthy_revocation_flag_starts_both_scripts_with_one_root_start() {
    revocation_at_b_gate(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revocation_does_not_mask_cancellation_at_b_guard() {
    revocation_at_b_gate(true, true).await;
}

#[tokio::test]
async fn pre_revoked_reads_writes_and_commands_never_consume_start() {
    let (dir, mut host) = deadline_fixture();
    // No ordinal pauses; keep the per-host actual-spawn record.
    let (hook, _reached, _release) = spawn_gate(&mut host, usize::MAX);
    fs::write(dir.path().join("binary"), [255, 254]).unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let revoked = Arc::new(AtomicBool::new(true));
    for (name, args) in [
        ("file.read", json!({"path":"binary"})),
        (
            "file.write",
            json!({"path":"new","content":"no","create_new":true}),
        ),
        (
            "file.write",
            json!({"path":"binary","content":"no","expected_sha256":hash(&[255, 254])}),
        ),
        (
            "command.execute",
            json!({"scripts":[{"executor":"touch","args":["marker"]}]}),
        ),
    ] {
        let prepared = host.prepare(Uuid::new_v4(), name, args).unwrap();
        let token = CancellationToken::new();
        let outcome = host
            .execute_with_deadline_and_revocation(
                prepared,
                token.clone(),
                counted(&starts, false),
                std::time::Instant::now() + Duration::from_secs(5),
                revoked.clone(),
            )
            .await;
        assert!(!token.is_cancelled());
        assert_eq!(outcome.status, "failed");
        assert_eq!(outcome.effect, "none");
        assert_eq!(outcome.result["code"], "admission_revoked");
        assert_eq!(outcome.result["format_error"], false);
        assert!(outcome.artifacts.is_empty());
        if name == "command.execute" {
            assert_eq!(outcome.result["scripts"], json!([]));
            assert_eq!(
                outcome.result["not_started"],
                json!([
                    {"ordinal":0,"status":"not_started","code":"admission_revoked"}])
            );
        }
    }
    assert!(revoked.load(Ordering::Acquire));
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert!(hook.spawned.lock().unwrap().is_empty());
    assert_eq!(fs::read(dir.path().join("binary")).unwrap(), vec![255, 254]);
    assert!(!dir.path().join("new").exists());
    assert!(!dir.path().join("marker").exists());
    assert_eq!(entries(dir.path()), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revocation_at_first_final_guard_never_consumes_start() {
    let (dir, mut host) = deadline_fixture();
    let (hook, reached, release) = spawn_gate(&mut host, 0);
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"touch","args":["marker"]}]}),
        )
        .unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let start = counted(&starts, false);
    let token = CancellationToken::new();
    let worker_token = token.clone();
    let revoked = Arc::new(AtomicBool::new(false));
    let worker_revoked = revoked.clone();
    let not_after = std::time::Instant::now() + Duration::from_secs(5);
    let job = tokio::spawn(async move {
        host.execute_with_deadline_and_revocation(
            prepared,
            worker_token,
            start,
            not_after,
            worker_revoked,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), reached)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert!(!token.is_cancelled());
    assert!(std::time::Instant::now() < not_after);
    revoked.store(true, Ordering::Release);
    release.send(()).unwrap();
    let outcome = job.await.unwrap();
    assert!(!token.is_cancelled());
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert!(hook.spawned.lock().unwrap().is_empty());
    assert!(!dir.path().join("marker").exists());
    assert_eq!(outcome.effect, "none");
    assert_eq!(outcome.result["code"], "admission_revoked");
    assert_eq!(outcome.result["format_error"], false);
    assert_eq!(outcome.result["scripts"], json!([]));
    assert_eq!(
        outcome.result["not_started"],
        json!([
            {"ordinal":0,"status":"not_started","code":"admission_revoked"}])
    );
}

#[tokio::test]
async fn revocation_during_root_start_is_rechecked_before_actual_spawn() {
    let (dir, mut host) = deadline_fixture();
    let (hook, _reached, _release) = spawn_gate(&mut host, usize::MAX);
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"touch","args":["marker"]}]}),
        )
        .unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let root_starts = starts.clone();
    let revoked = Arc::new(AtomicBool::new(false));
    let root_revoked = revoked.clone();
    let token = CancellationToken::new();
    let outcome = host
        .execute_with_deadline_and_revocation(
            prepared,
            token.clone(),
            Box::new(move || {
                root_starts.fetch_add(1, Ordering::SeqCst);
                root_revoked.store(true, Ordering::Release);
                Ok(())
            }),
            std::time::Instant::now() + Duration::from_secs(5),
            revoked.clone(),
        )
        .await;
    assert!(!token.is_cancelled());
    assert!(revoked.load(Ordering::Acquire));
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(hook.spawned.lock().unwrap().is_empty());
    assert!(!dir.path().join("marker").exists());
    assert_eq!(outcome.effect, "none");
    assert_eq!(outcome.result["code"], "admission_revoked");
    assert_eq!(outcome.result["format_error"], false);
    assert_eq!(outcome.result["scripts"], json!([]));
    assert_eq!(outcome.result["not_started"][0]["status"], "not_started");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revocation_after_file_lock_wait_is_loaded_at_actual_root_admission() {
    for write in [false, true] {
        let (dir, host) = deadline_fixture();
        fs::write(dir.path().join("doc"), "old").unwrap();
        let host = Arc::new(host);
        let first = host
            .prepare(Uuid::new_v4(), "file.read", json!({"path":"doc"}))
            .unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let first_host = host.clone();
        let first_job = tokio::spawn(async move {
            first_host
                .execute(
                    first,
                    CancellationToken::new(),
                    Box::new(move || {
                        started_tx.send(()).unwrap();
                        release_rx
                            .recv_timeout(Duration::from_secs(10))
                            .map_err(|_| ToolError::new("test_gate_timeout", false))?;
                        Ok(())
                    }),
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(3), started_rx)
            .await
            .unwrap()
            .unwrap();
        let (name, args) = if write {
            (
                "file.write",
                json!({"path":"doc","content":"no","expected_sha256":hash(b"old")}),
            )
        } else {
            ("file.read", json!({"path":"doc"}))
        };
        let prepared = host.prepare(Uuid::new_v4(), name, args).unwrap();
        let starts = Arc::new(AtomicUsize::new(0));
        let token = CancellationToken::new();
        let revoked = Arc::new(AtomicBool::new(false));
        let not_after = std::time::Instant::now() + Duration::from_secs(5);
        let waiter = host.execute_with_deadline_and_revocation(
            prepared,
            token.clone(),
            counted(&starts, false),
            not_after,
            revoked.clone(),
        );
        tokio::pin!(waiter);
        // Poll through API entry until it waits on the held file lock.
        let pending = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(waiter.as_mut(), cx).is_pending())
        })
        .await;
        assert!(pending);
        assert!(!token.is_cancelled());
        assert!(std::time::Instant::now() < not_after);
        revoked.store(true, Ordering::Release);
        release_tx.send(()).unwrap();
        assert_eq!(first_job.await.unwrap().status, "completed");
        let outcome = waiter.await;
        assert_eq!(starts.load(Ordering::SeqCst), 0);
        assert_eq!(outcome.status, "failed");
        assert_eq!(outcome.effect, "none");
        assert_eq!(outcome.result["code"], "admission_revoked");
        assert_eq!(outcome.result["format_error"], false);
        assert!(outcome.artifacts.is_empty());
        assert_eq!(fs::read(dir.path().join("doc")).unwrap(), b"old");
        assert_eq!(entries(dir.path()), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revocation_preserves_completed_script_output_assets() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = settings();
    settings.preview_bytes = 4;
    let mut host = ToolHost::new(dir.path(), settings).unwrap();
    let (hook, reached, release) = spawn_gate(&mut host, 1);
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[
                {"executor":"printf","args":["abcdefgh"]},
                {"executor":"printf","args":["must-not-run"]}]}),
        )
        .unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let start = counted(&starts, false);
    let revoked = Arc::new(AtomicBool::new(false));
    let worker_revoked = revoked.clone();
    let token = CancellationToken::new();
    let worker_token = token.clone();
    let not_after = std::time::Instant::now() + Duration::from_secs(5);
    let job = tokio::spawn(async move {
        host.execute_with_deadline_and_revocation(
            prepared,
            worker_token,
            start,
            not_after,
            worker_revoked,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), reached)
        .await
        .unwrap()
        .unwrap();
    assert!(!token.is_cancelled());
    assert!(std::time::Instant::now() < not_after);
    revoked.store(true, Ordering::Release);
    release.send(()).unwrap();
    let outcome = job.await.unwrap();
    assert_eq!(*hook.spawned.lock().unwrap(), vec![0]);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.effect, "confirmed");
    assert_eq!(outcome.result["code"], "admission_revoked");
    assert_eq!(outcome.result["scripts"].as_array().unwrap().len(), 1);
    assert_eq!(outcome.result["scripts"][0]["reaped"], true);
    assert_eq!(outcome.result["scripts"][0]["stdout"]["preview"], "abcd");
    assert_eq!(outcome.artifacts.len(), 1);
    assert_eq!(outcome.artifacts[0].bytes, b"abcdefgh");
    assert_assets(&outcome);
    assert_eq!(
        outcome.result["scripts"][0]["stdout"]["artifact"]["sha256"],
        outcome.artifacts[0].sha256
    );
    assert_eq!(
        outcome.result["not_started"][0]["code"],
        "admission_revoked"
    );
}

#[tokio::test]
async fn healthy_revocation_flag_cannot_grant_root_admission() {
    let (dir, mut host) = deadline_fixture();
    let (hook, _reached, _release) = spawn_gate(&mut host, usize::MAX);
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"touch","args":["marker"]}]}),
        )
        .unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let outcome = host
        .execute_with_deadline_and_revocation(
            prepared,
            CancellationToken::new(),
            counted(&starts, true),
            std::time::Instant::now() + Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
        )
        .await;
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(hook.spawned.lock().unwrap().is_empty());
    assert!(!dir.path().join("marker").exists());
    assert_eq!(outcome.effect, "none");
    assert_eq!(outcome.result["code"], "admission_rejected");
}

#[tokio::test]
async fn revocation_api_retains_shorter_running_timeout_and_unknown_effect() {
    let (_dir, host) = deadline_fixture();
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[{"executor":"sleep","args":["30"]}],"timeout_ms":100}),
        )
        .unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let token = CancellationToken::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        host.execute_with_deadline_and_revocation(
            prepared,
            token.clone(),
            counted(&starts, false),
            std::time::Instant::now() + Duration::from_secs(5),
            Arc::new(AtomicBool::new(false)),
        ),
    )
    .await
    .expect("the shorter tool timeout must still win");
    assert!(!token.is_cancelled());
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.result["code"], "timeout");
    assert_eq!(outcome.result["scripts"][0]["reaped"], true);
    assert_eq!(outcome.status, "unknown");
    assert_eq!(outcome.effect, "unknown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revocation_does_not_mask_shorter_timeout_at_b_guard() {
    let (dir, mut host) = deadline_fixture();
    let (hook, reached, release) = spawn_gate(&mut host, 1);
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[
                    {"executor":"touch","args":["a-marker"]},
                    {"executor":"touch","args":["b-marker"]}],"timeout_ms":1000}),
        )
        .unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let start = counted(&starts, false);
    let token = CancellationToken::new();
    let worker_token = token.clone();
    let revoked = Arc::new(AtomicBool::new(false));
    let worker_revoked = revoked.clone();
    let not_after = std::time::Instant::now() + Duration::from_secs(5);
    let job = tokio::spawn(async move {
        host.execute_with_deadline_and_revocation(
            prepared,
            worker_token,
            start,
            not_after,
            worker_revoked,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), reached)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*hook.spawned.lock().unwrap(), vec![0]);
    assert!(dir.path().join("a-marker").exists());
    // The batch clock started before this gate. Let only its tighter budget
    // expire, then set revocation too; neither condition needs a watcher.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(std::time::Instant::now() < not_after);
    assert!(!token.is_cancelled());
    revoked.store(true, Ordering::Release);
    release.send(()).unwrap();
    let outcome = job.await.unwrap();
    assert!(!token.is_cancelled());
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(*hook.spawned.lock().unwrap(), vec![0]);
    assert!(!dir.path().join("b-marker").exists());
    assert_eq!(outcome.status, "failed");
    assert_eq!(outcome.effect, "confirmed");
    assert_eq!(outcome.result["code"], "timeout");
    assert_eq!(outcome.result["format_error"], false);
    assert_eq!(outcome.result["scripts"].as_array().unwrap().len(), 1);
    assert_eq!(outcome.result["scripts"][0]["exit_code"], 0);
    assert_eq!(outcome.result["scripts"][0]["reaped"], true);
    assert_eq!(
        outcome.result["not_started"],
        json!([
            {"ordinal":1,"status":"not_started","code":"timeout"}])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deadline_between_scripts_keeps_a_and_never_spawns_b() {
    let (dir, mut host) = deadline_fixture();
    let (hook, reached, release) = spawn_gate(&mut host, 1);
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[
            {"executor":"touch","args":["a-marker"]},
            {"executor":"touch","args":["b-marker"]}]}),
        )
        .unwrap();
    let token = CancellationToken::new();
    let worker_token = token.clone();
    let starts = Arc::new(AtomicUsize::new(0));
    let start = counted(&starts, false);
    let not_after = std::time::Instant::now() + Duration::from_secs(2);
    let job = tokio::spawn(async move {
        host.execute_with_deadline(prepared, worker_token, start, not_after)
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), reached)
        .await
        .unwrap()
        .unwrap();
    // Reaching B's final guard proves A has been reaped and recorded already.
    assert!(dir.path().join("a-marker").exists());
    assert_eq!(*hook.spawned.lock().unwrap(), vec![0]);
    assert!(!dir.path().join("b-marker").exists());
    assert!(std::time::Instant::now() < not_after);
    tokio::time::sleep_until(tokio::time::Instant::from_std(not_after)).await;
    assert!(std::time::Instant::now() >= not_after);
    assert!(!token.is_cancelled());
    release.send(()).unwrap();
    let outcome = job.await.unwrap();
    assert!(!token.is_cancelled());
    assert_eq!(*hook.spawned.lock().unwrap(), vec![0]);
    assert!(!dir.path().join("b-marker").exists());
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.status, "failed");
    assert_eq!(outcome.effect, "confirmed");
    assert_eq!(outcome.result["code"], "timeout");
    assert_eq!(outcome.result["output_complete"], true);
    assert_eq!(outcome.result["scripts"].as_array().unwrap().len(), 1);
    assert_eq!(outcome.result["scripts"][0]["ordinal"], 0);
    assert_eq!(outcome.result["scripts"][0]["exit_code"], 0);
    assert_eq!(outcome.result["scripts"][0]["business_success"], true);
    assert_eq!(outcome.result["scripts"][0]["reaped"], true);
    assert_eq!(
        outcome.result["not_started"],
        json!([
            {"ordinal":1,"status":"not_started","code":"timeout"}])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deadline_at_first_spawn_guard_has_zero_admissions_and_markers() {
    let (dir, mut host) = deadline_fixture();
    let (hook, reached, release) = spawn_gate(&mut host, 0);
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[
            {"executor":"touch","args":["marker"]}]}),
        )
        .unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let start = counted(&starts, false);
    let token = CancellationToken::new();
    let worker_token = token.clone();
    let not_after = std::time::Instant::now() + Duration::from_secs(1);
    let job = tokio::spawn(async move {
        host.execute_with_deadline(prepared, worker_token, start, not_after)
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), reached)
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep_until(tokio::time::Instant::from_std(not_after)).await;
    assert!(std::time::Instant::now() >= not_after);
    release.send(()).unwrap();
    let outcome = job.await.unwrap();
    assert!(!token.is_cancelled());
    assert!(hook.spawned.lock().unwrap().is_empty());
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert!(!dir.path().join("marker").exists());
    assert_eq!(outcome.effect, "none");
    assert_eq!(outcome.result["scripts"], json!([]));
    assert_eq!(
        outcome.result["not_started"],
        json!([
            {"ordinal":0,"status":"not_started","code":"timeout"}])
    );
}

#[tokio::test]
async fn expired_deadline_entry_never_admits_reads_writes_or_commands() {
    let (dir, host) = deadline_fixture();
    fs::write(dir.path().join("binary"), [255, 254]).unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    for (name, args) in [
        ("file.read", json!({"path":"binary"})),
        (
            "file.write",
            json!({"path":"new","content":"no","create_new":true}),
        ),
        (
            "command.execute",
            json!({"scripts":[{"executor":"touch","args":["marker"]}]}),
        ),
    ] {
        let prepared = host.prepare(Uuid::new_v4(), name, args).unwrap();
        let token = CancellationToken::new();
        let outcome = host
            .execute_with_deadline(
                prepared,
                token.clone(),
                counted(&starts, false),
                std::time::Instant::now(),
            )
            .await;
        assert!(!token.is_cancelled());
        assert_eq!(outcome.result["code"], "timeout");
        assert_eq!(outcome.status, "failed");
        assert_eq!(outcome.effect, "none");
    }
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert!(!dir.path().join("new").exists());
    assert!(!dir.path().join("marker").exists());
    assert_eq!(entries(dir.path()), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_at_later_spawn_guard_preserves_completed_a() {
    let (dir, mut host) = deadline_fixture();
    let (hook, reached, release) = spawn_gate(&mut host, 1);
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[
            {"executor":"touch","args":["a-marker"]},
            {"executor":"touch","args":["b-marker"]}]}),
        )
        .unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let start = counted(&starts, false);
    let token = CancellationToken::new();
    let worker_token = token.clone();
    let job = tokio::spawn(async move {
        host.execute_with_deadline(
            prepared,
            worker_token,
            start,
            std::time::Instant::now() + Duration::from_secs(5),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), reached)
        .await
        .unwrap()
        .unwrap();
    token.cancel();
    release.send(()).unwrap();
    let outcome = job.await.unwrap();
    assert_eq!(outcome.status, "cancelled");
    assert_eq!(outcome.effect, "confirmed");
    assert_eq!(outcome.result["scripts"].as_array().unwrap().len(), 1);
    assert_eq!(outcome.result["scripts"][0]["exit_code"], 0);
    assert_eq!(outcome.result["not_started"][0]["code"], "cancelled");
    assert_eq!(*hook.spawned.lock().unwrap(), vec![0]);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(dir.path().join("a-marker").exists());
    assert!(!dir.path().join("b-marker").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deadline_while_file_lock_is_held_never_consumes_waiter_start() {
    let (dir, host) = deadline_fixture();
    let host = Arc::new(host);
    fs::write(dir.path().join("doc"), "old").unwrap();
    let first = host
        .prepare(
            Uuid::new_v4(),
            "file.write",
            json!({
            "path":"doc","content":"first","expected_sha256":hash(b"old")}),
        )
        .unwrap();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let first_host = host.clone();
    let first_job = tokio::spawn(async move {
        first_host
            .execute(
                first,
                CancellationToken::new(),
                Box::new(move || {
                    started_tx.send(()).unwrap();
                    release_rx
                        .recv_timeout(Duration::from_secs(10))
                        .map_err(|_| ToolError::new("test_gate_timeout", false))?;
                    Ok(())
                }),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), started_rx)
        .await
        .unwrap()
        .unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    for (name, args) in [
        ("file.read", json!({"path":"doc"})),
        (
            "file.write",
            json!({"path":"doc","content":"second","expected_sha256":hash(b"old")}),
        ),
    ] {
        let prepared = host.prepare(Uuid::new_v4(), name, args).unwrap();
        let token = CancellationToken::new();
        let outcome = host
            .execute_with_deadline(
                prepared,
                token.clone(),
                counted(&starts, false),
                std::time::Instant::now() + Duration::from_millis(100),
            )
            .await;
        assert!(!token.is_cancelled());
        assert_eq!(outcome.result["code"], "timeout");
        assert_eq!(outcome.effect, "none");
    }
    assert_eq!(starts.load(Ordering::SeqCst), 0);
    assert_eq!(fs::read(dir.path().join("doc")).unwrap(), b"old");
    release_tx.send(()).unwrap();
    let first_result = first_job.await.unwrap();
    assert_eq!(first_result.status, "completed");
    assert_eq!(first_result.effect, "confirmed");
    assert_eq!(fs::read(dir.path().join("doc")).unwrap(), b"first");
}

#[tokio::test]
async fn deadline_api_running_timeout_remains_unknown_and_reaped() {
    let (_dir, host) = deadline_fixture();
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[
            {"executor":"sleep","args":["30"]}]}),
        )
        .unwrap();
    let starts = Arc::new(AtomicUsize::new(0));
    let token = CancellationToken::new();
    let outcome = host
        .execute_with_deadline(
            prepared,
            token.clone(),
            counted(&starts, false),
            std::time::Instant::now() + Duration::from_secs(1),
        )
        .await;
    assert!(!token.is_cancelled());
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.result["code"], "timeout");
    assert_eq!(outcome.result["scripts"][0]["reaped"], true);
    assert_eq!(outcome.status, "unknown");
    assert_eq!(outcome.effect, "unknown");
}

#[tokio::test]
async fn deadline_api_does_not_extend_shorter_tool_timeout() {
    let (_dir, host) = deadline_fixture();
    let prepared = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[
            {"executor":"sleep","args":["30"]}],"timeout_ms":100}),
        )
        .unwrap();
    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        host.execute_with_deadline(
            prepared,
            CancellationToken::new(),
            allow(),
            std::time::Instant::now() + Duration::from_secs(5),
        ),
    )
    .await
    .expect("the shorter tool timeout must win over the turn deadline");
    assert_eq!(outcome.result["code"], "timeout");
    assert_eq!(outcome.result["scripts"][0]["reaped"], true);
    assert_eq!(outcome.status, "unknown");
    assert_eq!(outcome.effect, "unknown");
}

#[tokio::test]
async fn successful_batch_admits_only_once() {
    let (_d, host) = fixture();
    let p = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[
            {"executor":"printf","args":["one"]}, {"executor":"printf","args":["two"]}]}),
        )
        .unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let outcome = host
        .execute(p, CancellationToken::new(), counted(&count, false))
        .await;
    assert_eq!(outcome.result["business_success"], true);
    assert_eq!(outcome.result["scripts"].as_array().unwrap().len(), 2);
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn stdout_stderr_assets_have_exact_hashes() {
    let d = tempfile::tempdir().unwrap();
    let mut s = settings();
    s.preview_bytes = 4;
    let host = ToolHost::new(d.path(), s).unwrap();
    let outcome = execute(
        &host,
        "command.execute",
        shell("printf abcdefghijkl; printf mnopqrstuvwx >&2"),
    )
    .await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.artifacts.len(), 2);
    assert_assets(&outcome);
    assert_eq!(outcome.result["scripts"][0]["stdout"]["preview"], "abcd");
    assert_eq!(outcome.result["scripts"][0]["stderr"]["preview"], "mnop");
    assert_eq!(outcome.result["output_complete"], true);
    for stream in ["stdout", "stderr"] {
        assert_eq!(outcome.result["scripts"][0][stream]["complete"], true);
        assert_eq!(
            outcome.result["scripts"][0][stream]["preview_truncated"],
            true
        );
        let reference = &outcome.result["scripts"][0][stream]["artifact"];
        assert!(
            outcome
                .artifacts
                .iter()
                .any(|a| reference["sha256"] == a.sha256 && reference["bytes"] == a.bytes.len())
        );
    }
}

#[tokio::test]
async fn output_budget_bounds_both_pipes_without_killing_the_command() {
    let d = tempfile::tempdir().unwrap();
    let mut s = settings();
    s.preview_bytes = 16;
    s.max_output_bytes = 256;
    let host = ToolHost::new(d.path(), s).unwrap();
    let outcome = execute(&host, "command.execute", shell(r#"i=0; while [ "$i" -lt 2000 ]; do printf 0123456789abcdef; printf fedcba9876543210 >&2; i=$((i+1)); done; printf finished > done"#)).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.effect, "confirmed");
    assert_eq!(outcome.result["business_success"], true);
    assert_eq!(
        std::fs::read_to_string(d.path().join("done")).unwrap(),
        "finished"
    );
    assert_eq!(outcome.result["output_complete"], false);
    let script = &outcome.result["scripts"][0];
    assert_eq!(script["stdout_truncated"], true);
    assert_eq!(script["stderr_truncated"], true);
    assert_eq!(script["exit_code"], 0);
    let retained =
        script["stdout"]["bytes"].as_u64().unwrap() + script["stderr"]["bytes"].as_u64().unwrap();
    assert!(retained <= 256);
    assert_eq!(script["reaped"], true);
    assert!(
        outcome
            .artifacts
            .iter()
            .map(|a| a.bytes.len())
            .sum::<usize>()
            <= 256
    );
    assert_assets(&outcome);
}

#[tokio::test]
async fn a_full_log_budget_preserves_the_exit_code_and_remaining_script_evidence() {
    let d = tempfile::tempdir().unwrap();
    let mut s = settings();
    s.preview_bytes = 512;
    s.max_output_bytes = 512;
    let host = ToolHost::new(d.path(), s).unwrap();
    let outcome = execute(
        &host,
        "command.execute",
        json!({"scripts":[
            {"executor":"sh","args":["-c", "printf start; head -c 131072 /dev/zero | tr '\\000' x; printf finish"]},
            {"executor":"sh","args":["-c","printf failure >&2; exit 7"]},
            {"executor":"sh","args":["-c","touch unexpected"]}
        ]}),
    ).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.effect, "confirmed");
    assert_eq!(outcome.result["business_success"], false);
    assert_eq!(outcome.result["output_complete"], false);
    let scripts = &outcome.result["scripts"];
    let preview = scripts[0]["stdout"]["preview"].as_str().unwrap();
    assert!(preview.len() <= 512 && preview.starts_with("start") && preview.ends_with("finish"));
    assert_eq!(scripts[0]["stdout"]["complete"], false);
    assert_eq!(scripts[0]["stderr"]["complete"], true);
    assert_eq!(scripts[1]["exit_code"], 7);
    assert_eq!(scripts[1]["stderr_truncated"], true);
    assert_eq!(scripts[1]["stderr"]["bytes"], 0);
    assert_eq!(outcome.result["not_started"][0]["ordinal"], 2);
    assert!(!d.path().join("unexpected").exists());
}

#[tokio::test]
async fn timeout_reaps_owned_process_and_does_not_kill_unrelated_process() {
    let (_d, host) = fixture();
    let mut unrelated = tokio::process::Command::new("/bin/sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let outcome = execute(
        &host,
        "command.execute",
        json!({"scripts":[{"executor":"sh","args":["-c","exec /bin/sleep 30"]}],"timeout_ms":100}),
    )
    .await;
    let survived = unrelated.try_wait().unwrap().is_none();
    unrelated.kill().await.unwrap();
    unrelated.wait().await.unwrap();
    assert!(survived);
    assert_eq!(outcome.result["code"], "timeout");
    assert_eq!(outcome.status, "unknown");
    assert_eq!(outcome.effect, "unknown");
    assert_eq!(outcome.result["scripts"][0]["reaped"], true);
}

#[tokio::test]
async fn immediate_cancel_after_spawn_stops_owned_group_and_next_script() {
    let (d, host) = fixture();
    let p = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            json!({"scripts":[
            {"executor":"sh","args":["-c","printf started > started; /bin/sleep 30 & wait"]},
            {"executor":"sh","args":["-c","printf no > later"]}]}),
        )
        .unwrap();
    let token = CancellationToken::new();
    let cancellation = token.clone();
    let marker = d.path().join("started");
    let count = Arc::new(AtomicUsize::new(0));
    let (outcome, ()) = tokio::join!(host.execute(p, token, counted(&count, false)), async move {
        wait_for(&marker).await;
        cancellation.cancel();
    });
    assert_eq!(outcome.status, "cancelled");
    assert_eq!(outcome.effect, "unknown");
    assert_eq!(outcome.result["scripts"][0]["reaped"], true);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert!(!d.path().join("later").exists());
}

#[tokio::test]
async fn descendants_holding_pipes_are_bounded_by_batch_timeout() {
    let (_d, host) = fixture();
    let outcome = execute(
        &host,
        "command.execute",
        json!({"scripts":[
            {"executor":"sh","args":["-c","/bin/sleep 30 & exit 0"]}],"timeout_ms":100}),
    )
    .await;
    assert_eq!(outcome.result["code"], "timeout");
    assert_eq!(outcome.result["scripts"][0]["reaped"], true);
    assert_eq!(outcome.effect, "unknown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_while_target_lock_is_held_does_not_consume_start() {
    let (d, host) = fixture();
    let host = Arc::new(host);
    fs::write(d.path().join("doc"), "old").unwrap();
    let first = host
        .prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"doc","content":"first","expected_sha256":hash(b"old")}),
        )
        .unwrap();
    let second = host
        .prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"doc","content":"second","expected_sha256":hash(b"old")}),
        )
        .unwrap();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let first_host = host.clone();
    let first_job = tokio::spawn(async move {
        first_host
            .execute(
                first,
                CancellationToken::new(),
                Box::new(move || {
                    let _ = started_tx.send(());
                    release_rx
                        .recv_timeout(Duration::from_secs(3))
                        .map_err(|_| ToolError::new("test_gate_timeout", false))?;
                    Ok(())
                }),
            )
            .await
    });
    started_rx.await.unwrap();
    let token = CancellationToken::new();
    let stop = token.clone();
    let count = Arc::new(AtomicUsize::new(0));
    let (outcome, ()) = tokio::join!(
        host.execute(second, token, counted(&count, false)),
        async move {
            tokio::task::yield_now().await;
            stop.cancel();
        }
    );
    release_tx.send(()).unwrap();
    let first_result = first_job.await.unwrap();
    assert_eq!(outcome.status, "cancelled");
    assert_eq!(outcome.effect, "none");
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(first_result.status, "completed");
    assert_eq!(fs::read(d.path().join("doc")).unwrap(), b"first");
}

#[tokio::test]
async fn admission_time_external_replacement_is_not_overwritten() {
    let (d, host) = fixture();
    fs::write(d.path().join("doc"), "old").unwrap();
    let p = host
        .prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"doc","content":"tool","expected_sha256":hash(b"old")}),
        )
        .unwrap();
    let root = d.path().to_path_buf();
    let outcome = host
        .execute(
            p,
            CancellationToken::new(),
            Box::new(move || {
                fs::rename(root.join("doc"), root.join("previous")).unwrap();
                fs::write(root.join("doc"), "external").unwrap();
                Ok(())
            }),
        )
        .await;
    assert_eq!(outcome.result["code"], "conflict");
    assert_eq!(fs::read(d.path().join("doc")).unwrap(), b"external");
    let p = host
        .prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"new","content":"tool","create_new":true}),
        )
        .unwrap();
    let root = d.path().to_path_buf();
    let outcome = host
        .execute(
            p,
            CancellationToken::new(),
            Box::new(move || {
                fs::write(root.join("new"), "external-create").unwrap();
                Ok(())
            }),
        )
        .await;
    assert_eq!(outcome.result["code"], "conflict");
    assert_eq!(fs::read(d.path().join("new")).unwrap(), b"external-create");
    assert_eq!(entries(d.path()), 3);
}

#[tokio::test]
async fn root_alias_absolute_paths_work_but_relocated_cwd_is_rejected() {
    let outer = tempfile::tempdir().unwrap();
    let real = outer.path().join("real");
    let alias = outer.path().join("alias");
    fs::create_dir(&real).unwrap();
    fs::write(real.join("doc"), "safe").unwrap();
    symlink("real", &alias).unwrap();
    let host = ToolHost::new(&alias, settings()).unwrap();
    let read = execute(
        &host,
        "file.read",
        json!({"path":alias.join("doc").to_str().unwrap()}),
    )
    .await;
    assert_eq!(read.status, "completed");
    assert_eq!(read.result["preview"], "safe");
    let p = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            shell("printf no > marker"),
        )
        .unwrap();
    let moved = outer.path().join("moved");
    fs::rename(&real, &moved).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let result = host
        .execute(p, CancellationToken::new(), counted(&count, false))
        .await;
    assert_eq!(result.status, "failed");
    assert_eq!(result.effect, "none");
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert!(!moved.join("marker").exists());
}

#[tokio::test]
async fn help_is_registered_only_and_debug_does_not_reveal_raw_arguments() {
    let (_d, host) = fixture();
    let p = host
        .prepare(
            Uuid::new_v4(),
            "command.execute",
            shell("printf FAKE_KEY_not_a_real_secret"),
        )
        .unwrap();
    assert!(!format!("{p:?}").contains("FAKE_KEY"));
    let error = ToolError::new("admission_rejected", false);
    assert_eq!(error.to_string(), "tool error: admission_rejected");
    let outcome = execute(&host, "help", json!({"names":["file.read"]})).await;
    assert_eq!(outcome.result["tools"].as_array().unwrap().len(), 1);
    assert_eq!(outcome.result["tools"][0]["function"]["name"], "file.read");
}

#[test]
fn tool_settings_validation_is_shared_and_bounded() {
    let valid = settings();
    assert!(valid.validate().is_ok());

    let mut bad = valid.clone();
    bad.timeout_ms = 0;
    assert!(bad.validate().is_err());
    bad.timeout_ms = 300_001;
    assert!(bad.validate().is_err());
    let mut bad = valid.clone();
    bad.preview_bytes = 0;
    assert!(bad.validate().is_err());
    let mut bad = valid.clone();
    bad.preview_bytes = bad.max_output_bytes + 1;
    assert!(bad.validate().is_err());
    let mut bad = valid.clone();
    bad.max_output_bytes = 16 * 1024 * 1024 + 1;
    assert!(bad.validate().is_err());
    let mut bad = valid.clone();
    bad.max_file_bytes = 0;
    assert!(bad.validate().is_err());
    bad.max_file_bytes = 64 * 1024 * 1024 + 1;
    assert!(bad.validate().is_err());

    let mut bad = valid.clone();
    bad.executors.insert(
        "bad name!".into(),
        ExecutorSpec {
            program: "/bin/sh".into(),
            env_allowlist: vec![],
        },
    );
    assert!(bad.validate().is_err());

    for (name, spec) in [
        (
            "relative",
            ExecutorSpec {
                program: "sh".into(),
                env_allowlist: vec![],
            },
        ),
        (
            "nul",
            ExecutorSpec {
                program: std::path::PathBuf::from("/bin/with\0nul"),
                env_allowlist: vec![],
            },
        ),
        (
            "empty",
            ExecutorSpec {
                program: std::path::PathBuf::new(),
                env_allowlist: vec![],
            },
        ),
        (
            "env",
            ExecutorSpec {
                program: "/bin/sh".into(),
                env_allowlist: vec!["BAD-NAME".into()],
            },
        ),
    ] {
        let mut bad = valid.clone();
        bad.executors.insert(name.into(), spec);
        assert!(bad.validate().is_err(), "{name}");
    }
}

#[test]
fn discovered_executors_appear_in_command_schema_without_overwriting_explicit() {
    let mut settings = ToolSettings::default();
    settings.executors.insert(
        "sh".into(),
        ExecutorSpec {
            program: "/bin/sh".into(),
            env_allowlist: Vec::new(),
        },
    );
    let sources = crate::tools::discovery::merge_discovered(
        &mut settings,
        vec![
            crate::tools::discovery::DiscoveredExecutor {
                name: "python3".into(),
                program: "/usr/bin/python3".into(),
            },
            crate::tools::discovery::DiscoveredExecutor {
                name: "sh".into(),
                program: "/discovered/sh".into(),
            },
        ],
    );
    assert_eq!(settings.executors["sh"].program, Path::new("/bin/sh"));
    assert_eq!(sources["sh"], "explicit");
    assert_eq!(sources["python3"], "detected");
    let definitions = definitions_for(&settings);
    let command = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == "command.execute")
        .unwrap();
    let enum_values = command["function"]["parameters"]["properties"]["scripts"]["items"]
        ["properties"]["executor"]["enum"]
        .as_array()
        .unwrap();
    assert!(enum_values.contains(&json!("sh")));
    assert!(enum_values.contains(&json!("python3")));
}

#[test]
fn command_and_job_definitions_explain_linux_bash_boundaries() {
    let definitions = definitions_for(&settings());
    let function = |name: &str| {
        &definitions
            .iter()
            .find(|definition| definition["function"]["name"] == name)
            .unwrap()["function"]
    };
    let command = function("command.execute");
    let description = command["description"].as_str().unwrap();
    for guidance in [
        "fresh /tmp per script",
        "read-only uses a filtered project view",
        "Workspace-write provides a writable project mount",
        "clean explicit child cwd may be mounted alone",
        "Use cwd=. for Git branches and commits",
        "without the root .git",
        "fails without host fallback",
        "mounted at /workspace",
        "cwd to a workspace-relative directory",
        "use paths relative to that cwd",
        "do not cd to a host absolute path",
        "Native file tools take workspace-relative paths",
        "Unknown shell shapes are not auto-approved by workspace rules",
    ] {
        assert!(description.contains(guidance), "missing {guidance}");
    }
    let job = function("job.start");
    let description = job["description"].as_str().unwrap();
    assert!(description.contains("command_execute policy"));
    assert!(description.contains("Bash /workspace"));
    assert!(description.contains("Sandbox loopback is private"));
    assert_eq!(
        command["parameters"]["properties"]["timeout_ms"]["maximum"],
        300_000
    );
    assert_eq!(
        job["parameters"]["properties"]["timeout_ms"]["maximum"],
        1_800_000
    );
    assert_eq!(
        command["parameters"]["properties"]["scripts"]["items"]["properties"]["timeout_ms"]["maximum"],
        300_000
    );
    assert_eq!(
        job["parameters"]["properties"]["scripts"]["items"]["properties"]["timeout_ms"]["maximum"],
        1_800_000
    );
    let normalized_cmd = command["parameters"].clone();
    let normalized_job = job["parameters"].clone();
    assert_eq!(normalized_cmd["required"], json!(["description"]));
    assert_eq!(normalized_job["required"], normalized_cmd["required"]);
    assert_eq!(
        normalized_cmd["properties"]["escalate"]["enum"],
        json!(["network", "host", "host_once"])
    );
    assert_eq!(
        normalized_job["properties"]["escalate"]["enum"],
        json!(["network", "host"])
    );
    for field in ["executor", "args", "cwd", "env", "command", "justification"] {
        assert_eq!(
            normalized_cmd["properties"][field],
            normalized_job["properties"][field]
        );
    }
    let batch = |p: &Value| p["properties"]["scripts"]["items"]["required"].clone();
    assert_eq!(batch(&normalized_job), batch(&normalized_cmd));
}

#[path = "search_tests.rs"]
mod search_tests;
