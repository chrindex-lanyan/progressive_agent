use super::*;

#[test]
fn git_diff_argument_errors_use_the_visible_tool_schema() {
    let tools = wire_definitions(vec![crate::tools::git_diff::definition()]);
    for args in [
        json!({"head":"HEAD"}),
        json!({"base":"main","group":"staged"}),
        json!({"path":"../file"}),
        json!({"hunk":1}),
        json!({"path":"a","offset":3,"hunk":1}),
        json!({"path":"a","hunk":0}),
    ] {
        let slot = call_slots(&calls(&[("query", "git_diff", args.clone())]).1)
            .unwrap()
            .remove(0);
        let error = crate::tools::git_diff::parse(&args).unwrap_err();
        let result = tool_loop::preparation_result(&slot, &error, Some(&tools));
        assert!(result["hint"].as_str().unwrap().contains("git_diff"));
        if args.get("hunk").is_some() {
            assert!(result["hint"].as_str().unwrap().contains("hunk"));
        }
        assert!(tool_loop::preparation_result(&slot, &error, Some(&[]))["hint"].is_null());
    }
}

#[test]
fn feedback_only_names_visible_tools_and_leaves_ambiguous_choices_open() {
    let tool = |name: &str, fields: &[&str]| json!({"function":{"name":name,"parameters":{"required":fields}}});
    let read = tool("file_read", &["path"]);
    let web = tool("web_read", &["url"]);
    for code in ["unknown_tool", "member_tool_unsupported"] {
        let hidden = tool_loop::format_hint("execute", code, &[]).unwrap();
        assert!(!hidden.contains("command_execute"));
        let single = tool_loop::format_hint("read", code, std::slice::from_ref(&read)).unwrap();
        assert!(single.contains("file_read") && single.contains("path"));
        assert!(!single.contains("web_read"));
        let many = tool_loop::format_hint("read", code, &[read.clone(), web.clone()]).unwrap();
        assert!(many.contains("file_read(path)") && many.contains("web_read(url)"));
        assert!(!many.contains("Example"));
        for (name, wire) in [
            ("write_content", "file_write"),
            ("edit", "file_edit"),
            ("list", "file_list"),
        ] {
            let hint = tool_loop::format_hint(name, code, &[tool(wire, &["path"])]).unwrap();
            assert!(hint.contains(wire) && hint.contains("path"));
        }
    }
}

#[test]
fn local_and_remote_file_version_errors_suggest_the_same_fix() {
    let tools = [json!({"function":{"name":"file_write","parameters":{}}})];
    for code in [
        "expected_sha256_required",
        "missing_expected_sha256",
        "create_with_version",
        "invalid_sha256",
    ] {
        assert!(tool_loop::has_format_hint(code));
        let hint = tool_loop::format_hint("file.write", code, &tools).unwrap();
        assert!(hint.contains("expected_sha256") && hint.contains("create_new=true"));
        assert_eq!(tool_loop::format_hint("file.write", code, &[]), None);
    }
}

#[test]
fn observed_versions_are_scoped_to_matching_calls_and_preserve_explicit_hashes() {
    let hash = "a".repeat(64);
    let read = json!({"role":"assistant","tool_calls":[{"id":"read","function":{"name":"file_read","arguments":"{\"path\":\"one.txt\"}"}}]});
    let receipt = json!({"role":"tool","tool_call_id":"read","content":json!({"status":"completed","result":{"sha256":hash}}).to_string()});
    let versions =
        tool_loop::visible_versions(&[read.clone(), receipt.clone()], Uuid::new_v4()).files;
    let mut observed = json!({"path":"one.txt"});
    tool_loop::supply_file_defaults("file.edit", &mut observed, &versions);
    assert_eq!(observed["expected_sha256"], hash);
    for mut args in [
        json!({"path":"one.txt","expected_sha256":"other"}),
        json!({"path":"two.txt"}),
    ] {
        let original = args.clone();
        tool_loop::supply_file_defaults("file.edit", &mut args, &versions);
        assert_eq!(args, original);
    }
    let unrelated = json!({"role":"assistant","tool_calls":[{"id":"read","function":{"name":"web_read","arguments":"{}"}}]});
    assert!(
        tool_loop::visible_versions(&[read, unrelated, receipt], Uuid::new_v4())
            .files
            .is_empty()
    );
}

