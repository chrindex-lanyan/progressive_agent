use super::*;

fn settings() -> RuntimeSettings {
    RuntimeSettings {
        context_budget_tokens: Some(100_000),
        compaction: crate::compaction::CompactionSettings {
            enabled: true,
            l1_keep_recent_messages: 2,
            ..Default::default()
        },
        ..Default::default()
    }
}
fn slot(name: &str, args: Value) -> CallSlot {
    CallSlot {
        index: 0,
        provider_tool_id: format!("recall-{}", Uuid::new_v4()),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: name.into(),
        provider_tool_name: wire_tool_name(name).into(),
        raw_arguments: args.to_string(),
    }
}
async fn outcome(f: &Fixture, slot: &CallSlot) -> Value {
    let h = events(f).await;
    let event = h
        .iter()
        .find(|e| e.kind == "tool.result" && e.payload["call_id"] == json!(slot.call_id))
        .unwrap();
    let message = crate::projection::message_from_reader(
        &|r| f.runtime.store.lock().unwrap().read_asset(r),
        event,
    )
    .unwrap();
    let outcome: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
    if outcome["status"] != "completed" {
        eprintln!("{} result: {}", slot.name, outcome);
    }
    outcome
}
async fn seeded() -> (Fixture, Uuid, Step, Uuid) {
    seeded_extra(0).await
}

async fn seeded_extra(extra: usize) -> (Fixture, Uuid, Step, Uuid) {
    let f = fixture(vec![l2_reply("old observations")], settings()).await;
    let (run, mut step) = admission_owner(&f).await;
    let old = f
        .runtime
        .append(
            f.session,
            "user.message",
            old_user_payload(format!("中文 old needle evidence {}", "old ".repeat(1000))),
        )
        .await
        .unwrap();
    for index in 0..extra {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload(format!("{index} {}", "old ".repeat(1000))),
            )
            .await
            .unwrap();
    }
    for _ in 0..3 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("recent ".repeat(1000)),
            )
            .await
            .unwrap();
    }
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .manual_compact = ManualCompact::Queued;
    let (snapshot, _) = f
        .runtime
        .snapshot_main(f.session, run, &mut step, Vec::new(), None, None)
        .await
        .unwrap();
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .find(|event| event.event_id == snapshot)
            .unwrap()
            .payload["projection_version"],
        4
    );
    (f, run, step, old.event_id)
}

// Called only by this fixture marker; the response is derived from the actual
// preceding wire request, exercising a model's search -> ID read -> answer loop.
pub(super) fn dynamic_get(body: &Value) -> Value {
    let message = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap();
    let result: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "completed");
    let r = &result["result"];
    assert_eq!(r["matches"][0]["representation"], "summary_only");
    assert_eq!(r["matches"][0]["source"], "human");
    assert!(r.get("view_ref").is_none() && r["matches"][0].get("event_id").is_none());
    assert_eq!(r["remaining"]["calls"], 11);
    assert_eq!(r["instruction_authority"], "none");
    calls(&[("get-old","context.event.get",json!({"ref":r["matches"][0]["ref"],"offset":r["matches"][0]["match_start"],"max_bytes":128}))]).1
}

