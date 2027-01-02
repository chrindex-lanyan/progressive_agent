use super::*;
use std::cell::Cell;

fn test_view() -> View {
    View {
        recall_view_version: 1,
        recall_text_version: 1,
        session_id: Uuid::new_v4(),
        run_id: Uuid::new_v4(),
        snapshot_event_id: Uuid::new_v4(),
        source_cutoff: "999999".into(),
        projection_version: 2,
        compaction_plan_version: None,
        compaction_plan_digest: None,
        request_sha256: "a".repeat(64),
        snapshot_sha256: "b".repeat(64),
        checkpoint_through: None,
        raw: BTreeSet::new(),
        l1: BTreeMap::new(),
        l2: BTreeSet::new(),
    }
}
fn event(v: &View, n: u64, kind: &str, payload: Value) -> JournalEvent {
    JournalEvent {
        schema_version: 1,
        event_id: Uuid::new_v4(),
        session_id: v.session_id,
        seq: n.to_string(),
        kind: kind.into(),
        created_at: "2026-11-08T00:00:00Z".into(),
        payload,
        checksum: None,
    }
}
fn user(v: &View, n: u64, text: &str) -> JournalEvent {
    event(
        v,
        n,
        "user.message",
        json!({"message":{"role":"user","content":text}}),
    )
}
fn no_asset(_: &AssetRef) -> Result<Vec<u8>, RpcError> {
    panic!("unexpected asset read")
}
fn run_search(v: &View, h: &[JournalEvent], args: Value, prior: &[Previous]) -> Value {
    let all = sources(h, v, &|| Ok(())).unwrap();
    search(
        &no_asset,
        &all,
        v,
        &v.reference().unwrap(),
        parse(args).unwrap(),
        prior,
        (MAX_RESULT, &|| Ok(())),
    )
    .unwrap()
}
fn prior(result: Value) -> Previous<'static> {
    Previous {
        call: Uuid::new_v4(),
        result,
        args: &Value::Null,
    }
}
fn next_args(first: &Value, query: &str) -> Value {
    json!({"query":query,"view_ref":first["view_ref"],"cursor":first["next_cursor"]})
}

#[test]
fn recall_literal_filters_visible_text_and_excludes_reasoning_auxiliary_and_raw() {
    let mut v = test_view();
    let call = Uuid::new_v4();
    let step = Uuid::new_v4();
    let h = vec![
        user(&v, 1, "A.b[Z] 中文 abc"),
        user(&v, 2, "raw A.b[Z]"),
        event(
            &v,
            3,
            "model.response",
            json!({"purpose":"main","run_id":v.run_id,"step_id":step,"message":{"role":"assistant","content":"visible A.b[Z]","reasoning_content":"SECRET","tool_calls":[{"function":{"arguments":"ARG_SECRET"}}]}}),
        ),
        event(
            &v,
            4,
            "model.response",
            json!({"purpose":"context_summary","message":{"role":"assistant","content":"AUX_SECRET"}}),
        ),
        event(
            &v,
            5,
            "tool.intent",
            json!({"call_id":call,"run_id":v.run_id,"step_id":step,"plan":{"name":"context.search"}}),
        ),
        event(
            &v,
            6,
            "tool.result",
            json!({"call_id":call,"message":{"role":"tool","content":"SELF_SECRET"}}),
        ),
    ];
    v.raw.insert(h[1].event_id);
    v.checkpoint_through = Some(1);
    let r = run_search(&v, &h, json!({"query":"A.b[Z]"}), &[]);
    assert_eq!(r["match_count"], 2);
    assert_eq!(r["matches"][0]["seq"], "3");
    assert_eq!(r["matches"][0]["source"], "assistant");
    assert_eq!(r["matches"][1]["seq"], "1");
    assert_eq!(r["matches"][1]["source"], "human");
    assert_eq!(r["matches"][1]["representation"], "summary_only");
    for query in ["SECRET", "ARG_SECRET", "AUX_SECRET", "SELF_SECRET", "A.*Z"] {
        assert_eq!(
            run_search(&v, &h, json!({"query":query}), &[])["match_count"],
            0
        );
    }
    assert_eq!(
        run_search(
            &v,
            &h,
            json!({"query":"ABC","case_mode":"ascii_insensitive","roles":["user","user"],"after_seq":"0","before_seq":"1","from":"2026-11-08T00:00:00+00:00","to":"2026-11-09T00:00:00Z"}),
            &[]
        )["match_count"],
        1
    );
    assert_eq!(
        run_search(&v, &h, json!({"query":"ABC"}), &[])["match_count"],
        0
    );
    let all = sources(&h, &v, &|| Ok(())).unwrap();
    for args in [
        json!({}),
        json!({"roles":["user"]}),
        json!({"source":"human","query":" "}),
        json!({"source":"human","neighbor_events":1}),
        json!({"query":" "}),
        json!({"query":"x","session_id":v.session_id}),
        json!({"query":"x","after_seq":"01"}),
        json!({"query":"x","before_seq":"1","after_seq":"2"}),
        json!({"query":"x","run_id":Uuid::new_v4()}),
        json!({"query":"x","limit":9}),
        json!({"query":"x","source":"user"}),
    ] {
        assert!(
            parse(args)
                .and_then(|args| search(
                    &no_asset,
                    &all,
                    &v,
                    &v.reference().unwrap(),
                    args,
                    &[],
                    (MAX_RESULT, &|| Ok(()))
                ))
                .is_err()
        );
    }
}

