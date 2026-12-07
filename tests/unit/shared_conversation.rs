use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reading_freezes_its_head_and_checks_its_owner_cursor_and_expiry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("supervisor.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let mut head = 1u64;
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "workbench.worker.context");
            let action = &request["params"]["action"];
            let result = if action["type"] == "context_open" {
                head += 1;
                json!({"through_seq":head.to_string()})
            } else {
                let next = (action["cursor"]["offset"] == 0).then(|| json!({"seq":"1","offset":4}));
                json!({"page":{"entries":[],"historical_evidence":true,"instruction_authority":"none","next_cursor":next,
                    "frozen":action["through_seq"]}})
            };
            let response = json!({"id":1,"result":result});
            stream
                .get_mut()
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
        }
    });
    tokio::task::spawn_blocking(move || {
        let api = HistoryAccess::default();
        let workspace = Uuid::new_v4();
        api.workbench_route.set(workspace).unwrap();
        let consumer = Uuid::new_v4();
        let creator = Uuid::new_v4();
        let source = Source {
            source_workspace_id: Uuid::new_v4(),
            source_session_id: Uuid::new_v4(),
        };
        let bind = |lifetime: Lifetime| {
            let id = Uuid::new_v4();
            let call = Uuid::new_v4();
            let route = ManagedTextRoute {
                socket: path.clone(),
                host_pid: std::process::id(),
                owner: creator,
                operation_id: id,
                workspace_id: workspace,
            };
            let expiry = (lifetime == Lifetime::TenMinutes)
                .then(|| Utc::now() + chrono::Duration::minutes(10));
            api.bind_context(creator, call, consumer, source, route, (lifetime, expiry))
                .unwrap();
            (id, call)
        };
        let get = |session, reading_id, cursor| {
            api.context_page(session, &PageRequest { reading_id, cursor }, || Ok(()))
        };
        let (once, first) = bind(Lifetime::Once);
        let opened = api.open_context(consumer, once, first).unwrap();
        assert!(
            api.context_grant(consumer, source, Uuid::new_v4())
                .is_none()
        );
        assert!(get(Uuid::new_v4(), first, Cursor::default()).is_err());
        let page = get(consumer, first, Cursor::default()).unwrap();
        assert_eq!(page["frozen"], opened["through_seq"]);
        assert!(get(consumer, first, Cursor::default()).is_err());
        let cursor = serde_json::from_value(page["next_cursor"].clone()).unwrap();
        assert!(get(consumer, first, cursor).unwrap()["next_cursor"].is_null());
        assert!(api.state.lock().unwrap().context.is_empty());
        assert!(!api.has_dependencies(consumer));
        let (timed, second) = bind(Lifetime::TenMinutes);
        let old = api.open_context(consumer, timed, second).unwrap();
        let third = Uuid::new_v4();
        assert_eq!(api.context_grant(consumer, source, third), Some(timed));
        let fresh = api.open_context(consumer, timed, third).unwrap();
        assert_ne!(old["through_seq"], fresh["through_seq"]);
        assert_eq!(
            get(consumer, second, Cursor::default()).unwrap()["frozen"],
            old["through_seq"]
        );
        assert_eq!(
            get(consumer, third, Cursor::default()).unwrap()["frozen"],
            fresh["through_seq"]
        );
        api.state
            .lock()
            .unwrap()
            .context
            .get_mut(&timed)
            .unwrap()
            .expires = Some(Utc::now() - chrono::Duration::seconds(1));
        assert!(
            get(
                consumer,
                second,
                Cursor {
                    seq: "1".into(),
                    offset: 4
                }
            )
            .is_err()
        );
        assert!(
            api.context_grant(consumer, source, Uuid::new_v4())
                .is_none()
        );
        let (stopped, unread) = bind(Lifetime::Once);
        api.open_context(consumer, stopped, unread).unwrap();
        let page = get(consumer, unread, Cursor::default()).unwrap();
        let last = PageRequest {
            reading_id: unread,
            cursor: serde_json::from_value(page["next_cursor"].clone()).unwrap(),
        };
        assert!(
            api.context_page(consumer, &last, || Err(unavailable()))
                .is_err()
        );
        assert!(api.state.lock().unwrap().context.is_empty());
        let (revoked, reading) = bind(Lifetime::Once);
        api.open_context(consumer, revoked, reading).unwrap();
        api.revoke_context(creator, revoked);
        assert!(get(consumer, reading, Cursor::default()).is_err());
    })
    .await
    .unwrap();
    server.abort();
}
