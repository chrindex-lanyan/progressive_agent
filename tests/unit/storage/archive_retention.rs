//! Archive retention: pure window math and the bounded logical-expiry sweep.
use super::*;
use crate::bundle::{ExportOptions, RedactionMode};
use tokio_util::sync::CancellationToken;

fn open_store(temp: &tempfile::TempDir) -> Storage {
    Storage::open(&temp.path().join("data"), temp.path()).unwrap()
}

fn create(store: &mut Storage, title: &str) -> Uuid {
    store.create_session(Uuid::new_v4(), title).unwrap().id
}

fn archive(store: &mut Storage, session: Uuid) {
    store
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
}

fn archived_at(store: &Storage, session: Uuid) -> String {
    store.session_archived_at(session).unwrap().unwrap()
}

/// Rewind the frozen archive timestamp. The retention clock reads
/// `business_audits.created_at`; `validate_metadata_history` compares only the
/// action metadata, so the fold still validates after this fixture edit.
fn rewind_archive(store: &Storage, session: Uuid, to: &str) {
    let changed = store
        .db
        .execute(
            "UPDATE business_audits SET result_json=json_set(result_json,'$.created_at',?1)
             WHERE session_id=?2 AND kind='session_action'
               AND json_extract(result_json,'$.action.type')='archive'",
            params![to, session.to_string()],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

fn time(value: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(value)
        .unwrap()
        .with_timezone(&chrono::Utc)
}

fn lifecycle(store: &Storage, session: Uuid) -> SessionLifecycle {
    store.session_metadata(session).unwrap().lifecycle
}

fn page(store: &mut Storage, lifecycle: &str) -> Value {
    store
        .session_list_page(ListSessionPage {
            limit: Some(100),
            lifecycle: Some(lifecycle.into()),
            query: None,
            cursor: None,
        })
        .unwrap()
}

#[test]
fn retention_status_covers_zero_boundary_leap_year_and_clock_skew() {
    // 90 days from a leap day crosses February 29.
    let status = retention_status(
        "2024-02-15T00:00:00.000000Z",
        90,
        time("2024-03-01T00:00:00Z"),
    )
    .unwrap();
    assert_eq!(status.expires_at, "2024-05-15T00:00:00.000000Z");
    assert_eq!(status.window_days, 90);
    assert_eq!(status.state, RetentionState::WithinWindow);
    assert_eq!(status.remaining_days, 75);
    // Dec 1 + 90 days lands on the leap day itself.
    let leap = retention_status(
        "2023-12-01T00:00:00.000000Z",
        90,
        time("2023-12-02T00:00:00Z"),
    )
    .unwrap();
    assert_eq!(leap.expires_at, "2024-02-29T00:00:00.000000Z");
    // The last second and sub-second durations are still inside the window
    // (at least 1 remaining day); the expiry instant itself is expired.
    let last = retention_status(
        "2024-01-01T00:00:00.000000Z",
        90,
        time("2024-03-30T23:59:59Z"),
    )
    .unwrap();
    assert_eq!(last.remaining_days, 1);
    assert_eq!(last.state, RetentionState::ExpiringSoon);
    for sub_second in ["2024-03-30T23:59:59.500000Z", "2024-03-30T23:59:59.999999Z"] {
        let near_expiry =
            retention_status("2024-01-01T00:00:00.000000Z", 90, time(sub_second)).unwrap();
        assert_eq!(
            near_expiry.remaining_days, 1,
            "sub-second window before expiry must report at least 1 day: {sub_second}"
        );
        assert_eq!(near_expiry.state, RetentionState::ExpiringSoon);
    }
    let expired = retention_status(
        "2024-01-01T00:00:00.000000Z",
        90,
        time("2024-03-31T00:00:00Z"),
    )
    .unwrap();
    assert_eq!(expired.remaining_days, 0);
    assert_eq!(expired.state, RetentionState::Expired);
    // A zero-day window expires at the archive instant — and remains Expired
    // even if the wall clock is skewed behind `archived_at`.
    for now in ["2024-01-01T00:00:00Z", "2023-12-01T00:00:00Z"] {
        let zero = retention_status("2024-01-01T00:00:00.000000Z", 0, time(now)).unwrap();
        assert_eq!(zero.expires_at, "2024-01-01T00:00:00.000000Z");
        assert_eq!(zero.remaining_days, 0);
        assert_eq!(zero.state, RetentionState::Expired);
    }
    // A clock behind the archive instant never grants more than the window.
    let skewed = retention_status(
        "2024-01-01T00:00:00.000000Z",
        90,
        time("2023-12-01T00:00:00Z"),
    )
    .unwrap();
    assert_eq!(skewed.remaining_days, 90);
    assert_eq!(skewed.state, RetentionState::WithinWindow);
    // An unparsable timestamp fails closed.
    assert!(retention_status("not a timestamp", 90, time("2024-01-01T00:00:00Z")).is_err());
}

#[test]
fn session_list_page_is_read_only_and_sweep_converts_due_archive() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let stale = create(&mut store, "stale archive");
    let fresh = create(&mut store, "fresh archive");
    archive(&mut store, stale);
    archive(&mut store, fresh);
    rewind_archive(&store, stale, "2024-01-01T00:00:00.000000Z");
    let audits_before: i64 = store
        .db
        .query_row("SELECT COUNT(*) FROM business_audits", [], |row| row.get(0))
        .unwrap();
    // `session_list_page` is strictly read-only: it surfaces `expired` status
    // without mutating SQLite or journals.
    let archived = page(&mut store, "archived");
    let listed: Vec<&str> = archived["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert!(listed.contains(&stale.to_string().as_str()));
    assert!(listed.contains(&fresh.to_string().as_str()));
    assert_eq!(
        archived["metadata"][stale.to_string()]["retention"]["state"],
        "expired"
    );
    assert_eq!(lifecycle(&store, stale), SessionLifecycle::Archived);
    let audits_after: i64 = store
        .db
        .query_row("SELECT COUNT(*) FROM business_audits", [], |row| row.get(0))
        .unwrap();
    assert_eq!(audits_before, audits_after);

    // The explicit candidate finder + sweep converts only the due archive.
    assert_eq!(
        store.expired_archived_sessions(Utc::now(), 32).unwrap(),
        vec![stale]
    );
    let report = store.run_archive_sweep_for_test(Utc::now());
    assert_eq!(report.converted, 1);
    assert_eq!(lifecycle(&store, stale), SessionLifecycle::Deleted);
    assert_eq!(lifecycle(&store, fresh), SessionLifecycle::Archived);
    // Expiry is logical: the delete audit is a journal fact and data survives.
    let journal = store.verified_journal(stale).unwrap();
    assert!(
        journal.iter().any(|event| event.kind == "session.deleted"),
        "expiry must record a delete action in the journal"
    );
    assert!(!journal.is_empty());
    // It moved to the recycle bin, which is listed separately.
    let deleted = page(&mut store, "deleted");
    assert_eq!(deleted["sessions"][0]["id"], json!(stale));
    assert!(deleted["metadata"][stale.to_string()]["retention"].is_null());
    // Restore still works and clears the archive time.
    store
        .apply_session_action(stale, Uuid::new_v4(), SessionAction::Restore)
        .unwrap();
    assert_eq!(lifecycle(&store, stale), SessionLifecycle::Active);
    assert_eq!(store.session_archived_at(stale).unwrap(), None);
}

#[test]
fn archived_workspace_session_list_page_performs_zero_writes() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let stale = create(&mut store, "stale in archived workspace");
    archive(&mut store, stale);
    rewind_archive(&store, stale, "2024-01-01T00:00:00.000000Z");
    // Mark the workspace archived so any write attempt would violate read-only semantics.
    store
        .db
        .execute(
            "UPDATE workspaces SET lifecycle='archived' WHERE id=?1",
            params![store.workspace_id.to_string()],
        )
        .unwrap();
    let total_changes_before = store.db.total_changes();
    let journal_len_before = store.verified_journal(stale).unwrap().len();

    let archived = page(&mut store, "archived");
    assert_eq!(archived["sessions"][0]["id"], json!(stale));
    assert_eq!(
        archived["metadata"][stale.to_string()]["retention"]["state"],
        "expired"
    );
    assert_eq!(lifecycle(&store, stale), SessionLifecycle::Archived);
    assert_eq!(
        store.db.total_changes(),
        total_changes_before,
        "session.list.page must never write to SQLite in an archived workspace"
    );
    assert_eq!(
        store.verified_journal(stale).unwrap().len(),
        journal_len_before
    );
}

#[test]
fn expired_archive_behind_260_non_expired_archives_is_not_starved() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    // Create 260 older-created sessions archived recently (unexpired).
    for i in 0..260 {
        let session = create(&mut store, &format!("recent-{i}"));
        archive(&mut store, session);
        store
            .db
            .execute(
                "UPDATE sessions SET created_at=?1 WHERE id=?2",
                params![
                    format!("2020-01-01T00:{:02}:{:02}.000000Z", i / 60, i % 60),
                    session.to_string()
                ],
            )
            .unwrap();
    }
    // Session #261 was created later, but archived >90 days ago.
    let expired = create(&mut store, "expired-261");
    archive(&mut store, expired);
    rewind_archive(&store, expired, "2024-01-01T00:00:00.000000Z");

    let due = store.expired_archived_sessions(Utc::now(), 32).unwrap();
    assert_eq!(
        due,
        vec![expired],
        "expired session #261 must be found without head-of-line starvation"
    );

    // Also test rotating composite cursor past both retained and deleted sessions.
    let expired_second = create(&mut store, "expired-262");
    archive(&mut store, expired_second);
    rewind_archive(&store, expired_second, "2024-01-02T00:00:00.000000Z");
    let expired_third = create(&mut store, "expired-263");
    archive(&mut store, expired_third);
    rewind_archive(&store, expired_third, "2024-01-03T00:00:00.000000Z");

    let first_batch = store
        .expired_archived_sessions_after(Utc::now(), None, 1)
        .unwrap();
    assert_eq!(first_batch.len(), 1);
    assert_eq!(first_batch[0].1, expired);

    // Advance past `expired` (still archived / e.g. failed delete) -> `expired_second`.
    let second_batch = store
        .expired_archived_sessions_after(Utc::now(), Some(&first_batch[0]), 1)
        .unwrap();
    assert_eq!(second_batch.len(), 1);
    assert_eq!(second_batch[0].1, expired_second);

    // Delete `expired_second` so the cursor's session is no longer in the
    // archived ring. The composite `(sort_ts, id)` cursor must advance to
    // `expired_third` instead of wrapping back to `expired`.
    store
        .apply_session_action(expired_second, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    let third_batch = store
        .expired_archived_sessions_after(Utc::now(), Some(&second_batch[0]), 1)
        .unwrap();
    assert_eq!(third_batch.len(), 1);
    assert_eq!(third_batch[0].1, expired_third);

    // Past the end of the ring, the cursor wraps back around to retry `expired`.
    let wrapped_batch = store
        .expired_archived_sessions_after(Utc::now(), Some(&third_batch[0]), 1)
        .unwrap();
    assert_eq!(wrapped_batch.len(), 1);
    assert_eq!(wrapped_batch[0].1, expired);
}

#[test]
fn expired_archive_with_a_failing_conversion_keeps_the_page_and_surfaces_expired() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = create(&mut store, "busy archive");
    archive(&mut store, session);
    rewind_archive(&store, session, "2024-01-01T00:00:00.000000Z");
    // An unfinished run makes the delete fail before any durable write, so the
    // sweep must contain the error instead of failing or poisoning the Store.
    store
        .db
        .execute(
            "INSERT INTO runs(id,session_id,status,created_at) VALUES (?1,?2,'active',?3)",
            params![
                Uuid::new_v4().to_string(),
                session.to_string(),
                now_timestamp()
            ],
        )
        .unwrap();
    let report = store.run_archive_sweep_for_test(Utc::now());
    assert_eq!(report.expired, 1);
    assert_eq!(report.converted, 0);
    assert_eq!(report.failed, 1);
    let archived = page(&mut store, "archived");
    assert!(!store.is_poisoned());
    assert_eq!(archived["sessions"][0]["id"], json!(session));
    assert_eq!(lifecycle(&store, session), SessionLifecycle::Archived);
    let retention = &archived["metadata"][session.to_string()]["retention"];
    assert_eq!(retention["state"], "expired");
    assert_eq!(retention["remaining_days"], 0);
    assert_eq!(retention["window_days"], 90);
    assert!(
        retention["expires_at"]
            .as_str()
            .unwrap()
            .starts_with("2024-03-31"),
        "unexpected expiry: {retention}"
    );
}

