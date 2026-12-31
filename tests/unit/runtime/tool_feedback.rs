use super::*;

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

#[tokio::test]
async fn short_write_is_rejected_then_the_exact_call_creates_one_file() {
    for remote in [false, true] {
        let args = json!({"path":"new.txt","content":"one write","create_new":true});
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
                "job_id",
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
