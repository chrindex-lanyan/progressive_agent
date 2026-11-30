use super::*;

#[test]
fn history_index_warm_asset_verification_preserves_shared_budget_and_deduplication() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    fs::create_dir(&project).unwrap();
    let mut store = Storage::open(&root.path().join("data"), &project).unwrap();
    let session = store.create_session(Uuid::new_v4(), "budget").unwrap().id;
    let bytes = br#"{"role":"user","content":"needle"}"#;
    let asset = store.put_asset(bytes).unwrap();
    let event = match store.append(EventDraft {
        event_id: Uuid::new_v4(),
        session_id: session,
        kind: "user.message".into(),
        created_at: now_timestamp(),
        payload: json!({"message_asset":asset}),
    }) {
        AppendOutcome::Committed(event) => event,
        result => panic!("{result:?}"),
    };
    // Exercise the real reader with earlier reads already consuming the shared
    // 32 MiB allowance; no large or timing-sensitive fixture is needed.
    for warm in [false, true] {
        store.history_index.clear();
        if warm {
            let reader = Reader::new(&store, &|| Ok(()));
            reader.history(session).unwrap();
            reader.indexed_text(&event).unwrap();
        }
        let exhausted = Reader::new(&store, &|| Ok(()));
        exhausted.history(session).unwrap();
        exhausted.bytes.set(READ_BYTES - bytes.len() + 1);
        assert_eq!(
            exhausted.indexed_text(&event).err().unwrap().message,
            "session_history_asset_bytes"
        );
        let reader = Reader::new(&store, &|| Ok(()));
        reader.history(session).unwrap();
        reader.bytes.set(READ_BYTES - bytes.len());
        assert_eq!(&*reader.indexed_text(&event).unwrap().text, "needle");
        assert_eq!(reader.bytes.get(), READ_BYTES);
        assert_eq!(&*reader.indexed_text(&event).unwrap().text, "needle");
        assert_eq!(reader.bytes.get(), READ_BYTES);
    }
}