#[test]
fn unexpired_archives_and_active_sessions_are_never_converted() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let active = create(&mut store, "ancient active");
    let archived = create(&mut store, "archived yesterday");
    archive(&mut store, archived);
    // An active session is never even a candidate, whatever its age.
    store
        .db
        .execute(
            "UPDATE sessions SET created_at=?1 WHERE id=?2",
            params!["2019-01-01T00:00:00.000000Z", active.to_string()],
        )
        .unwrap();
    let at = archived_at(&store, archived);
    let expires = time(&at) + chrono::Duration::days(90);
    let report = store.run_archive_sweep_for_test(expires - chrono::Duration::seconds(1));
    assert!(report.ran);
    assert_eq!(report.scanned, 1, "only the archived session is scanned");
    assert_eq!(
        report.converted, 0,
        "one second early must not convert: {report:?}"
    );
    assert_eq!(lifecycle(&store, active), SessionLifecycle::Active);
    assert_eq!(lifecycle(&store, archived), SessionLifecycle::Archived);
    // The window boundary itself expires.
    let report = store.run_archive_sweep_for_test(expires);
    assert_eq!(report.converted, 1, "{report:?}");
    assert_eq!(lifecycle(&store, archived), SessionLifecycle::Deleted);
    assert_eq!(lifecycle(&store, active), SessionLifecycle::Active);
}

