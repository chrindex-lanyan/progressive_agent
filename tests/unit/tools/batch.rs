use super::*;
use std::sync::{Arc, atomic::AtomicBool};

#[test]
fn script_options_are_optional_and_only_advertised_on_batch_items() {
    let mut settings = ToolSettings::default();
    settings.executors.insert(
        "test".into(),
        ExecutorSpec {
            program: "test".into(),
            env_allowlist: vec![],
        },
    );
    let definitions = definitions_for(&settings);
    for name in ["command.execute", "job.start"] {
        let def = definitions
            .iter()
            .find(|d| d["function"]["name"] == name)
            .unwrap();
        let props = &def["function"]["parameters"]["properties"];
        let fields = &props["scripts"]["items"]["properties"];
        assert_eq!(fields["id"]["maxLength"], MAX_SCRIPT_ID_CHARS);
        assert_eq!(fields["continue_on_error"]["type"], "boolean");
        assert!(props.get("id").is_none() && props.get("continue_on_error").is_none());
    }
    for id in [
        "  ".to_string(),
        "one\ntwo".to_string(),
        "x".repeat(MAX_SCRIPT_ID_CHARS + 1),
    ] {
        let mut args = json!({"scripts":[{"executor":"test","args":[],"id":id}]});
        let parsed = CommandArgs::parse(&mut args).unwrap();
        assert_eq!(
            parsed.batch_timeout_ms(true, 1000).unwrap_err().code,
            "invalid_script_id"
        );
    }
    assert!(!continue_after_exit(true, None));
    assert!(!continue_after_exit(true, Some(0)));
}

#[tokio::test]
async fn script_ids_and_nonzero_exits_survive_foreground_and_background_batches() {
    let workspace = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let (program, exit) = (
        PathBuf::from(std::env::var_os("COMSPEC").unwrap()),
        |code: i32| json!(["/D", "/C", format!("exit /b {code}")]),
    );
    #[cfg(target_os = "linux")]
    let (program, exit) = (PathBuf::from("/bin/sh"), |code: i32| {
        json!(["-c", format!("exit {code}")])
    });
    let mut settings = ToolSettings::default();
    settings.executors.insert(
        "test".into(),
        ExecutorSpec {
            program,
            env_allowlist: vec![],
        },
    );
    let host = ToolHost::new(workspace.path(), settings).unwrap();
    for tool in ["command.execute", "job.start"] {
        for (keep_going, last_exit) in [(false, 0), (true, 0), (true, 9)] {
            let mut args = json!({"scripts":[
                {"id":"检查","executor":"test","args":exit(7)},
                {"id":"inspect","executor":"test","args":exit(last_exit),"continue_on_error":true}
            ]});
            if keep_going {
                args["scripts"][0]["continue_on_error"] = json!(true);
            }
            let plan = host.prepare(Uuid::new_v4(), tool, args).unwrap();
            assert_eq!(
                plan.summary.contains("continue after nonzero exit"),
                keep_going
            );
            let cancel = CancellationToken::new();
            let start: StartFn = Box::new(|| Ok(()));
            let outcome = if tool == "command.execute" {
                host.execute(plan, cancel, start).await
            } else {
                host.execute_background(
                    plan,
                    cancel,
                    start,
                    Arc::new(AtomicBool::new(false)),
                    Box::new(|_, _| Ok(())),
                )
                .await
            };
            let result = &outcome.result;
            assert_eq!(outcome.status, "completed", "{result}");
            assert_eq!(result["business_success"], false);
            assert_eq!(result["scripts"][0]["id"], "检查");
            assert_eq!(result["scripts"][0]["exit_code"], 7);
            assert_eq!(
                result["exit_code"],
                if last_exit == 0 { 7 } else { last_exit }
            );
            let second = if keep_going {
                assert_eq!(result["scripts"][1]["exit_code"], last_exit);
                &result["scripts"][1]
            } else {
                assert_eq!(result["scripts"].as_array().unwrap().len(), 1);
                &result["not_started"][0]
            };
            assert_eq!(second["ordinal"], 1);
            assert_eq!(second["id"], "inspect");
        }
    }
}
