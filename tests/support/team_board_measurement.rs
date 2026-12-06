//! Opt-in TA-004 public RPC pagination against a synthetic board.
use super::{Fixture, session};
use progressive_agent::team::{MAX_BOARD_TEXT_BYTES, valid_board_text};
use progressive_agent::wire;
use serde_json::{Value, json};

const ITEMS: usize = 17;

fn payloads() -> Vec<(&'static str, String)> {
    vec![
        ("small_ascii", "x".repeat(1024)),
        ("max_ascii", "x".repeat(MAX_BOARD_TEXT_BYTES)),
        (
            "max_utf8",
            "界".repeat(MAX_BOARD_TEXT_BYTES / 3) + &"x".repeat(MAX_BOARD_TEXT_BYTES % 3),
        ),
        ("max_json_escape", "\u{001f}".repeat(MAX_BOARD_TEXT_BYTES)),
    ]
}

// Include the JSON-RPC envelope used at the caller boundary.
fn response_bytes(result: &Value) -> usize {
    serde_json::to_vec(&wire::success(json!(1), result.clone()))
        .unwrap()
        .len()
}

#[test]
fn board_measurement_payloads_respect_raw_byte_not_json_byte_limit() {
    for (name, text) in payloads() {
        assert!(valid_board_text(&text), "{name}");
        let encoded = serde_json::to_string(&text).unwrap();
        let expansion = if name == "max_json_escape" { 6 } else { 1 };
        assert_eq!(encoded.len(), text.len() * expansion + 2, "{name}");
        if name != "small_ascii" {
            assert_eq!(text.len(), MAX_BOARD_TEXT_BYTES);
            assert!(!valid_board_text(&(text + "x")));
        }
    }
    assert!(!valid_board_text("\0"));
}

#[tokio::test]
#[ignore = "opt-in synthetic TA-004 paged RPC measurement"]
async fn blackboard_unpaged_responses_offline_measurement() {
    use progressive_agent::core::Core;
    use uuid::Uuid;

    for (name, text) in payloads() {
        let fixture = Fixture::new();
        let mut store = fixture.open();
        let session = session(&mut store);
        let history_lock = store
            .acquire_board_lock(session, "history", None, Some(3_600_000))
            .unwrap();
        for index in 0..ITEMS {
            store
                .put_board_entry(
                    session,
                    "history",
                    index as u64,
                    Some(&text),
                    None,
                    history_lock.lock_token,
                    None,
                )
                .unwrap();
            let key = format!("entry-{:02}", ITEMS - index);
            let lock = store
                .acquire_board_lock(session, &key, None, Some(3_600_000))
                .unwrap();
            store
                .put_board_entry(session, &key, 0, Some(&text), None, lock.lock_token, None)
                .unwrap();
            store
                .release_board_lock(session, &key, lock.lock_token)
                .unwrap();
        }
        store
            .acquire_board_lock(session, "entry-04-open", None, Some(3_600_000))
            .unwrap();
        drop(store);
        let core = Core::new(fixture.open(), 4);
        core.initialized();
        let instance = Uuid::new_v4();
        let client = core
            .handle(instance, "client.open", json!({"key":"board-pages"}))
            .await
            .unwrap()["client_ref"]
            .clone();
        let call = async |method, params| {
            let envelope = core
                .handle(
                    instance,
                    "rpc.dispatch",
                    json!({"client_ref":client,"request":wire::request(1,method,params)}),
                )
                .await
                .unwrap();
            assert!(envelope["response"]["error"].is_null(), "{envelope}");
            let bytes = response_bytes(&envelope);
            assert!(
                bytes < wire::MAX_FRAME_BYTES,
                "{method} {name} returned {bytes} bytes"
            );
            envelope["response"]["result"].clone()
        };
        let team = call("team.get", json!({"session_id":session})).await;
        let mut board = call("team.board.list", json!({"session_id":session})).await;
        assert_eq!(team["board"], board);
        let mut entries = Vec::new();
        let mut locks = Vec::new();
        let mut board_pages = 0;
        let mut max_bytes = response_bytes(&team);
        loop {
            board_pages += 1;
            max_bytes = max_bytes.max(response_bytes(&board));
            for entry in board["entries"].as_array().unwrap() {
                assert_eq!(entry["text"].as_str(), Some(text.as_str()));
                entries.push(entry["key"].as_str().unwrap().to_owned());
            }
            locks.extend(
                board["locks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|l| l["key"].as_str().unwrap().to_owned()),
            );
            let Some(cursor) = board["next_key"].as_str() else {
                break;
            };
            board = call(
                "team.board.list",
                json!({"session_id":session,"after_key":cursor}),
            )
            .await;
            assert!(board_pages <= ITEMS + 2, "cursor did not advance");
        }
        let mut expected = (1..=ITEMS)
            .map(|i| format!("entry-{i:02}"))
            .collect::<Vec<_>>();
        expected.push("history".to_owned());
        assert_eq!(entries, expected);
        assert_eq!(locks, ["entry-04-open", "history"]);
        let mut seen = 0;
        let mut history_pages = 0;
        let mut after = None;
        loop {
            let mut args = json!({"session_id":session,"key":"history"});
            if let Some(cursor) = after {
                args["after_revision"] = json!(cursor);
            }
            let page = call("team.board.history", args).await;
            history_pages += 1;
            max_bytes = max_bytes.max(response_bytes(&page));
            if name == "small_ascii" {
                assert!(page.is_array());
            }
            let revisions = page
                .as_array()
                .or_else(|| page["revisions"].as_array())
                .unwrap();
            for revision in revisions {
                seen += 1;
                assert_eq!(revision["revision"], seen);
                assert_eq!(revision["text"].as_str(), Some(text.as_str()));
            }
            after = page["next_revision"].as_u64();
            if after.is_none() {
                break;
            }
            assert_eq!(after, Some(seen));
        }
        assert_eq!(seen, ITEMS as u64);
        if name != "small_ascii" {
            assert!(board_pages > 1 && history_pages > 1);
        }
        println!(
            "TA004 {name}: board_pages={board_pages}, history_pages={history_pages}, peak_response_bytes={max_bytes}"
        );
    }
}