#[test]
fn sweep_is_throttled_and_retries_after_the_interval() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    create(&mut store, "throttled");
    assert_eq!(store.archive_sweep, None);
    assert!(store.take_archive_sweep_slot());
    let first = store.archive_sweep.expect("the first tick claims a slot");
    assert!(!store.take_archive_sweep_slot());
    assert_eq!(
        store.archive_sweep,
        Some(first),
        "a second immediate tick must not claim another slot"
    );
    store.reset_archive_sweep_throttle();
    assert!(store.take_archive_sweep_slot());
    assert_ne!(
        store.archive_sweep,
        Some(first),
        "the wheel retries after the interval"
    );
}

#[test]
fn fresh_archive_reports_within_window_on_the_page() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = open_store(&temp);
    let session = create(&mut store, "fresh archive");
    archive(&mut store, session);
    let archived = page(&mut store, "archived");
    let entry = &archived["metadata"][session.to_string()];
    assert_eq!(entry["lifecycle"], "archived");
    assert_eq!(entry["archived_at"], json!(archived_at(&store, session)));
    let retention = &entry["retention"];
    assert_eq!(retention["window_days"], 90);
    assert_eq!(retention["state"], "within_window");
    assert_eq!(retention["remaining_days"], 90);
    assert!(retention["expires_at"].as_str().unwrap().ends_with("Z"));
    // Active and deleted rows are never evaluated.
    let active = page(&mut store, "active");
    assert!(active["metadata"][Uuid::new_v4().to_string()].is_null());
    for row in active["metadata"].as_object().unwrap().values() {
        assert!(row["retention"].is_null(), "{row}");
        assert!(row["archived_at"].is_null(), "{row}");
    }
}