#[tokio::test]
async fn recall_reads_the_plan_and_summary_once_for_both_live_and_checkpoint_views() {
    let f = super::manual_checkpoint::compacted(false, Some("retain the board note")).await;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let anchor = history
        .iter()
        .find(|e| e.payload["manual_compact"] == true && e.payload["projection_version"] == 4)
        .unwrap();
    let followup = history
        .iter()
        .find(|e| e.payload[crate::projection::CHECKPOINT_FIELD] == json!(anchor.event_id))
        .unwrap();
    let plan = &anchor.payload["context_plan_asset"]["sha256"];
    let summary = &anchor.payload["context_plan_summary"]["l2"]["summary_asset"]["sha256"];
    for snapshot in [anchor, followup] {
        let plans = std::cell::Cell::new(0);
        let summaries = std::cell::Cell::new(0);
        let read = |asset: &AssetRef| {
            if *plan == asset.sha256 {
                plans.set(plans.get() + 1);
            }
            if *summary == asset.sha256 {
                summaries.set(summaries.get() + 1);
            }
            f.runtime.store.lock().unwrap().read_asset(asset)
        };
        let (result, _) = crate::recall::execute(
            &read,
            &history,
            crate::recall::Request {
                session: f.session,
                run: serde_json::from_value(snapshot.payload["run_id"].clone()).unwrap(),
                step: serde_json::from_value(snapshot.payload["step_id"].clone()).unwrap(),
                name: "context.search",
                args: json!({"query":"early-raw-history","source":"human"}),
                max_bytes: crate::recall::MAX_RESULT,
            },
            &[],
            &|| Ok(()),
        )
        .unwrap();
        assert_eq!(result["matches"][0]["representation"], "summary_only");
        assert_eq!((plans.get(), summaries.get()), (1, 1));
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn recall_real_l2_search_get_loop_replays_and_exports_without_new_scan_or_model() {
    let f = fixture(
        vec![
            l2_reply("older observations"),
            calls(&[(
                "find-old",
                "context.search",
                json!({"query":"unique_needle","source":"human"}),
            )]),
            text("__recall_test_dynamic_get__"),
            text("answer grounded in recalled evidence"),
        ],
        settings(),
    )
    .await;
    f.runtime.hydrate(f.session).await.unwrap();
    f.runtime.bind_session_model(f.session).await.unwrap();
    for i in 0..4 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload(format!(
                    "{} {}",
                    if i == 1 { "unique_needle" } else { "ordinary" },
                    "old evidence ".repeat(600)
                )),
            )
            .await
            .unwrap();
    }
    f.runtime.activate();
    f.runtime.queue_compact(f.session).await.unwrap();
    submit(&f).await;
    done(&f).await;
    let bodies = f.mock.requests.lock().unwrap().clone();
    assert_eq!(bodies.len(), 4);
    assert!(
        bodies[1]["messages"]
            .to_string()
            .contains("older observations")
    );
    assert!(!bodies[1]["messages"].to_string().contains("unique_needle"));
    let last = bodies[3]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|m| m["role"] == "tool")
        .unwrap();
    let read: Value = serde_json::from_str(last["content"].as_str().unwrap()).unwrap();
    assert_eq!(read["status"], "completed");
    assert!(
        read["result"]["text"]
            .as_str()
            .unwrap()
            .starts_with("unique_needle")
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 4);
    let h = events(&f).await;
    let request = h
        .iter()
        .find(|e| e.kind == "tool.intent" && e.payload["plan"]["name"] == "context.event.get")
        .unwrap();
    let run = Uuid::parse_str(request.payload["run_id"].as_str().unwrap()).unwrap();
    let step = Uuid::parse_str(request.payload["step_id"].as_str().unwrap()).unwrap();
    let call = Uuid::parse_str(request.payload["call_id"].as_str().unwrap()).unwrap();
    let error = f
        .runtime
        .store
        .lock()
        .unwrap()
        .recall(
            crate::recall::Request {
                session: f.session,
                run,
                step,
                name: "context.event.get",
                args: request.payload["plan"]["arguments"].clone(),
                max_bytes: 8192,
            },
            call,
            Value::Null,
            &|| Ok(()),
        )
        .unwrap_err();
    assert_eq!(error.message, "recall_view_invalid");
}

