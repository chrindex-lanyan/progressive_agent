use super::*;

fn command(row: Value) -> Value {
    json!({"status":"completed","effect":"confirmed","artifacts":[],
        "result":{"business_success":true,"scripts":[row]}})
}

fn card(args: Value, receipt: &Value) -> Value {
    let message = attach(
        "report",
        Uuid::new_v4(),
        &args.to_string(),
        receipt,
        "start",
        "end",
    )
    .unwrap();
    serde_json::from_str(message.lines().last().unwrap()).unwrap()
}

#[test]
fn local_and_ssh_share_only_executed_arguments_and_decoded_output() {
    let args = json!({"description":"private label", "justification":"private reason",
    "scripts":[
        {"executor":"bash","command":"probe 版本","cwd":"src","env":{"PRIVATE":"private value"}},
        {"executor":"sh","args":["-c","unstarted"]}
    ]});
    let local = json!({"ordinal":0,"exit_code":7,
        "stdout":{"preview":"版本 3.53.2","preview_truncated":true,"artifact":{"sha256":"private digest"}},
        "stderr":{"preview":"failed","complete":true}});
    let ssh = json!({"ordinal":0,"exit_code":7,"stdout":"版本 3.53.2","stdout_truncated":true,"stderr":"failed"});
    for row in [local, ssh] {
        let mut receipt = command(row);
        receipt["result"]["business_success"] = json!(false);
        receipt["result"]["not_started"] = json!([{"ordinal":1}]);
        let shared = card(args.clone(), &receipt);
        assert_eq!(
            shared["scripts"],
            json!([{
                "ordinal":0, "executor":"bash","args":["-c","probe 版本"],"cwd":"src","exit_code":7,
                "stdout":"版本 3.53.2", "stdout_truncated":true, "stderr":"failed"
            }])
        );
        assert_eq!(shared["not_started"], 1);
        assert_eq!(shared["business_success"], false);
        assert!(!shared.to_string().contains("private"));
    }
}

#[test]
fn partial_remote_batches_and_unconfirmed_commands_never_get_a_reference() {
    let mut receipt = command(json!({"ordinal":0,"exit_code":0,"stdout":"ok"}));
    receipt["effect"] = json!("read");
    assert!(eligible(&receipt));
    for code in ["bwrap_required", "timeout"] {
        receipt["result"]["code"] = json!(code);
        receipt["result"]["business_success"] = json!(false);
        receipt["result"]["not_started"] = json!([{"ordinal":1,"code":code}]);
        assert!(!eligible(&receipt));
    }
    receipt["result"]["code"] = Value::Null;
    receipt["effect"] = json!("unknown");
    assert!(!eligible(&receipt));
    assert!(!eligible(
        &json!({"status":"completed","result":{"code":"job_accepted"}})
    ));
}

#[test]
fn long_command_evidence_keeps_utf8_output_edges_and_never_silently_clips_the_message() {
    let text = format!("first\n{}\nlast", "表情🦀".repeat(1000));
    let args = json!({"executor":"python3","args":["-c",text]});
    let receipt = command(json!({"ordinal":0,"exit_code":0,"stdout":text,"stderr":""}));
    let shared = card(args.clone(), &receipt);
    let row = &shared["scripts"][0];
    assert_eq!(row["args_truncated"], true);
    assert!(row.get("args").is_none());
    assert_eq!(row["stdout_truncated"], true);
    let stdout = row["stdout"].as_str().unwrap();
    assert!(stdout.starts_with("first\n") && stdout.ends_with("\nlast"));
    assert!(stdout.len() <= 2048);
    let oversized = attach(
        &"x".repeat(crate::team::MAX_MESSAGE_BYTES),
        Uuid::new_v4(),
        &args.to_string(),
        &receipt,
        "start",
        "end",
    )
    .unwrap_err();
    assert_eq!(oversized.message, "team_evidence_too_large");
}