#[test]
fn sweep_result_is_consistent_after_reopen_and_data_stays_exportable() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let session = {
        let mut store = Storage::open(&data, &workspace).unwrap();
        let session = create(&mut store, "exportable archive");
        assert!(matches!(
            store.append(EventDraft {
                event_id: Uuid::new_v4(),
                session_id: session,
                kind: "audit.note".into(),
                created_at: now_timestamp(),
                payload: json!({"action":"retention_fixture","note":"durable fact"}),
            }),
            AppendOutcome::Committed(_)
        ));
        archive(&mut store, session);
        // The injected clock makes the archive due without editing the audit
        // chain, so the reopened Store still reconciles cleanly.
        let report = store.run_archive_sweep_for_test(time("2124-01-01T00:00:00Z"));
        assert_eq!(report.converted, 1);
        // The deleted archive still exports a full record.
        let built = crate::bundle::build_export(
            &store,
            session,
            ExportOptions {
                redaction: RedactionMode::Full,
            },
            &CancellationToken::new(),
        )
        .unwrap();
        assert!(!built.bytes.is_empty());
        session
    };
    let mut store = Storage::open(&data, &workspace).unwrap();
    assert_eq!(lifecycle(&store, session), SessionLifecycle::Deleted);
    assert_eq!(store.session_archived_at(session).unwrap(), None);
    assert_eq!(
        store
            .verified_journal(session)
            .unwrap()
            .last()
            .unwrap()
            .kind,
        "session.deleted"
    );
    let deleted = page(&mut store, "deleted");
    assert_eq!(deleted["sessions"][0]["id"], json!(session));
    store
        .apply_session_action(session, Uuid::new_v4(), SessionAction::Restore)
        .unwrap();
    assert_eq!(lifecycle(&store, session), SessionLifecycle::Active);
}

/// The retention clock cannot be moved by editing SQLite alone: the frozen
/// action draft binds the archive timestamp, so startup refuses the edit.
#[test]
fn rewinding_the_archive_time_is_rejected_at_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    {
        let mut store = Storage::open(&data, &workspace).unwrap();
        let session = create(&mut store, "rewound archive");
        archive(&mut store, session);
        rewind_archive(&store, session, "2024-01-01T00:00:00.000000Z");
    }
    let error = match Storage::open(&data, &workspace) {
        Ok(_) => panic!("an edited archive time must not reopen"),
        Err(error) => error,
    };
    assert!(
        format!("{error:#}").contains("draft mismatch"),
        "an edited archive time must fail closed: {error:#}"
    );
}
