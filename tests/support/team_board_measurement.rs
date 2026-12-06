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

#[tokio::test]
async fn legacy_short_boards_stay_complete_and_tied_history_rows_page_once() {
    use progressive_agent::core::Core;
    use rusqlite::{Connection, params};
    use uuid::Uuid;

    let fixture = Fixture::new();
    let mut store = fixture.open();
    let session = session(&mut store);
    let lock = store
        .acquire_board_lock(session, "seed", None, Some(3_600_000))
        .unwrap();
    store
        .release_board_lock(session, "seed", lock.lock_token)
        .unwrap();
    drop(store);

    let mut db = Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    let team: String = db
        .query_row(
            "SELECT id FROM teams WHERE root_session_id=?1",
            [session.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let tx = db.transaction().unwrap();
    let stamp = "2026-11-22T00:00:00.000000Z";
    for i in 1..=65 {
        tx.execute(
            "INSERT INTO board_entries(id,team_id,key,text,revision,created_at,updated_at)
                   VALUES(?1,?2,?3,'x',1,?4,?4)",
            params![
                Uuid::new_v4().to_string(),
                team,
                format!("key-{i:02}"),
                stamp
            ],
        )
        .unwrap();
    }
    let mut ids = Vec::new();
    for revision in (1..=64).chain([64, 65]) {
        let id = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO board_history(id,team_id,entry_key,revision,text,operation,created_at)
                   VALUES(?1,?2,'key-01',?3,'x','updated',?4)",
            params![id, team, revision, stamp],
        )
        .unwrap();
        ids.push(id);
    }
    tx.commit().unwrap();
    drop(db);
    let core = Core::new(fixture.open(), 4);
    core.initialized();
    let instance = Uuid::new_v4();
    let client = core
        .handle(instance, "client.open", json!({"key":"board-compat"}))
        .await
        .unwrap()["client_ref"]
        .clone();
    let call = async |method, params| {
        core.handle(
            instance,
            "rpc.dispatch",
            json!({"client_ref":client,"request":wire::request(1,method,params)}),
        )
        .await
        .unwrap()["response"]
            .clone()
    };
    let full = call("team.board.list", json!({"session_id":session})).await;
    assert_eq!(full["result"]["entries"].as_array().unwrap().len(), 65);
    let full_team = call("team.get", json!({"session_id":session})).await["result"].clone();
    assert_eq!(full_team["board"], full["result"]);
    // Use the caller's ID to leave exactly the same response space as a large
    // member/task list, without generating a megabyte of unrelated team rows.
    let call_with_room = async |view: Value, spare: usize| {
        let minimum = serde_json::to_vec(&wire::success(json!(""), view))
            .unwrap()
            .len();
        let id = "a".repeat(wire::MAX_FRAME_BYTES - minimum - spare);
        core.handle(
            instance,
            "rpc.dispatch",
            json!({"client_ref":client,"request":
            wire::request(id,"team.get",json!({"session_id":session}))}),
        )
        .await
        .unwrap()["response"]
            .clone()
    };
    assert_eq!(
        call_with_room(full_team.clone(), 8).await["result"]["board"],
        full["result"]
    );
    let mut metadata = full_team;
    metadata["board"] = json!({"entries":[],"locks":[]});
    assert_eq!(
        call_with_room(metadata, 64).await["result"]["board"],
        json!({"entries":[],"locks":[],"next_key":""})
    );
    let page = call(
        "team.board.list",
        json!({"session_id":session,"after_key":""}),
    )
    .await;
    assert_eq!(page["result"]["next_key"], "key-64");
    assert_eq!(
        call(
            "team.get",
            json!({"session_id":session,"board_window":true})
        )
        .await["result"]["board"],
        page["result"]
    );
    let history = |revision: Option<u64>, id: Option<&str>| {
        let mut params = json!({"session_id":session,"key":"key-01"});
        if let Some(revision) = revision {
            params["after_revision"] = json!(revision);
        }
        if let Some(id) = id {
            params["after_id"] = json!(id);
        }
        call("team.board.history", params)
    };
    let full = history(None, None).await;
    assert_eq!(
        full["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ids
    );
    let first = history(Some(0), None).await;
    assert_eq!(first["result"]["next_revision"], 64);
    assert_eq!(first["result"]["next_id"], ids[63]);
    let second = history(Some(64), Some(&ids[63])).await;
    let revisions = second["result"]["revisions"].as_array().unwrap();
    assert_eq!(
        revisions
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ids[64..]
    );
    assert!(second["result"]["next_revision"].is_null());
    assert_eq!(
        history(Some(64), None).await["result"]["revisions"][0]["revision"],
        65
    );
    assert_eq!(
        history(Some(64), Some(&ids[0])).await["error"]["code"],
        wire::RpcError::invalid_params("cursor").code
    );
}