#[tokio::test]
async fn recall_l1_marker_reads_the_original_without_search_and_replays_after_reopen() {
    let mut settings = settings();
    settings.compaction.soft_trigger_pct = Some(25);
    settings.compaction.l2_enabled = false;
    let mut f = fixture(
        vec![
            calls(&[("provider-file-id", "file.read", json!({"path":"first.txt"}))]),
            text("read"),
        ],
        settings,
    )
    .await;
    let path = f.workspace.join("first.txt");
    std::fs::write(
        &path,
        format!(
            "{}original-middle{}",
            "a".repeat(12_000),
            "b".repeat(40_000)
        ),
    )
    .unwrap();
    submit(&f).await;
    done(&f).await;
    let original = events(&f)
        .await
        .into_iter()
        .find(|e| e.kind == "tool.result")
        .unwrap();
    let call = &original.payload["call_id"];
    std::fs::write(path, "changed").unwrap();
    for _ in 0..2 {
        f.runtime
            .append(
                f.session,
                "user.message",
                old_user_payload("later ".repeat(4_000)),
            )
            .await
            .unwrap();
    }
    f.mock.replies.lock().unwrap().extend([
        calls(&[("recover", "context.event.get", json!({"call_id":call}))]),
        text("verified"),
    ]);
    submit(&f).await;
    done(&f).await;
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        let marker = requests[2]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["tool_call_id"] == "provider-file-id")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(marker.starts_with(crate::compaction::TRUNCATION_PREFIX));
        assert!(marker.contains(call.as_str().unwrap()));
        assert!(marker.contains("context_event_get"));
        assert!(!marker.contains("original-middle"));
        let message = requests[3]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["tool_call_id"] == "recover")
            .unwrap();
        let receipt: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
        assert_eq!(receipt["result"]["source"], "tool");
        assert_eq!(receipt["result"]["seq"], original.seq);
        assert!(receipt["result"]["ref"].is_string());
        assert!(
            receipt["result"]["text"]
                .as_str()
                .unwrap()
                .contains("original-middle")
        );
    }
    let workspace = f.workspace.clone();
    let session = f.session;
    let temp = std::mem::replace(&mut f._temp, tempfile::tempdir().unwrap());
    drop(f);
    let store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
    let history = store.events(session, 0, 1000).unwrap();
    let read = |reference: &AssetRef| store.read_asset(reference);
    let result = history.iter().rfind(|e| e.kind == "tool.result").unwrap();
    crate::recall::validate_frozen(&read, result, &history).unwrap();
    assert_eq!(
        crate::projection::replay_events(session, &history, &read).unwrap()["replayable"],
        true
    );
}

#[tokio::test]
async fn offline_ssh_browses_omitted_history_and_polls_team_without_a_remote_request() {
    let mut f = fixture(
        vec![
            l2_reply("earlier instructions"),
            calls(&[
                (
                    "history",
                    "context.search",
                    json!({"source":"human","limit":1}),
                ),
                ("status", "team.wait", json!({"timeout_ms":0})),
            ]),
            text("done"),
        ],
        settings(),
    )
    .await;
    let (backend, opening) = crate::workspace_backend::tests::pending_ssh_fixture(&f._temp);
    backend.apply_ssh_open_outcome(None);
    drop(opening);
    Arc::get_mut(&mut f.runtime).unwrap().backend = backend;
    let session = f.session;
    f.runtime
        .set_session_team_mode(session, true)
        .await
        .unwrap();
    f.runtime
        .db(move |store| {
            store.ensure_team(session)?;
            store.create_member(session, "reviewer", None, "")
        })
        .await
        .unwrap();
    f.runtime.bind_session_model(session).await.unwrap();
    for i in 0..4 {
        let input = old_user_payload(format!("earlier {i} {}", "evidence ".repeat(800)));
        f.runtime
            .append(session, "user.message", input)
            .await
            .unwrap();
    }
    let coordinator = super::team_wake::install_coordinator(&f).await;
    f.runtime.queue_compact(session).await.unwrap();
    submit(&f).await;
    done(&f).await;
    assert!(coordinator.shutdown(Duration::from_secs(2)).await);
    assert_eq!(f.runtime.replay(session).await.unwrap()["replayable"], true);
    let bodies = f.mock.requests.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    let result = |id: &str| {
        let msg = bodies[2]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["tool_call_id"] == id)
            .unwrap();
        let outcome: Value = serde_json::from_str(msg["content"].as_str().unwrap()).unwrap();
        assert_eq!(outcome["status"], "completed", "{outcome}");
        outcome["result"].clone()
    };
    assert_eq!(result("history")["matches"][0]["source"], "human");
    let roster = result("status");
    assert_eq!(roster["members"][0]["name"], "reviewer");
    assert!(roster["members"][0].get("untrusted_text").is_none());
}

