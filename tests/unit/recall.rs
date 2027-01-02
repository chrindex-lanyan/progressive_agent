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
fn prior(result: Value) -> Previous {
    Previous {
        call: Uuid::new_v4(),
        result,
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
    assert_eq!(r["matches"][1]["seq"], "1");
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
        json!({"query":" "}),
        json!({"query":"x","session_id":v.session_id}),
        json!({"query":"x","after_seq":"01"}),
        json!({"query":"x","before_seq":"1","after_seq":"2"}),
        json!({"query":"x","run_id":Uuid::new_v4()}),
        json!({"query":"x","limit":9}),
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
    let text = format!("{}needle", "x".repeat(MAX_SCAN - 2));
    let h = vec![user(&v, 1, &text)];
    let first = run_search(&v, &h, json!({"query":"needle"}), &[]);
    assert_eq!(first["scanned_bytes"], MAX_SCAN);
    assert_eq!(first["match_count"], 0);
    assert_eq!(first["limit_reason"], "scan_byte_limit");
    let second = run_search(&v, &h, next_args(&first, "needle"), &[prior(first)]);
    assert_eq!(second["matches"][0]["match_start"], MAX_SCAN - 2);
    assert_eq!(second["has_more"], false);
}

#[test]
fn recall_matching_pagination_duplicates_neighbors_and_response_bytes_are_bounded() {
    let v = test_view();
    let h = vec![
        user(&v, 1, "older neighbor"),
        user(&v, 2, &"中 needle ".repeat(100)),
        user(&v, 3, "visible neighbor"),
    ];
    let args = json!({"query":"needle","limit":2,"neighbor_events":1,"snippet_bytes":64});
    let first = run_search(&v, &h, args.clone(), &[]);
    assert_eq!(first["match_count"], 2);
    assert!(first["matches"][1]["neighbor_of_event_id"].is_string());
    assert!(result_bytes(&first).unwrap() <= MAX_RESULT);
    assert_eq!(first["matches"][1]["seq"], "1");
    let previous = vec![prior(first.clone())];
    let duplicate = run_search(&v, &h, args, &previous);
    assert_eq!(duplicate["status"], "duplicate");
    assert!(duplicate.get("matches").is_none());
    let mut args = json!({"query":"needle","limit":2,"neighbor_events":1,"snippet_bytes":64,"view_ref":first["view_ref"],"cursor":first["next_cursor"]});
    let next = run_search(&v, &h, args.clone(), &previous);
    assert!(
        next["matches"][0]["match_start"].as_u64() > first["matches"][0]["match_start"].as_u64()
    );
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
    let escaped = vec![user(&v, 4, &"\"needle\\\n".repeat(200))];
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
