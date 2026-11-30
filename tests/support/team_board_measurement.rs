//! Opt-in TA-004 storage/serialization measurement, not a transport benchmark.
use super::{Fixture, session};
use progressive_agent::team::{MAX_BOARD_TEXT_BYTES, valid_board_text};
use progressive_agent::wire;
use serde::Serialize;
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

// Matches the inner JSON-RPC success envelope with a short numeric request id.
// Excludes newline, workspace/plugin wrappers, HTTP and network overhead.
fn response_bytes(result: &impl Serialize) -> usize {
    let value = wire::success(json!(1), serde_json::to_value(result).unwrap());
    let line = value.to_string();
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), value);
    line.len()
}

#[derive(Serialize)]
struct Sample {
    items: usize,
    history_response_bytes: usize,
    board_response_bytes: usize,
    team_response_bytes: usize,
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

#[test]
#[ignore = "opt-in synthetic TA-004 response-size baseline"]
fn blackboard_unpaged_responses_offline_measurement() {
    let mut cases = Vec::new();
    for (name, text) in payloads() {
        let fixture = Fixture::new();
        let mut storage = fixture.open();
        let history_session = session(&mut storage);
        let board_session = session(&mut storage);
        let history_lock = storage
            .acquire_board_lock(history_session, "history", None, Some(3_600_000))
            .unwrap();
        let mut samples = Vec::new();
        for count in 1..=ITEMS {
            let entry = storage
                .put_board_entry(
                    history_session,
                    "history",
                    (count - 1) as u64,
                    Some(&text),
                    None,
                    history_lock.lock_token,
                    None,
                )
                .unwrap();
            assert_eq!(entry.revision, count as u64);
            let history = storage.board_history(history_session, "history").unwrap();
            assert_eq!(history.len(), count);
            for (index, revision) in history.iter().enumerate() {
                assert_eq!(revision.revision, (index + 1) as u64);
                assert_eq!(revision.text.as_deref(), Some(text.as_str()));
                assert_eq!(revision.key, "history");
                assert_eq!(
                    revision.operation,
                    if index == 0 { "created" } else { "updated" }
                );
            }
            // Insert in reverse key order, checking the actual storage sort.
            let key = format!("entry-{:02}", ITEMS - count);
            let lock = storage
                .acquire_board_lock(board_session, &key, None, Some(60_000))
                .unwrap();
            storage
                .put_board_entry(
                    board_session,
                    &key,
                    0,
                    Some(&text),
                    None,
                    lock.lock_token,
                    None,
                )
                .unwrap();
            storage
                .release_board_lock(board_session, &key, lock.lock_token)
                .unwrap();
            let board = storage.board(board_session).unwrap();
            assert_eq!(board.entries.len(), count);
            assert!(board.locks.is_empty());
            for (index, entry) in board.entries.iter().enumerate() {
                assert_eq!(entry.key, format!("entry-{:02}", ITEMS - count + index));
                assert_eq!(entry.revision, 1);
                assert_eq!(entry.text.as_deref(), Some(text.as_str()));
            }
            let team = storage.team_view(board_session).unwrap();
            assert_eq!(team.board, board);
            assert_eq!(team.members.len(), 1); // Lazy, stable leader only.
            assert!(team.tasks.is_empty());
            samples.push(Sample {
                items: count,
                history_response_bytes: response_bytes(&history),
                board_response_bytes: response_bytes(&board),
                // Storage defaults; Core overwrites capability booleans.
                team_response_bytes: response_bytes(&team),
            });
        }
        storage
            .release_board_lock(history_session, "history", history_lock.lock_token)
            .unwrap();
        let history = storage.board_history(history_session, "history").unwrap();
        let latest = storage.board(history_session).unwrap();
        assert_eq!(latest.entries.len(), 1);
        assert_eq!(latest.entries[0].revision, ITEMS as u64);
        assert_eq!(latest.entries[0].text.as_deref(), Some(text.as_str()));
        assert!(response_bytes(&latest) < wire::MAX_FRAME_BYTES);
        let board = storage.board(board_session).unwrap();
        drop(storage);
        let reopened = fixture.open();
        assert_eq!(
            reopened.board_history(history_session, "history").unwrap(),
            history
        );
        assert_eq!(reopened.board(history_session).unwrap(), latest);
        assert_eq!(reopened.board(board_session).unwrap(), board);
        assert_eq!(reopened.team_view(board_session).unwrap().board, board);
        // Every single-row response fits; accumulated max-size data does not.
        let first = &samples[0];
        let last = samples.last().unwrap();
        assert!(first.history_response_bytes < wire::MAX_FRAME_BYTES);
        assert!(first.board_response_bytes < wire::MAX_FRAME_BYTES);
        assert!(first.team_response_bytes < wire::MAX_FRAME_BYTES);
        let exceeds = name != "small_ascii";
        assert_eq!(last.history_response_bytes > wire::MAX_FRAME_BYTES, exceeds);
        assert_eq!(last.board_response_bytes > wire::MAX_FRAME_BYTES, exceeds);
        assert_eq!(last.team_response_bytes > wire::MAX_FRAME_BYTES, exceeds);
        cases.push(json!({
            "case": name,
            "payload_utf8_bytes": text.len(),
            "payload_json_string_bytes": serde_json::to_string(&text).unwrap().len(),
            "first_over_frame": {
                "history_revisions": samples.iter().find(|s| s.history_response_bytes > wire::MAX_FRAME_BYTES).map(|s| s.items),
                "board_entries": samples.iter().find(|s| s.board_response_bytes > wire::MAX_FRAME_BYTES).map(|s| s.items),
                "team_board_entries": samples.iter().find(|s| s.team_response_bytes > wire::MAX_FRAME_BYTES).map(|s| s.items),
            },
            "history_latest_entries": latest.entries.len(),
            "history_latest_response_bytes": response_bytes(&latest),
            "reopen_equal": true,
            "samples": samples,
        }));
    }
    println!(
        "TA004_MEASUREMENT {}",
        json!({
            "schema": 1,
            "max_frame_bytes": wire::MAX_FRAME_BYTES,
            "max_board_text_bytes": MAX_BOARD_TEXT_BYTES,
            "items_per_layout": ITEMS,
            "envelope": "inner JSON-RPC success; numeric id=1; no newline or transport wrapper",
            "team_capabilities": "Storage defaults; not Core runtime readiness",
            "transport_executed": false,
            "cases": cases,
        })
    );
}
