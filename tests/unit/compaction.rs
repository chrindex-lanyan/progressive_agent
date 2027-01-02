use super::*;

#[test]
fn summary_forms_preserve_identity_unknown_results_and_utf8_without_mutating_history() {
    let content = format!(
        "status=completed {} artifact=résultat",
        "结果🧪".repeat(4000)
    );
    let mut view = selectable_view(&content);
    view.messages[2]["reasoning_content"] = json!("private");
    let entries = l2_summary_entries(&view.messages[1..], &view.sources);
    for form in [SummaryInputForm::PreviewV1, SummaryInputForm::BriefV1] {
        let bytes = form.encode(&entries, Some("verified summary")).unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let projected = &body["messages"][2];
        assert_eq!(projected["event_id"], entries[2]["event_id"]);
        assert_eq!(projected["message"]["tool_call_id"], "call-1");
        let excerpt = projected["message"]["content"].as_str().unwrap();
        assert!(excerpt.starts_with("status=completed") && excerpt.ends_with("artifact=résultat"));
        assert!(excerpt.contains("bytes omitted") && !excerpt.contains('�'));
        assert_eq!(body["messages"][0], entries[0]);
        assert_eq!(body["prior_summary"], "verified summary");
        assert!(!body.to_string().contains("private"));
        let mut unknown = entries.clone();
        unknown[2]["outcome"] = json!("unknown");
        assert_eq!(
            form.encode(&unknown, None).unwrap(),
            encode_l2_summary_entries(&unknown, None).unwrap()
        );
    }
    assert_eq!(entries[2]["message"]["content"], content);
}

#[test]
fn recovery_input_keeps_outcome_references_and_binds_omitted_text() {
    let mut view = selectable_view("received");
    view.messages[2]["tool_calls"][0]["function"]["arguments"] = json!("大段数据".repeat(2000));
    let mut entries = l2_summary_entries(&view.messages[1..], &view.sources);
    entries[2]["outcome"] = json!("unknown");
    let form = SummaryInputForm::ExcerptsV1 { bytes: 512 };
    let original = form.encode(&entries, None).unwrap();
    let json: Value = serde_json::from_slice(&original).unwrap();
    assert_eq!(json["unknown_tool_outcomes"][0], entries[2]["event_id"]);
    assert!(json["omitted_messages"].as_u64().unwrap() > 0);
    assert!(json["messages"].to_string().contains("next"));
    entries[1]["message"]["tool_calls"][0]["function"]["arguments"] = json!("changed");
    let changed: Value = serde_json::from_slice(&form.encode(&entries, None).unwrap()).unwrap();
    assert_eq!(changed["messages"], json["messages"]);
    assert_ne!(changed["source_sha256"], json["source_sha256"]);
    assert!(form.encode(&entries, Some("prior")).is_err());
}

#[test]
fn unmarked_summary_candidate_replays_full_input_and_original_output_budget() {
    use crate::{journal::JournalEvent, projection, providers::chat};
    let config = chat::ProviderConfig::default();
    let legacy = l2_summary_provider_config(&config);
    assert!(legacy.max_output_tokens > summary_request_config(&config).max_output_tokens);
    let view = selectable_view(&"old".repeat(5000));
    let entries = l2_summary_entries(&view.messages[1..], &view.sources);
    let input = encode_l2_summary_entries(&entries, None).unwrap();
    let messages = [
        projection::stable_system_message(L2_SUMMARY_SYSTEM),
        l2_summary_user_message(input.clone()).unwrap(),
    ];
    let request = chat::build_request(&legacy, &messages, &[]).unwrap();
    let hash = digest(&serde_json::to_vec(&request).unwrap());
    let system = L2_SUMMARY_SYSTEM.as_bytes();
    let output =
        br#"{"goal":"legacy","constraints":[],"completed":[],"open":[],"risks":[],"next":[]}"#;
    let asset = |bytes: &[u8]| AssetRef {
        sha256: digest(bytes),
        bytes: bytes.len() as u64,
    };
    let event = |kind: &str, payload: Value| JournalEvent {
        schema_version: 1,
        event_id: Uuid::new_v4(),
        session_id: Uuid::nil(),
        seq: "1".into(),
        kind: kind.into(),
        created_at: String::new(),
        payload,
        checksum: None,
    };
    let selection = json!({"provider_id":"test","model_id":"legacy"});
    let snapshot = event(
        "request.snapshot",
        json!({
            "purpose":"context_summary","projection_version":2,
            "system_context_version":projection::SUMMARY_SYSTEM_CONTEXT_VERSION,
            "provider_config":legacy,"selection":selection,"request_sha256":hash,"system_asset":asset(system)
        }),
    );
    let candidate = event(
        L2_CANDIDATE_EVENT,
        json!({
            "snapshot_event_id":snapshot.event_id,"transport_instance_id":Uuid::new_v4(),
            "request_sha256":hash,"output_asset":asset(output)
        }),
    );
    let id = candidate.event_id;
    let mut history = [snapshot, candidate];
    let chain =
        projection::l2_summary_sources(&history, id, entries.len(), &config, &selection).unwrap();
    let read = |a: &AssetRef| {
        Ok(if a.sha256 == digest(system) {
            system.to_vec()
        } else {
            output.to_vec()
        })
    };
    let rebuilt = projection::verify_l2_summary(&read, &chain, &entries, &config)
        .unwrap()
        .unwrap();
    assert_eq!(rebuilt.input, input);
    history[1].payload["input_form"] = json!("brief_v1");
    assert!(
        projection::l2_summary_sources(&history, id, entries.len(), &config, &selection).is_err()
    );
}

fn contract() -> Contract {
    chat_completions_v1()
}

fn limits() -> L1Limits {
    L1Limits {
        keep_recent_messages: 2,
        min_result_bytes: 2048,
        preview_bytes: 2048,
        head_ratio_pct: 75,
        max_transforms: 64,
        min_savings_bytes: 1024,
    }
}

fn big_content() -> String {
    format!(
        "{{\"status\":\"ok\",\"effect\":\"read\",\"result\":{{\"payload\":\"{}\"}},\"artifacts\":[]}}",
        "a".repeat(6000)
    )
}

fn assistant_call(provider_call_id: &str, tool: &str) -> Value {
    json!({
        "role": "assistant",
        "content": null,
        "tool_calls": [{
            "id": provider_call_id,
            "type": "function",
            "function": {"name": tool, "arguments": "{}"},
        }],
    })
}

fn tool_message(provider_call_id: &str, content: &str) -> Value {
    json!({"role": "tool", "tool_call_id": provider_call_id, "content": content})
}

fn facts(call_id: Uuid, provider_call_id: &str, status: &str, effect: &str) -> ToolResultFacts {
    ToolResultFacts {
        call_id,
        provider_tool_id: provider_call_id.into(),
        status: status.into(),
        effect: effect.into(),
        verified: false,
        observed: false,
        direct_read: false,
    }
}

fn source(kind: &str, seq: u64, tool_result: Option<ToolResultFacts>) -> MessageSource {
    MessageSource {
        event_id: Uuid::new_v4(),
        seq: seq.to_string(),
        kind: kind.into(),
        tool_result,
    }
}

struct View {
    messages: Vec<Value>,
    sources: Vec<MessageSource>,
    total_bytes: usize,
}

fn selectable_view(content: &str) -> View {
    let call = Uuid::new_v4();
    let messages = vec![
        json!({"role": "system", "content": "system"}),
        json!({"role": "user", "content": "please"}),
        assistant_call("call-1", "file.read"),
        tool_message("call-1", content),
        json!({"role": "assistant", "content": "done"}),
        json!({"role": "user", "content": "next"}),
    ];
    let sources = vec![
        source("user.message", 1, None),
        source("model.response", 2, None),
        source(
            "tool.result",
            3,
            Some(facts(call, "call-1", "completed", "read")),
        ),
        source("model.response", 4, None),
        source("user.message", 5, None),
    ];
    View {
        total_bytes: content.len(),
        messages,
        sources,
    }
}

fn gate(before: u64, after: u64) -> PlanGate {
    let budget = 1_000_000u64;
    let window = 1_000_000u64;
    let reserve = 4096u64;
    PlanGate {
        input_limit_bytes: input_limit_bytes(budget, window, reserve),
        budget_tokens: budget,
        window_tokens: window,
        output_reserve_tokens: reserve,
        before_body_bytes: before,
        after_body_bytes: after,
        before_estimate_tokens: before + reserve + 256,
        after_estimate_tokens: after + reserve + 256,
        estimator: ESTIMATOR.into(),
        window_fallback: None,
    }
}

fn meta(before: u64, after: u64) -> PlanMeta {
    PlanMeta {
        created_at: "2026-11-01T00:00:00Z".into(),
        gate: gate(before, after),
    }
}

fn plan_for(view: &View) -> Plan {
    let draft = plan_l1(
        &view.messages,
        &view.sources,
        &limits(),
        &BTreeSet::new(),
        &contract(),
    )
    .unwrap()
    .expect("a transform");
    draft
        .into_plan(&contract(), meta(50_000, 20_000))
        .expect("valid plan")
}

fn l2_segment(gate: &PlanGate) -> PlanL2 {
    let messages = vec![
        PlanCoveredMessage {
            event_id: Uuid::from_u128(100),
            seq: "1".into(),
            sha256: "a".repeat(64),
        },
        PlanCoveredMessage {
            event_id: Uuid::from_u128(101),
            seq: "2".into(),
            sha256: "b".repeat(64),
        },
    ];
    PlanL2 {
        summary_asset: AssetRef {
            sha256: "c".repeat(64),
            bytes: 120,
        },
        summary_bytes: 120,
        summary_estimated_tokens: 30,
        covered: PlanCovered {
            count: 2,
            first_event_id: messages[0].event_id,
            last_event_id: messages[1].event_id,
            digest: covered_digest(&messages).unwrap(),
            messages,
        },
        insertion_index: 0,
        keep_recent_messages: 2,
        l1_keep_recent_messages: 2,
        protected_event_ids: vec![Uuid::from_u128(200)],
        before_body_bytes: gate.before_body_bytes,
        after_body_bytes: gate.after_body_bytes,
        before_estimate_tokens: gate.before_estimate_tokens,
        after_estimate_tokens: gate.after_estimate_tokens,
        blackboard_hint: None,
    }
}

fn v2_plan() -> Plan {
    let view = selectable_view(&big_content());
    let mut plan = plan_for(&view);
    plan.version = PLAN_FORMAT_VERSION_V2;
    plan.l2 = Some(l2_segment(&plan.gate));
    plan
}

#[test]
fn effective_recent_keep_is_bounded_by_configuration_and_budget() {
    let mut messages = vec![json!({"role": "system", "content": "system"})];
    for index in 0..10 {
        messages.push(json!({"role": "user", "content": format!("message-{index}")}));
    }
    // A tiny configured window is already the hard floor.
    assert_eq!(effective_keep_recent_messages(&messages, 2, 1_000_000), 2);
    // A generous budget keeps at most the configured window, never more.
    assert_eq!(effective_keep_recent_messages(&messages, 8, 1_000_000), 8);
    // No usable budget falls back to the configured value.
    assert_eq!(effective_keep_recent_messages(&messages, 8, 0), 8);

    let mut large = vec![json!({"role": "system", "content": "system"})];
    for index in 0..6 {
        large.push(json!({
            "role": "user",
            "content": format!("large-{index}-{}", "x".repeat(10_000)),
        }));
    }
    // Each tail message exceeds 16% of this budget, but two stay protected.
    let effective = effective_keep_recent_messages(&large, 64, 10_000);
    assert_eq!(effective, 2);
    assert!(effective <= 64);
}

#[test]
fn pending_batch_keeps_its_two_inputs_and_later_notice_but_not_an_older_prompt() {
    let messages = [
        json!({"role":"user","content":"older interrupted turn"}),
        json!({"role":"user","content":"first queued input"}),
        json!({"role":"user","content":"second queued input"}),
        json!({"role":"assistant","tool_calls":[{"id":"read"}]}),
        json!({"role":"tool","tool_call_id":"read","content":"result"}),
        json!({"role":"user","content":"later notice"}),
    ];
    assert_eq!(pending_tool_tail(&messages, 2), 5);
}

#[test]
fn effective_keep_protects_the_recent_tool_pair_and_l1_never_edits_it() {
    let old_call = Uuid::new_v4();
    let recent_call = Uuid::new_v4();
    let content = big_content();
    let messages = vec![
        json!({"role": "system", "content": "system"}),
        json!({"role": "user", "content": "old request"}),
        assistant_call("call-old", "file.read"),
        tool_message("call-old", &content),
        json!({"role": "user", "content": "tail one"}),
        assistant_call("call-recent", "file.read"),
        tool_message("call-recent", &content),
        json!({"role": "user", "content": "tail two"}),
    ];
    let sources = vec![
        source("user.message", 1, None),
        source("model.response", 2, None),
        source(
            "tool.result",
            3,
            Some(facts(old_call, "call-old", "completed", "read")),
        ),
        source("user.message", 4, None),
        source("model.response", 5, None),
        source(
            "tool.result",
            6,
            Some(facts(recent_call, "call-recent", "completed", "read")),
        ),
        source("user.message", 7, None),
    ];
    let effective = effective_keep_recent_messages(&messages, 8, 6);
    assert_eq!(effective, 2);
    let mut limits = limits();
    limits.keep_recent_messages = effective;
    let draft = plan_l1(&messages, &sources, &limits, &BTreeSet::new(), &contract())
        .unwrap()
        .expect("the old tool result remains eligible");
    assert_eq!(draft.transforms.len(), 1);
    assert_eq!(draft.transforms[0].target_event_id, sources[2].event_id);
    assert!(draft.skipped.iter().any(|skip| {
        skip.target_event_id == sources[5].event_id && skip.reason == SKIP_RECENT_WINDOW
    }));

    let ids: Vec<Uuid> = sources.iter().map(|source| source.event_id).collect();
    let mut applied = messages.clone();
    draft.apply(&mut applied, &ids).unwrap();
    assert_ne!(applied[3], messages[3], "the old result is compacted");
    assert_eq!(
        applied[5..],
        messages[5..],
        "the recent tool pair and tail stay byte-identical"
    );
}