#[test]
fn recall_reuses_the_validated_original_user_asset() {
    let v = test_view();
    let at = "2026-11-08T00:00:00Z";
    let text = "长输入".repeat(4100);
    let injected =
        crate::context::render_injected(crate::journal::InputOrigin::User, at, at, &text).unwrap();
    let mut e = event(&v, 1, "user.message", json!(injected));
    e.payload["input_id"] = json!(e.event_id);
    e.payload["operation_id"] = json!(e.event_id);
    e.payload["step_id"] = json!(Uuid::new_v4());
    e.payload
        .as_object_mut()
        .unwrap()
        .remove("original_content");
    e.payload["original_content_asset"] = json!({
        "sha256":crate::compaction::digest(text.as_bytes()), "bytes":text.len()
    });
    let h = [e];
    let all = sources(&h, &v, &|| Ok(())).unwrap();
    let reads = std::cell::Cell::new(0);
    let read = |_: &AssetRef| {
        reads.set(reads.get() + 1);
        Ok(text.as_bytes().to_vec())
    };
    assert_eq!(canonical(&read, &all[0]).unwrap(), text);
    assert_eq!(reads.get(), 1);
}

#[test]
fn recall_user_role_includes_injections_but_human_source_only_finds_direct_turns() {
    use crate::context::{InjectedMessage, render_injected, render_team_injection};
    use crate::journal::InputOrigin;
    let v = test_view();
    let at = "2026-11-08T00:00:00Z";
    let injected = |seq, id, injection: InjectedMessage| {
        let mut e = event(&v, seq, "user.message", json!(injection));
        e.event_id = id;
        e.payload["input_id"] = json!(id);
        e.payload["operation_id"] = json!(id);
        e.payload["step_id"] = json!(Uuid::new_v4());
        e
    };
    let leader = Uuid::new_v4();
    let report = crate::team::TeamMessage {
        id: Uuid::new_v4(),
        team_id: Uuid::new_v4(),
        member_id: Some(leader),
        sender_member_id: Some(Uuid::new_v4()),
        recipient_member_id: Some(leader),
        role: "assistant".into(),
        content: "needle ".repeat(8),
        status: "delivered".into(),
        created_at: at.into(),
    };
    let job = Uuid::new_v4();
    let notice = json!({"job_id":job,"status":"completed","effect":"read","reason":"needle",
                        "finished_at":at,"output_bytes":0,"output_truncated":false});
    let history = vec![
        user(&v, 1, "legacy needle"),
        injected(
            4,
            Uuid::new_v4(),
            render_injected(InputOrigin::User, at, at, "direct needle").unwrap(),
        ),
        injected(
            5,
            Uuid::new_v4(),
            render_injected(InputOrigin::OperatorVerification, at, at, "needle").unwrap(),
        ),
        injected(
            6,
            job,
            render_injected(InputOrigin::JobCompletion, at, at, &notice.to_string()).unwrap(),
        ),
        injected(
            19,
            report.id,
            render_team_injection(&report, at, at, &report.content).unwrap(),
        ),
    ];
    let role = run_search(
        &v,
        &history,
        json!({"query":"needle","roles":["user"]}),
        &[],
    );
    let rows = role["matches"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|h| h["source"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["team", "job", "operator", "human"]
    );
    assert_eq!(rows[0]["match_start"], 0);
    assert_eq!(rows[3]["seq"], "4");
    let human = run_search(
        &v,
        &history,
        json!({"query":"needle","source":"human"}),
        &[],
    );
    assert_eq!(human["match_count"], 2);
    assert_eq!(human["scanned_events"], 2);
    assert_eq!(human["matches"][0]["snippet"], "direct needle");
    assert_eq!(human["matches"][1]["snippet"], "legacy needle");
    let recent = run_search(&v, &history, json!({"source":"human"}), &[]);
    assert_eq!(recent["match_count"], 2);
    assert_eq!(recent["matches"][0]["snippet"], "direct needle");
    assert_eq!(recent["matches"][1]["snippet"], "legacy needle");
    for source in ["team", "job", "operator"] {
        let recent = run_search(&v, &history, json!({"source":source}), &[]);
        assert_eq!(recent["match_count"], 1);
        assert_eq!(recent["matches"][0]["source"], source);
    }
    let contradictory = json!({"query":"needle","roles":["assistant"],"source":"human"});
    assert_eq!(
        run_search(&v, &history, contradictory, &[])["scanned_events"],
        0
    );
}

#[test]
fn recall_l1_omitted_middle_and_l2_precedence_use_original_utf8_offsets() {
    let mut v = test_view();
    let call = Uuid::new_v4();
    let text = "HEAD中间 needle TAIL";
    let h = vec![
        event(
            &v,
            1,
            "tool.intent",
            json!({"call_id":call,"plan":{"name":"job.read"}}),
        ),
        event(
            &v,
            2,
            "tool.result",
            json!({"call_id":call,"model_content":text,"message":{"role":"tool","content":"longer raw receipt with request and duplicate logs"}}),
        ),
    ];
    let id = h[1].event_id;
    v.raw.insert(id);
    v.l1.insert(id, (4, 5, text.len()));
    let recent = run_search(&v, &h, json!({"source":"tool","tool_name":"job_read"}), &[]);
    assert_eq!(recent["matches"][0]["snippet"], "中间 needle");
    assert_eq!(recent["matches"][0]["snippet_start"], 4);
    assert_eq!(recent["scanned_bytes"], "中间 needle".len());
    assert_eq!(
        run_search(&v, &h, json!({"query":"HEAD"}), &[])["match_count"],
        0
    );
    let hit = run_search(&v, &h, json!({"query":"needle"}), &[]);
    assert_eq!(
        run_search(&v, &h, json!({"query":"duplicate logs"}), &[])["match_count"],
        0
    );
    assert_eq!(hit["matches"][0]["representation"], "l1_transformed");
    assert_eq!(hit["matches"][0]["source"], "tool");
    for name in ["job.read", "job_read"] {
        let found = run_search(&v, &h, json!({"query":"needle","tool_name":name}), &[]);
        assert_eq!(found["matches"], hit["matches"]);
    }
    assert_eq!(hit["matches"][0]["match_start"], 11);
    let all = sources(&h, &v, &|| Ok(())).unwrap();
    let args = |offset: Option<usize>, max_bytes| Get {
        view_ref: v.reference().unwrap(),
        event_id: id,
        offset,
        max_bytes,
    };
    let r = get(
        &no_asset,
        &all,
        &v,
        &v.reference().unwrap(),
        args(None, 3),
        &[],
        MAX_RESULT,
    )
    .unwrap();
    assert_eq!(r["text"], "中");
    assert_eq!(r["source"]["source"], "tool");
    assert_eq!(r["start_offset"], 4);
    assert_eq!(r["next_offset"], 7);
    let reference = v.reference().unwrap();
    let direct = resolve_get(json!({"call_id":call,"max_bytes":3}), &all, &v, &reference).unwrap();
    let page = get(&no_asset, &all, &v, &reference, direct, &[], MAX_RESULT).unwrap();
    assert_eq!(page, r, "same gap and fingerprint without needing a search");
    let continuation = resolve_get(
        json!({"view_ref":page["view_ref"],"event_id":page["source"]["event_id"],"offset":page["next_offset"]}),
        &all,
        &v,
        &reference,
    )
    .unwrap();
    let prior_page = prior(page.clone());
    let mut short = json!({"ref":event_ref(prior_page.call,"2"),"offset":page["next_offset"]});
    refs::expand("context.event.get", &mut short, &[prior_page]).unwrap();
    assert_eq!(
        short,
        json!({"view_ref":reference,"event_id":id,"offset":page["next_offset"]})
    );
    let tail = get(
        &no_asset,
        &all,
        &v,
        &reference,
        continuation,
        &[],
        MAX_RESULT,
    )
    .unwrap();
    assert_eq!(tail["text"], "间 needle");
    assert_eq!(tail["end_of_event"], true);
    for args in [
        json!({"call_id":Uuid::new_v4()}),
        json!({"call_id":call,"event_id":id}),
        json!({"call_id":call,"view_ref":reference}),
        json!({"event_id":id}),
    ] {
        assert!(resolve_get(args, &all, &v, &reference).is_err());
    }
    for offset in [0, 5, text.len() - 5, text.len()] {
        assert!(
            get(
                &no_asset,
                &all,
                &v,
                &v.reference().unwrap(),
                args(Some(offset), 8),
                &[],
                MAX_RESULT
            )
            .is_err()
        );
    }
    assert!(
        get(
            &no_asset,
            &all,
            &v,
            &v.reference().unwrap(),
            args(None, 2),
            &[],
            MAX_RESULT
        )
        .is_err()
    );
    v.l2.insert(id);
    assert!(resolve_get(json!({"call_id":call}), &all, &v, &reference).is_err());
    let r = run_search(&v, &h, json!({"query":"HEAD"}), &[]);
    assert_eq!(r["match_count"], 1);
    assert_eq!(r["matches"][0]["representation"], "summary_only");
    v.l2.clear();
    v.l1.clear();
    assert!(resolve_get(json!({"call_id":call}), &all, &v, &reference).is_err());
}

#[test]
fn recall_browses_omitted_prefixes_with_byte_and_event_limits() {
    let mut v = test_view();
    let mut h = vec![
        user(&v, 1, "excluded by lower bound"),
        user(&v, 2, "older"),
        user(&v, 3, &"中".repeat(80)),
        user(&v, 4, "already visible"),
    ];
    v.raw.insert(h[3].event_id);
    h.extend((5..=1004).map(|n| user(&v, n, "")));
    let args = json!({"source":"human","after_seq":"1","snippet_bytes":64});
    let first = run_search(&v, &h, args.clone(), &[]);
    assert_eq!(first["limit_reason"], "scan_event_limit");
    assert_eq!(first["scanned_events"], 1000);
    assert_eq!(first["match_count"], 0);
    let mut next = args;
    next["view_ref"] = first["view_ref"].clone();
    next["cursor"] = first["next_cursor"].clone();
    let page = run_search(&v, &h, next, &[prior(first)]);
    assert_eq!(page["has_more"], false);
    assert_eq!(page["match_count"], 2);
    assert_eq!(page["scanned_bytes"], 63 + "older".len());
    let first = &page["matches"][0];
    assert_eq!(first["snippet"], "中".repeat(21));
    assert_eq!(first["snippet_end"], 63);
    assert_eq!(first["snippet_truncated"], true);
    assert!(first["match_start"].is_null() && first["match_end"].is_null());
    assert_eq!(page["matches"][1]["snippet"], "older");
}

#[test]
fn recall_zero_hit_event_limit_cursor_continues_and_rejects_filter_changes() {
    let v = test_view();
    let h = (1..=1002)
        .map(|n| user(&v, n, if n == 1 { "needle" } else { "miss" }))
        .collect::<Vec<_>>();
    let first = run_search(&v, &h, json!({"query":"needle"}), &[]);
    assert_eq!(first["match_count"], 0);
    assert_eq!(first["scanned_events"], 1000);
    assert_eq!(first["has_more"], true);
    assert_eq!(first["limit_reason"], "scan_event_limit");
    let args = next_args(&first, "needle");
    let previous = vec![prior(first.clone())];
    let second = run_search(&v, &h, args, &previous);
    assert_eq!(second["matches"][0]["seq"], "1");
    assert_eq!(second["has_more"], false);
    assert_eq!(second["scanned_events"], 2);
    let all = sources(&h, &v, &|| Ok(())).unwrap();
    for args in [
        next_args(&first, "changed"),
        json!({"query":"needle","view_ref":first["view_ref"],"cursor":first["next_cursor"],"roles":["user"]}),
        json!({"query":"needle","view_ref":first["view_ref"],"cursor":first["next_cursor"],"source":"human"}),
    ] {
        assert!(
            search(
                &no_asset,
                &all,
                &v,
                &v.reference().unwrap(),
                parse(args).unwrap(),
                &previous,
                (MAX_RESULT, &|| Ok(()))
            )
            .is_err()
        );
    }
}

#[test]
fn recall_byte_limit_continuation_keeps_matches_crossing_scan_boundary() {
    let v = test_view();
    let text = format!(
        "{}needle{}needle",
        "x".repeat(MAX_SCAN - 2),
        "x".repeat(MAX_SCAN)
    );
    let h = vec![user(&v, 1, &text)];
    let first = run_search(&v, &h, json!({"query":"needle"}), &[]);
    assert_eq!(first["scanned_bytes"], MAX_SCAN);
    assert_eq!(first["match_count"], 0);
    assert_eq!(first["limit_reason"], "scan_byte_limit");
    let second = run_search(&v, &h, next_args(&first, "needle"), &[prior(first)]);
    assert_eq!(second["matches"][0]["match_start"], MAX_SCAN - 2);
    assert_eq!(second["match_count"], 1);
    assert_eq!(second["has_more"], false);
}

#[test]
fn recall_matching_pagination_duplicates_neighbors_and_response_bytes_are_bounded() {
    let v = test_view();
    let h = vec![
        user(&v, 1, "another needle"),
        user(&v, 2, "older neighbor"),
        user(&v, 3, &"中 needle ".repeat(100)),
        user(&v, 4, "visible neighbor"),
    ];
    let args = json!({"query":"needle","limit":2,"neighbor_events":1,"snippet_bytes":64});
    let first = run_search(&v, &h, args.clone(), &[]);
    assert_eq!(first["match_count"], 2);
    assert_eq!(first["matches"][0]["match_start"], 4);
    assert!(first["matches"][1]["neighbor_of_event_id"].is_string());
    assert!(result_bytes(&first).unwrap() <= MAX_RESULT);
    assert_eq!(first["matches"][1]["seq"], "2");
    let previous = vec![prior(first.clone())];
    let duplicate = run_search(&v, &h, args, &previous);
    assert_eq!(duplicate["status"], "duplicate");
    assert!(duplicate.get("matches").is_none());
    let mut args = json!({"query":"needle","limit":2,"neighbor_events":1,"snippet_bytes":64,"view_ref":first["view_ref"],"cursor":first["next_cursor"]});
    let next = run_search(&v, &h, args.clone(), &previous);
    assert_eq!(next["matches"][0]["seq"], "1");
    assert_eq!(next["match_count"], 1);
    assert_eq!(next["has_more"], false);
    args["cursor"] = json!("forged");
    let all = sources(&h, &v, &|| Ok(())).unwrap();
    assert!(
        search(
            &no_asset,
            &all,
            &v,
            &v.reference().unwrap(),
            parse(args).unwrap(),
            &previous,
            (MAX_RESULT, &|| Ok(()))
        )
        .is_err()
    );
    let escaped = (4..=8)
        .map(|n| user(&v, n, &"\"needle\\\n".repeat(200)))
        .collect::<Vec<_>>();
    let all = sources(&escaped, &v, &|| Ok(())).unwrap();
    let r = search(
        &no_asset,
        &all,
        &v,
        &v.reference().unwrap(),
        parse(json!({"query":"needle","limit":8,"snippet_bytes":512})).unwrap(),
        &[],
        (3000, &|| Ok(())),
    )
    .unwrap();
    assert!(result_bytes(&r).unwrap() <= 3000);
    assert_eq!(r["has_more"], true);
}

#[test]
fn recall_old_occurrence_receipts_replay_and_resume_at_the_frozen_offset() {
    let v = test_view();
    let step = Uuid::new_v4();
    let call = Uuid::new_v4();
    let args = json!({"query":"needle", "limit":2});
    let history = vec![
        user(&v, 1, "needle needle needle"),
        event(
            &v,
            2,
            "request.snapshot",
            json!({"purpose":"main","projection_version":2,"run_id":v.run_id,"step_id":step,
                   "context_event_ids":[],"request_body_asset":{"sha256":v.request_sha256,"bytes":0}}),
        ),
        event(
            &v,
            3,
            "tool.intent",
            json!({"call_id":call,"run_id":v.run_id,"step_id":step,
                   "plan":{"name":"context.search","arguments":args}}),
        ),
    ];
    let v = view(&no_asset, &history, &history[1], false).unwrap();
    let receipt = |seq, id: Uuid, result: &Value| {
        let body = json!({"status":"completed","effect":"read","artifacts":[],"result":result});
        event(
            &v,
            seq,
            "tool.result",
            json!({"call_id":id,"message":{"role":"tool","content":body.to_string()}}),
        )
    };
    let frozen = |result: &Value| validate_frozen(&no_asset, &receipt(4, call, result), &history);
    let mut result = run_search(&v, &history, args.clone(), &[]);
    frozen(&result).unwrap();
    result["matches"][0]["source"] = json!("team");
    assert!(frozen(&result).is_err());

    // Before grouping, a single event could fill the page and leave a mid-text cursor.
    let mut first = result["matches"][0].clone();
    first.as_object_mut().unwrap().remove("source");
    let mut second = first.clone();
    second["match_start"] = json!(7);
    second["match_end"] = json!(13);
    let mut filters: Search = parse(args).unwrap();
    filters.view_ref = Some(v.reference().unwrap());
    assert!(json!(filters).get("source").is_none());
    let resume = Resume {
        seq: "1".into(),
        event_id: history[0].event_id,
        recall_text_offset: 13,
        event_complete: false,
    };
    page(
        &mut result,
        &[first, second],
        Some(&resume),
        &v.reference().unwrap(),
        &digest(&filters).unwrap(),
        "match_limit",
        (1, 13),
    )
    .unwrap();
    frozen(&result).unwrap();
    let old_receipt = receipt(4, call, &result);
    let mut next = next_args(&result, "needle");
    next["limit"] = json!(2);
    let resumed = run_search(&v, &history, next, &[prior(result)]);
    assert_eq!(resumed["matches"][0]["match_start"], 14);
    assert_eq!(resumed["has_more"], false);

    // An existing search result remains usable by both old and new event reads.
    let mut history = history;
    history.push(old_receipt);
    let read_call = Uuid::new_v4();
    let reference = v.reference().unwrap();
    let args = json!({"view_ref":reference,"event_id":history[0].event_id,"max_bytes":32});
    history.push(event(
        &v,
        5,
        "tool.intent",
        json!({"call_id":read_call,"run_id":v.run_id,"step_id":step,
               "plan":{"name":"context.event.get","arguments":args}}),
    ));
    let all = sources(&history, &v, &|| Ok(())).unwrap();
    let mut read = get(
        &no_asset,
        &all,
        &v,
        &reference,
        parse(args).unwrap(),
        &[],
        MAX_RESULT,
    )
    .unwrap();
    let check_read =
        |result: &Value| validate_frozen(&no_asset, &receipt(6, read_call, result), &history);
    check_read(&read).unwrap();
    read["source"]["source"] = json!("team");
    assert!(check_read(&read).is_err());
    read["source"].as_object_mut().unwrap().remove("source");
    check_read(&read).unwrap();
}

#[test]
fn recall_short_pages_rebuild_the_query_from_the_journal_and_replay() {
    check_short_pages(
        json!({"query":"needle","source":"human","limit":1,"case_mode":"ascii_insensitive"}),
    );
    check_short_pages(json!({"source":"human","limit":1}));
}

fn check_short_pages(initial: Value) {
    let v = test_view();
    let step = Uuid::new_v4();
    let mut history = vec![
        user(&v, 1, "old NEEDLE"),
        user(&v, 2, "mid needle"),
        user(&v, 3, "new NEEDLE"),
        event(
            &v,
            4,
            "request.snapshot",
            json!({"purpose":"main","projection_version":2,"run_id":v.run_id,"step_id":step,
                "context_event_ids":[],"request_body_asset":{"sha256":v.request_sha256,"bytes":0}}),
        ),
    ];
    let v = view(&no_asset, &history, &history[3], false).unwrap();
    let mut request = initial.clone();
    for (i, seq) in ["3", "2", "1"].into_iter().enumerate() {
        let (calls, _, prior) =
            previous(&no_asset, &history, v.session_id, v.run_id, u64::MAX).unwrap();
        assert_eq!(calls, i);
        let mut expanded = request.clone();
        refs::expand("context.search", &mut expanded, &prior).unwrap();
        let result = run_search(&v, &history, expanded, &prior);
        assert_eq!(result["matches"][0]["seq"], seq);
        let call = Uuid::new_v4();
        let n = history.len() as u64 + 1;
        let step_id = if i == 0 { step } else { Uuid::new_v4() };
        history.push(event(
            &v,
            n,
            "tool.intent",
            json!({"call_id":call, "run_id":v.run_id, "step_id":step_id,
                "plan":{"name":"context.search","arguments":request}}),
        ));
        let body = json!({"status":"completed","effect":"read","artifacts":[],"result":result});
        let receipt = event(
            &v,
            n + 1,
            "tool.result",
            json!({"call_id":call,"model_content":"short","message":{"role":"tool","content":body.to_string()}}),
        );
        validate_frozen(&no_asset, &receipt, &history).unwrap();
        if initial.get("query").is_none() && i == 0 {
            let mut forged = body.clone();
            forged["result"]["matches"][0]["match_start"] = json!(0);
            let mut invalid = receipt.clone();
            invalid.payload["message"]["content"] = json!(forged.to_string());
            assert!(validate_frozen(&no_asset, &invalid, &history).is_err());
        }
        history.push(receipt);
        request = json!({"cursor":page_ref(call)});
    }

    let (_, bytes, prior) =
        previous(&no_asset, &history, v.session_id, v.run_id, u64::MAX).unwrap();
    assert_eq!(
        bytes,
        prior
            .iter()
            .map(|p| result_bytes(&p.result).unwrap())
            .sum::<usize>()
    );
    assert!(prior.iter().all(|p| p.args == &initial));
    let cursor = page_ref(prior[0].call);
    let mut repeat = json!({"cursor":cursor});
    refs::expand("context.search", &mut repeat, &prior).unwrap();
    assert_eq!(
        run_search(&v, &history, repeat, &prior)["duplicate_of_call_id"],
        json!(prior[1].call)
    );
    for mut invalid in [
        request,
        json!({"cursor":cursor,"query":"new"}),
        json!({"cursor":cursor,"source":"tool"}),
    ] {
        assert!(refs::expand("context.search", &mut invalid, &prior).is_err());
    }
    let (_, _, other_run) =
        previous(&no_asset, &history, v.session_id, Uuid::new_v4(), u64::MAX).unwrap();
    assert!(refs::expand("context.search", &mut json!({"cursor":cursor}), &other_run).is_err());
}

#[test]
fn recall_short_event_ref_only_resolves_a_returned_source() {
    let v = test_view();
    let history = [user(&v, 1, "old"), user(&v, 2, "needle")];
    let prior = [prior(run_search(
        &v,
        &history,
        json!({"query":"needle"}),
        &[],
    ))];
    let reference = event_ref(prior[0].call, "2");
    let mut get = json!({"ref":reference,"max_bytes":16});
    refs::expand("context.event.get", &mut get, &prior).unwrap();
    assert_eq!(
        get,
        json!({"view_ref":v.reference().unwrap(),"event_id":history[1].event_id,"max_bytes":16})
    );
    for mut invalid in [
        json!({"ref":reference,"call_id":prior[0].call}),
        json!({"ref":event_ref(prior[0].call, "1")}),
    ] {
        assert!(refs::expand("context.event.get", &mut invalid, &prior).is_err());
    }
    assert!(refs::expand("context.event.get", &mut json!({"ref":reference}), &[]).is_err());
}

#[test]
fn recall_scan_deadline_returns_continuation_and_cancellation_returns_error() {
    let v = test_view();
    let h = vec![user(&v, 1, &"x".repeat(4000))];
    let all = sources(&h, &v, &|| Ok(())).unwrap();
    let checks = Cell::new(0);
    let check = || {
        checks.set(checks.get() + 1);
        if checks.get() > 2 {
            Err(fail("recall_deadline"))
        } else {
            Ok(())
        }
    };
    let result = search(
        &no_asset,
        &all,
        &v,
        &v.reference().unwrap(),
        parse(json!({"query":"needle"})).unwrap(),
        &[],
        (MAX_RESULT, &check),
    )
    .unwrap();
    assert_eq!(result["limit_reason"], "deadline");
    assert_eq!(result["has_more"], true);
    assert_eq!(result["match_count"], 0);
    let cancelled = || Err(fail("recall_cancelled"));
    assert_eq!(
        search(
            &no_asset,
            &all,
            &v,
            &v.reference().unwrap(),
            parse(json!({"query":"needle"})).unwrap(),
            &[],
            (MAX_RESULT, &cancelled)
        )
        .unwrap_err()
        .message,
        "recall_cancelled"
    );
}