#[tokio::test]
async fn recall_charges_full_results_and_follows_only_returned_short_links() {
    let (f, run, step, _) = seeded_extra(1).await;
    let mut bytes = crate::recall::MAX_RUN_BYTES;
    let mut cursor = Value::Null;
    let mut reference = Value::Null;
    for i in 0..6 {
        let call = match i {
            0 => slot(
                "context.search",
                json!({"query":"old","source":"human","limit":1,"snippet_bytes":4096}),
            ),
            1 => slot("context.search", json!({"cursor":cursor, "query":"old"})),
            2 => slot("context.search", json!({"cursor":cursor})),
            3 => slot(
                "context.event.get",
                json!({"ref":reference,"call_id":Uuid::new_v4()}),
            ),
            _ => slot("context.event.get", json!({"ref":reference})),
        };
        f.runtime.call(f.session, run, &step, &call).await.unwrap();
        let h = events(&f).await;
        let event = h
            .iter()
            .find(|e| e.event_id == call.primary_result_event_id)
            .unwrap();
        let read = |r: &AssetRef| f.runtime.store.lock().unwrap().read_asset(r);
        crate::recall::validate_frozen(&read, event, &h).unwrap();
        let full = crate::projection::message_from_reader(&read, event).unwrap();
        let size = full["content"].as_str().unwrap().len();
        bytes -= size;
        let visible = crate::projection::model_message_from_reader(&read, event).unwrap();
        let content = visible["content"].as_str().unwrap();
        let value: Value = serde_json::from_str(content).unwrap();
        let r = &value["result"];
        if matches!(i, 1 | 3) {
            assert!(size <= 256);
            assert_eq!(r["code"], "invalid_recall_arguments");
            assert!(
                r["hint"]
                    .as_str()
                    .unwrap()
                    .contains(if i == 1 { "cursor" } else { "ref" })
            );
            continue;
        }
        assert_eq!(r["remaining"], json!({"calls":11-i,"bytes":bytes}));
        assert!(!content.contains("view_ref") && !content.contains("sha256"));
        match i {
            0 => {
                cursor = r["next_cursor"].clone();
                assert!(cursor.as_str().unwrap().starts_with("p."));
                assert_eq!(r["effective"]["snippet_bytes"], 2048);
            }
            2 => {
                reference = r["matches"][0]["ref"].clone();
                assert!(reference.as_str().unwrap().starts_with("e."));
                assert!(!r["has_more"].as_bool().unwrap());
            }
            4 => {
                assert_eq!(r["source"], "human");
                assert!(r["text"].as_str().unwrap().len() > 4000);
                assert_eq!(r["end_of_event"], true);
            }
            5 => {
                assert_eq!(r["status"], "duplicate");
                assert!(r.get("duplicate_of_call_id").is_none());
                assert!(
                    full["content"]
                        .as_str()
                        .unwrap()
                        .contains("duplicate_of_call_id")
                );
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn browse_by_source_yields_jumpable_snippets_without_keyword_offsets() {
    let (f, run, step, _) = seeded_extra(2).await;
    let mut args = json!({"source":"human","limit":1,"snippet_bytes":64});
    let mut last = u64::MAX;
    for i in 1..=2 {
        let call = slot("context.search", args);
        f.runtime.call(f.session, run, &step, &call).await.unwrap();
        let h = events(&f).await;
        let event = h
            .iter()
            .find(|e| e.event_id == call.primary_result_event_id)
            .unwrap();
        let read = |r: &AssetRef| f.runtime.store.lock().unwrap().read_asset(r);
        crate::recall::validate_frozen(&read, event, &h).unwrap();
        let msg = crate::projection::model_message_from_reader(&read, event).unwrap();
        let page: Value = serde_json::from_str(msg["content"].as_str().unwrap()).unwrap();
        let row = &page["result"]["matches"][0];
        assert_eq!(row["source"], "human");
        assert!(row.get("match_start").is_none() && row.get("match_end").is_none());
        let seq = row["seq"].as_str().unwrap().parse::<u64>().unwrap();
        assert!(seq < last);
        last = seq;
        assert_eq!(page["result"]["remaining"]["calls"], 12 - (i * 2 - 1));
        assert!(
            page["result"]["next_cursor"]
                .as_str()
                .unwrap()
                .starts_with("p.")
        );
        args = json!({"cursor":page["result"]["next_cursor"]});
        let jump = slot(
            "context.event.get",
            json!({"ref":row["ref"],
            "offset":row["snippet_start"],"max_bytes":64}),
        );
        f.runtime.call(f.session, run, &step, &jump).await.unwrap();
        let fetched = outcome(&f, &jump).await;
        assert_eq!(fetched["result"]["text"], row["snippet"]);
        assert_eq!(fetched["result"]["next_offset"], row["snippet_end"]);
    }
}

#[tokio::test]
async fn recall_distinguishes_invalid_offsets_and_suggests_readable_utf8_boundaries() {
    let (f, run, step, _) = seeded().await;
    let query = slot("context.search", json!({"query":"needle"}));
    f.runtime.call(f.session, run, &step, &query).await.unwrap();
    let hit = outcome(&f, &query).await;
    let id = &hit["result"]["matches"][0]["event_id"];
    let view = &hit["result"]["view_ref"];
    let read_at = |offset| {
        slot(
            "context.event.get",
            json!({
                "event_id":id,"view_ref":view,"offset":offset,"max_bytes":3
            }),
        )
    };
    for (offset, reason, suggested, expected) in [
        (4, "offset_inside_character", 3, "文"),
        (9000, "offset_not_recallable", 0, "中"),
    ] {
        let invalid = read_at(offset);
        f.runtime
            .call(f.session, run, &step, &invalid)
            .await
            .unwrap();
        let error = outcome(&f, &invalid).await;
        assert_eq!(error["result"]["message"], reason);
        assert_eq!(error["result"]["suggested_offset"], suggested);
        assert!(encode(&error).unwrap().len() <= 256);
        let jump = read_at(suggested);
        f.runtime.call(f.session, run, &step, &jump).await.unwrap();
        let result = outcome(&f, &jump).await;
        assert_eq!(result["result"]["text"], expected);
        assert_eq!(result["result"]["start_offset"], suggested);
    }
}

#[tokio::test]
async fn recall_legacy_schema_keeps_long_refs_and_the_unstated_page_size() {
    let (f, run, mut step, id) = seeded().await;
    step.versions.recall_refs = false;
    let query = slot("context.search", json!({"query":"needle"}));
    f.runtime.call(f.session, run, &step, &query).await.unwrap();
    let found = outcome(&f, &query).await;
    let get = slot(
        "context.event.get",
        json!({"view_ref":found["result"]["view_ref"],"event_id":id}),
    );
    f.runtime.call(f.session, run, &step, &get).await.unwrap();
    let page = outcome(&f, &get).await;
    assert_eq!(page["result"]["text"].as_str().unwrap().len(), 1024);
    let h = events(&f).await;
    let read = |r: &AssetRef| f.runtime.store.lock().unwrap().read_asset(r);
    for event in h.iter().filter(|e| e.kind == "tool.result") {
        assert!(event.payload.get("model_content").is_none());
        crate::recall::validate_frozen(&read, event, &h).unwrap();
    }
}

#[tokio::test]
async fn capped_recall_receipts_include_limits_and_replay_with_duplicates() {
    let (f, run, step, id) = seeded().await;
    let search = slot(
        "context.search",
        json!({"query":"needle","limit":9,"snippet_bytes":3000}),
    );
    f.runtime
        .call(f.session, run, &step, &search)
        .await
        .unwrap();
    let found = outcome(&f, &search).await;
    assert_eq!(
        found["result"]["effective"],
        json!({"limit":8,"snippet_bytes":2048})
    );
    for status in ["ok", "duplicate"] {
        let read = slot(
            "context.event.get",
            json!({
                "view_ref":found["result"]["view_ref"],"event_id":id,"max_bytes":32768
            }),
        );
        f.runtime.call(f.session, run, &step, &read).await.unwrap();
        let result = outcome(&f, &read).await;
        assert_eq!(result["result"]["status"], status);
        assert_eq!(result["result"]["effective"], json!({"max_bytes":16384}));
    }
    let history = events(&f).await;
    let read = |a: &AssetRef| f.runtime.store.lock().unwrap().read_asset(a);
    for result in history.iter().filter(|e| e.kind == "tool.result") {
        crate::recall::validate_frozen(&read, result, &history).unwrap();
    }
}

#[tokio::test]
async fn recall_frozen_results_reject_tampering_cross_run_view_and_missing_assets() {
    let (f, run, step, id) = seeded_extra(5).await;
    let search = slot("context.search", json!({"query":"old"}));
    f.runtime
        .call(f.session, run, &step, &search)
        .await
        .unwrap();
    let found = outcome(&f, &search).await;
    assert_eq!(found["status"], "completed");
    let reference = found["result"]["view_ref"].clone();
    let get = slot(
        "context.event.get",
        json!({"view_ref":reference,"event_id":id,"offset":0,"max_bytes":7}),
    );
    f.runtime.call(f.session, run, &step, &get).await.unwrap();
    assert_eq!(outcome(&f, &get).await["result"]["text"], "中文 ");
    let h = events(&f).await;
    let result = h
        .iter()
        .find(|e| e.event_id == get.primary_result_event_id)
        .unwrap();
    let read = |r: &AssetRef| f.runtime.store.lock().unwrap().read_asset(r);
    crate::recall::validate_frozen(&read, result, &h).unwrap();
    let search_result = h
        .iter()
        .find(|e| e.event_id == search.primary_result_event_id)
        .unwrap();
    crate::recall::validate_frozen(&read, search_result, &h).unwrap();
    for corrupt_cursor in [false, true] {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let mut event = search_result.clone();
        let mut message = crate::projection::message_from_reader(&read, &event).unwrap();
        let mut body: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
        if corrupt_cursor {
            let token = body["result"]["next_cursor"].as_str().unwrap();
            let mut cursor: Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(token).unwrap()).unwrap();
            cursor["resume"]["recall_text_offset"] = json!(usize::MAX);
            body["result"]["next_cursor"] = json!(URL_SAFE_NO_PAD.encode(encode(&cursor).unwrap()));
        } else {
            body["result"]["matches"][1] = body["result"]["matches"][0].clone();
        }
        message["content"] = json!(body.to_string());
        event
            .payload
            .as_object_mut()
            .unwrap()
            .remove("message_asset");
        event.payload["message"] = message;
        assert!(crate::recall::validate_frozen(&read, &event, &h).is_err());
    }
    let mut tampered = result.clone();
    let mut message = crate::projection::message_from_reader(&read, result).unwrap();
    let mut value: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
    value["result"]["text"] = json!("FORGED");
    message["content"] = json!(value.to_string());
    tampered
        .payload
        .as_object_mut()
        .unwrap()
        .remove("message_asset");
    tampered.payload["message"] = message;
    assert!(crate::recall::validate_frozen(&read, &tampered, &h).is_err());
    let denied = slot(
        "context.event.get",
        json!({"view_ref":reference,"event_id":Uuid::new_v4()}),
    );
    f.runtime
        .call(f.session, run, &step, &denied)
        .await
        .unwrap();
    assert_eq!(outcome(&f, &denied).await["status"], "failed");
    let mut altered = h.clone();
    let snap = altered
        .iter_mut()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .unwrap();
    snap.payload["run_id"] = json!(Uuid::new_v4());
    assert!(crate::recall::validate_frozen(&read, result, &altered).is_err());
    let snapshot = h
        .iter()
        .find(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
        .unwrap();
    let missing: AssetRef =
        serde_json::from_value(snapshot.payload["tools_asset"].clone()).unwrap();
    let absent = |r: &AssetRef| {
        if *r == missing {
            Err(problem("missing retained asset"))
        } else {
            read(r)
        }
    };
    assert!(crate::projection::project_snapshot(&absent, snapshot, &h).is_err());
}

#[tokio::test]
async fn recall_shared_quota_counts_duplicates_and_survives_storage_reopen() {
    let (mut f, run, step, id) = seeded().await;
    let search = slot("context.search", json!({"query":"needle"}));
    f.runtime
        .call(f.session, run, &step, &search)
        .await
        .unwrap();
    let found = outcome(&f, &search).await;
    assert_eq!(found["status"], "completed");
    let again = slot("context.search", json!({"query":"needle"}));
    f.runtime.call(f.session, run, &step, &again).await.unwrap();
    assert_eq!(outcome(&f, &again).await["result"]["status"], "duplicate");
    let args = json!({"view_ref":found["result"]["view_ref"],"event_id":id});
    for i in 2..12 {
        let expected = if i == 2 { "ok" } else { "duplicate" };
        let get = slot("context.event.get", args.clone());
        f.runtime.call(f.session, run, &step, &get).await.unwrap();
        assert_eq!(outcome(&f, &get).await["result"]["status"], expected);
    }
    let denied = slot("context.search", json!({"query":"old"}));
    f.runtime
        .call(f.session, run, &step, &denied)
        .await
        .unwrap();
    assert_eq!(
        outcome(&f, &denied).await["result"]["message"],
        "recall_budget_exceeded"
    );
    let h = events(&f).await;
    let read = |r: &AssetRef| f.runtime.store.lock().unwrap().read_asset(r);
    let (count, bytes, prior) =
        crate::recall::previous(&read, &h, f.session, run, u64::MAX).unwrap();
    assert_eq!(count, crate::recall::MAX_CALLS + 1);
    assert_eq!(prior.len(), crate::recall::MAX_CALLS);
    assert!(bytes < crate::recall::MAX_RUN_BYTES);
    let session = f.session;
    let workspace = f.workspace.clone();
    let data = f._temp.path().join("data");
    let temp = std::mem::replace(&mut f._temp, tempfile::tempdir().unwrap());
    drop(f);
    let store = Storage::open(&data, &workspace).unwrap();
    let mut recovered = Vec::new();
    for e in store.events(session, 0, 1000).unwrap() {
        recovered.push(e);
    }
    let (count2, bytes2, prior2) =
        crate::recall::previous(&|r| store.read_asset(r), &recovered, session, run, u64::MAX)
            .unwrap();
    assert_eq!(
        (count2, bytes2, prior2.len()),
        (count, bytes, crate::recall::MAX_CALLS)
    );
    drop(store);
    drop(temp);
}

#[tokio::test]
async fn recall_disabled_member_and_stop_deny_before_history_access() {
    for mode in ["disabled", "member", "stopped"] {
        let f = fixture(Vec::new(), {
            let mut settings = settings();
            settings.compaction.enabled = mode != "disabled";
            settings
        })
        .await;
        let (run, step) = admission_owner(&f).await;
        if mode == "member" {
            f.runtime
                .lock()
                .sessions
                .get_mut(&f.session)
                .unwrap()
                .team_read_only = true;
        }
        if mode == "stopped" {
            f.runtime
                .stop(f.session, StopMode::Immediate)
                .await
                .unwrap();
        }
        let call = slot("context.search", json!({"query":"private"}));
        let result = f.runtime.call(f.session, run, &step, &call).await;
        if mode == "stopped" {
            assert!(result.is_err());
        } else {
            result.unwrap();
            assert_ne!(outcome(&f, &call).await["status"], "completed");
        }
        assert!(
            !events(&f)
                .await
                .iter()
                .any(|e| e.kind == "tool.intent" && e.payload["plan"]["name"] == "context.search")
        );
        assert!(f.mock.requests.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn recall_registry_is_opt_in_and_matches_named_and_generic_help() {
    use tool_description::Version::{OptionalV2, RequiredV1};
    for (version, expected_delta) in [
        (OptionalV2, 2_644),
        (RequiredV1, super::R02_MAIN_SCHEMA_BUDGET_DELTA),
    ] {
        let mut f = fixture(Vec::new(), settings()).await;
        if version == RequiredV1 {
            f.session = super::tool_labels::unmarked_session(&f.runtime, f.session).await;
        }
        let (run, mut step) = admission_owner(&f).await;
        let enabled = f.runtime.main_prefix(f.session, &step).await.unwrap();
        step.settings.compaction.enabled = false;
        let disabled = f.runtime.main_prefix(f.session, &step).await.unwrap();
        assert_eq!(enabled.registry.len(), disabled.registry.len() + 2);
        assert!(!json!(disabled.tools).to_string().contains("context_search"));
        let delta = encode(&enabled.tools).unwrap().len() - encode(&disabled.tools).unwrap().len()
            + encode(&enabled.system).unwrap().len()
            - encode(&disabled.system).unwrap().len();
        assert!(
            delta <= expected_delta,
            "R02 main schema delta ({version:?}): {delta} > {expected_delta}"
        );
        let get = enabled
            .tools
            .iter()
            .find(|tool| tool["function"]["name"] == "context_event_get")
            .unwrap();
        let params = &get["function"]["parameters"];
        assert_eq!(params["properties"]["call_id"]["type"], "string");
        assert_eq!(params["properties"]["ref"]["type"], "string");
        assert!(
            params["properties"]["offset"]["description"]
                .as_str()
                .unwrap()
                .contains("UTF-8")
        );
        assert_eq!(params["properties"]["max_bytes"]["default"], 16384);
        assert!(
            !params["required"]
                .as_array()
                .is_some_and(|names| names.contains(&json!("event_id")))
        );
        step.settings.compaction.enabled = true;
        for args in [
            json!({}),
            json!({"names":["context_search","context_event_get"]}),
        ] {
            let help = slot("help", args);
            f.runtime.call(f.session, run, &step, &help).await.unwrap();
            let result = outcome(&f, &help).await;
            assert_eq!(result["status"], "completed");
            assert!(
                result["result"]["tools"]
                    .to_string()
                    .contains("context_search")
            );
            assert!(
                result["result"]["tools"]
                    .to_string()
                    .contains("context_event_get")
            );
        }
    }
}

#[tokio::test]
async fn recall_cumulative_result_bytes_include_metadata_and_failures() {
    // Each event can now supply at most one match per query.
    let (f, run, step, _) = seeded_extra(8).await;
    let mut total = 0usize;
    let mut limited = false;
    for query in [
        "old", "ld", "d", "o", "ol", "old ", "ld ", "d o", "d ol", "old o", " old", "d old",
    ] {
        let call = slot(
            "context.search",
            json!({"query":query,"limit":8,"snippet_bytes":2048}),
        );
        f.runtime.call(f.session, run, &step, &call).await.unwrap();
        let value = outcome(&f, &call).await;
        let bytes = encode(&value).unwrap().len();
        assert!(bytes <= crate::recall::MAX_RESULT);
        total += bytes;
        assert!(
            total <= crate::recall::MAX_RUN_BYTES,
            "run returned {total} bytes"
        );
        if value["status"] == "failed" {
            assert_eq!(value["result"]["message"], "recall_budget_exceeded");
            limited = true;
        }
    }
    assert!(
        limited,
        "fixture must exhaust bytes before exhausting the call limit"
    );
}

#[tokio::test]
async fn recall_ended_run_cross_run_and_archived_session_do_not_reuse_view() {
    let (f, run, step, id) = seeded().await;
    let search = slot("context.search", json!({"query":"needle"}));
    f.runtime
        .call(f.session, run, &step, &search)
        .await
        .unwrap();
    let reference = outcome(&f, &search).await["result"]["view_ref"].clone();
    let session = f.session;
    f.runtime
        .db(move |s| {
            let r = s
                .list_runs(session)?
                .into_iter()
                .find(|r| r.id == run)
                .unwrap();
            s.update_run(run, "completed", r.steps, r.requests, None)
        })
        .await
        .unwrap();
    let (new_run, new_step) = admission_owner(&f).await;
    let get = slot(
        "context.event.get",
        json!({"view_ref":reference,"event_id":id}),
    );
    f.runtime
        .call(session, new_run, &new_step, &get)
        .await
        .unwrap();
    assert_eq!(
        outcome(&f, &get).await["result"]["message"],
        "recall_view_invalid"
    );
    f.runtime
        .db(move |s| {
            let r = s
                .list_runs(session)?
                .into_iter()
                .find(|r| r.id == new_run)
                .unwrap();
            s.update_run(new_run, "completed", r.steps, r.requests, None)?;
            s.apply_session_action(
                session,
                Uuid::new_v4(),
                crate::journal::SessionAction::Archive,
            )
        })
        .await
        .unwrap();
    let request = crate::recall::Request {
        session,
        run,
        step: step.id,
        name: "context.event.get",
        args: json!({"view_ref":reference,"event_id":id}),
        max_bytes: 8192,
    };
    assert_eq!(
        f.runtime
            .store
            .lock()
            .unwrap()
            .recall(request, search.call_id, Value::Null, &|| Ok(()))
            .unwrap_err()
            .message,
        "recall_view_invalid"
    );
}