#[test]
fn l1_plan_decodes_and_replays() {
    let view = selectable_view(&big_content());
    let draft = plan_l1(
        &view.messages,
        &view.sources,
        &limits(),
        &BTreeSet::new(),
        &contract(),
    )
    .unwrap()
    .expect("one transform");
    let plan = draft
        .clone()
        .into_plan(&contract(), meta(50_000, 20_000))
        .unwrap();
    assert!(plan.l2.is_none(), "L1-only plans carry no L2 keep fields");
    let decoded = decode_plan(&encode_plan(&plan).unwrap()).unwrap();
    assert_eq!(decoded, plan);

    let ids: Vec<Uuid> = view.sources.iter().map(|source| source.event_id).collect();
    let mut applied = view.messages.clone();
    apply_transforms(&mut applied, &ids, &decoded.l1.transforms, |reference| {
        draft
            .replacements
            .iter()
            .find(|replacement| {
                digest(&replacement.content) == reference.sha256
                    && replacement.content.len() as u64 == reference.bytes
            })
            .map(|replacement| replacement.content.clone())
            .ok_or(PlanError::AssetMismatch)
    })
    .unwrap();
    assert_ne!(applied[3], view.messages[3]);
    assert_eq!(applied[2], view.messages[2]);
    assert_eq!(applied[4], view.messages[4]);
}

#[test]
fn plan_l1_selects_only_unprotected_tool_results() {
    let view = selectable_view(&big_content());
    let draft = plan_l1(
        &view.messages,
        &view.sources,
        &limits(),
        &BTreeSet::new(),
        &contract(),
    )
    .unwrap()
    .expect("one transform");
    assert_eq!(draft.transforms.len(), 1);
    assert_eq!(draft.candidates, 1);
    assert_eq!(draft.replacements.len(), 1);
    let transform = &draft.transforms[0];
    assert_eq!(transform.kind, KIND_TOOL_RESULT_REPLACE);
    assert_eq!(transform.strategy, STRATEGY_HEAD_TAIL);
    assert_eq!(transform.target_event_id, view.sources[2].event_id);
    assert_eq!(transform.target_seq, "3");
    assert_eq!(transform.tool, "file.read");
    assert_eq!(
        transform.original_message_sha256,
        message_sha256(&view.messages[3]).unwrap()
    );
    assert_eq!(transform.original_bytes, view.total_bytes as u64);
    assert_eq!(
        transform.head_bytes + transform.tail_bytes + transform.omitted_bytes,
        transform.original_bytes
    );
    assert_eq!(
        transform.replacement_bytes,
        transform.replacement_asset.bytes
    );
    assert!(transform.replacement_bytes < transform.original_bytes);
    assert_eq!(draft.replaced_bytes, transform.replacement_bytes);
    assert!(draft.replacements[0].content.len() as u64 >= transform.replacement_bytes);
    // The protected recent window never becomes a target.
    assert!(
        draft
            .transforms
            .iter()
            .all(
                |transform| transform.target_event_id != view.sources[3].event_id
                    && transform.target_event_id != view.sources[4].event_id
            )
    );
}

