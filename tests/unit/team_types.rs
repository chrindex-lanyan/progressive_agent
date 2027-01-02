use super::*;
use crate::plan::valid_plan_status;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn names_keys_and_relative_links_are_bounded() {
    assert!(valid_member_name("alpha"));
    assert!(valid_member_name("成员-1"));
    assert!(!valid_member_name(""));
    assert!(!valid_member_name(" leader "));
    assert!(!valid_member_name("leader"));
    assert!(!valid_member_name("bad\nname"));
    assert!(valid_board_key("decision"));
    assert!(!valid_board_key(" with-space "));
    assert!(valid_relative_link("docs/design.md"));
    assert!(valid_relative_link("./notes/a.txt"));
    assert!(!valid_relative_link("/etc/passwd"));
    assert!(!valid_relative_link("../escape"));
    assert!(!valid_relative_link("https://example.com/x"));
    assert!(!valid_relative_link("C:/secret"));
    assert!(!valid_relative_link("~/secret"));
    assert!(valid_task_status("in_progress"));
    assert!(!valid_task_status("done"));
    assert!(valid_plan_status("done"));
    assert!(!valid_plan_status("completed"));
}

#[test]
fn task_tools_is_optional_additive_and_defaults_off() {
    let omitted: TaskSave = serde_json::from_value(json!({
        "subject": "no tools"
    }))
    .unwrap();
    assert_eq!(omitted.tools, None);
    let enabled: TaskSave = serde_json::from_value(json!({
        "subject": "tools",
        "tools": true
    }))
    .unwrap();
    assert_eq!(enabled.tools, Some(true));
    let progress = MemberRunProgress {
        steps_used: 1,
        requests_used: 2,
        tools_used: 3,
        active_ms: 4,
    };
    let roundtrip: MemberRunProgress =
        serde_json::from_value(serde_json::to_value(&progress).unwrap()).unwrap();
    assert_eq!(roundtrip, progress);
    let error = MemberStepError {
        kind: "provider_error".into(),
        code: "http_500".into(),
        http_status: Some(500),
    };
    let roundtrip: MemberStepError =
        serde_json::from_value(serde_json::to_value(&error).unwrap()).unwrap();
    assert_eq!(roundtrip, error);
}

#[test]
fn graphs_reject_cycles_missing_nodes_and_self_edges() {
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let c = Uuid::new_v4();
    let nodes: BTreeSet<Uuid> = [a, b, c].into_iter().collect();
    let mut edges = BTreeMap::new();
    edges.insert(b, vec![a]);
    edges.insert(c, vec![b]);
    assert!(acyclic(&nodes, &edges));
    edges.insert(a, vec![c]);
    assert!(!acyclic(&nodes, &edges));
    edges.insert(a, vec![a]);
    assert!(!acyclic(&nodes, &edges));
    let missing = Uuid::new_v4();
    let mut edges = BTreeMap::new();
    edges.insert(a, vec![missing]);
    assert!(!acyclic(&nodes, &edges));
    let mut edges = BTreeMap::new();
    edges.insert(a, vec![b, b]);
    assert!(!acyclic(&nodes, &edges));
}

#[test]
fn canonical_task_input_is_shared_and_does_not_trim() {
    assert_eq!(task_input(" subject ", ""), " subject ");
    assert_eq!(
        task_input(" subject ", " description\n"),
        " subject \n\n description\n"
    );
    assert_eq!(task_input("s", "d"), "s\n\nd");
    assert_eq!(MAX_TASK_ATTEMPTS, 2);
}

#[test]
fn team_capabilities_message_wake_is_additive_and_defaults_off() {
    let capabilities = TeamCapabilities::default();
    assert!(capabilities.single_turn);
    assert!(!capabilities.queue_stealing);
    assert!(!capabilities.tools);
    assert!(!capabilities.auto_dispatch);
    assert!(!capabilities.await_support);
    assert!(!capabilities.auto_wake);
    assert!(!capabilities.message_wake);
    let value = serde_json::to_value(&capabilities).unwrap();
    assert_eq!(value["message_wake"], false);
    assert_eq!(value["await"], false);
    assert_eq!(value["auto_wake"], false);
}

#[test]
fn member_completion_omits_only_summaries_repeated_in_the_report() {
    let run = Uuid::new_v4();
    let member = Uuid::new_v4();
    let notice = |summary: &str, report: Option<&str>| -> Value {
        let content = encode_member_message_completion_notice(
            run,
            member,
            "completed",
            None,
            summary,
            report,
        );
        serde_json::from_str(&content).unwrap()
    };
    let report = "检查完成。\n发现新问题。";
    for summary in [report, "检查完成。"] {
        let body = notice(summary, Some(report));
        assert!(body.get("untrusted_summary").is_none());
        assert_eq!(body["untrusted_report"], report);
        assert_eq!(body["member_id"], json!(member));
        assert_eq!(body["run_id"], json!(run));
    }
    let distinct = "检查完成。还须复测。";
    assert_eq!(
        notice(distinct, Some(report))["untrusted_summary"],
        distinct
    );
    assert_eq!(notice(distinct, None)["untrusted_summary"], distinct);
    let failure = encode_member_message_completion_notice(
        run,
        member,
        "failed",
        Some("timeout"),
        distinct,
        Some(report),
    );
    let failed: Value = serde_json::from_str(&failure).unwrap();
    assert_eq!(failed["untrusted_summary"], distinct);
    assert_eq!(failed["error_code"], "timeout");
    assert!(failed.get("untrusted_report").is_none());
}

#[test]
fn valid_message_bounds_escaped_json_and_member_completion_report_checks_identity() {
    assert!(valid_message("normal report"));
    // Control-char spam that expands 6x under JSON escaping must be rejected
    // before hitting the 1 MiB wire frame ceiling.
    let hostile = "\x1b".repeat(120 * 1024);
    assert!(!valid_message(&hostile));

    let run_id = Uuid::new_v4();
    let member_id = Uuid::new_v4();
    let notice = encode_member_message_completion_notice(
        run_id,
        member_id,
        "completed",
        None,
        "summary",
        Some("detailed report"),
    );
    assert_eq!(
        parse_member_message_completion_report(&notice, run_id, member_id).unwrap(),
        Some(("detailed report".into(), false))
    );
    assert!(parse_member_message_completion_report(&notice, Uuid::new_v4(), member_id).is_err());

    let forged_failed = serde_json::json!({
        "kind": "member_message_completion",
        "run_id": run_id,
        "member_id": member_id,
        "status": "failed",
        "untrusted_report": "should not exist",
    })
    .to_string();
    assert!(parse_member_message_completion_report(&forged_failed, run_id, member_id).is_err());

    let bad_flag = serde_json::json!({
        "kind": "member_message_completion",
        "run_id": run_id,
        "member_id": member_id,
        "status": "completed",
        "untrusted_report": "missing marker",
        "untrusted_report_truncated": true,
    })
    .to_string();
    assert!(parse_member_message_completion_report(&bad_flag, run_id, member_id).is_err());
}

#[test]
fn json_string_encoded_len_matches_serde_json_across_all_ascii_and_unicode() {
    let mut sample = String::new();
    for b in 0u8..=127 {
        sample.push(b as char);
    }
    sample.push_str("中文测试🚀é");
    assert_eq!(
        json_string_encoded_len(&sample),
        serde_json::to_string(&sample).unwrap().len()
    );
    let (clipped, trunc) = truncate_str_to_json_encoded_len(&sample, 40);
    assert!(trunc);
    assert!(serde_json::to_string(clipped).unwrap().len() <= 40);
}
