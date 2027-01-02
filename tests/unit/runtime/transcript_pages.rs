use super::*;
use crate::storage::StorageSettings;
use crate::tools::ToolSettings;

#[tokio::test]
async fn transcript_pages_match_original_history_across_cold_witnesses_and_restart() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let mut store = Storage::open(&data, root.path()).unwrap();
    let session = store.create_session(Uuid::new_v4(), "paging").unwrap().id;
    let mut ms = 0;
    let mut append = |kind: &str, mut payload: Value| {
        ms += 1;
        let event_id = Uuid::new_v4();
        if kind == "tool.result" {
            payload["primary_result_event_id"] = json!(event_id);
        }
        let AppendOutcome::Committed(row) = store.append(EventDraft {
            session_id: session,
            event_id,
            kind: kind.into(),
            created_at: format!("2030-01-01T00:10:00.{ms:03}Z"),
            payload,
        }) else {
            panic!("failed to append {kind}")
        };
        row
    };
    for n in 1..=12 {
        append(
            "user.message",
            json!({"message":{"role":"user","content":n.to_string()}}),
        );
    }
    append(
        "user.message",
        json!({"origin":"operator_verification",
        "message":{"role":"user","content":"not a new turn"}}),
    );
    let (run, step, call) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let time = "2030-01-01T00:10:00Z";
    let notice = append(
        crate::context::CLOCK_NOTICE_EVENT,
        json!({
            "requires_binding":true,"run_id":run,"step_id":step,"injected_at":time,
            "message":crate::context::clock_notice_message(time).unwrap()
        }),
    );
    let snapshot = append(
        "request.snapshot",
        json!({
            "purpose":"main","run_id":run,"step_id":step,"step_clock":{"utc":time},
            "context_event_ids":[notice.event_id]
        }),
    );
    // The response and result must find evidence outside their own page.
    let gap = || json!({"text":"x".repeat(64 * 1024)});
    append("audit.note", gap());
    let response = append(
        "model.response",
        json!({
            "purpose":"main","run_id":run,"step_id":step,"snapshot_event_id":snapshot.event_id,
            "message":{"role":"assistant","content":"bound"}
        }),
    );
    let hash = "b".repeat(64);
    append(
        "tool.intent",
        json!({
            "call_id":call,"run_id":run,"step_id":step,"plan_hash":hash,
            "plan":{"name":"file.read","call_id":call,"plan_hash":hash}
        }),
    );
    append(
        "tool.started",
        json!({"call_id":call,"run_id":run,"step_id":step,"plan_hash":hash}),
    );
    append("audit.note", gap());
    let result = append(
        "tool.result",
        json!({"call_id":call,"status":"completed","effect":"none",
        "message":{"role":"tool","content":"done"}}),
    );
    let last = append(
        "user.message",
        json!({"message":{"role":"user","content":"continue"}}),
    );
    drop(store);

    let before = |row: &JournalEvent| row.seq.parse::<u64>().unwrap() - 1;
    let mut baseline = None;
    for bytes in [0, 32 * 1024, 64 << 20] {
        let mut store = Storage::open_with_settings(
            &data,
            root.path(),
            StorageSettings {
                journal_cache_max_bytes: bytes,
                ..Default::default()
            },
        )
        .unwrap();
        if bytes > 0 {
            drop(store.main_request_history(session, true).unwrap());
        }
        let runtime = RuntimeService::new(
            Arc::new(Mutex::new(store)),
            Arc::new(ToolHost::new(root.path(), ToolSettings::default()).unwrap()),
            None,
            None,
            RuntimeSettings::default(),
            broadcast::channel(16).0,
        );
        let tail = runtime
            .transcript_after(session, before(&result), 128, true)
            .await
            .unwrap();
        assert_eq!(tail["messages"][0]["duration_ms"], 2);
        assert_eq!(tail["messages"][0]["artifact_display"]["tool"], "file.read");
        assert_eq!(tail["messages"][1]["turn_index"], 13);
        assert_eq!(tail["recent_turns"][0]["turn_index"], 4);
        // A page entirely in the hot suffix needs only the cold turn markers.
        let hot = runtime
            .transcript_older(session, None, 1, true)
            .await
            .unwrap();
        assert_eq!(hot["messages"][0], tail["messages"][1]);
        assert_eq!(hot["recent_turns"], tail["recent_turns"]);
        assert_eq!(hot["turn_neighbors"][0]["turn_index"], 1);
        assert_eq!(hot["prev_seq"], last.seq);
        let reply = runtime
            .transcript_after(session, before(&response), 1, true)
            .await
            .unwrap();
        assert_eq!(reply["messages"][0]["request_duration_ms"], 2);
        assert_eq!(
            reply["late_messages"][0]["event_id"],
            json!(notice.event_id)
        );
        let clock = runtime
            .transcript_older(session, Some(before(&notice) + 2), 1, true)
            .await
            .unwrap();
        assert_eq!(clock["messages"], reply["late_messages"]);
        let older = runtime
            .transcript_older(session, Some(9), 3, false)
            .await
            .unwrap();
        assert_eq!(older["messages"][0]["turn_index"], 5);
        assert_eq!(older["turn_neighbors"][0]["turn_index"], 1);
        let pages = [tail, hot, reply, clock, older];
        if let Some(expected) = &baseline {
            assert_eq!(&pages, expected);
        } else {
            baseline = Some(pages);
        }
    }
}