#[tokio::test]
async fn implicit_file_versions_use_delivered_reads_and_never_guess_replacements() {
    let path = "doc.txt";
    let f = fixture(
        vec![
            calls(&[("new", "file.write", json!({"path":path,"content":"before"}))]),
            calls(&[("read", "file.read", json!({"path":path}))]),
            calls(&[(
                "edit",
                "file.edit",
                json!({"path":path,"edits":[{"old":"before","new":"after"}]}),
            )]),
            calls(&[(
                "overwrite",
                "file.write",
                json!({"path":path,"content":"lost"}),
            )]),
            text("Done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let codes = history
        .iter()
        .filter(|e| e.kind == "tool.result")
        .map(|e| {
            let m = message_from(&f.runtime.store.lock().unwrap(), e).unwrap();
            serde_json::from_str::<Value>(m["content"].as_str().unwrap()).unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(codes.len(), 4);
    assert_eq!(codes[2]["status"], "completed", "{codes:?}");
    assert_eq!(codes[3]["status"], "failed");
    assert_eq!(
        std::fs::read_to_string(f.workspace.join(path)).unwrap(),
        "after"
    );
}

#[tokio::test]
async fn same_step_edits_keep_the_observed_version_and_recover_after_a_read() {
    let edit = |old: &str, new: &str| json!({"path":"doc.txt","edits":[{"old":old,"new":new}]});
    let f = fixture(
        vec![
            calls(&[(
                "new",
                "file.write",
                json!({"path":"doc.txt","content":"abc"}),
            )]),
            calls(&[
                ("first", "file.edit", edit("a", "A")),
                ("second", "file.edit", edit("b", "B")),
            ]),
            calls(&[("stale", "file.edit", edit("b", "B"))]),
            calls(&[("read", "file.read", json!({"path":"doc.txt"}))]),
            calls(&[(
                "remaining",
                "file.edit",
                json!({"path":"doc.txt","edits":[{"old":"b","new":"B"},{"old":"c","new":"C"}]}),
            )]),
            text("Done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let results: Vec<Value> = events(&f)
        .await
        .iter()
        .filter(|e| e.kind == "tool.result")
        .map(|e| {
            let msg = message_from(&f.runtime.store.lock().unwrap(), e).unwrap();
            serde_json::from_str(msg["content"].as_str().unwrap()).unwrap()
        })
        .collect();
    assert_eq!(results.len(), 6);
    assert_eq!(results[2]["result"]["code"], "conflict");
    assert_eq!(results[2]["effect"], "none");
    assert_eq!(results[3]["result"]["code"], "file_version_unavailable");
    assert!(
        results[3]["result"]["hint"]
            .as_str()
            .unwrap()
            .contains("file_read")
    );
    assert_eq!(results[4]["result"]["preview"], "Abc");
    assert_eq!(results[5]["status"], "completed");
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("doc.txt")).unwrap(),
        "ABC"
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn empty_board_is_writable_once_without_a_hash() {
    for read_first in [false, true] {
        let mut replies = vec![];
        if read_first {
            replies.push(calls(&[(
                "read",
                "file.read",
                json!({"path":"@blackboard.md"}),
            )]));
        }
        replies.extend([
            calls(&[(
                "first",
                "file.write",
                json!({"path":"@blackboard.md","content":"goal"}),
            )]),
            calls(&[(
                "again",
                "file.write",
                json!({"path":"@blackboard.md","content":"overwrite"}),
            )]),
            text("Done"),
        ]);
        let f = fixture(replies, RuntimeSettings::default()).await;
        f.runtime
            .store
            .lock()
            .unwrap()
            .set_blackboard_mode(f.session, true)
            .unwrap();
        submit(&f).await;
        done(&f).await;
        assert_eq!(
            f.runtime
                .store
                .lock()
                .unwrap()
                .read_blackboard_file(f.session)
                .unwrap(),
            "goal"
        );
    }
}

#[tokio::test]
async fn read_with_file_arguments_suggests_the_visible_tool_without_dispatch() {
    let f = fixture(
        vec![
            calls(&[("short", "read", json!({"file_read":"tests/xmake.lua"}))]),
            text("Done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    assert!(!history.iter().any(|e| e.kind == "tool.started"));
    let receipt = history.iter().find(|e| e.kind == "tool.result").unwrap();
    let rejected: Value =
        serde_json::from_str(receipt.payload["message"]["content"].as_str().unwrap()).unwrap();
    assert_eq!(rejected["effect"], "none");
    assert_eq!(rejected["result"]["code"], "unknown_tool");
    let hint = rejected["result"]["hint"].as_str().unwrap();
    assert!(
        hint.contains("file_read") && hint.contains("path"),
        "{hint}"
    );
    assert!(
        !hint.contains("job_read") && !hint.contains("xmake.lua"),
        "{hint}"
    );
}

#[tokio::test]
async fn short_write_is_rejected_then_the_exact_call_creates_one_file() {
    for remote in [false, true] {
        let args = json!({"path":"new.txt","content":"one write"});
        let mut f = fixture(
            vec![
                calls(&[("short", "write", args.clone())]),
                calls(&[("correct", "file.write", args)]),
                text("Done"),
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
            None
        };
        submit(&f).await;
        done(&f).await;
        let history = events(&f).await;
        let receipts: Vec<_> = history.iter().filter(|e| e.kind == "tool.result").collect();
        assert_eq!(receipts.len(), 2);
        let result = |event| {
            let message = message_from(&f.runtime.store.lock().unwrap(), event).unwrap();
            serde_json::from_str::<Value>(message["content"].as_str().unwrap()).unwrap()
        };
        let rejected = result(receipts[0]);
        assert_eq!(rejected["effect"], "none");
        assert_eq!(rejected["result"]["code"], "unknown_tool");
        assert!(
            rejected["result"]["hint"]
                .as_str()
                .unwrap()
                .contains("file_write")
        );
        assert_eq!(
            history.iter().filter(|e| e.kind == "tool.started").count(),
            1
        );
        assert_eq!(result(receipts[1])["status"], "completed");
        if let Some(supervisor) = supervisor {
            supervisor.shutdown().await;
        } else {
            assert_eq!(
                std::fs::read_to_string(f.workspace.join("new.txt")).unwrap(),
                "one write"
            );
        }
    }
}

#[tokio::test]
async fn invalid_ranges_search_and_job_arguments_get_actionable_feedback_on_both_backends() {
    for remote in [false, true] {
        let cases = [
            (
                "file.read",
                json!({"path":"unused","metadata_only":true,"start_line":1}),
                "invalid_range",
                "metadata_only",
            ),
            (
                "file.search",
                json!({"query":"[","mode":"regex"}),
                "invalid_regex",
                "mode=literal",
            ),
            (
                "job.read",
                json!({"job_id":"invalid"}),
                "invalid_arguments",
                "job_id=job.id",
            ),
            (
                "command.execute",
                json!({"executor":"sh","command":"echo sentinel","args":[]}),
                "mutually_exclusive_arguments",
                "args",
            ),
            (
                "job.start",
                json!({"scripts":[{"executor":"sh","command":"echo sentinel","args":["-c","pwd"]}]}),
                "mutually_exclusive_arguments",
                "args",
            ),
        ];
        let mut f = fixture(
            vec![
                calls(
                    &cases
                        .iter()
                        .map(|(name, args, _, _)| (*name, *name, args.clone()))
                        .collect::<Vec<_>>(),
                ),
                text("Done"),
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
            None
        };
        submit(&f).await;
        done(&f).await;
        let history = events(&f).await;
        assert!(!history.iter().any(|e| matches!(
            e.kind.as_str(),
            "tool.intent" | "tool.started" | "approval.requested"
        )));
        for (id, _, code, expected) in cases {
            let event = history
                .iter()
                .find(|e| e.kind == "tool.result" && e.payload["provider_tool_id"] == id)
                .unwrap();
            let message = message_from(&f.runtime.store.lock().unwrap(), event).unwrap();
            let body: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
            assert_eq!(body["result"]["code"], code, "{body}");
            assert_eq!(body["effect"], "none");
            if code == "mutually_exclusive_arguments" {
                assert_eq!(body["result"]["fields"], json!(["command", "args"]));
                assert_eq!(body["result"]["format_error"], true);
                assert!(!body.to_string().contains("sentinel"));
            }
            if id == "job.read" {
                let hint = body["result"]["hint"].as_str().unwrap();
                assert!(
                    hint.contains("timeout_ms=0") && hint.contains("job completion"),
                    "{hint}"
                );
            }
            assert!(
                body["result"]["hint"]
                    .as_str()
                    .is_some_and(|s| s.contains(expected)),
                "{body}"
            );
        }
        if let Some(supervisor) = supervisor {
            supervisor.shutdown().await;
        }
    }
}

#[tokio::test]
async fn malformed_commands_receive_feedback_without_dispatch_locally_and_over_ssh() {
    for remote in [false, true] {
        let mut f = fixture(
            vec![
                calls(&[
                    ("short", "execute", json!({"scripts":["-lc"]})),
                    ("bad", "command.execute", json!({"scripts":["-lc"]})),
                    (
                        "alias",
                        "exec_command",
                        json!({"executor":"sh","args":["-c","echo sentinel"]}),
                    ),
                ]),
                text("Done"),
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
            None
        };
        submit(&f).await;
        done(&f).await;
        let history = events(&f).await;
        assert!(!history.iter().any(|e| matches!(
            e.kind.as_str(),
            "tool.intent" | "tool.started" | "approval.requested"
        )));
        let receipts = history
            .iter()
            .filter(|e| e.kind == "tool.result")
            .collect::<Vec<_>>();
        assert_eq!(receipts.len(), 3);
        for event in receipts {
            let message = message_from(&f.runtime.store.lock().unwrap(), event).unwrap();
            let body: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
            assert_eq!(body["status"], "failed");
            assert_eq!(body["effect"], "none");
            assert_eq!(body["result"]["format_error"], true);
            let expected = if event.payload["provider_tool_id"] == "bad" {
                "invalid_arguments"
            } else {
                "unknown_tool"
            };
            assert_eq!(body["result"]["code"], expected);
            let hint = body["result"]["hint"].as_str().unwrap();
            assert!(
                hint.contains("command_execute")
                    && hint.contains("executor")
                    && hint.contains("args"),
                "{hint}"
            );
            assert!(!hint.contains("sentinel"));
            if remote {
                assert!(hint.contains(r#""executor":"sh""#), "{hint}");
            }
        }
        if let Some(supervisor) = supervisor {
            supervisor.shutdown().await;
        }
    }
}

#[tokio::test]
async fn remote_command_cwd_feedback_explains_the_root_without_starting_commands() {
    let mut f = fixture(
        vec![calls(&[
            ("root", "command.execute", json!({"executor":"bash","command":"pwd","cwd":"/workspace"})),
            ("missing", "command.execute", json!({"scripts":[{"executor":"sh","command":"pwd"},{"executor":"sh","command":"pwd","cwd":"missing-cwd"}]})),
        ]),text("Done")],
        RuntimeSettings::default(),
    ).await;
    let (backend, supervisor) = crate::workspace_backend::mock_remote_backend(&f._temp).await;
    Arc::get_mut(&mut f.runtime).unwrap().backend = backend;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    assert!(!history.iter().any(|e| matches!(
        e.kind.as_str(),
        "tool.intent" | "tool.started" | "approval.requested"
    )));
    let receipts: Vec<_> = history
        .iter()
        .filter(|e| e.kind == "tool.result")
        .map(|event| {
            let message = message_from(&f.runtime.store.lock().unwrap(), event).unwrap();
            serde_json::from_str::<Value>(message["content"].as_str().unwrap()).unwrap()
        })
        .collect();
    assert_eq!(receipts.len(), 2);
    assert_eq!(receipts[0]["result"]["code"], "invalid_path");
    let hint = receipts[0]["result"]["hint"].as_str().unwrap();
    assert!(hint.contains("workspace-relative") && hint.contains(r#"cwd=".""#));
    assert_eq!(receipts[1]["result"]["code"], "not_found");
    assert_eq!(receipts[1]["result"]["preflight"]["ordinal"], 1);
    supervisor.shutdown().await;
}