#[test]
fn protected_set_refuses_recent_unknown_and_already_compacted_results() {
    let content = big_content();
    let view = selectable_view(&content);
    let protected = ProtectedSet::build(
        &view.messages,
        &view.sources,
        limits().keep_recent_messages,
        &BTreeSet::new(),
    )
    .unwrap();
    assert_eq!(protected.reason(0), Some(ProtectedReason::ProtectedRole));
    assert_eq!(protected.reason(1), Some(ProtectedReason::ProtectedRole));
    assert_eq!(protected.reason(2), None);
    assert_eq!(protected.reason(3), Some(ProtectedReason::ProtectedRole));
    assert_eq!(protected.reason(4), Some(ProtectedReason::ProtectedRole));

    // A tool result inside the recent window is protected for that reason.
    let recent_call = Uuid::new_v4();
    let recent_messages = vec![
        json!({"role": "system", "content": "system"}),
        json!({"role": "user", "content": "please"}),
        assistant_call("call-2", "file.read"),
        tool_message("call-2", &content),
    ];
    let recent_sources = vec![
        source("user.message", 1, None),
        source("model.response", 2, None),
        source(
            "tool.result",
            3,
            Some(facts(recent_call, "call-2", "ok", "read")),
        ),
    ];
    let recent = ProtectedSet::build(
        &recent_messages,
        &recent_sources,
        limits().keep_recent_messages,
        &BTreeSet::new(),
    )
    .unwrap();
    assert_eq!(recent.reason(2), Some(ProtectedReason::RecentWindow));
    let threshold = limits().candidate_threshold();
    assert!(!recent_results_pageable(
        &recent_messages,
        &recent_sources,
        2,
        threshold
    ));
    let mut pending = recent_sources.clone();
    let result = pending[2].tool_result.as_mut().unwrap();
    result.direct_read = true;
    result.effect = "unknown".into();
    assert!(recent_results_pageable(
        &recent_messages,
        &pending,
        2,
        threshold
    ));
    let emergency = ProtectedSet::build(&recent_messages, &pending, 0, &BTreeSet::new()).unwrap();
    assert_eq!(emergency.reason(2), Some(ProtectedReason::UnknownEffect));

    let mut unknown = selectable_view(&content);
    let call = unknown.sources[2].tool_result.as_ref().unwrap().call_id;
    unknown.sources[2].tool_result = Some(facts(call, "call-1", "unknown", "unknown"));
    assert!(
        plan_l1(
            &unknown.messages,
            &unknown.sources,
            &limits(),
            &BTreeSet::new(),
            &contract(),
        )
        .unwrap()
        .is_none()
    );
    // A recorded operator verification releases the evidence protection.
    let verified = BTreeSet::from([call]);
    assert!(
        plan_l1(
            &unknown.messages,
            &unknown.sources,
            &limits(),
            &verified,
            &contract(),
        )
        .unwrap()
        .is_some()
    );

    unknown.sources[2].tool_result.as_mut().unwrap().observed = true;
    let draft = plan_l1(
        &unknown.messages,
        &unknown.sources,
        &limits(),
        &BTreeSet::new(),
        &contract(),
    )
    .unwrap()
    .unwrap();
    let ids: Vec<_> = unknown.sources.iter().map(|s| s.event_id).collect();
    draft.apply(&mut unknown.messages, &ids).unwrap();
    assert!(
        unknown.messages[3]["content"]
            .as_str()
            .unwrap()
            .contains("outcome unknown")
    );

    let mut compacted = selectable_view(&content);
    let already = format!("{TRUNCATION_PREFIX}call_id=x]\n{}", "b".repeat(6000));
    compacted.messages[3] = tool_message("call-1", &already);
    assert!(
        plan_l1(
            &compacted.messages,
            &compacted.sources,
            &limits(),
            &BTreeSet::new(),
            &contract(),
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn reused_provider_ids_bind_to_each_completed_tool_group() {
    let content = big_content();
    let mut view = selectable_view(&content);
    let first = view.sources[2].tool_result.as_ref().unwrap().call_id;
    let second = Uuid::new_v4();
    view.messages.extend([
        assistant_call("call-1", "file.list"),
        tool_message("call-1", &content),
        json!({"role":"assistant","content":"done"}),
        json!({"role":"user","content":"continue"}),
    ]);
    view.sources.extend([
        source("model.response", 6, None),
        source(
            "tool.result",
            7,
            Some(facts(second, "call-1", "completed", "read")),
        ),
        source("model.response", 8, None),
        source("user.message", 9, None),
    ]);
    let plan = plan_for(&view);
    let transforms = &plan.l1.transforms;
    assert_eq!(transforms.len(), 2);
    for (transform, index, call_id, name) in [
        (&transforms[0], 2, first, "file.read"),
        (&transforms[1], 6, second, "file.list"),
    ] {
        assert_eq!(transform.target_event_id, view.sources[index].event_id);
        assert_eq!(transform.call_id, call_id);
        assert_eq!(transform.tool, name);
    }
    let cover = |sources: &[MessageSource]| {
        plan_l2_coverage(&view.messages, sources, 2, &[], L2_SUMMARY_INPUT_MAX_BYTES)
            .unwrap()
            .unwrap()
            .len()
    };
    assert_eq!(cover(&view.sources), 7);
    // The first call's verification cannot release the second call's evidence.
    view.sources[6].tool_result.as_mut().unwrap().effect = "unknown".into();
    let protected =
        ProtectedSet::build(&view.messages, &view.sources, 2, &BTreeSet::from([first])).unwrap();
    assert_eq!(protected.reason(2), None);
    assert_eq!(protected.reason(6), Some(ProtectedReason::UnknownEffect));
    assert_eq!(cover(&view.sources), 5);
}

#[test]
fn pairing_violations_refuse_the_whole_transform() {
    let content = big_content();
    let call = Uuid::new_v4();
    // An assistant tool call without its result.
    let messages = vec![
        json!({"role": "system", "content": "system"}),
        assistant_call("call-1", "file.read"),
    ];
    let sources = vec![source("model.response", 1, None)];
    assert_eq!(
        ProtectedSet::build(&messages, &sources, 2, &BTreeSet::new()).unwrap_err(),
        PlanError::Structure
    );

    // A tool result without its assistant call.
    let messages = vec![
        json!({"role": "system", "content": "system"}),
        tool_message("call-1", &content),
    ];
    let sources = vec![source(
        "tool.result",
        1,
        Some(facts(call, "call-1", "ok", "read")),
    )];
    assert_eq!(
        ProtectedSet::build(&messages, &sources, 2, &BTreeSet::new()).unwrap_err(),
        PlanError::Structure
    );

    // Duplicate assistant call identity.
    let messages = vec![
        json!({"role": "system", "content": "system"}),
        json!({"role": "assistant", "tool_calls": [
            {"id": "call-1", "type": "function", "function": {"name": "a", "arguments": "{}"}},
            {"id": "call-1", "type": "function", "function": {"name": "b", "arguments": "{}"}},
        ]}),
    ];
    let sources = vec![source("model.response", 1, None)];
    assert_eq!(
        ProtectedSet::build(&messages, &sources, 2, &BTreeSet::new()).unwrap_err(),
        PlanError::Structure
    );

    // Repeated results remain invalid, even with two matching IDs in the
    // same assistant batch. Validate the tail outside the coverage boundary too.
    let mut view = selectable_view(&content);
    view.messages.insert(4, tool_message("call-1", &content));
    view.sources.insert(
        3,
        source(
            "tool.result",
            4,
            Some(facts(Uuid::new_v4(), "call-1", "completed", "read")),
        ),
    );
    for batch in [assistant_call("call-1", "a"), messages[1].clone()] {
        view.messages[2] = batch;
        assert_eq!(
            ProtectedSet::build(&view.messages, &view.sources, 3, &BTreeSet::new()).unwrap_err(),
            PlanError::Structure
        );
        assert_eq!(
            plan_l2_coverage(
                &view.messages,
                &view.sources,
                3,
                &[],
                L2_SUMMARY_INPUT_MAX_BYTES
            )
            .unwrap_err(),
            PlanError::Structure
        );
    }
}

#[test]
fn unknown_contract_and_no_eligible_result_produce_no_plan() {
    let view = selectable_view(&big_content());
    let unknown = Contract {
        id: "unknown/v9",
        revision: 1,
        evidence_status: "unobserved",
        allowed_transforms: Vec::new(),
    };
    assert!(
        plan_l1(
            &view.messages,
            &view.sources,
            &limits(),
            &BTreeSet::new(),
            &unknown,
        )
        .unwrap()
        .is_none()
    );

    let small = selectable_view("tiny tool result");
    assert!(
        plan_l1(
            &small.messages,
            &small.sources,
            &limits(),
            &BTreeSet::new(),
            &contract(),
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn plan_l1_is_deterministic_and_bounded() {
    let view = selectable_view(&big_content());
    let first = plan_l1(
        &view.messages,
        &view.sources,
        &limits(),
        &BTreeSet::new(),
        &contract(),
    )
    .unwrap()
    .unwrap();
    let second = plan_l1(
        &view.messages,
        &view.sources,
        &limits(),
        &BTreeSet::new(),
        &contract(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(first.transforms, second.transforms);
    let first_plan = first
        .clone()
        .into_plan(&contract(), meta(50_000, 20_000))
        .unwrap();
    let second_plan = second.into_plan(&contract(), meta(50_000, 20_000)).unwrap();
    assert_eq!(
        encode_plan(&first_plan).unwrap(),
        encode_plan(&second_plan).unwrap()
    );

    // min_savings higher than any attainable saving refuses every candidate.
    let mut strict = limits();
    strict.min_savings_bytes = 1_000_000;
    assert!(
        plan_l1(
            &view.messages,
            &view.sources,
            &strict,
            &BTreeSet::new(),
            &contract(),
        )
        .unwrap()
        .is_none()
    );

    // Two eligible results but only one allowed transform.
    let call_a = Uuid::new_v4();
    let call_b = Uuid::new_v4();
    let content = big_content();
    let messages = vec![
        json!({"role": "system", "content": "system"}),
        json!({"role": "user", "content": "go"}),
        assistant_call("call-1", "file.read"),
        tool_message("call-1", &content),
        assistant_call("call-2", "file.list"),
        tool_message("call-2", &content),
        json!({"role": "assistant", "content": "done"}),
        json!({"role": "user", "content": "next"}),
    ];
    let sources = vec![
        source("user.message", 1, None),
        source("model.response", 2, None),
        source(
            "tool.result",
            3,
            Some(facts(call_a, "call-1", "ok", "read")),
        ),
        source("model.response", 4, None),
        source(
            "tool.result",
            5,
            Some(facts(call_b, "call-2", "ok", "read")),
        ),
        source("model.response", 6, None),
        source("user.message", 7, None),
    ];
    let mut one = limits();
    one.max_transforms = 1;
    let draft = plan_l1(&messages, &sources, &one, &BTreeSet::new(), &contract())
        .unwrap()
        .unwrap();
    assert_eq!(draft.transforms.len(), 1);
    assert_eq!(draft.candidates, 2);
    assert!(
        draft
            .skipped
            .iter()
            .any(|skip| skip.reason == SKIP_MAX_TRANSFORMS)
    );
}

#[test]
fn plan_l1_keeps_large_savings_when_candidates_exceed_max_transforms() {
    let contents = [4_000usize, 7_000, 12_000, 10_000];
    let calls = ["call-1", "call-2", "call-3", "call-4"];
    let mut messages = vec![
        json!({"role": "system", "content": "system"}),
        json!({"role": "user", "content": "please"}),
    ];
    let mut sources = vec![source("user.message", 1, None)];
    let mut seq = 2u64;
    for (index, (call, bytes)) in calls.iter().zip(contents).enumerate() {
        let call_id = Uuid::new_v4();
        messages.push(assistant_call(call, "file.read"));
        let content = format!("{{\"payload\":\"{}\"}}", "x".repeat(bytes));
        messages.push(tool_message(call, &content));
        sources.push(source("model.response", seq, None));
        sources.push(source(
            "tool.result",
            seq + 1,
            Some(facts(call_id, call, "ok", "read")),
        ));
        seq += 2;
        assert_eq!(sources.len(), messages.len() - 1, "pair {index}");
    }
    messages.push(json!({"role": "assistant", "content": "done"}));
    sources.push(source("model.response", seq, None));
    messages.push(json!({"role": "user", "content": "next"}));
    sources.push(source("user.message", seq + 1, None));

    // Four large results are candidates, but only two may be transformed. The
    // fourth tool result is recent (keep_recent_messages = 4) and stays protected.
    let mut one = limits();
    one.keep_recent_messages = 4;
    one.max_transforms = 2;
    let draft = plan_l1(&messages, &sources, &one, &BTreeSet::new(), &contract())
        .unwrap()
        .expect("bounded transforms");
    assert_eq!(draft.candidates, 4);
    assert_eq!(draft.transforms.len(), 2);
    let selected: Vec<Uuid> = draft
        .transforms
        .iter()
        .map(|transform| transform.target_event_id)
        .collect();
    // The older 4,000-byte result is skipped in favour of the 7,000- and
    // 12,000-byte results, still emitted in history order.
    assert_eq!(selected, vec![sources[4].event_id, sources[6].event_id]);
    assert!(draft.skipped.iter().any(|skip| {
        skip.target_event_id == sources[2].event_id && skip.reason == SKIP_MAX_TRANSFORMS
    }));
    assert!(draft.skipped.iter().any(|skip| {
        skip.target_event_id == sources[8].event_id && skip.reason == SKIP_RECENT_WINDOW
    }));
    assert!(!selected.contains(&sources[8].event_id));

    let plan = draft
        .clone()
        .into_plan(&contract(), meta(50_000, 20_000))
        .expect("valid plan");
    assert_eq!(plan.l1.applied, 2);
    encode_plan(&plan).expect("encodable plan");

    let ids: Vec<Uuid> = sources.iter().map(|source| source.event_id).collect();
    let mut applied = messages.clone();
    draft.apply(&mut applied, &ids).unwrap();
    assert_ne!(applied[5], messages[5]);
    assert_ne!(applied[7], messages[7]);
    assert_eq!(
        applied[3], messages[3],
        "max-transform skip stays untouched"
    );
    assert_eq!(
        applied[8..],
        messages[8..],
        "recent protected window stays untouched"
    );
}

#[test]
fn plan_l1_keeps_protective_skips_when_discarded_candidates_exceed_cap() {
    let mut messages = vec![
        json!({"role": "system", "content": "system"}),
        json!({"role": "user", "content": "start"}),
    ];
    let mut sources = vec![source("user.message", 1, None)];
    let mut seq = 2u64;
    let push_tool = |messages: &mut Vec<Value>,
                     sources: &mut Vec<MessageSource>,
                     seq: &mut u64,
                     id: &str,
                     bytes: usize,
                     effect: &str| {
        let call_id = Uuid::new_v4();
        messages.push(assistant_call(id, "file.read"));
        messages.push(tool_message(id, &"x".repeat(bytes)));
        sources.push(source("model.response", *seq, None));
        let event = source(
            "tool.result",
            *seq + 1,
            Some(facts(call_id, id, "completed", effect)),
        );
        let event_id = event.event_id;
        sources.push(event);
        *seq += 2;
        event_id
    };

    // 65 smaller old candidates discarded via max_transforms.
    for i in 0..65 {
        push_tool(
            &mut messages,
            &mut sources,
            &mut seq,
            &format!("small-{i}"),
            4_500,
            "read",
        );
    }
    // 64 larger eligible candidates selected for transforms.
    for i in 0..MAX_TRANSFORMS {
        push_tool(
            &mut messages,
            &mut sources,
            &mut seq,
            &format!("big-{i}"),
            12_000,
            "read",
        );
    }
    // Late protective skips must survive truncation to MAX_TRANSFORMS.
    let unknown_id = push_tool(
        &mut messages,
        &mut sources,
        &mut seq,
        "unk",
        9_000,
        "unknown",
    );
    let recent_id = push_tool(&mut messages, &mut sources, &mut seq, "rec", 9_000, "read");

    let mut cfg = limits();
    cfg.keep_recent_messages = 2;
    cfg.max_transforms = MAX_TRANSFORMS;
    let draft = plan_l1(&messages, &sources, &cfg, &BTreeSet::new(), &contract())
        .unwrap()
        .expect("plan created");
    assert_eq!(draft.transforms.len(), MAX_TRANSFORMS);
    assert_eq!(draft.skipped.len(), MAX_TRANSFORMS);
    assert!(
        draft.skipped.iter().any(|skip| {
            skip.target_event_id == unknown_id && skip.reason == SKIP_UNKNOWN_EFFECT
        })
    );
    assert!(
        draft
            .skipped
            .iter()
            .any(|skip| { skip.target_event_id == recent_id && skip.reason == SKIP_RECENT_WINDOW })
    );
    // Skipped list remains in ascending history order.
    let positions: Vec<usize> = draft
        .skipped
        .iter()
        .map(|skip| {
            sources
                .iter()
                .position(|source| source.event_id == skip.target_event_id)
                .unwrap()
        })
        .collect();
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn truncation_respects_utf8_boundaries_and_never_grows() {
    let content = "😀中".repeat(200);
    assert!(content.len() > 1000);
    let truncated =
        truncate_tool_content(&content, Uuid::new_v4(), "file.read", 20, 75).expect("truncatable");
    assert!(truncated.content.starts_with(TRUNCATION_PREFIX));
    assert!(truncated.content.ends_with('中'));
    assert_eq!(
        truncated.head_bytes + truncated.tail_bytes + truncated.omitted_bytes,
        truncated.original_bytes
    );
    assert!(truncated.head_bytes > 0 && truncated.tail_bytes > 0);
    assert!(truncated.content.len() < content.len());
    assert!(truncated.content.contains("bytes omitted by the Harness"));

    // Content that cannot produce two non-empty kept windows is refused.
    assert!(truncate_tool_content("short", Uuid::new_v4(), "x", 256, 75).is_none());
    assert!(truncate_tool_content("", Uuid::new_v4(), "x", 256, 75).is_none());
    assert!(truncate_tool_content("x".repeat(100).as_str(), Uuid::new_v4(), "x", 0, 75).is_none());
}

#[test]
fn direct_read_marker_respects_the_asset_limit_and_reuses_frozen_text() {
    let mut view = selectable_view(&"中".repeat(40_000));
    let mut limits = limits();
    limits.min_result_bytes = 65_536;
    limits.preview_bytes = MAX_REPLACEMENT_BYTES as usize;
    let draft = |view: &View| {
        plan_l1(
            &view.messages,
            &view.sources,
            &limits,
            &BTreeSet::new(),
            &contract(),
        )
        .unwrap()
        .unwrap()
    };
    let old = draft(&view);
    let target = &old.transforms[0];
    view.sources[2].tool_result.as_mut().unwrap().direct_read = true;
    let fresh = draft(&view);
    let text = std::str::from_utf8(&fresh.replacements[0].content).unwrap();
    assert!(text.contains("context_event_get"));
    assert!(text.len() <= MAX_REPLACEMENT_BYTES as usize);
    let new = &fresh.transforms[0];
    assert_eq!(
        new.head_bytes + new.tail_bytes + new.omitted_bytes,
        new.original_bytes
    );
    assert_eq!(new.head_bytes % 3, 0);
    assert_eq!(new.tail_bytes % 3, 0);
    let pins = BTreeMap::from([(
        target.target_event_id,
        target.replacement_asset.sha256.clone(),
    )]);
    let restored = plan_l1_pinned_only(
        &view.messages,
        &view.sources,
        &limits,
        &BTreeSet::new(),
        &contract(),
        &pins,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        restored.replacements[0].content,
        old.replacements[0].content
    );
}

#[test]
fn apply_keeps_role_and_tool_call_id_and_rejects_a_second_application() {
    let view = selectable_view(&big_content());
    let draft = plan_l1(
        &view.messages,
        &view.sources,
        &limits(),
        &BTreeSet::new(),
        &contract(),
    )
    .unwrap()
    .unwrap();
    let ids: Vec<Uuid> = view.sources.iter().map(|source| source.event_id).collect();
    let mut messages = view.messages.clone();
    draft.apply(&mut messages, &ids).unwrap();
    assert_eq!(messages[3]["role"], "tool");
    assert_eq!(messages[3]["tool_call_id"], "call-1");
    assert_eq!(
        messages[3]["content"].as_str().unwrap(),
        String::from_utf8(draft.replacements[0].content.clone()).unwrap()
    );
    assert_eq!(messages[2], view.messages[2]);
    assert_eq!(messages[4], view.messages[4]);
    // Applying the frozen plan twice is a digest mismatch, never a silent no-op.
    assert_eq!(
        draft.apply(&mut messages, &ids).unwrap_err(),
        PlanError::MessageMismatch
    );
}

#[test]
fn plan_roundtrip_and_validation_negatives() {
    let view = selectable_view(&big_content());
    let plan = plan_for(&view);
    let bytes = encode_plan(&plan).unwrap();
    assert_eq!(decode_plan(&bytes).unwrap(), plan);
    let summary = plan_summary(&plan);
    assert_eq!(summary["reason"], REASON_BUDGET);
    assert_eq!(summary["l1"]["transforms"], 1);
    assert_eq!(summary["l2"], Value::Null);
    assert_eq!(summary["after_bytes"], plan.gate.after_body_bytes);

    let mutations: Vec<fn(&mut Plan)> = vec![
        |plan: &mut Plan| plan.version = 2,
        |plan: &mut Plan| plan.reason = "manual".into(),
        |plan: &mut Plan| plan.contract.id = "unknown/v1".into(),
        |plan: &mut Plan| plan.gate.after_body_bytes = plan.gate.before_body_bytes,
        |plan: &mut Plan| plan.gate.input_limit_bytes += 1,
        |plan: &mut Plan| plan.l1.transforms[0].kind = "tool_result_delete".into(),
        |plan: &mut Plan| plan.l1.transforms[0].replacement_asset.sha256 = "not-a-hash".into(),
        |plan: &mut Plan| plan.l1.transforms[0].replacement_bytes = 1,
        |plan: &mut Plan| plan.l1.transforms.push(plan.l1.transforms[0].clone()),
        |plan: &mut Plan| plan.l1.replaced_bytes = 1,
    ];
    for mutate in mutations {
        let mut tampered = plan.clone();
        mutate(&mut tampered);
        assert!(validate_plan(&tampered).is_err());
    }
    assert!(decode_plan(&vec![b'{'; MAX_PLAN_BYTES + 1]).is_err());
    assert!(decode_plan(b"not json").is_err());
}

#[test]
fn snapshot_plan_summary_matches_plan_fields() {
    let view = selectable_view(&big_content());
    let plan = plan_for(&view);
    let summary = plan_summary(&plan);
    assert_eq!(
        summary["contract"],
        json!({"id": CONTRACT_ID, "revision": CONTRACT_REVISION})
    );
    assert_eq!(summary["before_bytes"], plan.gate.before_body_bytes);
    assert_eq!(summary["after_bytes"], plan.gate.after_body_bytes);
    assert_eq!(
        summary["before_estimate_tokens"],
        plan.gate.before_estimate_tokens
    );
    assert_eq!(
        summary["after_estimate_tokens"],
        plan.gate.after_estimate_tokens
    );
    assert_eq!(summary["l1"]["replaced_bytes"], plan.l1.replaced_bytes);
}

#[test]
fn full_l2_coverage_fits_the_frozen_plan() {
    let mut plan = v2_plan();
    let l2 = plan.l2.as_mut().unwrap();
    let messages: Vec<_> = (0..MAX_L2_COVERED_MESSAGES)
        .map(|index| PlanCoveredMessage {
            event_id: Uuid::from_u128(10_000 + index as u128),
            seq: (u64::MAX - (MAX_L2_COVERED_MESSAGES - index) as u64).to_string(),
            sha256: digest(&index.to_le_bytes()),
        })
        .collect();
    l2.covered = PlanCovered {
        count: messages.len() as u32,
        first_event_id: messages.first().unwrap().event_id,
        last_event_id: messages.last().unwrap().event_id,
        digest: covered_digest(&messages).unwrap(),
        messages,
    };
    l2.protected_event_ids = (0..MAX_L2_PROTECTED)
        .map(|index| Uuid::from_u128(20_000 + index as u128))
        .collect();
    let encoded = encode_plan(&plan).unwrap();
    assert_eq!(decode_plan(&encoded).unwrap(), plan);
}

#[test]
fn plan_v2_l2_summary_roundtrips_and_rejects_protected_or_inconsistent_cover() {
    let plan = v2_plan();
    assert_eq!(plan.version, PLAN_FORMAT_VERSION_V2);
    let bytes = encode_plan(&plan).unwrap();
    let decoded = decode_plan(&bytes).unwrap();
    assert_eq!(decoded, plan);
    assert_eq!(decoded.l2.as_ref().unwrap().covered.count, 2);

    let summary = plan_summary(&plan);
    assert_eq!(summary["l2"]["summary_asset"]["bytes"], 120);
    assert_eq!(summary["l2"]["covered"]["count"], 2);
    assert_eq!(
        summary["l2"]["covered"]["digest"],
        plan.l2.as_ref().unwrap().covered.digest
    );
    assert_eq!(summary["l2"]["insertion_index"], 0);

    let mutations: Vec<fn(&mut Plan)> = vec![
        |plan: &mut Plan| plan.version = PLAN_FORMAT_VERSION,
        |plan: &mut Plan| plan.version = 3,
        |plan: &mut Plan| plan.l2 = None,
        |plan: &mut Plan| plan.l2.as_mut().unwrap().summary_asset.sha256 = "nope".into(),
        |plan: &mut Plan| plan.l2.as_mut().unwrap().summary_bytes += 1,
        |plan: &mut Plan| {
            plan.l2.as_mut().unwrap().summary_asset.bytes = MAX_L2_SUMMARY_BYTES + 1;
            plan.l2.as_mut().unwrap().summary_bytes = MAX_L2_SUMMARY_BYTES + 1;
        },
        |plan: &mut Plan| plan.l2.as_mut().unwrap().summary_estimated_tokens = 0,
        |plan: &mut Plan| plan.l2.as_mut().unwrap().keep_recent_messages = 1,
        |plan: &mut Plan| plan.l2.as_mut().unwrap().keep_recent_messages = 65,
        |plan: &mut Plan| plan.l2.as_mut().unwrap().l1_keep_recent_messages = 1,
        |plan: &mut Plan| plan.l2.as_mut().unwrap().l1_keep_recent_messages = 65,
        |plan: &mut Plan| plan.l2.as_mut().unwrap().l1_keep_recent_messages = 3,
        |plan: &mut Plan| plan.l2.as_mut().unwrap().covered.count += 1,
        |plan: &mut Plan| plan.l2.as_mut().unwrap().covered.messages[1].sha256 = "x".repeat(63),
        |plan: &mut Plan| plan.l2.as_mut().unwrap().covered.messages[1].seq = "1".into(),
        |plan: &mut Plan| {
            plan.l2.as_mut().unwrap().covered.messages[1].event_id = Uuid::from_u128(100)
        },
        |plan: &mut Plan| plan.l2.as_mut().unwrap().covered.digest = "d".repeat(64),
        |plan: &mut Plan| plan.l2.as_mut().unwrap().covered.first_event_id = Uuid::nil(),
        |plan: &mut Plan| plan.l2.as_mut().unwrap().insertion_index = 1_000_001,
        |plan: &mut Plan| {
            plan.l2.as_mut().unwrap().protected_event_ids = vec![Uuid::from_u128(100)]
        },
        |plan: &mut Plan| {
            plan.l2.as_mut().unwrap().protected_event_ids =
                vec![Uuid::from_u128(200), Uuid::from_u128(200)]
        },
        |plan: &mut Plan| plan.l2.as_mut().unwrap().protected_event_ids = vec![Uuid::nil()],
        |plan: &mut Plan| plan.l2.as_mut().unwrap().before_body_bytes += 1,
        |plan: &mut Plan| plan.l2.as_mut().unwrap().after_estimate_tokens += 1,
        |plan: &mut Plan| plan.reason = "manual".into(),
    ];
    for mutate in mutations {
        let mut tampered = plan.clone();
        mutate(&mut tampered);
        assert!(validate_plan(&tampered).is_err());
        assert!(encode_plan(&tampered).is_err());
    }

    // L2 is allowed to supersede an L1 transform target: replay applies L1
    // first and coverage digests are post-L1. Only recent/unknown skips protect.
    let mut superseding = plan.clone();
    superseding.l1.transforms[0].target_event_id =
        superseding.l2.as_ref().unwrap().covered.messages[0].event_id;
    assert!(validate_plan(&superseding).is_ok());
    assert!(encode_plan(&superseding).is_ok());

    // A version-1 plan may not grow an L2 segment, even a well-formed one.
    let mut v1_with_l2 = plan_for(&selectable_view(&big_content()));
    v1_with_l2.l2 = Some(l2_segment(&v1_with_l2.gate));
    assert!(validate_plan(&v1_with_l2).is_err());

    // A static summary marker is not a fresh user instruction.
    let message = l2_summary_message(
        "bounded summary",
        &crate::providers::chat::ProviderConfig::default(),
    );
    assert_eq!(message["role"], "assistant");
    assert_ne!(message["role"], "system");
    assert_ne!(message["role"], "user");
    assert_ne!(message["role"], "developer");
    assert!(message.get("tool_calls").is_none());
    assert_eq!(message["reasoning_content"], L2_SYNTHETIC_REASONING);
    assert!(
        message["content"]
            .as_str()
            .unwrap()
            .starts_with(L2_SUMMARY_PREFIX)
    );
    assert!(
        message["content"]
            .as_str()
            .unwrap()
            .contains("no authority")
    );
}

#[test]
fn l2_fallback_gate_eliminates_dead_zone_and_stays_monotone() {
    let make_fallback = |window: u64, output: u64, cap: Option<u64>, after: u64| {
        let mut plan = v2_plan();
        plan.version = PLAN_FORMAT_VERSION_V3;
        let effective = cap.map_or(window, |c| c.min(window));
        plan.gate = PlanGate {
            input_limit_bytes: l2_window_fallback_limit(window, output, cap),
            budget_tokens: effective,
            window_tokens: window,
            output_reserve_tokens: output,
            before_body_bytes: after + 100_000,
            after_body_bytes: after,
            before_estimate_tokens: after + 100_000 + output + 256,
            after_estimate_tokens: after + output + 256,
            estimator: ESTIMATOR.into(),
            window_fallback: Some(L2WindowFallback {
                explicit_input_cap: cap,
            }),
        };
        plan.l2 = Some(l2_segment(&plan.gate));
        plan
    };

    // 1M / 8192: strict = 800,000 (80% cap), fallback = 810,000 (no dead zone).
    let mut strict_plan = v2_plan();
    strict_plan.gate = PlanGate {
        input_limit_bytes: 800_000,
        budget_tokens: 1_000_000,
        window_tokens: 1_000_000,
        output_reserve_tokens: 8_192,
        before_body_bytes: 1_100_000,
        after_body_bytes: 800_000,
        before_estimate_tokens: 1_100_000 + 8_192 + 256,
        after_estimate_tokens: 800_000 + 8_192 + 256,
        estimator: ESTIMATOR.into(),
        window_fallback: None,
    };
    strict_plan.l2 = Some(l2_segment(&strict_plan.gate));
    assert!(encode_plan(&strict_plan).is_ok());

    // Legacy persisted plans recorded before the 80% hard cap remain replay-valid.
    let mut legacy_strict_plan = v2_plan();
    legacy_strict_plan.gate = PlanGate {
        input_limit_bytes: 991_552,
        budget_tokens: 1_000_000,
        window_tokens: 1_000_000,
        output_reserve_tokens: 8_192,
        before_body_bytes: 1_100_000,
        after_body_bytes: 991_552,
        before_estimate_tokens: 1_100_000 + 8_192 + 256,
        after_estimate_tokens: 991_552 + 8_192 + 256,
        estimator: ESTIMATOR.into(),
        window_fallback: None,
    };
    legacy_strict_plan.l2 = Some(l2_segment(&legacy_strict_plan.gate));
    assert!(encode_plan(&legacy_strict_plan).is_ok());

    for valid_after in [800_001, 805_000, 810_000] {
        let plan = make_fallback(1_000_000, 8_192, None, valid_after);
        assert_eq!(decode_plan(&encode_plan(&plan).unwrap()).unwrap(), plan);
    }
    // At or below strict must use v2, not v3.
    assert!(encode_plan(&make_fallback(1_000_000, 8_192, None, 800_000)).is_err());
    // Above fallback must be rejected.
    assert!(encode_plan(&make_fallback(1_000_000, 8_192, None, 810_001)).is_err());
    assert!(encode_plan(&make_fallback(1_000_000, 8_192, None, 1_005_000)).is_err());

    // budget_tokens = window + output is rejected for fallback plans.
    let mut bad_budget = make_fallback(1_000_000, 8_192, None, 805_000);
    bad_budget.gate.budget_tokens = 1_008_192;
    assert!(encode_plan(&bad_budget).is_err());

    // Large output reserves (64K / 128K) keep bounded 1% fallback.
    assert!(encode_plan(&make_fallback(256_000, 64_000, None, 194_304)).is_ok());
    assert!(encode_plan(&make_fallback(256_000, 64_000, None, 194_305)).is_err());
    assert!(encode_plan(&make_fallback(1_000_000, 128_000, None, 810_000)).is_ok());
    assert!(encode_plan(&make_fallback(1_000_000, 128_000, None, 810_001)).is_err());

    // Zero strict room rejects fallback even if margin > 256.
    assert!(encode_plan(&make_fallback(64_000, 64_000, None, 1)).is_err());

    // An explicit cap still wins even when it is above the model window.
    let mut capped = make_fallback(256_000, 64_000, Some(257_000), 192_000);
    assert_eq!(capped.gate.input_limit_bytes, 192_744);
    assert_eq!(
        plan_summary(&capped)["admission"],
        "provider_window_fallback"
    );
    assert!(encode_plan(&capped).is_ok());
    capped.gate.after_body_bytes = 192_745;
    capped.gate.after_estimate_tokens = 192_745 + 64_000 + 256;
    assert!(encode_plan(&capped).is_err());
}

#[test]
fn l2_covered_cannot_intersect_l1_recent_or_unknown_skips() {
    let prepare = || {
        let mut plan = v2_plan();
        plan.l1.transforms.clear();
        plan.l1.applied = 0;
        plan.l1.replaced_bytes = 0;
        plan.l1.candidates = 0;
        plan
    };

    for reason in [SKIP_RECENT_WINDOW, SKIP_UNKNOWN_EFFECT] {
        let mut plan = prepare();
        let covered_id = plan.l2.as_ref().unwrap().covered.messages[0].event_id;
        plan.l1.skipped = vec![PlanSkipped {
            target_event_id: covered_id,
            reason: reason.into(),
        }];
        assert!(
            validate_plan(&plan).is_err(),
            "L2 must not cover L1 {reason} target"
        );
        assert!(encode_plan(&plan).is_err());
    }

    // A protective skip for a different event does not block coverage.
    let mut plan = prepare();
    plan.l1.skipped = vec![PlanSkipped {
        target_event_id: Uuid::from_u128(999),
        reason: SKIP_RECENT_WINDOW.into(),
    }];
    assert!(validate_plan(&plan).is_ok());

    // Ordinary skipped reasons do not assert protection and remain coverable.
    for reason in [
        SKIP_ALREADY_COMPACTED,
        SKIP_INSUFFICIENT_SAVINGS,
        SKIP_MAX_TRANSFORMS,
    ] {
        let mut plan = prepare();
        let covered_id = plan.l2.as_ref().unwrap().covered.messages[0].event_id;
        plan.l1.skipped = vec![PlanSkipped {
            target_event_id: covered_id,
            reason: reason.into(),
        }];
        assert!(
            validate_plan(&plan).is_ok(),
            "ordinary skip {reason} must remain coverable"
        );
        assert!(encode_plan(&plan).is_ok());
    }
}

#[test]
fn l2_summary_output_is_strict_bounded_and_deterministic() {
    let valid = json!({
        "goal": "ship the bounded fix",
        "constraints": ["no model calls in tests"],
        "completed": [
            {"action": "edited parser", "result_ref": "event:abc", "unknown": false},
            {"action": "probed external state", "unknown": true}
        ],
        "open": ["verify export"],
        "risks": ["provider may reject assistant summary"],
        "next": ["run replay"]
    });
    let bytes = serde_json::to_vec(&valid).unwrap();
    let (parsed, rendered) = parse_l2_summary(&bytes).unwrap();
    assert_eq!(parsed.goal, "ship the bounded fix");
    let fenced = format!("```json\r\n{valid}\r\n```");
    let (stored, text) = parse_l2_reply(&fenced).unwrap();
    assert_eq!(stored, valid.to_string());
    assert_eq!(text, rendered);
    assert!(parse_l2_summary(fenced.as_bytes()).is_err());
    assert!(parse_l2_reply(&format!("prefix {fenced}")).is_err());
    assert!(parse_l2_reply(&format!("{fenced}\n{fenced}")).is_err());
    assert_eq!(parse_l2_reply("{").unwrap_err(), "invalid_json");
    assert_eq!(parse_l2_reply("{}").unwrap_err(), "invalid_summary_fields");
    assert_eq!(
        parse_l2_reply(&" ".repeat(L2_SUMMARY_OUTPUT_MAX_BYTES + 1)).unwrap_err(),
        "summary_too_large"
    );
    assert_eq!(rendered, parse_l2_summary(&bytes).unwrap().1);
    assert!(rendered.contains("result_ref: event:abc"));
    assert!(rendered.contains("outcome: unknown"));

    let mut unknown_field = valid.clone();
    unknown_field["extra"] = json!(true);
    assert_eq!(
        parse_l2_summary(&serde_json::to_vec(&unknown_field).unwrap()).unwrap_err(),
        PlanError::InvalidPlan
    );
    let mut missing = valid.clone();
    missing.as_object_mut().unwrap().remove("risks");
    assert!(parse_l2_summary(&serde_json::to_vec(&missing).unwrap()).is_err());
    let mut too_many = valid.clone();
    too_many["constraints"] = json!(vec!["x"; L2_SUMMARY_ITEM_LIMIT + 1]);
    assert!(parse_l2_summary(&serde_json::to_vec(&too_many).unwrap()).is_err());
    let mut too_long = valid.clone();
    too_long["goal"] = json!("x".repeat(L2_SUMMARY_FIELD_MAX_BYTES + 1));
    assert!(parse_l2_summary(&serde_json::to_vec(&too_long).unwrap()).is_err());
    assert!(parse_l2_summary(&vec![b'x'; L2_SUMMARY_OUTPUT_MAX_BYTES + 1]).is_err());
    assert!(parse_l2_summary(b"not a json object").is_err());
}

#[test]
fn manual_keeps_oversized_and_uncertain_groups_and_finds_later_history() {
    let view = selectable_view(&big_content());
    let mut messages = view.messages.clone();
    let mut sources = view.sources.clone();
    sources[0].kind = crate::projection::CHECKPOINT_KIND.into();
    let keep = sources.len() - 3;
    assert_eq!(
        l2_start(&messages, &sources, keep, 1200, true),
        Err("l2_input_limit")
    );
    sources[2].tool_result.as_mut().unwrap().effect = "unknown".into();
    assert_eq!(
        l2_start(&messages, &sources, keep, L2_SUMMARY_INPUT_MAX_BYTES, true),
        Err("l2_protected_tool")
    );
    messages.insert(4, json!({"role":"user","content":"later history"}));
    sources.insert(3, source("user.message", 4, None));
    // A short instruction before an unresolved group cannot pay for
    // even the fixed summary marker. Do not let it starve the suffix.
    sources[0].kind = "user.message".into();
    assert_eq!(
        l2_start(&messages, &sources, keep, L2_SUMMARY_INPUT_MAX_BYTES, true),
        Ok(3)
    );
    sources[0].kind = crate::projection::CHECKPOINT_KIND.into();
    assert_eq!(
        l2_start(&messages, &sources, keep, L2_SUMMARY_INPUT_MAX_BYTES, true),
        Ok(3)
    );
    sources[2].tool_result.as_mut().unwrap().effect = "none".into();
    assert_eq!(l2_start(&messages, &sources, keep, 1200, true), Ok(3));
    assert_eq!(
        l2_start(&messages, &sources, keep, L2_SUMMARY_INPUT_MAX_BYTES, true),
        Ok(0)
    );
}

#[test]
fn automatic_l2_only_moves_past_complete_protected_groups() {
    let View {
        mut messages,
        mut sources,
        ..
    } = selectable_view(&big_content());
    messages.insert(4, json!({"role":"user","content":"later history"}));
    sources.insert(3, source("user.message", 4, None));
    assert_eq!(
        l2_start(&messages, &sources, 2, 1200, false),
        Err("l2_no_new_history")
    );
    sources[2].tool_result.as_mut().unwrap().effect = "unknown".into();
    assert_eq!(
        l2_start(&messages, &sources, 2, 1200, false),
        Err("l2_no_new_history")
    );
    messages[4]["content"] = json!("later history".repeat(10));
    assert_eq!(
        l2_start(&messages, &sources, 2, 1200, false),
        Err("l2_no_new_history")
    );
    messages[4]["content"] = json!("later history".repeat(25));
    assert_eq!(l2_start(&messages, &sources, 2, 1200, false), Ok(3));
    assert_eq!(
        l2_start(&messages, &sources, 3, 1200, false),
        Err("l2_protected_tool")
    );
    sources[2].tool_result.as_mut().unwrap().provider_tool_id = "mismatch".into();
    assert_eq!(
        l2_start(&messages, &sources, 2, 1200, false),
        Err("l2_planning_failed")
    );
}

#[test]
fn oversized_parallel_tool_group_is_kept_whole_for_canonical_and_wire_limits() {
    let View {
        mut messages,
        mut sources,
        ..
    } = selectable_view("ok");
    // This exceeds the marker alone, but not the rendered summary template.
    messages[1]["content"] = json!("x".repeat(170));
    let mut second = assistant_call("call-2", "file.write")["tool_calls"][0].take();
    second["function"]["arguments"] = json!(json!({"text":"\"".repeat(800)}).to_string());
    messages[2]["tool_calls"]
        .as_array_mut()
        .unwrap()
        .push(second);
    messages.insert(4, tool_message("call-2", "done"));
    sources.insert(
        3,
        source(
            "tool.result",
            4,
            Some(facts(Uuid::new_v4(), "call-2", "completed", "write")),
        ),
    );
    messages.insert(
        5,
        json!({"role":"user","content":"later history".repeat(30)}),
    );
    sources.insert(4, source("user.message", 5, None));
    let group = l2_summary_entries(&messages[2..=4], &sources[1..4]);
    let size = encode_l2_summary_entries(&group, None).unwrap().len();
    for manual in [false, true] {
        // The short user instruction can remain outside the interval.
        assert_eq!(l2_start(&messages, &sources, 2, size, manual), Ok(1));
        assert_eq!(l2_start(&messages, &sources, 2, size - 1, manual), Ok(4));
        assert_eq!(
            l2_start(&messages, &sources, 3, size - 1, manual),
            Err("l2_input_limit")
        );
        assert_eq!(
            l2_start_with_fit(
                &messages,
                &sources,
                2,
                size * 2,
                manual,
                &Default::default(),
                |input| {
                    let wire = json!({"content":String::from_utf8(input).unwrap()});
                    Ok(wire.to_string().len() <= size + 500)
                }
            ),
            Ok(4)
        );
        assert_eq!(
            l2_start_with_fit(
                &messages,
                &sources,
                2,
                size * 2,
                manual,
                &Default::default(),
                |_| Err("l2_summary_request_invalid")
            ),
            Err("l2_summary_request_invalid")
        );
    }
    // Missing or mismatched results cannot be treated as a completed group.
    messages[4]["tool_call_id"] = json!("call-wrong");
    assert_eq!(
        l2_start(&messages, &sources, 2, size - 1, false),
        Err("l2_planning_failed")
    );
}

#[test]
fn l2_coverage_keeps_protected_pairs_recent_window_and_input_bound() {
    let view = selectable_view(&big_content());
    let messages = view.messages.clone();
    let sources = view.sources.clone();
    let coverage = plan_l2_coverage(&messages, &sources, 2, &[], L2_SUMMARY_INPUT_MAX_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(coverage.len(), 3);
    assert_eq!(coverage.insertion_index, 0);
    let input = l2_summary_input(&messages, &sources, &coverage).unwrap();
    assert!(input.len() <= L2_SUMMARY_INPUT_MAX_BYTES);

    let coverage = plan_l2_coverage(&messages, &sources, 3, &[], L2_SUMMARY_INPUT_MAX_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(coverage.len(), 1);

    let mut unknown = sources.clone();
    unknown[2].tool_result.as_mut().unwrap().effect = "unknown".into();
    let coverage = plan_l2_coverage(&messages, &unknown, 2, &[], L2_SUMMARY_INPUT_MAX_BYTES)
        .unwrap()
        .unwrap();
    assert_eq!(coverage.len(), 1);

    let skipped = vec![PlanSkipped {
        target_event_id: sources[0].event_id,
        reason: SKIP_RECENT_WINDOW.into(),
    }];
    assert!(
        plan_l2_coverage(&messages, &sources, 2, &skipped, L2_SUMMARY_INPUT_MAX_BYTES)
            .unwrap()
            .is_none()
    );

    let coverage = plan_l2_coverage(&messages, &sources, 2, &[], 1024)
        .unwrap()
        .unwrap();
    assert_eq!(coverage.len(), 1);
    assert!(
        plan_l2_coverage(&messages, &sources, 2, &[], 1)
            .unwrap()
            .is_none()
    );

    let mut malformed = sources.clone();
    malformed[2].tool_result = None;
    assert_eq!(
        plan_l2_coverage(&messages, &malformed, 2, &[], L2_SUMMARY_INPUT_MAX_BYTES).unwrap_err(),
        PlanError::Structure
    );

    let mut with_reasoning = messages.clone();
    with_reasoning[2]["reasoning_content"] = json!("SECRET_CHAIN_OF_THOUGHT");
    let coverage = plan_l2_coverage(
        &with_reasoning,
        &sources,
        2,
        &[],
        L2_SUMMARY_INPUT_MAX_BYTES,
    )
    .unwrap()
    .unwrap();
    let input =
        String::from_utf8(l2_summary_input(&with_reasoning, &sources, &coverage).unwrap()).unwrap();
    assert!(!input.contains("SECRET_CHAIN_OF_THOUGHT"));
}

#[test]
fn l2_extension_only_adds_closed_tool_groups_with_known_outcomes() {
    let mut view = selectable_view(&big_content());
    view.messages[2]["reasoning_content"] = json!("not part of summary input");
    let result = view.sources[2].tool_result.as_mut().unwrap();
    result.status = "failed".into();
    result.effect = "none".into();
    let prior = Some((1, "validated prior summary"));
    let plan = |sources: &[MessageSource], prior| {
        plan_l2_coverage_after(
            &view.messages,
            sources,
            2,
            &[],
            L2_SUMMARY_INPUT_MAX_BYTES,
            prior,
        )
        .unwrap()
    };
    let (coverage, new_ends) = plan(&view.sources, prior).unwrap();
    assert_eq!(coverage.len(), 3);
    assert_eq!(
        new_ends,
        [3],
        "never cut a new summary inside the tool group"
    );
    let input = l2_summary_input_after(
        &view.messages,
        &view.sources,
        &coverage,
        prior,
        SummaryInputForm::Full,
    )
    .unwrap();
    let body: Value = serde_json::from_slice(&input).unwrap();
    assert_eq!(body["version"], 2);
    assert_eq!(body["prior_summary"], "validated prior summary");
    let delta = body["messages"].as_array().unwrap();
    assert_eq!(delta.len(), 2);
    assert_eq!(delta[0]["message"]["role"], "assistant");
    assert!(delta[0]["message"].get("reasoning_content").is_none());
    assert_eq!(delta[1]["message"]["role"], "tool");
    assert!(plan(&view.sources, Some((2, "cut inside a tool group"))).is_none());

    for (status, effect) in [("failed", "unknown"), ("outcome_unknown", "none")] {
        let mut protected = view.sources.clone();
        let result = protected[2].tool_result.as_mut().unwrap();
        result.status = status.into();
        result.effect = effect.into();
        let (coverage, new_ends) = plan(&protected, prior).unwrap();
        assert_eq!(coverage.len(), 1);
        assert!(
            new_ends.is_empty(),
            "reuse does not permit covering an unknown effect"
        );
        assert!(
            l2_summary_input_after(
                &view.messages,
                &protected,
                &coverage,
                prior,
                SummaryInputForm::Full
            )
            .is_err()
        );
    }
}

#[test]
fn l2_coverage_tries_largest_shorter_prefix_after_hard_input_overflow() {
    let mut view = selectable_view(&big_content());
    view.messages[4]["content"] = json!("x".repeat(L2_SUMMARY_INPUT_MAX_BYTES));
    view.messages
        .push(json!({"role": "user", "content": "latest"}));
    view.sources.push(source("user.message", 6, None));
    let mut longest = L2Coverage {
        insertion_index: 0,
        covered: view.sources[..4]
            .iter()
            .zip(&view.messages[1..])
            .map(|(source, message)| PlanCoveredMessage {
                event_id: source.event_id,
                seq: source.seq.clone(),
                sha256: message_sha256(message).unwrap(),
            })
            .collect(),
    };
    assert_eq!(
        l2_summary_input(&view.messages, &view.sources, &longest),
        Err(PlanError::Limits),
    );

    let shorter = plan_l2_coverage(
        &view.messages,
        &view.sources,
        2,
        &[],
        L2_SUMMARY_INPUT_MAX_BYTES,
    )
    .unwrap()
    .expect("a shorter prefix contains the complete tool pair");
    assert_eq!(shorter.insertion_index, 0);
    assert_eq!(shorter.covered.as_slice(), &longest.covered[..3]);
    assert!(l2_summary_input(&view.messages, &view.sources, &shorter).is_ok());

    longest.covered[3].event_id = Uuid::nil();
    assert_eq!(
        l2_summary_input(&view.messages, &view.sources, &longest),
        Err(PlanError::Structure),
    );
}

#[test]
fn l2_coverage_counts_escaped_bytes_and_validates_tail_after_capacity_miss() {
    let mut view = selectable_view("quotes: \"; newline: \n; slash: \\; utf-8: 中");
    view.messages[2]["reasoning_content"] = json!("reasoning bytes are not summary input");
    let complete = plan_l2_coverage(
        &view.messages,
        &view.sources,
        2,
        &[],
        L2_SUMMARY_INPUT_MAX_BYTES,
    )
    .unwrap()
    .unwrap();
    assert_eq!(complete.len(), 3);
    let exact = l2_summary_input(&view.messages, &view.sources, &complete)
        .unwrap()
        .len();
    assert_eq!(
        plan_l2_coverage(&view.messages, &view.sources, 2, &[], exact).unwrap(),
        Some(complete),
    );

    let shorter = plan_l2_coverage(&view.messages, &view.sources, 2, &[], exact - 1)
        .unwrap()
        .unwrap();
    assert_eq!(shorter.len(), 1, "the cutoff cannot split the tool pair");

    view.sources.last_mut().unwrap().event_id = Uuid::nil();
    assert_eq!(
        plan_l2_coverage(&view.messages, &view.sources, 2, &[], exact - 1),
        Err(PlanError::Structure),
    );
}

#[test]
fn l2_summary_budget_and_wire_limits_are_exact() {
    // The canonical budget is the smaller of the fixed 1 MiB absolute cap and
    // the room left by the effective window (`min(window, cap)`), output
    // reserve, and fixed 2 KiB envelope.
    assert_eq!(
        ContextBudget::new(1_000_000, 128_000, None).summary_input_budget(),
        L2_SUMMARY_INPUT_MAX_BYTES
    );
    assert_eq!(
        ContextBudget::new(1_000_000, 64_000, Some(256_000)).summary_input_budget(),
        189_952 * 24 / 5
    );
    assert_eq!(
        ContextBudget::new(256 * 1024, 8_192, None).summary_input_budget(),
        L2_SUMMARY_INPUT_MAX_BYTES
    );
    assert_eq!(
        ContextBudget::new(64 * 1024, 8_192, None).summary_input_budget(),
        55_296 * 24 / 5
    );
    assert_eq!(
        ContextBudget::new(4_000_000, 120_000, None).summary_input_budget(),
        L2_SUMMARY_INPUT_MAX_BYTES
    );
    // A reserve that exhausts the window (or operator cap) yields a valid zero
    // budget, never an underflow.
    assert_eq!(
        ContextBudget::new(64 * 1024, 64_000, None).summary_input_budget(),
        0
    );
    assert_eq!(
        ContextBudget::new(1_000_000, 128_000, Some(64_000)).summary_input_budget(),
        0
    );
    assert_eq!(
        ContextBudget::new(4_096, u32::MAX, None).summary_input_budget(),
        0
    );

    // The wire ceiling is exact for both window and operator cap, and enforces
    // the 12 MiB serialized wire limit independently of token estimate.
    let budget = ContextBudget::new(100_000, 8_192, None);
    let exact = 100_000 - 8_192 - 256;
    assert!(budget.summary_wire_fits(exact, exact as u64));
    assert!(!budget.summary_wire_fits(exact, (exact + 1) as u64));
    assert!(!budget.summary_wire_fits((MAX_MAIN_REQUEST_WIRE_BYTES + 1) as usize, 100));
    assert!(!budget.summary_wire_fits(usize::MAX, u64::MAX));
    let capped = ContextBudget::new(1_000_000, 8_192, Some(100_000));
    assert!(capped.summary_wire_fits(exact, exact as u64));
    assert!(!capped.summary_wire_fits(exact, (exact + 1) as u64));

    // A zero canonical budget is a no-op, not a malformed planning request.
    let view = selectable_view(&big_content());
    assert!(
        plan_l2_coverage_after(&view.messages, &view.sources, 2, &[], 0, None)
            .unwrap()
            .is_none()
    );
    assert!(
        plan_l2_coverage(&view.messages, &view.sources, 2, &[], 0)
            .unwrap()
            .is_none()
    );
}

#[test]
fn context_budget_scheme_a_derives_consistent_monotone_limits() {
    // 64K/8K and 128K/8K: 80% hard cap and 85% soft ratio stay strictly monotone.
    let b64 = ContextBudget::new(64_000, 8_192, None);
    assert_eq!(b64.hard_trigger_limit(), 51_200);
    assert_eq!(b64.soft_pressure_byte_limit(), 43_520);

    let b128 = ContextBudget::new(128_000, 8_192, None);
    assert_eq!(b128.hard_trigger_limit(), 102_400);
    assert_eq!(b128.soft_pressure_byte_limit(), 87_040);
    assert!(b128.soft_pressure_byte_limit() > b64.soft_pressure_byte_limit());

    // 256K/64K: output reserve (25%) exceeds 20%, so output deduction governs.
    let b256 = ContextBudget::new(256_000, 64_000, None);
    assert_eq!(b256.hard_trigger_limit(), 191_744);
    assert_eq!(b256.soft_pressure_byte_limit(), 162_982);
    assert!(b256.soft_pressure_byte_limit() < b256.hard_trigger_limit() as usize);
    assert_eq!(b256.window_fallback_limit(), Some(194_304));
    assert_eq!(
        ContextBudget::new(256_000, 64_000, Some(256_000)).hard_trigger_limit(),
        191_744
    );
    assert_eq!(
        ContextBudget::new(256_000, 64_000, Some(256_000)).window_fallback_limit(),
        None
    );
    assert!(ContextBudget::new(256_000, 64_000, Some(256_000)).exceeds_operator_cap(191_745));
    // Under Scheme A, cap = 150K caps total window (150K - 64K - 256 = 85,744 < 80% * 150K).
    let capped = ContextBudget::new(256_000, 64_000, Some(150_000));
    assert_eq!(capped.effective_window(), 150_000);
    assert_eq!(capped.hard_trigger_limit(), 85_744);
    assert_eq!(capped.summary_input_budget(), 83_952 * 24 / 5);
    assert_eq!(capped.window_fallback_limit(), None);

    // 500K/64K: 80% hard cap = 400K, 85% soft = 340K.
    let b500 = ContextBudget::new(500_000, 64_000, None);
    assert_eq!(b500.hard_trigger_limit(), 400_000);
    assert_eq!(b500.soft_pressure_byte_limit(), 340_000);
    assert_eq!(b500.window_fallback_limit(), Some(405_000));

    // 1M/128K: 80% hard cap = 800K, default soft sweet spot capped at 500K.
    let b1m = ContextBudget::new(1_000_000, 128_000, None);
    assert_eq!(b1m.hard_trigger_limit(), 800_000);
    assert_eq!(b1m.send_limit(), 871_744);
    assert!(b1m.summary_wire_fits(3_000_000, 871_744));
    assert!(!b1m.summary_wire_fits(3_000_000, 871_745));
    assert_eq!(b1m.soft_pressure_byte_limit(), 500_000);
    assert_eq!(b1m.window_fallback_limit(), Some(810_000));

    // Explicit user cap overrides the default 500K soft-pressure sweet-spot ceiling.
    let b1m_explicit = ContextBudget::new(1_000_000, 128_000, Some(1_000_000));
    assert_eq!(b1m_explicit.hard_trigger_limit(), 800_000);
    assert_eq!(b1m_explicit.soft_pressure_byte_limit(), 680_000);
    assert_eq!(b1m_explicit.window_fallback_limit(), None);

    // A cap above window does not raise effective_window, and still caps fallback when binding.
    let over = ContextBudget::new(256_000, 64_000, Some(257_000));
    assert_eq!(over.effective_window(), 256_000);
    assert_eq!(over.hard_trigger_limit(), 191_744);
    assert_eq!(over.window_fallback_limit(), Some(192_744));
    assert!(!over.exceeds_operator_cap(192_744));
    assert!(over.exceeds_operator_cap(192_745));

    // Explicit cap below 80% * model_window is honored directly (minus output + 256)
    // without double-shrinking.
    let explicit_small = ContextBudget::new(1_000_000, 128_000, Some(600_000));
    assert_eq!(explicit_small.hard_trigger_limit(), 471_744);
    assert_eq!(explicit_small.soft_pressure_token_limit(), 400_982);

    // Optional soft_trigger_pct overrides soft threshold proportionally while keeping
    // the 80% hard gate untouched and staying strictly below hard_trigger_limit.
    let b1m_focus = ContextBudget::new(1_000_000, 128_000, None).with_soft_trigger_pct(Some(38));
    assert_eq!(b1m_focus.hard_trigger_limit(), 800_000);
    assert_eq!(b1m_focus.soft_pressure_token_limit(), 380_000);

    let b1m_bulk = ContextBudget::new(1_000_000, 128_000, None).with_soft_trigger_pct(Some(65));
    assert_eq!(b1m_bulk.hard_trigger_limit(), 800_000);
    assert_eq!(b1m_bulk.soft_pressure_token_limit(), 650_000);

    // When output_reserve > 20%, soft_trigger_pct still clamps at 95% of hard_trigger_limit.
    let b256_high_out = ContextBudget::new(256_000, 64_000, None).with_soft_trigger_pct(Some(72));
    assert_eq!(b256_high_out.hard_trigger_limit(), 191_744);
    assert_eq!(b256_high_out.soft_pressure_token_limit(), 191_744 * 19 / 20);

    // CompactionSettings validates soft_trigger_pct bounds (25..=72).
    let mut cfg = CompactionSettings::default();
    assert!(cfg.validate().is_ok());
    cfg.soft_trigger_pct = Some(25);
    assert!(cfg.validate().is_ok());
    cfg.soft_trigger_pct = Some(72);
    assert!(cfg.validate().is_ok());
    cfg.soft_trigger_pct = Some(24);
    assert!(cfg.validate().is_err());
    cfg.soft_trigger_pct = Some(73);
    assert!(cfg.validate().is_err());

    // Exhausted windows yield zero strict room and no window fallback.
    let tiny = ContextBudget::new(1_024, 2_048, None);
    assert_eq!(tiny.hard_trigger_limit(), 0);
    assert_eq!(tiny.soft_pressure_token_limit(), 0);
    assert_eq!(tiny.window_fallback_limit(), None);
}

#[test]
fn default_compaction_and_dsh_pressure_boundaries() {
    let settings = CompactionSettings::default();
    assert!(settings.enabled && settings.l1_enabled && settings.l2_enabled);
    assert!(
        serde_json::from_value::<CompactionSettings>(json!({}))
            .unwrap()
            .enabled
    );
    assert!(
        !serde_json::from_value::<CompactionSettings>(json!({"enabled": false}))
            .unwrap()
            .enabled
    );
    assert_eq!(
        ContextBudget::new(1_000_000, 128_000, None).soft_pressure_token_limit(),
        500_000
    );
    assert_eq!(
        ContextBudget::new(128_000, 8_192, None).soft_pressure_token_limit(),
        87_040
    );
    assert_eq!(
        ContextBudget::new(128_000, 8_192, Some(64_000)).soft_pressure_token_limit(),
        47_219
    );
    assert_eq!(pressure_input_tokens(1_025), 513);
}

#[test]
fn l2_enabled_defaults_true_and_old_settings_remain_compatible() {
    assert!(CompactionSettings::default().l2_enabled);
    let old: CompactionSettings = serde_json::from_value(json!({
        "enabled": true,
        "l1_enabled": true,
        "l1_keep_recent_messages": 4,
    }))
    .unwrap();
    assert!(old.l2_enabled);
    assert_eq!(old.l1_keep_recent_messages, 4);
    let disabled: CompactionSettings = serde_json::from_value(json!({
        "enabled": true,
        "l1_enabled": true,
        "l2_enabled": false,
    }))
    .unwrap();
    assert!(!disabled.l2_enabled);
}

#[test]
fn continued_history_summarizes_only_whole_turns_without_private_state() {
    let mut view = selectable_view(&big_content());
    view.messages[2]["provider_continuation"] = json!({"output":"opaque-call"});
    view.messages[4]["provider_continuation"] = json!({"signature":"opaque-reply"});
    view.messages[4]["reasoning_content"] = json!("hidden reasoning");
    view.messages.push(assistant_call("call-2", "file.read"));
    view.messages.push(tool_message("call-2", "fresh data"));
    view.sources.push(source("model.response", 6, None));
    view.sources.push(source(
        "tool.result",
        7,
        Some(facts(Uuid::new_v4(), "call-2", "completed", "read")),
    ));

    let plan = |sources: &[MessageSource], keep, limit| {
        plan_l2_coverage_after(&view.messages, sources, keep, &[], limit, None).unwrap()
    };
    let (coverage, ends) = plan(&view.sources, 2, L2_SUMMARY_INPUT_MAX_BYTES).unwrap();
    assert_eq!(ends, [4]);
    assert_eq!(coverage.len(), 4);
    assert_eq!(
        coverage.covered[3].sha256,
        message_sha256(&view.messages[4]).unwrap()
    );
    let input = l2_summary_input(&view.messages, &view.sources, &coverage).unwrap();
    let encoded = std::str::from_utf8(&input).unwrap();
    assert!(encoded.contains("call-1") && encoded.contains("done"));
    for private in [
        "opaque-",
        "provider_continuation",
        "hidden reasoning",
        "call-2",
    ] {
        assert!(!encoded.contains(private));
    }
    assert!(plan(&view.sources, 2, input.len()).is_some());
    assert!(plan(&view.sources, 2, input.len() - 1).is_none());
    assert_eq!(
        protected_l2_skip_reason(&view.messages, &view.sources, 2),
        "l2_input_limit"
    );
    assert!(plan(&view.sources, 4, L2_SUMMARY_INPUT_MAX_BYTES).is_none());
    assert_eq!(
        protected_l2_skip_reason(&view.messages, &view.sources, 4),
        "l2_recent_window"
    );
    let mut protected = view.sources.clone();
    protected[4].kind = "progress.reminder".into();
    assert!(plan(&protected, 2, L2_SUMMARY_INPUT_MAX_BYTES).is_none());
    assert_eq!(
        protected_l2_skip_reason(&view.messages, &protected, 2),
        "provider_continuation_protected"
    );
    protected[4].kind = "user.message".into();
    protected[2].tool_result.as_mut().unwrap().effect = "unknown".into();
    assert!(plan(&protected, 2, L2_SUMMARY_INPUT_MAX_BYTES).is_none());
    assert_eq!(
        protected_l2_skip_reason(&view.messages, &protected, 2),
        "l2_protected_tool"
    );
    assert!(!l2_interval_allowed(&view.messages, 1, 4));
    assert!(!l2_interval_allowed(&view.messages, 0, 3));
    view.messages[1]["image_inputs"] = json!([{}]);
    assert!(!l2_interval_allowed(&view.messages, 0, 4));
    assert!(l2_summary_input(&view.messages, &view.sources, &coverage).is_err());
}

#[test]
fn continued_history_extends_a_checkpoint_only_with_a_new_completed_turn() {
    use crate::providers::chat::{Profile, ProviderConfig};
    let config = ProviderConfig {
        profile: Profile::OpenAiResponses,
        reasoning_effort: Some("high".into()),
        ..Default::default()
    };
    let summary = l2_summary_message("prior", &config);
    assert!(summary.get("reasoning_content").is_none());
    let mut messages = vec![
        json!({"role":"system","content":"system"}),
        summary,
        json!({"role":"user","content":"second"}),
        json!({"role":"assistant","content":"reply"}),
        json!({"role":"user","content":"third"}),
        json!({"role":"assistant","content":"recent"}),
    ];
    let sources = [
        source(crate::projection::CHECKPOINT_KIND, 1, None),
        source("user.message", 2, None),
        source("model.response", 3, None),
        source("user.message", 4, None),
        source("model.response", 5, None),
    ];
    let plan = |messages: &[Value], keep| {
        plan_l2_coverage_after(
            messages,
            &sources,
            keep,
            &[],
            L2_SUMMARY_INPUT_MAX_BYTES,
            None,
        )
        .unwrap()
    };
    assert!(plan(&messages, 4).is_none());
    messages[5]["provider_continuation"] = json!({"output":"tail"});
    assert!(plan(&messages, 4).is_none());
    let (coverage, ends) = plan(&messages, 2).unwrap();
    assert_eq!(ends, [3]);
    assert_eq!(coverage.len(), 3);
}

#[test]
fn subscription_continuation_keeps_old_l1_previews_and_replays_the_same_blocks() {
    let mut view = selectable_view(&big_content());
    let plan = plan_for(&view);
    let old = &plan.l1.transforms[0];
    let pinned = BTreeMap::from([(old.target_event_id, old.replacement_asset.sha256.clone())]);
    view.messages[4]["reasoning_content"] = json!("thought");
    view.messages[4]["provider_continuation"] = json!({
        "contract":"pa_provider/v2", "scope_sha256":"a".repeat(64), "request_sha256":"b".repeat(64),
        "blocks":[
            {"type":"reasoning","text":"thought"},
            {"type":"continuation","data":{"cursor":"private"}},
            {"type":"text","text":"done"}
        ]
    });
    crate::providers::continuation::validate_message(&view.messages[4]).unwrap();
    let draft = plan_l1_pinned_only(
        &view.messages,
        &view.sources,
        &limits(),
        &BTreeSet::new(),
        &contract(),
        &pinned,
    )
    .unwrap()
    .unwrap();
    assert_eq!(draft.transforms, plan.l1.transforms);
    let ids: Vec<_> = view.sources.iter().map(|s| s.event_id).collect();
    let mut replayed = view.messages.clone();
    apply_transforms(&mut replayed, &ids, &draft.transforms, |_| {
        Ok(draft.replacements[0].content.clone())
    })
    .unwrap();
    assert_ne!(replayed[3]["content"], view.messages[3]["content"]);
    assert_eq!(replayed[3]["tool_call_id"], "call-1");
    assert_eq!(replayed[4], view.messages[4]);

    // A v2 reply cannot relax protection on older non-v2 carriers.
    view.messages[2]["provider_continuation"] = json!({"output":[]});
    assert!(has_prefix_bound_continuation(&view.messages));
}

#[test]
fn continuation_refuses_l1_and_mid_turn_l2_with_or_without_images() {
    for image in [false, true] {
        let mut view = selectable_view(&big_content());
        let coverage = plan_l2_coverage(
            &view.messages,
            &view.sources,
            2,
            &[],
            L2_SUMMARY_INPUT_MAX_BYTES,
        )
        .unwrap()
        .unwrap();
        let plan = plan_for(&view);
        if image {
            let bytes = crate::images::tests::png_bytes(2, 3, false);
            let input = crate::images::InputImage {
                source: crate::images::ImageSource {
                    path: "original.png".into(),
                }
                .into(),
                asset: crate::images::reference(&bytes),
                media_type: "image/png".into(),
                width: 2,
                height: 3,
            };
            view.messages[1]["image_inputs"] = json!([input.inline(&bytes).unwrap()]);
        }
        view.messages[2]["provider_continuation"] =
            json!({"encrypted":"OPAQUE_MUST_NOT_ENTER_SUMMARY"});
        let before = view.messages.clone();
        assert!(
            plan_l1(
                &view.messages,
                &view.sources,
                &limits(),
                &BTreeSet::new(),
                &contract()
            )
            .unwrap()
            .is_none()
        );
        assert!(
            plan_l2_coverage(
                &view.messages,
                &view.sources,
                2,
                &[],
                L2_SUMMARY_INPUT_MAX_BYTES
            )
            .unwrap()
            .is_none()
        );
        assert!(l2_summary_input(&view.messages, &view.sources, &coverage).is_err());
        let ids: Vec<_> = view.sources.iter().map(|source| source.event_id).collect();
        assert!(
            apply_transforms(&mut view.messages, &ids, &plan.l1.transforms, |_| panic!(
                "must refuse before reading replacement"
            ))
            .is_err()
        );
        let l2 = v2_plan().l2.unwrap();
        assert!(
            apply_l2_summary(
                &mut view.messages,
                &ids,
                &l2,
                b"unused summary",
                &crate::providers::chat::ProviderConfig::default(),
            )
            .is_err()
        );
        assert_eq!(view.messages, before);
    }
}

#[test]
fn user_image_stays_outside_tool_previews_and_summary_intervals() {
    let mut view = selectable_view(&big_content());
    let original = plan_l2_coverage(
        &view.messages,
        &view.sources,
        2,
        &[],
        L2_SUMMARY_INPUT_MAX_BYTES,
    )
    .unwrap()
    .unwrap();
    view.messages[1]["image_inputs"] = json!([{"data_base64":"PRIVATE_IMAGE"}]);
    let image = view.messages[1].clone();
    let draft = plan_l1(
        &view.messages,
        &view.sources,
        &limits(),
        &BTreeSet::new(),
        &contract(),
    )
    .unwrap()
    .unwrap();
    let ids: Vec<_> = view.sources.iter().map(|source| source.event_id).collect();
    apply_transforms(&mut view.messages, &ids, &draft.transforms, |_| {
        Ok(draft.replacements[0].content.clone())
    })
    .unwrap();
    assert_eq!(view.messages[1], image);
    assert!(view.messages[3]["content"].as_str().unwrap().len() < view.total_bytes);
    assert_eq!(
        l2_summary_input(&view.messages, &view.sources, &original),
        Err(PlanError::InvalidPlan)
    );
    assert!(!l2_interval_allowed(&view.messages, 0, 1));
    assert!(l2_interval_allowed(&view.messages, 1, 3));
    for manual in [false, true] {
        assert_eq!(
            l2_start(
                &view.messages,
                &view.sources,
                2,
                L2_SUMMARY_INPUT_MAX_BYTES,
                manual
            ),
            Ok(1)
        );
    }
}

#[test]
fn plan_l1_with_pinned_preserves_l2_prefix_drops_stale_hash_and_yields_to_oversized() {
    let payload = |n: usize| {
        format!(
            "{{\"status\":\"ok\",\"effect\":\"read\",\"result\":{{\"payload\":\"{}\"}},\"artifacts\":[]}}",
            "x".repeat(n)
        )
    };
    let make_pair = |seq_base: u64, cid: &str, bytes: usize| {
        let call_uuid = Uuid::new_v4();
        let call_msg = assistant_call(cid, "file.read");
        let call_src = source("model.completed", seq_base, None);
        let res_msg = tool_message(cid, &payload(bytes));
        let res_src = source(
            "tool.result",
            seq_base + 1,
            Some(facts(call_uuid, cid, "ok", "read")),
        );
        (call_msg, call_src, res_msg, res_src)
    };

    let (c_small, s_c_small, m_small, s_small) = make_pair(1, "call_small", 6_000);
    let (c_med, s_c_med, m_med, s_med) = make_pair(3, "call_med", 20_000);
    let recent_u1 = json!({"role": "user", "content": "recent1"});
    let recent_u2 = json!({"role": "user", "content": "recent2"});
    let messages = vec![
        json!({"role": "system", "content": "sys"}),
        c_small.clone(),
        m_small.clone(),
        c_med.clone(),
        m_med.clone(),
        recent_u1.clone(),
        recent_u2.clone(),
    ];
    let sources = vec![
        s_c_small.clone(),
        s_small.clone(),
        s_c_med.clone(),
        s_med.clone(),
        source("user.message", 5, None),
        source("user.message", 6, None),
    ];
    let mut lim = limits();
    lim.max_transforms = 2;
    let baseline = plan_l1(&messages, &sources, &lim, &BTreeSet::new(), &contract())
        .unwrap()
        .unwrap();
    let small_sha = baseline
        .transforms
        .iter()
        .find(|t| t.target_event_id == s_small.event_id)
        .unwrap()
        .replacement_asset
        .sha256
        .clone();

    // 1. With max_transforms = 1, pinned small survives a larger unpinned tail candidate.
    lim.max_transforms = 1;
    let mut pinned = BTreeMap::new();
    pinned.insert(s_small.event_id, small_sha.clone());
    let (kept, kept_altered) = plan_l1_with_pinned(
        &messages,
        &sources,
        &lim,
        &BTreeSet::new(),
        &contract(),
        &pinned,
        Some(50_000),
    )
    .unwrap()
    .unwrap();
    assert!(
        kept_altered,
        "pinning small over larger med must report altered_selection=true"
    );
    assert_eq!(kept.transforms.len(), 1);
    assert_eq!(kept.transforms[0].target_event_id, s_small.event_id);
    assert!(
        kept.skipped
            .iter()
            .any(|s| s.target_event_id == s_med.event_id && s.reason == SKIP_MAX_TRANSFORMS)
    );

    // 2. Stale replacement digest (e.g. L1 preview policy changed) drops the pin.
    let mut stale = BTreeMap::new();
    stale.insert(s_small.event_id, "0".repeat(64));
    let (unpinned, stale_altered) = plan_l1_with_pinned(
        &messages,
        &sources,
        &lim,
        &BTreeSet::new(),
        &contract(),
        &stale,
        Some(50_000),
    )
    .unwrap()
    .unwrap();
    assert!(!stale_altered, "stale pin matches pure top-K");
    assert_eq!(unpinned.transforms[0].target_event_id, s_med.event_id);

    // 3. Oversized candidate (>= summary limit) enters tier 0 and preempts pinned small.
    let (c_huge, s_c_huge, m_huge, s_huge) = make_pair(7, "call_huge", 60_000);
    let messages_huge = vec![
        json!({"role": "system", "content": "sys"}),
        c_small.clone(),
        m_small.clone(),
        c_huge.clone(),
        m_huge.clone(),
        recent_u1.clone(),
        recent_u2.clone(),
    ];
    let sources_huge = vec![
        s_c_small.clone(),
        s_small.clone(),
        s_c_huge.clone(),
        s_huge.clone(),
        source("user.message", 9, None),
        source("user.message", 10, None),
    ];
    let (preempted, preempted_altered) = plan_l1_with_pinned(
        &messages_huge,
        &sources_huge,
        &lim,
        &BTreeSet::new(),
        &contract(),
        &pinned,
        Some(50_000),
    )
    .unwrap()
    .unwrap();
    assert!(
        !preempted_altered,
        "oversized huge already beats small in pure top-K"
    );
    assert_eq!(preempted.transforms[0].target_event_id, s_huge.event_id);

    // 4. An already-pinned oversized item stays in tier 0 so a new oversized tail
    // evicts a small pinned item rather than another oversized item.
    let (c_pin_big, s_c_pin_big, m_pin_big, s_pin_big) = make_pair(11, "call_pin_big", 70_000);
    let messages_both = vec![
        json!({"role": "system", "content": "sys"}),
        c_pin_big,
        m_pin_big,
        c_small,
        m_small,
        c_huge,
        m_huge,
        recent_u1,
        recent_u2,
    ];
    let sources_both = vec![
        s_c_pin_big,
        s_pin_big.clone(),
        s_c_small,
        s_small.clone(),
        s_c_huge,
        s_huge.clone(),
        source("user.message", 13, None),
        source("user.message", 14, None),
    ];
    lim.max_transforms = 3;
    let all_three = plan_l1(
        &messages_both,
        &sources_both,
        &lim,
        &BTreeSet::new(),
        &contract(),
    )
    .unwrap()
    .unwrap();
    let pin_big_sha = all_three
        .transforms
        .iter()
        .find(|t| t.target_event_id == s_pin_big.event_id)
        .unwrap()
        .replacement_asset
        .sha256
        .clone();
    pinned.insert(s_pin_big.event_id, pin_big_sha);
    lim.max_transforms = 2;
    let (chosen, chosen_altered) = plan_l1_with_pinned(
        &messages_both,
        &sources_both,
        &lim,
        &BTreeSet::new(),
        &contract(),
        &pinned,
        Some(50_000),
    )
    .unwrap()
    .unwrap();
    assert!(
        !chosen_altered,
        "two oversized items already equal pure top-2"
    );
    let ids: Vec<Uuid> = chosen
        .transforms
        .iter()
        .map(|t| t.target_event_id)
        .collect();
    assert_eq!(ids, vec![s_pin_big.event_id, s_huge.event_id]);

    // 5. Extra candidate inside recent_window (candidates > max_transforms, discarded empty)
    // must NOT falsely report altered_selection.
    let (c_rec, s_c_rec, m_rec, s_rec) = make_pair(20, "call_rec", 25_000);
    let msgs_rec = vec![
        json!({"role": "system", "content": "sys"}),
        messages[1].clone(),
        messages[2].clone(),
        c_rec,
        m_rec,
    ];
    let srcs_rec = vec![sources[0].clone(), sources[1].clone(), s_c_rec, s_rec];
    lim.max_transforms = 1;
    let mut pin_only_small = BTreeMap::new();
    pin_only_small.insert(s_small.event_id, small_sha.clone());
    let (rec_draft, rec_altered) = plan_l1_with_pinned(
        &msgs_rec,
        &srcs_rec,
        &lim,
        &BTreeSet::new(),
        &contract(),
        &pin_only_small,
        Some(50_000),
    )
    .unwrap()
    .unwrap();
    assert_eq!(rec_draft.candidates, 2);
    assert_eq!(rec_draft.transforms.len(), 1);
    assert!(
        !rec_altered,
        "protected recent_window candidate must not trigger fallback"
    );

    // 6. Pinned item already strictly better than discarded tail -> altered_selection=false.
    let med_sha = baseline
        .transforms
        .iter()
        .find(|t| t.target_event_id == s_med.event_id)
        .unwrap()
        .replacement_asset
        .sha256
        .clone();
    let mut pin_med = BTreeMap::new();
    pin_med.insert(s_med.event_id, med_sha);
    let (_, med_altered) = plan_l1_with_pinned(
        &messages,
        &sources,
        &lim,
        &BTreeSet::new(),
        &contract(),
        &pin_med,
        Some(50_000),
    )
    .unwrap()
    .unwrap();
    assert!(
        !med_altered,
        "pinned item already in pure top-K must report false"
    );

    // 7. Equal-savings tie-break: pinning the later index over an earlier equal-savings
    // index alters selection (true); pinning the earlier index matches pure top-K (false).
    let (c_eq1, s_c_eq1, m_eq1, s_eq1) = make_pair(30, "call_eq1", 10_000);
    let (c_eq2, s_c_eq2, m_eq2, s_eq2) = make_pair(32, "call_eq2", 10_000);
    let msgs_eq = vec![
        json!({"role": "system", "content": "sys"}),
        c_eq1,
        m_eq1,
        c_eq2,
        m_eq2,
        json!({"role": "user", "content": "r1"}),
        json!({"role": "user", "content": "r2"}),
    ];
    let srcs_eq = vec![
        s_c_eq1,
        s_eq1.clone(),
        s_c_eq2,
        s_eq2.clone(),
        source("user.message", 34, None),
        source("user.message", 35, None),
    ];
    lim.max_transforms = 2;
    let eq_both = plan_l1(&msgs_eq, &srcs_eq, &lim, &BTreeSet::new(), &contract())
        .unwrap()
        .unwrap();
    let eq1_sha = eq_both.transforms[0].replacement_asset.sha256.clone();
    let eq2_sha = eq_both.transforms[1].replacement_asset.sha256.clone();
    lim.max_transforms = 1;
    let mut pin_later = BTreeMap::new();
    pin_later.insert(s_eq2.event_id, eq2_sha);
    let (_, later_altered) = plan_l1_with_pinned(
        &msgs_eq,
        &srcs_eq,
        &lim,
        &BTreeSet::new(),
        &contract(),
        &pin_later,
        Some(50_000),
    )
    .unwrap()
    .unwrap();
    assert!(
        later_altered,
        "pinning later equal-savings candidate differs from unpinned index order"
    );
    let mut pin_earlier = BTreeMap::new();
    pin_earlier.insert(s_eq1.event_id, eq1_sha);
    let (_, earlier_altered) = plan_l1_with_pinned(
        &msgs_eq,
        &srcs_eq,
        &lim,
        &BTreeSet::new(),
        &contract(),
        &pin_earlier,
        Some(50_000),
    )
    .unwrap()
    .unwrap();
    assert!(
        !earlier_altered,
        "pinning earlier equal-savings candidate matches pure top-K"
    );
}

#[test]
fn token_estimator_weights_scripts() {
    // ASCII / code / JSON: 3.6 bytes = 1 token (ceil(units / 360)).
    assert_eq!(estimate_tokens(b""), 0);
    assert_eq!(estimate_tokens(b"a"), 1);
    assert_eq!(estimate_tokens(b"abc"), 1);
    assert_eq!(estimate_tokens(b"abcd"), 2);
    assert_eq!(estimate_tokens(&[b'x'; 36]), 10);
    assert_eq!(estimate_tokens(&[b'x'; 37]), 11);
    assert_eq!(estimate_tokens(&vec![b'x'; 820_000]), 227_778);

    // CJK Han and fullwidth forms: 4.8 UTF-8 bytes = 1 token.
    // 320 Chinese chars = 960 UTF-8 bytes -> 960 / 4.8 = 200 tokens exact.
    assert_eq!(estimate_tokens("中".repeat(320).as_bytes()), 200);
    assert_eq!(estimate_tokens("你好，世界！".as_bytes()), 4);

    // Kana / Hangul / Cyrillic / other scripts: 4.0 bytes = 1 token.
    // 16 hiragana = 48 bytes -> 12 tokens; 8 Cyrillic chars = 16 bytes -> 4 tokens.
    assert_eq!(estimate_tokens("あ".repeat(16).as_bytes()), 12);
    assert_eq!(estimate_tokens("Д".repeat(8).as_bytes()), 4);

    // 4-byte symbols/emoji: 3.0 bytes = 1 token.
    assert_eq!(estimate_tokens("🚀".as_bytes()), 2);
    assert_eq!(estimate_tokens("🚀🚀🚀".as_bytes()), 4);

    // Mixed ASCII (4 bytes = 400 units) + 7 Han (7 * 225 = 1575 units) = 1975 units -> 6 tokens.
    assert_eq!(estimate_tokens("rust你好世界一二三".as_bytes()), 6);

    // Invalid UTF-8 bytes fail closed at 1 byte = 1 token.
    assert_eq!(estimate_tokens(&[0xff, 0xfe, b'a']), 3);

    // Bytes-only fallback keeps the ASCII baseline.
    assert_eq!(estimate_tokens_for_bytes(0), 0);
    assert_eq!(estimate_tokens_for_bytes(36), 10);
    assert_eq!(estimate_tokens_for_bytes(37), 11);
}

#[test]
fn protocol_token_anchor_calibrates_exact_growth_and_shrink() {
    // Missing or zero anchor falls back to script heuristic.
    assert_eq!(
        calibrate_input_tokens(50_000, None),
        (50_000, "script_heuristic")
    );
    assert_eq!(
        calibrate_input_tokens(
            50_000,
            Some(ProtocolTokenAnchor {
                prompt_tokens: 0,
                body_estimate_tokens: 50_000
            })
        ),
        (50_000, "script_heuristic")
    );
    assert_eq!(
        calibrate_input_tokens(
            50_000,
            Some(ProtocolTokenAnchor {
                prompt_tokens: 40_000,
                body_estimate_tokens: 0
            })
        ),
        (50_000, "script_heuristic")
    );

    // Exact match returns authoritative protocol count.
    let deepseek_cn = ProtocolTokenAnchor {
        prompt_tokens: 60_000,
        body_estimate_tokens: 100_000,
    };
    assert_eq!(
        calibrate_input_tokens(100_000, Some(deepseek_cn)),
        (60_000, "protocol")
    );

    // Growth adds heuristic delta on top of protocol prompt_tokens.
    assert_eq!(
        calibrate_input_tokens(115_000, Some(deepseek_cn)),
        (75_000, "protocol_calibrated")
    );

    // Shrink with lower ratio (0.6x) stays at heuristic floor until next provider response re-anchors.
    assert_eq!(
        calibrate_input_tokens(40_000, Some(deepseek_cn)),
        (40_000, "protocol_calibrated")
    );

    // Shrink with higher ratio (1.5x) preserves upward density calibration.
    let dense = ProtocolTokenAnchor {
        prompt_tokens: 150_000,
        body_estimate_tokens: 100_000,
    };
    assert_eq!(
        calibrate_input_tokens(40_000, Some(dense)),
        (60_000, "protocol_calibrated")
    );

    // Extreme ratio (> 2.5x) is clamped to 2.5x on shrink.
    let extreme = ProtocolTokenAnchor {
        prompt_tokens: 500_000,
        body_estimate_tokens: 100_000,
    };
    assert_eq!(
        calibrate_input_tokens(40_000, Some(extreme)),
        (100_000, "protocol_calibrated")
    );

    // Implausibly low prompt_tokens (< 1/3 heuristic, e.g. stub relay returning 1 or
    // uncached-only count) must fall back to the script heuristic instead of disarming compaction.
    let stub = ProtocolTokenAnchor {
        prompt_tokens: 1,
        body_estimate_tokens: 100_000,
    };
    assert_eq!(
        calibrate_input_tokens(120_000, Some(stub)),
        (120_000, "script_heuristic")
    );
    let uncached_only = ProtocolTokenAnchor {
        prompt_tokens: 10_000,
        body_estimate_tokens: 200_000,
    };
    assert_eq!(
        calibrate_input_tokens(205_000, Some(uncached_only)),
        (205_000, "script_heuristic")
    );
}

#[test]
fn validate_plan_accepts_l1_l2_and_fallback_and_rejects_wire_overrun() {
    let view = selectable_view(&big_content());
    let build_draft = || {
        plan_l1(
            &view.messages,
            &view.sources,
            &limits(),
            &BTreeSet::new(),
            &contract(),
        )
        .unwrap()
        .expect("l1 draft")
    };
    let gate = PlanGate {
        input_limit_bytes: 800_000,
        budget_tokens: 1_000_000,
        window_tokens: 1_000_000,
        output_reserve_tokens: 131_072,
        // 3.6 MB ASCII before (~1.125M tok) -> 1.2 MB ASCII after (~375K tok), strictly > input_limit_bytes in raw bytes.
        before_body_bytes: 3_600_000,
        after_body_bytes: 1_200_000,
        before_estimate_tokens: 1_125_000 + 131_072 + 256,
        after_estimate_tokens: 375_000 + 131_072 + 256,
        estimator: ESTIMATOR.into(),
        window_fallback: None,
    };
    let plan_l1 = build_draft()
        .into_plan(
            &contract(),
            PlanMeta {
                created_at: "2026-12-09T00:00:00Z".into(),
                gate: gate.clone(),
            },
        )
        .expect("L1 plan accepts 1.2 MB body when estimate is 375K tok");
    assert_eq!(plan_l1.version, PLAN_FORMAT_VERSION);
    assert!(supports_plan_format(3, u64::from(PLAN_FORMAT_VERSION)));
    assert!(supports_plan_format(4, u64::from(PLAN_FORMAT_VERSION_V2)));
    assert!(supports_plan_format(4, u64::from(PLAN_FORMAT_VERSION_V3)));

    // v2: strict L2 plan.
    let mut plan_v2 = plan_l1.clone();
    plan_v2.version = PLAN_FORMAT_VERSION_V2;
    plan_v2.l2 = Some(l2_segment(&gate));
    validate_plan(&plan_v2).expect("v2 strict L2 plan is valid");

    // v3: 1% window fallback L2 plan (800K + 10K = 810K).
    let fallback_limit = l2_window_fallback_limit(1_000_000, 131_072, None);
    assert_eq!(fallback_limit, 800_000 + 10_000);
    let mut gate_v3 = gate.clone();
    gate_v3.input_limit_bytes = fallback_limit;
    gate_v3.before_body_bytes = 4_000_000;
    gate_v3.after_body_bytes = 3_490_000;
    gate_v3.before_estimate_tokens = 950_000 + 131_072 + 256;
    gate_v3.after_estimate_tokens = 805_000 + 131_072 + 256;
    gate_v3.window_fallback = Some(L2WindowFallback {
        explicit_input_cap: None,
    });
    let mut plan_v3 = plan_v2.clone();
    plan_v3.version = PLAN_FORMAT_VERSION_V3;
    plan_v3.gate = gate_v3.clone();
    plan_v3.l2 = Some(l2_segment(&gate_v3));
    validate_plan(&plan_v3).expect("v3 1% fallback L2 plan is valid");

    // Legacy v3 persisted plan (pre-80%-cap: 868_672 + 10_000 = 878_672) remains replay-valid.
    let mut legacy_v3 = plan_v3.clone();
    legacy_v3.gate.input_limit_bytes = 868_672 + 10_000;
    legacy_v3.gate.after_estimate_tokens = 872_000 + 131_072 + 256;
    legacy_v3.l2 = Some(l2_segment(&legacy_v3.gate));
    validate_plan(&legacy_v3).expect("legacy pre-80%-cap v3 plan stays replay-valid");

    // Reject v3 if after_input actually fits strict_limit.
    let mut bad_v3 = plan_v3;
    bad_v3.gate.after_estimate_tokens = 800_000 + 131_072 + 256;
    assert_eq!(validate_plan(&bad_v3).unwrap_err(), PlanError::InvalidPlan);

    // Reject body exceeding MAX_MAIN_REQUEST_WIRE_BYTES (12 MiB) even if tokens fit.
    let mut wire_over = gate;
    wire_over.before_body_bytes = MAX_MAIN_REQUEST_WIRE_BYTES + 4096;
    wire_over.after_body_bytes = MAX_MAIN_REQUEST_WIRE_BYTES + 1;
    assert_eq!(
        build_draft()
            .into_plan(
                &contract(),
                PlanMeta {
                    created_at: "2026-12-09T00:00:00Z".into(),
                    gate: wire_over,
                },
            )
            .unwrap_err(),
        PlanError::InvalidPlan
    );
}

#[test]
fn plan_l1_pinned_only_keeps_verbatim_pins_without_mutating_new_candidates() {
    let payload = |n: usize| {
        format!(
            "{{\"status\":\"ok\",\"effect\":\"read\",\"result\":{{\"payload\":\"{}\"}},\"artifacts\":[]}}",
            "x".repeat(n)
        )
    };
    let make_pair = |seq_base: u64, cid: &str, bytes: usize| {
        let call_uuid = Uuid::new_v4();
        let call_msg = assistant_call(cid, "file.read");
        let call_src = source("model.completed", seq_base, None);
        let res_msg = tool_message(cid, &payload(bytes));
        let res_src = source(
            "tool.result",
            seq_base + 1,
            Some(facts(call_uuid, cid, "ok", "read")),
        );
        (call_msg, call_src, res_msg, res_src)
    };

    let (c_old, s_c_old, m_old, s_old) = make_pair(1, "call_old", 8_000);
    let (c_new, s_c_new, m_new, s_new) = make_pair(3, "call_new", 24_000);
    let messages = vec![
        json!({"role": "system", "content": "sys"}),
        c_old,
        m_old,
        c_new,
        m_new,
        json!({"role": "user", "content": "recent1"}),
        json!({"role": "user", "content": "recent2"}),
    ];
    let sources = vec![
        s_c_old,
        s_old.clone(),
        s_c_new,
        s_new,
        source("user.message", 5, None),
        source("user.message", 6, None),
    ];
    let mut lim = limits();
    lim.max_transforms = 16;
    let full = plan_l1(&messages, &sources, &lim, &BTreeSet::new(), &contract())
        .unwrap()
        .unwrap();
    assert_eq!(full.transforms.len(), 2);
    let old_sha = full
        .transforms
        .iter()
        .find(|t| t.target_event_id == s_old.event_id)
        .unwrap()
        .replacement_asset
        .sha256
        .clone();

    let mut pinned = BTreeMap::new();
    pinned.insert(s_old.event_id, old_sha);
    let sticky = plan_l1_pinned_only(
        &messages,
        &sources,
        &lim,
        &BTreeSet::new(),
        &contract(),
        &pinned,
    )
    .unwrap()
    .unwrap();
    assert_eq!(sticky.transforms.len(), 1);
    assert_eq!(sticky.transforms[0].target_event_id, s_old.event_id);
    assert_eq!(sticky.candidates, 2);

    // A stale hash never matches pinned-only mode.
    pinned.insert(s_old.event_id, "0".repeat(64));
    assert!(
        plan_l1_pinned_only(
            &messages,
            &sources,
            &lim,
            &BTreeSet::new(),
            &contract(),
            &pinned,
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn plan_l1_pinned_for_l2_keeps_exact_pins_and_allows_empty_tail_with_skips() {
    let payload = |n: usize| {
        format!(
            "{{\"status\":\"ok\",\"effect\":\"read\",\"result\":{{\"payload\":\"{}\"}},\"artifacts\":[]}}",
            "x".repeat(n)
        )
    };
    let make_pair = |seq_base: u64, cid: &str, bytes: usize| {
        let call_uuid = Uuid::new_v4();
        let call_msg = assistant_call(cid, "file.read");
        let call_src = source("model.completed", seq_base, None);
        let res_msg = tool_message(cid, &payload(bytes));
        let res_src = source(
            "tool.result",
            seq_base + 1,
            Some(facts(call_uuid, cid, "ok", "read")),
        );
        (call_msg, call_src, res_msg, res_src)
    };

    let (c_old, s_c_old, m_old, s_old) = make_pair(1, "call_old", 8_000);
    let (c_new, s_c_new, m_new, s_new) = make_pair(3, "call_new", 24_000);
    let (c_rec, s_c_rec, m_rec, s_rec) = make_pair(5, "call_rec", 16_000);
    let messages = vec![
        json!({"role": "system", "content": "sys"}),
        c_old,
        m_old,
        c_new,
        m_new,
        c_rec,
        m_rec,
    ];
    let sources = vec![
        s_c_old,
        s_old.clone(),
        s_c_new,
        s_new,
        s_c_rec,
        s_rec.clone(),
    ];
    let mut lim = limits();
    lim.max_transforms = 16;
    lim.keep_recent_messages = 2;

    let full = plan_l1(&messages, &sources, &lim, &BTreeSet::new(), &contract())
        .unwrap()
        .unwrap();
    let old_sha = full
        .transforms
        .iter()
        .find(|t| t.target_event_id == s_old.event_id)
        .unwrap()
        .replacement_asset
        .sha256
        .clone();

    // Non-empty pin: keeps exact pin without mutating `call_new`, and preserves protective skips.
    let mut pinned = BTreeMap::new();
    pinned.insert(s_old.event_id, old_sha);
    let sticky = plan_l1_pinned_for_l2(
        &messages,
        &sources,
        &lim,
        &BTreeSet::new(),
        &contract(),
        &pinned,
    )
    .unwrap()
    .expect("pinned pv=4 draft");
    assert_eq!(sticky.transforms.len(), 1);
    assert_eq!(sticky.transforms[0].target_event_id, s_old.event_id);
    assert!(
        sticky
            .skipped
            .iter()
            .any(|s| s.target_event_id == s_rec.event_id && s.reason == SKIP_RECENT_WINDOW)
    );

    // Empty pin: still succeeds with L1 = 0 while preserving protective skips for L2.
    let empty_pins = BTreeMap::new();
    assert!(
        plan_l1_pinned_only(
            &messages,
            &sources,
            &lim,
            &BTreeSet::new(),
            &contract(),
            &empty_pins,
        )
        .unwrap()
        .is_none()
    );
    let empty_l2 = plan_l1_pinned_for_l2(
        &messages,
        &sources,
        &lim,
        &BTreeSet::new(),
        &contract(),
        &empty_pins,
    )
    .unwrap()
    .expect("empty pv=4 draft");
    assert!(empty_l2.transforms.is_empty());
    assert_eq!(empty_l2.replaced_bytes, 0);
    assert!(
        empty_l2
            .skipped
            .iter()
            .any(|s| s.target_event_id == s_rec.event_id && s.reason == SKIP_RECENT_WINDOW)
    );

    // Stale pin digest produces 0 matched transforms (caller detects `len() != pinned.len()`).
    pinned.insert(s_old.event_id, "0".repeat(64));
    let stale = plan_l1_pinned_for_l2(
        &messages,
        &sources,
        &lim,
        &BTreeSet::new(),
        &contract(),
        &pinned,
    )
    .unwrap()
    .expect("stale hash yields empty draft");
    assert!(stale.transforms.is_empty());
}
