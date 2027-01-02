use super::*;
use crate::storage::{StorageSettings, journal_scan_count_for_test};
use tool_description::Version;

#[test]
fn approval_context_preserves_cold_evidence_and_owning_snapshot_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let mut store = Storage::open(&data, root.path()).unwrap();
    let session = store.create_session(Uuid::new_v4(), "approval").unwrap().id;
    let (run, step) = (Uuid::new_v4(), Uuid::new_v4());
    let mut append = |kind: &str, payload| {
        let event_id = Uuid::new_v4();
        assert!(matches!(
            store.append(EventDraft {
                event_id,
                session_id: session,
                kind: kind.into(),
                created_at: now(),
                payload,
            }),
            AppendOutcome::Committed(_)
        ));
        event_id
    };
    let owner = append("request.snapshot", json!({"purpose":"main"}));
    append(
        "model.response",
        json!({"purpose":"main","run_id":run,"step_id":step,"snapshot_event_id":owner}),
    );
    let latest = append(
        "request.snapshot",
        json!({"purpose":"main","tool_description_version":2}),
    );
    let other = Uuid::new_v4();
    append(
        "model.response",
        json!({"purpose":"main","run_id":run,"step_id":other,"snapshot_event_id":latest}),
    );
    append(
        "audit.note",
        json!({"action":"approval_evaluation","decision":"deny","format_failure":true}),
    );
    append("audit.note", json!({"text":"x".repeat(65_536)}));
    append("tool.result", json!({"format_error":true}));
    let full = store.observed_journal(session).unwrap();
    let expected = approval_projection(&full);
    let initial = Version::from_creation(&full[0]).unwrap();
    assert_eq!(expected["format_failures"], 2);
    assert_eq!(expected["last_decision"], "deny");
    drop(store);

    // The first pass uses the mapped prefix and the second reads the log by offset.
    for capacity in [256 << 20, 1] {
        let mut store = Storage::open_with_settings(
            &data,
            root.path(),
            StorageSettings {
                journal_cache_max_bytes: 16 << 10,
                journal_map_max_bytes: capacity,
            },
        )
        .unwrap();
        store.main_request_history(session, true).unwrap();
        let before = journal_scan_count_for_test();
        for (id, version) in [
            (step, Version::RequiredV1),
            (other, Version::OptionalV2),
            (Uuid::new_v4(), initial),
        ] {
            let (state, label) = human_approval_context(&mut store, session, run, id).unwrap();
            assert_eq!(state, expected);
            assert_eq!(label, version);
        }
        assert!(
            store
                .latest_main_matches(session, |e| e.event_id == latest)
                .unwrap()
        );
        assert_eq!(journal_scan_count_for_test(), before);
    }
}
