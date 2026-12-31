use super::*;
use crate::providers::{
    chat::{Profile, build_request, build_request_for_snapshot},
    responses::ProjectionOptions,
};
use serde_json::json;

fn rejected(id: &str, name: &str) -> [Value; 2] {
    let receipt = json!({"status":"failed","effect":"none","artifacts":[],
        "result":{"format_error":true,"code":"unknown_tool","hint":"use the declared tool name"}});
    [
        json!({"role":"assistant","content":null,"tool_calls":[
            {"id":id,"type":"function","function":{"name":name,"arguments":"{}"}}
        ]}),
        json!({"role":"tool","tool_call_id":id,"content":receipt.to_string()}),
    ]
}

fn history() -> Vec<Value> {
    vec![
        json!({"role":"system","content":"fixed"}),
        json!({"role":"user","content":"start"}),
    ]
}

#[test]
fn distinct_rejections_leave_only_the_unobserved_pair_on_plain_routes() {
    let mut messages = history();
    messages.extend(rejected("first", "execute"));
    messages.extend(rejected("second", "write"));
    messages.push(json!({"role":"user","content":"reminder"}));
    let original = messages.clone();
    for profile in [
        Profile::OpenAi,
        Profile::DeepSeek,
        Profile::OpenAiResponses,
        Profile::AnthropicMessages,
    ] {
        let config = ProviderConfig {
            profile,
            ..Default::default()
        };
        let live = |input: &[Value]| {
            build_request_for_snapshot(
                &config,
                input,
                &[],
                false,
                ProjectionOptions {
                    rejections: RejectionHistory::live(&config),
                    ..Default::default()
                },
            )
        };
        let mut expected = history();
        expected.extend_from_slice(&messages[4..]);
        let projected = live(&messages).unwrap();
        assert_eq!(
            projected,
            build_request(&config, &expected, &[]).unwrap(),
            "{profile:?}"
        );
        assert_eq!(live(&messages).unwrap(), projected);
        let mut broken = messages.clone();
        broken[3]["tool_call_id"] = json!("mismatch");
        assert!(live(&broken).is_err(), "{profile:?}");
        assert_eq!(messages, original);
    }
}

#[test]
fn snapshots_choose_the_original_rejection_policy() {
    let mut messages = history();
    for id in ["old", "repeated", "current"] {
        messages.extend(rejected(id, "execute"));
    }
    let config = ProviderConfig {
        profile: Profile::OpenAi,
        ..Default::default()
    };
    for (snapshot, keep) in [
        (json!({}), vec![0, 1, 2, 3, 4, 5, 6, 7]),
        (
            json!({"omit_repeated_rejections":true}),
            vec![0, 1, 2, 3, 6, 7],
        ),
        (json!({"omit_observed_rejections":true}), vec![0, 1, 6, 7]),
    ] {
        let expected = keep
            .into_iter()
            .map(|i| messages[i].clone())
            .collect::<Vec<_>>();
        let body = build_request_for_snapshot(
            &config,
            &messages,
            &[],
            false,
            ProjectionOptions {
                rejections: RejectionHistory::from_snapshot(&snapshot),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            serde_json::to_vec(&body).unwrap(),
            serde_json::to_vec(&build_request(&config, &expected, &[]).unwrap()).unwrap()
        );
    }
}

#[test]
fn preserve_content_parallel_calls_and_execution_evidence() {
    let mut messages = history();
    messages.extend(rejected("a", "execute"));
    messages.push(json!({"role":"assistant","content":"acknowledged"}));
    let policy = RejectionHistory::UntilObserved;
    assert_eq!(policy.omissions(&messages), HashSet::from([2, 3]));
    let mut visible = messages.clone();
    visible[2]["content"] = json!("important explanation");
    assert!(policy.omissions(&visible).is_empty());
    let mut batch = messages.clone();
    let [b, result] = rejected("b", "read");
    batch[2]["tool_calls"]
        .as_array_mut()
        .unwrap()
        .push(b["tool_calls"][0].clone());
    batch.insert(4, result);
    assert!(policy.omissions(&batch).is_empty());
    let mut image = messages.clone();
    image[3][crate::images::MESSAGE_FIELD] = json!([{}]);
    assert!(policy.omissions(&image).is_empty());
    for change in [
        json!({"effect":"unknown"}),
        json!({"effect":"confirmed"}),
        json!({"status":"denied"}),
        json!({"status":"cancelled"}),
        json!({"artifacts":[{"bytes":8}]}),
        json!({"result":{"code":"timeout","format_error":false}}),
        json!({"result":{"code":"version_conflict"}}),
        json!({"result":{"format_error":true,"scripts":[{"exit_code":1}]}}),
    ] {
        let mut with_evidence = messages.clone();
        let mut receipt: Value =
            serde_json::from_str(messages[3]["content"].as_str().unwrap()).unwrap();
        receipt
            .as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        with_evidence[3]["content"] = json!(receipt.to_string());
        assert!(policy.omissions(&with_evidence).is_empty(), "{change}");
    }
}
