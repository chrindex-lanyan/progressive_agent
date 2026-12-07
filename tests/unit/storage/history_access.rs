use super::*;
use crate::history_access::{HistoryAccess, HistoryQuery, ReadContext};

fn request(consumer: Uuid, run: Uuid, query: HistoryQuery) -> ReadContext {
    ReadContext {
        consumer,
        run,
        step: Uuid::new_v4(),
        call: Uuid::new_v4(),
        query,
    }
}
fn search(source: Uuid) -> HistoryQuery {
    HistoryQuery::Search(
        serde_json::from_value(
            json!({"session_id":source,"query":"secret","limit":5,"snippet_bytes":256}),
        )
        .unwrap(),
    )
}
fn allow(access: &HistoryAccess, store: &Storage, consumer: Uuid, source: Uuid) -> (Uuid, Uuid) {
    let client = Uuid::new_v4();
    let workspace = store.get_session(consumer).unwrap().workspace_id;
    access
        .load_dependencies(
            workspace,
            consumer,
            store.history_dependencies(consumer).unwrap(),
        )
        .unwrap();
    let g = access
        .grant(
            client,
            workspace,
            consumer,
            source,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    (client, g.grant_id)
}

#[test]
fn session_history_reads_commit_provenance_before_content_and_restart_requires_regrant() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let consumer = store.create_session(Uuid::new_v4(), "reader").unwrap().id;
    let source = store.create_session(Uuid::new_v4(), "source").unwrap().id;
    let original = committed(
        &mut store,
        draft(
            source,
            "user.message",
            json!({"message":{"role":"user","content":"secret 原文"}}),
        ),
    );
    let access = HistoryAccess::default();
    let run = Uuid::new_v4();
    assert!(
        store
            .read_session_history(request(consumer, run, search(source)), &access, &|| Ok(()))
            .is_err()
    );
    let (client, grant) = allow(&access, &store, consumer, source);
    let (result, audit) = store
        .read_session_history(request(consumer, run, search(source)), &access, &|| Ok(()))
        .unwrap();
    assert_eq!(result["matches"].as_array().unwrap().len(), 1);
    assert_eq!(audit.payload["source_session_ids"], json!([source]));
    assert_eq!(
        store.history_dependencies(consumer).unwrap(),
        [crate::history_access::SourcePermission::history(source)].into()
    );
    let hash = format!("{:x}", Sha256::digest("secret 原文".as_bytes()));
    let query = HistoryQuery::Event(
        serde_json::from_value(
            json!({"session_id":source,"event_id":original.event_id,"expected_text_sha256":hash}),
        )
        .unwrap(),
    );
    let (body, _) = store
        .read_session_history(request(consumer, run, query), &access, &|| Ok(()))
        .unwrap();
    assert_eq!(body["text"], "secret 原文");
    access.revoke(client, grant).unwrap();
    assert!(
        store
            .read_session_history(request(consumer, run, search(source)), &access, &|| Ok(()))
            .is_err()
    );
    drop(store);
    let store = Storage::open(&data, &workspace).unwrap();
    let recovered = HistoryAccess::default();
    let workspace = store.get_session(consumer).unwrap().workspace_id;
    recovered
        .load_dependencies(
            workspace,
            consumer,
            store.history_dependencies(consumer).unwrap(),
        )
        .unwrap();
    assert!(recovered.check_consumer(workspace, consumer).is_err());
    allow(&recovered, &store, consumer, source);
    recovered.check_consumer(workspace, consumer).unwrap();
}

#[test]
fn session_history_transitive_reads_require_each_source_and_survive_cycles() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let a = store.create_session(Uuid::new_v4(), "A").unwrap().id;
    let b = store.create_session(Uuid::new_v4(), "B").unwrap().id;
    let c = store.create_session(Uuid::new_v4(), "C").unwrap().id;
    committed(
        &mut store,
        draft(
            a,
            "user.message",
            json!({"message":{"role":"user","content":"secret in A"}}),
        ),
    );
    let access = HistoryAccess::default();
    allow(&access, &store, b, a);
    store
        .read_session_history(request(b, Uuid::new_v4(), search(a)), &access, &|| Ok(()))
        .unwrap();
    committed(
        &mut store,
        draft(
            b,
            "model.response",
            json!({"message":{"role":"assistant","content":"secret derived from A"}}),
        ),
    );
    let (b_client, b_grant) = allow(&access, &store, c, b);
    assert!(
        store
            .read_session_history(request(c, Uuid::new_v4(), search(b)), &access, &|| Ok(()))
            .is_err()
    );
    assert!(store.history_dependencies(c).unwrap().is_empty());
    access.revoke(b_client, b_grant).unwrap();
    access
        .check_loaded_consumer(c)
        .expect("failed read must not block future requests after revoke");
    assert!(!access.has_dependencies(c));
    allow(&access, &store, c, b);
    let (client, grant) = allow(&access, &store, c, a);
    let (body, audit) = store
        .read_session_history(request(c, Uuid::new_v4(), search(b)), &access, &|| Ok(()))
        .unwrap();
    assert_eq!(body["matches"].as_array().unwrap().len(), 1);
    let dependencies: std::collections::BTreeSet<Uuid> =
        serde_json::from_value(audit.payload["source_session_ids"].clone()).unwrap();
    assert_eq!(dependencies, [a, b].into());
    access.revoke(client, grant).unwrap();
    assert!(access.check_loaded_consumer(c).is_err());
    // B now reads C: the C -> B edge terminates without a self grant;
    // A remains an independently required source.
    allow(&access, &store, b, c);
    store
        .read_session_history(request(b, Uuid::new_v4(), search(c)), &access, &|| Ok(()))
        .unwrap();
}

#[test]
fn model_history_does_not_republish_another_sessions_read_as_a_copy() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let a = store.create_session(Uuid::new_v4(), "A").unwrap().id;
    let b = store.create_session(Uuid::new_v4(), "B").unwrap().id;
    let c = store.create_session(Uuid::new_v4(), "C").unwrap().id;
    let original = committed(
        &mut store,
        draft(
            a,
            "user.message",
            json!({"message":{"role":"user","content":"secret 原文"}}),
        ),
    );
    let access = HistoryAccess::default();
    allow(&access, &store, b, a);
    let mut imported = Vec::new();
    let mut record_result = |store: &mut Storage, call: Uuid, body: Value, as_asset: bool| {
        let message = json!({"role":"tool","tool_call_id":call,
            "content":json!({"status":"completed","effect":"read","result":body,"artifacts":[]}).to_string()});
        let mut payload = json!({"call_id":call,"status":"completed","effect":"read"});
        if as_asset {
            payload["message_asset"] = json!(
                store
                    .put_asset(&serde_json::to_vec(&message).unwrap())
                    .unwrap()
            );
        } else {
            payload["message"] = message;
        }
        imported.push(committed(store, draft(b, "tool.result", payload)).event_id);
    };
    for as_asset in [false, true] {
        let read = request(b, Uuid::new_v4(), search(a));
        let call = read.call;
        let (body, _) = store
            .read_session_history(read, &access, &|| Ok(()))
            .unwrap();
        assert_eq!(body["matches"][0]["event_id"], json!(original.event_id));
        record_result(&mut store, call, body, as_asset);
    }
    // The same text can be hydrated again by B's native recall under another call ID.
    // Only its persisted intent/result boundary is needed for this projection test.
    for name in crate::recall::NAMES {
        let call = Uuid::new_v4();
        committed(
            &mut store,
            draft(
                b,
                "tool.intent",
                json!({"call_id":call,
            "plan":{"call_id":call,"name":name}}),
            ),
        );
        record_result(&mut store, call, json!({"text":"secret 原文"}), false);
    }
    let pointer = format!("Reference to {a}/{}", original.event_id);
    let reference = committed(
        &mut store,
        draft(
            b,
            "user.message",
            json!({"message":{"role":"user","content":pointer}}),
        ),
    );
    let ordinary = committed(
        &mut store,
        draft(
            b,
            "tool.result",
            json!({"call_id":Uuid::new_v4(),
            "message":{"role":"tool","content":"ordinary B output"}}),
        ),
    );

    // Authenticated operator reads still work and prime the shared text index.
    let HistoryQuery::Search(args) = search(b) else {
        unreachable!()
    };
    let operator = store.session_search(args).unwrap();
    assert!(imported.iter().all(|id| {
        operator["matches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["event_id"] == json!(id))
    }));
    let from_b = |store: &mut Storage, access: &HistoryAccess, query| {
        store
            .read_session_history(request(c, Uuid::new_v4(), query), access, &|| Ok(()))
            .map(|(result, _)| result)
    };
    let read_event = |event_id, hash: &Value| {
        serde_json::from_value(
            json!({"session_id":b,"event_id":event_id,"expected_text_sha256":hash}),
        )
        .unwrap()
    };
    allow(&access, &store, c, b);
    // An authorized ancestor is still not an implicit copy owned by B.
    allow(&access, &store, c, a);
    assert_eq!(
        from_b(&mut store, &access, search(b)).unwrap()["matches"],
        json!([])
    );
    for id in &imported {
        let hit = operator["matches"]
            .as_array()
            .unwrap()
            .iter()
            .find(|hit| hit["event_id"] == json!(id))
            .unwrap();
        assert!(
            store
                .session_event_get(read_event(*id, &hit["text_sha256"]))
                .is_ok()
        );
        assert_eq!(
            from_b(
                &mut store,
                &access,
                HistoryQuery::Event(read_event(*id, &hit["text_sha256"]))
            )
            .unwrap_err()
            .message,
            "visible event not found"
        );
    }
    for (text, event) in [
        (pointer.as_str(), reference.event_id),
        ("ordinary B output", ordinary.event_id),
    ] {
        let query = HistoryQuery::Search(
            serde_json::from_value(json!({"session_id":b,"query":text})).unwrap(),
        );
        let result = from_b(&mut store, &access, query).unwrap();
        assert_eq!(result["matches"][0]["event_id"], json!(event));
        assert_eq!(result["matches"][0]["text"], text);
    }
    let direct_a = from_b(&mut store, &access, search(a)).unwrap();
    assert_eq!(direct_a["matches"][0]["event_id"], json!(original.event_id));

    // A separately submitted copy is real B text, even with identical bytes.
    let copy = committed(
        &mut store,
        draft(
            b,
            "user.message",
            json!({"message":{"role":"user","content":"secret 原文"}}),
        ),
    );
    drop(store);
    let mut store = Storage::open(&data, &workspace).unwrap();
    let access = HistoryAccess::default();
    allow(&access, &store, c, b);
    allow(&access, &store, c, a);
    let result = from_b(&mut store, &access, search(b)).unwrap();
    let hits = result["matches"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["event_id"], json!(copy.event_id));
    assert_eq!(
        from_b(
            &mut store,
            &access,
            HistoryQuery::Event(read_event(copy.event_id, &hits[0]["text_sha256"]))
        )
        .unwrap()["text"],
        "secret 原文"
    );
}

#[test]
fn session_history_cancel_quota_fingerprint_and_invalid_audit_fail_closed() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let consumer = store.create_session(Uuid::new_v4(), "reader").unwrap().id;
    let source = store.create_session(Uuid::new_v4(), "source").unwrap().id;
    let access = HistoryAccess::default();
    allow(&access, &store, consumer, source);
    let run = Uuid::new_v4();
    assert!(
        store
            .read_session_history(request(consumer, run, search(source)), &access, &|| Err(
                RpcError::new(CONFLICT, "cancelled")
            ))
            .is_err()
    );
    assert!(store.history_dependencies(consumer).unwrap().is_empty());
    for _ in 0..4 {
        store
            .read_session_history(request(consumer, run, search(source)), &access, &|| Ok(()))
            .unwrap();
    }
    assert!(
        store
            .read_session_history(request(consumer, run, search(source)), &access, &|| Ok(()))
            .is_err()
    );
    committed(
        &mut store,
        draft(
            consumer,
            "audit.note",
            json!({"action":"session_history_read","version":99}),
        ),
    );
    assert!(store.history_dependencies(consumer).is_err());
    assert!(
        store
            .read_session_history(
                request(consumer, Uuid::new_v4(), search(source)),
                &access,
                &|| Ok(())
            )
            .is_err()
    );
}

#[test]
fn session_lifetime_history_survives_logout_and_restart_but_never_revocation_or_retirement() {
    use crate::history_access::SourcePermission;
    let (_root, data, path) = setup();
    let mut store = Storage::open(&data, &path).unwrap();
    let consumer = store.create_session(Uuid::new_v4(), "receiver").unwrap().id;
    let source = store.create_session(Uuid::new_v4(), "origin").unwrap().id;
    let workspace = store.get_session(consumer).unwrap().workspace_id;
    committed(
        &mut store,
        draft(
            source,
            "user.message",
            json!({"message":{"role":"user","content":"secret persisted"}}),
        ),
    );
    let client = Uuid::new_v4();
    let access = HistoryAccess::default();
    let issue = |access: &HistoryAccess, store: &Storage| {
        access
            .grant_session_for(
                store,
                client,
                workspace,
                consumer,
                SourcePermission::history(source),
                access.prepare_generation().unwrap(),
            )
            .unwrap()
    };
    let grant = issue(&access, &store);
    access.clear_client(client);
    assert!(access.available(consumer));
    assert_eq!(issue(&access, &store).grant_id, grant.grant_id);
    drop(store);
    let mut store = Storage::open(&data, &path).unwrap();
    let recovered = HistoryAccess::default();
    recovered.load_session_grants(&store).unwrap();
    let new_client = Uuid::new_v4();
    assert_eq!(recovered.snapshot(new_client).unwrap()["grants"], json!([]));
    assert_eq!(
        recovered.snapshot_with_session_grants(new_client).unwrap()["grants"][0]["grant_id"],
        json!(grant.grant_id)
    );
    recovered
        .load_dependencies(
            workspace,
            consumer,
            store.history_dependencies(consumer).unwrap(),
        )
        .unwrap();
    for _ in 0..2 {
        let (body, _) = store
            .read_session_history(
                request(consumer, Uuid::new_v4(), search(source)),
                &recovered,
                &|| Ok(()),
            )
            .unwrap();
        assert_eq!(body["matches"].as_array().unwrap().len(), 1);
    }
    assert!(recovered.revoke(client, grant.grant_id).is_err());
    recovered
        .revoke_session_grant(&store, new_client, grant.grant_id)
        .unwrap();
    assert!(recovered.check_consumer(workspace, consumer).is_err());
    let fresh = HistoryAccess::default();
    fresh.load_session_grants(&store).unwrap();
    assert!(!fresh.available(consumer));
    issue(&fresh, &store);
    let mut fence = std::sync::Arc::new(fresh).fence(source).unwrap();
    store
        .apply_session_action(source, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    fence.commit().unwrap();
    store
        .apply_session_action(source, Uuid::new_v4(), SessionAction::Restore)
        .unwrap();
    drop(store);
    let store = Storage::open(&data, &path).unwrap();
    let restored = HistoryAccess::default();
    restored.load_session_grants(&store).unwrap();
    assert!(!restored.available(consumer));
}

#[cfg(target_os = "linux")]
#[test]
fn session_lifetime_history_workspace_archive_removes_all_grants_before_restore() {
    use crate::history_access::SourcePermission;
    let (_root, data, path) = setup();
    let mut store = Storage::open(&data, &path).unwrap();
    let consumer = store.create_session(Uuid::new_v4(), "receiver").unwrap().id;
    let source = store.create_session(Uuid::new_v4(), "origin").unwrap().id;
    let workspace = store.get_session(consumer).unwrap().workspace_id;
    let access = HistoryAccess::default();
    let generation = access.prepare_generation().unwrap();
    let creator = Uuid::new_v4();
    let foreign = SourcePermission::in_workspace(
        source,
        crate::history_access::ReadTarget::SessionHistory,
        Uuid::new_v4(),
        workspace,
    );
    assert!(
        access
            .grant_session_for(&store, creator, workspace, consumer, foreign, generation)
            .is_err()
    );
    access
        .grant_session_for(
            &store,
            creator,
            workspace,
            consumer,
            SourcePermission::history(source),
            generation,
        )
        .unwrap();
    for archived in [true, false] {
        let args = WorkspaceActionArgs {
            workspace_id: workspace,
            operation_id: Uuid::new_v4(),
            expected_revision: store.workspace_info().unwrap()["revision"]
                .as_u64()
                .unwrap(),
            confirm: true,
        };
        store
            .change_workspace(args, archived, "operator")
            .unwrap()
            .guard
            .unwrap()
            .finish()
            .unwrap();
    }
    drop(store);
    let store = Storage::open(&data, &path).unwrap();
    let restarted = HistoryAccess::default();
    restarted.load_session_grants(&store).unwrap();
    assert!(!restarted.available(consumer));
}

#[test]
fn session_lifetime_history_retirement_delete_and_rollback_are_atomic() {
    use crate::history_access::SourcePermission;
    let (_root, data, path) = setup();
    let mut store = Storage::open(&data, &path).unwrap();
    let consumer = store.create_session(Uuid::new_v4(), "receiver").unwrap().id;
    let source = store.create_session(Uuid::new_v4(), "origin").unwrap().id;
    let workspace = store.get_session(consumer).unwrap().workspace_id;
    let access = HistoryAccess::default();
    access
        .grant_session_for(
            &store,
            Uuid::new_v4(),
            workspace,
            consumer,
            SourcePermission::history(source),
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    {
        let tx = store.db.transaction().unwrap();
        tx.execute(
            "UPDATE session_metadata SET lifecycle='deleted' WHERE session_id=?1",
            [consumer.to_string()],
        )
        .unwrap();
        let count: i64 = tx
            .query_row("SELECT count(*) FROM session_history_grants", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
        tx.rollback().unwrap();
    }
    assert_eq!(store.session_history_grants(128).unwrap().len(), 1);
    store
        .apply_session_action(consumer, Uuid::new_v4(), SessionAction::Delete)
        .unwrap();
    drop(store);
    let store = Storage::open(&data, &path).unwrap();
    let restarted = HistoryAccess::default();
    restarted.load_session_grants(&store).unwrap();
    assert!(!restarted.available(consumer));
}

#[test]
fn cross_session_read_rejects_remote_ssh_provenance_without_corrupting_consumer() {
    use crate::history_access::{AUDIT_ACTION, SourcePermission};
    use crate::remote_ssh::RemoteSshSource;

    let (_root, data, workspace_dir) = setup();
    let mut store = Storage::open(&data, &workspace_dir).unwrap();
    let consumer = store.create_session(Uuid::new_v4(), "consumer").unwrap().id;
    let source = store
        .create_session(Uuid::new_v4(), "ssh-source")
        .unwrap()
        .id;
    let workspace_id = store.get_session(source).unwrap().workspace_id;

    let mut ssh_settings = crate::remote_ssh::test_settings();
    let key_path = workspace_dir.join("dummy-ssh-key");
    std::fs::write(&key_path, b"TEST SSH KEY\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    ssh_settings
        .connections
        .get_mut("fixture")
        .unwrap()
        .identity_file = key_path;
    let resolved = ssh_settings.resolve().unwrap()["fixture"].clone();
    let ssh_source: RemoteSshSource = resolved.source(workspace_id);

    // Build a valid completed v8 SSH read sequence on `source`.
    let (old, mut history) = crate::root_images::tests::fixture();
    let args = json!({"connection_id":"fixture","path":"/secret.txt"});
    let value = json!({
        "source": ssh_source,
        "path": "/secret.txt",
        "canonical_path_observed": "/secret.txt",
        "observed_at": "2026-11-11T00:00:00Z",
        "text": "secret ssh payload",
        "bytes": 18,
        "sha256": crate::compaction::digest(b"secret ssh payload"),
        "attributes": {"type": "file", "size": 18},
    });
    let tools_asset = store
        .put_asset(
            &serde_json::to_vec(&json!([{"type":"function","function":{"name":"ssh_read"}}]))
                .unwrap(),
        )
        .unwrap();
    let registry_asset = store
        .put_asset(
            &serde_json::to_vec(&json!([{"type":"function","function":{"name":"ssh.read"}}]))
                .unwrap(),
        )
        .unwrap();
    history[1].payload["tools_asset"] = json!(tools_asset);
    history[1].payload["tool_registry_asset"] = json!(registry_asset);
    history[1].payload["tool_name_mapping"] = json!({"ssh_read": "ssh.read"});
    let slot = &mut history[2].payload["call_slots"][0];
    slot["name"] = json!("ssh.read");
    slot["provider_tool_name"] = json!("ssh_read");
    slot["raw_arguments"] = json!(args.to_string());
    history[2].payload["message"]["tool_calls"][0]["function"]["name"] = json!("ssh_read");
    history[2].payload["message"]["tool_calls"][0]["function"]["arguments"] =
        json!(args.to_string());
    history[3].payload = json!({
        "run_id": old.run_id,
        "step_id": old.step_id,
        "call_id": old.call_id,
        "plan_hash": "b".repeat(64),
        "plan": {
            "name": "ssh.read",
            "call_id": old.call_id,
            "arguments": args,
            "risk": "ask",
            "risk_reasons": [],
            "summary": {},
            "plan_hash": "b".repeat(64),
            "ssh": ssh_source,
        }
    });
    history[4].payload["plan_hash"] = json!("b".repeat(64));
    history[5].payload["action"] = json!(AUDIT_ACTION);
    history[5].payload["version"] = json!(8);
    history[5].payload["workspace_id"] = json!(workspace_id);
    history[5].payload["consumer_session_id"] = json!(source);
    history[5].payload["method"] = json!("ssh.read");
    history[5].payload["source_permissions"] =
        json!([SourcePermission::remote_ssh(ssh_source.clone())]);
    let value_bytes = serde_json::to_vec(&value).unwrap();
    history[5].payload["result_bytes"] = json!(value_bytes.len());
    history[5].payload["result_sha256"] = json!(crate::compaction::digest(&value_bytes));
    for field in ["root_image", "run_id", "step_id"] {
        history[6].payload.as_object_mut().unwrap().remove(field);
    }
    history[6].payload["message"]["content"] = json!(
        json!({"status": "completed", "effect": "read", "result": value, "artifacts": []})
            .to_string()
    );
    for event in history.into_iter().skip(1) {
        committed(
            &mut store,
            EventDraft {
                event_id: event.event_id,
                session_id: source,
                kind: event.kind,
                created_at: now_timestamp(),
                payload: event.payload,
            },
        );
    }
    committed(
        &mut store,
        draft(
            source,
            "user.message",
            json!({"message":{"role":"user","content":"secret marker"}}),
        ),
    );
    assert!(
        store
            .history_dependencies(source)
            .unwrap()
            .contains(&SourcePermission::remote_ssh(ssh_source.clone())),
        "source session must carry verified remote SSH provenance"
    );

    // Grant the consumer BOTH history access to `source` AND the matching remote SSH grant.
    let access = HistoryAccess::default();
    access.install_remote_ssh(&ssh_settings).unwrap();
    allow(&access, &store, consumer, source);
    access
        .grant_remote_ssh(
            Uuid::new_v4(),
            workspace_id,
            consumer,
            "fixture",
            &ssh_source.configuration_sha256,
            &["read".to_owned()],
            access.prepare_generation().unwrap(),
        )
        .unwrap();

    let consumer_events_before = store.verified_journal(consumer).unwrap().len();
    let err = store
        .read_session_history(
            request(consumer, Uuid::new_v4(), search(source)),
            &access,
            &|| Ok(()),
        )
        .unwrap_err();
    assert_eq!(err.code, CONFLICT);
    assert_eq!(err.message, "remote SSH provenance cannot cross sessions");
    // Consumer journal and provenance must remain completely clean.
    assert_eq!(
        store.verified_journal(consumer).unwrap().len(),
        consumer_events_before
    );
    assert!(store.history_dependencies(consumer).unwrap().is_empty());
}

#[test]
fn model_history_omits_core_typed_injections_but_preserves_direct_text_and_refs() {
    use crate::context::{
        InjectedMessage, render_completion_injection, render_injected,
        render_manual_completion_injection, render_team_injection,
    };
    use crate::team::{
        CompletionNoticeSource, CompletionView, ManualCompletionNoticeSource, TeamMessage,
    };
    use std::collections::BTreeSet;

    const MARKER: &str = "typed projection marker";
    const CREATED: &str = "2026-01-01T00:00:00Z";
    const INJECTED: &str = "2026-01-01T00:00:01Z";
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let b = store.create_session(Uuid::new_v4(), "B").unwrap().id;
    let c = store.create_session(Uuid::new_v4(), "C").unwrap().id;

    // Persist the same rendering fields and stable input/event IDs as the runner.
    let append_input =
        |store: &mut Storage, id: Uuid, operation: Uuid, rendered: &InjectedMessage| {
            let mut payload = serde_json::to_value(rendered).unwrap();
            payload["input_id"] = json!(id);
            payload["operation_id"] = json!(operation);
            payload["step_id"] = json!(Uuid::new_v4());
            committed(
                store,
                EventDraft {
                    event_id: id,
                    session_id: b,
                    kind: "user.message".into(),
                    created_at: now_timestamp(),
                    payload,
                },
            );
        };

    let team_id = Uuid::new_v4();
    let sender = Uuid::new_v4();
    let recipient = Uuid::new_v4();
    let message = TeamMessage {
        id: Uuid::new_v4(),
        team_id,
        member_id: Some(recipient),
        sender_member_id: Some(sender),
        recipient_member_id: Some(recipient),
        role: "assistant".into(),
        content: format!("{MARKER}: Team message 原文"),
        status: "delivered".into(),
        created_at: CREATED.into(),
    };
    let completion = |kind| CompletionView {
        id: Uuid::new_v4(),
        member_id: sender,
        run_id: Uuid::new_v4(),
        task_id: Some(Uuid::new_v4()),
        status: "completed".into(),
        summary: format!("{MARKER}: {kind}"),
        error_kind: None,
        error_code: None,
        created_at: CREATED.into(),
        notice_input_id: None,
    };
    let automatic =
        CompletionNoticeSource::from_completion(team_id, &completion("Team completion")).unwrap();
    let manual = ManualCompletionNoticeSource::from_completion(
        team_id,
        None,
        1,
        &completion("manual Team completion"),
    )
    .unwrap();

    // This records a synthetic job locally; nothing is run to generate its notice.
    let job = Uuid::new_v4();
    store
        .create_background_job(job, b, json!({"call_id":job}))
        .unwrap();
    store.mark_background_running(job).unwrap();
    store
        .finish_background_job(
            job,
            "completed",
            "confirmed",
            Some(MARKER),
            json!({"reaped":true}),
            false,
        )
        .unwrap();
    let (finished_at, job_notice) = store.background_job_notice(b, job).unwrap();

    let mut direct = Vec::new();
    let injected = [
        (
            message.id,
            render_team_injection(&message, CREATED, INJECTED, &message.content).unwrap(),
        ),
        (
            automatic.completion_id,
            render_completion_injection(&automatic, CREATED, INJECTED, &automatic.notice_content())
                .unwrap(),
        ),
        (
            manual.completion_id,
            render_manual_completion_injection(
                &manual,
                CREATED,
                INJECTED,
                &manual.notice_content(),
            )
            .unwrap(),
        ),
        (
            job,
            render_injected(
                InputOrigin::JobCompletion,
                &finished_at,
                &finished_at,
                &job_notice,
            )
            .unwrap(),
        ),
    ];
    for (id, rendered) in &injected {
        append_input(&mut store, *id, *id, rendered);
        // An explicit submission with the same visible bytes is a separate event.
        let copy = Uuid::new_v4();
        let authored = render_injected(
            InputOrigin::User,
            CREATED,
            INJECTED,
            &rendered.original_content,
        )
        .unwrap();
        append_input(&mut store, copy, Uuid::new_v4(), &authored);
        direct.push((copy, authored.original_content));
    }
    let verification = Uuid::new_v4();
    let verified = render_injected(
        InputOrigin::OperatorVerification,
        CREATED,
        INJECTED,
        &format!("{MARKER}: operator verification"),
    )
    .unwrap();
    append_input(&mut store, verification, Uuid::new_v4(), &verified);
    direct.push((verification, verified.original_content));

    // Unmarked journal messages still expose the literal reference, not its target.
    let literal = format!("{MARKER}: ref:{b}/{}", message.id);
    let reference = committed(
        &mut store,
        draft(
            b,
            "user.message",
            json!({"message":{"role":"user","content":literal}}),
        ),
    );
    direct.push((reference.event_id, literal));
    let direct_ids = direct.iter().map(|(id, _)| *id).collect::<BTreeSet<_>>();

    let search_args = || serde_json::from_value(json!({"session_id":b,"query":MARKER})).unwrap();
    let hit_ids = |result: &Value| {
        result["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| serde_json::from_value::<Uuid>(hit["event_id"].clone()).unwrap())
            .collect::<BTreeSet<_>>()
    };
    let event_args = |id, text: &str| {
        let hash = format!("{:x}", Sha256::digest(text.as_bytes()));
        serde_json::from_value(json!({"session_id":b,"event_id":id,"expected_text_sha256":hash}))
            .unwrap()
    };

    // Public operator queries must still see both sets and warm the shared index.
    let operator = store.session_search(search_args()).unwrap();
    let all_ids = direct_ids
        .iter()
        .copied()
        .chain(injected.iter().map(|(id, _)| *id))
        .collect();
    assert_eq!(hit_ids(&operator), all_ids);
    for (id, text) in injected
        .iter()
        .map(|(id, item)| (id, &item.original_content))
        .chain(direct.iter().map(|(id, text)| (id, text)))
    {
        let got = store.session_event_get(event_args(*id, text)).unwrap();
        assert_eq!(got["event_id"], json!(id));
        assert_eq!(got["text"], json!(text));
    }

    let access = HistoryAccess::default();
    allow(&access, &store, c, b);
    let model_read = |store: &mut Storage, query| {
        store
            .read_session_history(request(c, Uuid::new_v4(), query), &access, &|| Ok(()))
            .map(|(body, _)| body)
    };
    let model = model_read(&mut store, HistoryQuery::Search(search_args())).unwrap();
    for (id, text) in &direct {
        let got = model_read(&mut store, HistoryQuery::Event(event_args(*id, text))).unwrap();
        assert_eq!(got["event_id"], json!(id));
        assert_eq!(got["text"], json!(text));
    }
    let exact_leaks: Vec<_> = injected
        .iter()
        .filter_map(|(id, item)| {
            match model_read(
                &mut store,
                HistoryQuery::Event(event_args(*id, &item.original_content)),
            ) {
                Ok(_) => Some(item.origin),
                Err(error) => {
                    assert_eq!(error.code, crate::wire::NOT_FOUND);
                    assert_eq!(error.message, "visible event not found");
                    None
                }
            }
        })
        .collect();
    assert_eq!(
        (&hit_ids(&model), exact_leaks),
        (&direct_ids, Vec::new()),
        "scoped history.search must return only direct IDs and history.event.get must hide every typed injection even with the right fingerprint",
    );

    // The typed boundary is in the journal, not in either live reader's cache.
    drop(store);
    let mut store = Storage::open(&data, &workspace).unwrap();
    let access = HistoryAccess::default();
    allow(&access, &store, c, b);
    let (after_restart, _) = store
        .read_session_history(
            request(c, Uuid::new_v4(), HistoryQuery::Search(search_args())),
            &access,
            &|| Ok(()),
        )
        .unwrap();
    assert_eq!(hit_ids(&after_restart), direct_ids);
}

#[test]
fn history_sources_discovers_local_candidates_without_authorizing_reads() {
    let (root, data, workspace) = setup();
    let foreign_workspace = root.path().join("foreign-workspace");
    std::fs::create_dir(&foreign_workspace).unwrap();
    Storage::open(&data, &foreign_workspace)
        .unwrap()
        .create_session(Uuid::new_v4(), "foreign candidate")
        .unwrap();

    let mut store = Storage::open(&data, &workspace).unwrap();
    let consumer = store.create_session(Uuid::new_v4(), "reader").unwrap();
    let source = store
        .create_session(Uuid::new_v4(), "private title")
        .unwrap();
    let archived = store
        .create_session(Uuid::new_v4(), "archived candidate")
        .unwrap();
    store
        .apply_session_action(archived.id, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    let text = "secret source text";
    let original = committed(
        &mut store,
        draft(
            source.id,
            "user.message",
            json!({"message":{"role":"user","content":text}}),
        ),
    );
    drop(store);

    let mut store = Storage::open(&data, &workspace).unwrap();
    let prepared_operation = Uuid::new_v4();
    let prepared = store
        .create_session(prepared_operation, "prepared candidate")
        .unwrap();
    // Model the durable interruption after the journal append but before the
    // creation operation finishes. Do this after open, which repairs such rows.
    assert_eq!(
        store
            .db
            .execute(
                "UPDATE operations SET state='prepared' WHERE operation_id=?1",
                [prepared_operation.to_string()],
            )
            .unwrap(),
        1
    );
    let access = HistoryAccess::default();
    let deps = store.history_dependencies(consumer.id).unwrap();
    assert!(deps.is_empty());
    access
        .load_dependencies(consumer.workspace_id, consumer.id, deps)
        .unwrap();
    let run = Uuid::new_v4();
    let read = |store: &mut Storage, access: &HistoryAccess, run, query| {
        store.read_session_history(request(consumer.id, run, query), access, &|| Ok(()))
    };
    let (listed, audit) = read(&mut store, &access, run, HistoryQuery::Sources).unwrap();
    assert_eq!(listed["sources"], json!([]));
    assert_eq!(
        listed["local_candidates"],
        json!([{"session_id":source.id,"workspace_id":consumer.workspace_id}])
    );
    assert_eq!(listed["local_candidates_truncated"], false);
    assert!(!listed.to_string().contains(text));
    assert!(!listed.to_string().contains("private title"));
    assert_eq!(audit.kind, "audit.note");
    assert_eq!(audit.payload["action"], "session_history_read");
    assert_eq!(audit.payload["version"], 2);
    assert_eq!(audit.payload["method"], "history.sources");
    assert_eq!(audit.payload["run_id"], json!(run));
    for field in ["source_permissions", "grant_ids", "source_session_ids"] {
        assert_eq!(audit.payload[field], json!([]), "{field}");
    }

    let discovered: Uuid =
        serde_json::from_value(listed["local_candidates"][0]["session_id"].clone()).unwrap();
    let hash = format!("{:x}", Sha256::digest(text.as_bytes()));
    let event = || {
        HistoryQuery::Event(
            serde_json::from_value(json!({
                "session_id":discovered,"event_id":original.event_id,"expected_text_sha256":hash
            }))
            .unwrap(),
        )
    };
    let artifacts = HistoryQuery::ArtifactList(
        serde_json::from_value(json!({"session_id":discovered,"cursor":null,"limit":5})).unwrap(),
    );
    for query in [search(discovered), event(), artifacts] {
        assert!(read(&mut store, &access, run, query).is_err());
    }
    for _ in 1..4 {
        read(&mut store, &access, run, HistoryQuery::Sources).unwrap();
    }
    assert!(store.history_dependencies(consumer.id).unwrap().is_empty());
    assert!(!access.has_dependencies(consumer.id));

    drop(store);
    let mut store = Storage::open(&data, &workspace).unwrap();
    let recovered = HistoryAccess::default();
    recovered
        .load_dependencies(
            consumer.workspace_id,
            consumer.id,
            store.history_dependencies(consumer.id).unwrap(),
        )
        .unwrap();
    let quota = read(&mut store, &recovered, run, HistoryQuery::Sources).unwrap_err();
    assert_eq!(quota.code, crate::wire::CONFLICT);
    assert_eq!(quota.message, "session history run quota exhausted");
    assert!(!recovered.has_dependencies(consumer.id));
    assert!(read(&mut store, &recovered, Uuid::new_v4(), event()).is_err());

    // Reopening completed the interrupted creation, so it is now a candidate
    // even when another source has an explicit grant.
    let candidate = store.get_session(prepared.id).unwrap();
    let (_, grant) = allow(&recovered, &store, consumer.id, discovered);
    let granted_run = Uuid::new_v4();
    let (listed, audit) = read(&mut store, &recovered, granted_run, HistoryQuery::Sources).unwrap();
    assert_eq!(listed["sources"].as_array().unwrap().len(), 1);
    assert_eq!(listed["sources"][0]["session_id"], json!(discovered));
    assert_eq!(listed["sources"][0]["title"], "private title");
    assert_eq!(
        listed["local_candidates"],
        json!([{"session_id":candidate.id,"workspace_id":consumer.workspace_id}])
    );
    let permission = crate::history_access::SourcePermission::history(discovered);
    assert_eq!(audit.payload["grant_ids"], json!([grant]));
    assert_eq!(audit.payload["source_session_ids"], json!([discovered]));
    assert_eq!(audit.payload["source_permissions"], json!([permission]));
    assert_eq!(
        store.history_dependencies(consumer.id).unwrap(),
        [permission].into()
    );
    let (found, _) = read(&mut store, &recovered, granted_run, search(discovered)).unwrap();
    assert_eq!(found["matches"][0]["event_id"], json!(original.event_id));
    let (found, _) = read(&mut store, &recovered, granted_run, event()).unwrap();
    assert_eq!(found["text"], text);
}

#[test]
fn history_sources_truncates_only_when_local_candidates_exceed_sixteen() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let consumer = store.create_session(Uuid::new_v4(), "reader").unwrap();
    let access = HistoryAccess::default();
    access
        .load_dependencies(
            consumer.workspace_id,
            consumer.id,
            store.history_dependencies(consumer.id).unwrap(),
        )
        .unwrap();
    let run = Uuid::new_v4();
    let mut eligible = std::collections::BTreeSet::new();
    for count in 1..=17 {
        let candidate = store.create_session(Uuid::new_v4(), "candidate").unwrap();
        eligible.insert((candidate.created_at, candidate.id));
        if count < 16 {
            continue;
        }
        let (listed, _) = store
            .read_session_history(
                request(consumer.id, run, HistoryQuery::Sources),
                &access,
                &|| Ok(()),
            )
            .unwrap();
        let expected = eligible
            .iter()
            .rev()
            .take(16)
            .map(|(_, id)| json!({"session_id":id,"workspace_id":consumer.workspace_id}))
            .collect::<Vec<_>>();
        assert_eq!(listed["local_candidates"], json!(expected));
        assert_eq!(listed["local_candidates_truncated"], count > 16);
    }
}

#[test]
fn workspace_text_history_reads_only_canonical_direct_input_without_a_grant() {
    use crate::{history_access::WorkspaceTextQuery, journal::InputOrigin};

    let (_root, data, path) = setup();
    let mut store = Storage::open(&data, &path).unwrap();
    let consumer = store.create_session(Uuid::new_v4(), "reader").unwrap();
    let source = store.create_session(Uuid::new_v4(), "source").unwrap();
    let injected_at = now_timestamp();
    let stamp = injected_at.as_str();
    let typed = |origin, input_id, operation_id, created_at: &str, text: &str| {
        submitted_text_draft(
            source.id,
            origin,
            input_id,
            operation_id,
            created_at,
            stamp,
            text,
        )
    };
    let input = store
        .enqueue_input(source.id, Uuid::new_v4(), "secret 原文")
        .unwrap();
    let direct = committed(
        &mut store,
        typed(
            input.origin,
            input.id,
            input.operation_id,
            &input.created_at,
            &input.content,
        ),
    );
    let imported = committed(
        &mut store,
        typed(
            InputOrigin::User,
            Uuid::new_v4(),
            Uuid::new_v4(),
            stamp,
            "secret imported text",
        ),
    );
    let notice_id = Uuid::new_v4();
    let job = json!({
        "job_id": notice_id,
        "status": "completed",
        "effect": "unknown",
        "reason": "secret synthetic job notice",
        "finished_at": stamp,
        "output_bytes": 0,
        "output_truncated": false,
    });
    let notice = committed(
        &mut store,
        typed(
            InputOrigin::JobCompletion,
            notice_id,
            notice_id,
            stamp,
            &job.to_string(),
        ),
    );
    let legacy = committed(
        &mut store,
        draft(
            source.id,
            "user.message",
            json!({
                "message": {"role": "user", "content": "secret legacy text"},
            }),
        ),
    );
    let derived = committed(
        &mut store,
        draft(
            source.id,
            "model.response",
            json!({
                "message": {"role": "assistant", "content": "secret derived text"},
            }),
        ),
    );
    let HistoryQuery::Search(args) = search(source.id) else {
        unreachable!()
    };
    // Prime the operator index so it cannot accidentally widen the strict projection.
    let operator = store.session_search(args).unwrap();
    let event_query = |event_id, hash: &Value| {
        WorkspaceTextQuery::Event(
            serde_json::from_value(json!({
                "session_id": source.id,
                "event_id": event_id,
                "expected_text_sha256": hash,
            }))
            .unwrap(),
        )
    };
    let search_query = || {
        let HistoryQuery::Search(args) = search(source.id) else {
            unreachable!()
        };
        WorkspaceTextQuery::Search(args)
    };
    let read = |store: &mut Storage, access: &HistoryAccess, query| {
        store.read_session_history(
            request(
                consumer.id,
                Uuid::new_v4(),
                HistoryQuery::WorkspaceText(query),
            ),
            access,
            &|| Ok(()),
        )
    };
    let access = HistoryAccess::default();
    store
        .ensure_history_access_dependencies(&access, consumer.id)
        .unwrap();
    let (body, audit) = read(&mut store, &access, search_query()).unwrap();
    let hits = body["matches"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["event_id"], json!(direct.event_id));
    assert_eq!(audit.payload["source_session_ids"], json!([source.id]));
    assert_eq!(audit.payload["grant_ids"], json!([]));
    assert_eq!(
        audit.payload["source_permissions"],
        json!([{
            "workspace_text_session_id": source.id,
            "workspace_id": source.workspace_id,
        }])
    );

    let direct_query = || event_query(direct.event_id, &hits[0]["text_sha256"]);
    let (event, _) = read(&mut store, &access, direct_query()).unwrap();
    assert_eq!(event["text"], "secret 原文");
    for hidden in [notice, legacy, derived, imported] {
        let hit = operator["matches"]
            .as_array()
            .unwrap()
            .iter()
            .find(|hit| hit["event_id"] == json!(hidden.event_id))
            .unwrap();
        assert_eq!(
            read(
                &mut store,
                &access,
                event_query(hidden.event_id, &hit["text_sha256"])
            )
            .unwrap_err()
            .message,
            "visible event not found",
        );
    }
    assert!(
        store
            .read_session_history(
                request(consumer.id, Uuid::new_v4(), search(source.id)),
                &access,
                &|| Ok(())
            )
            .is_err()
    );

    drop(store);
    let mut store = Storage::open(&data, &path).unwrap();
    let recovered = std::sync::Arc::new(HistoryAccess::default());
    recovered
        .load_dependencies(
            consumer.workspace_id,
            consumer.id,
            store.history_dependencies(consumer.id).unwrap(),
        )
        .unwrap();
    assert!(
        recovered
            .check_consumer(consumer.workspace_id, consumer.id)
            .is_err()
    );
    assert_eq!(
        store
            .ensure_history_access_dependencies(&recovered, consumer.id)
            .unwrap(),
        consumer.workspace_id,
    );
    read(&mut store, &recovered, direct_query()).unwrap();
    let mut fence = recovered.fence(source.id).unwrap();
    assert!(
        recovered
            .check_consumer(consumer.workspace_id, consumer.id)
            .is_err()
    );
    store
        .apply_session_action(source.id, Uuid::new_v4(), SessionAction::Archive)
        .unwrap();
    fence.commit().unwrap();
    drop(fence);
    assert!(
        recovered
            .check_consumer(consumer.workspace_id, consumer.id)
            .is_err()
    );
    assert!(
        store
            .ensure_history_access_dependencies(&recovered, consumer.id)
            .is_err()
    );
    assert!(read(&mut store, &recovered, search_query()).is_err());
    assert!(read(&mut store, &recovered, direct_query()).is_err());
    let mut fence = recovered.fence(source.id).unwrap();
    store
        .apply_session_action(source.id, Uuid::new_v4(), SessionAction::Restore)
        .unwrap();
    fence.commit().unwrap();
    drop(fence);
    assert!(
        recovered
            .check_consumer(consumer.workspace_id, consumer.id)
            .is_err()
    );
    store
        .ensure_history_access_dependencies(&recovered, consumer.id)
        .unwrap();
    read(&mut store, &recovered, direct_query()).unwrap();
}

fn submitted_text_draft(
    session: Uuid,
    origin: crate::journal::InputOrigin,
    input_id: Uuid,
    operation_id: Uuid,
    created_at: &str,
    injected_at: &str,
    text: &str,
) -> EventDraft {
    let rendered = crate::context::render_injected(origin, created_at, injected_at, text).unwrap();
    let mut event = draft(
        session,
        "user.message",
        json!({
            "input_id": input_id,
            "operation_id": operation_id,
            "step_id": Uuid::new_v4(),
            "origin": rendered.origin,
            "created_at": rendered.created_at,
            "injected_at": rendered.injected_at,
            "timezone": rendered.timezone,
            "rendering_version": rendered.rendering_version,
            "original_content": rendered.original_content,
            "message": rendered.message,
        }),
    );
    event.event_id = input_id;
    event
}

#[test]
fn workspace_text_history_keeps_foreign_read_authorizations_separate() {
    use crate::history_access::{ReadTarget, SourcePermission, WorkspaceTextQuery};
    let (root, data, path) = setup();
    let other_path = root.path().join("other-workspace");
    fs::create_dir(&other_path).unwrap();
    let mut local = Storage::open(&data, &path).unwrap();
    let a = local.create_session(Uuid::new_v4(), "A").unwrap();
    let b = local.create_session(Uuid::new_v4(), "B").unwrap();
    let c = local.create_session(Uuid::new_v4(), "C").unwrap();
    for (session, text) in [
        (a.id, "secret origin; secret continuation".into()),
        (b.id, format!("secret copy with reference to {}", a.id)),
    ] {
        let input = local.enqueue_input(session, Uuid::new_v4(), &text).unwrap();
        committed(
            &mut local,
            submitted_text_draft(
                session,
                input.origin,
                input.id,
                input.operation_id,
                &input.created_at,
                &input.created_at,
                &input.content,
            ),
        );
    }
    let read = |store: &mut Storage, access: &HistoryAccess, consumer, query| {
        store.read_session_history(request(consumer, Uuid::new_v4(), query), access, &|| Ok(()))
    };
    let scoped = |source, cursor: Option<&str>, owned| {
        let args = serde_json::from_value(
            json!({"session_id":source,"query":"secret","limit":1,"cursor":cursor}),
        )
        .unwrap();
        if owned {
            HistoryQuery::WorkspaceText(WorkspaceTextQuery::Search(args))
        } else {
            HistoryQuery::Search(args)
        }
    };
    let access = HistoryAccess::default();
    local
        .ensure_history_access_dependencies(&access, b.id)
        .unwrap();
    let (page, _) = read(&mut local, &access, b.id, scoped(a.id, None, true)).unwrap();
    let cursor = page["next_cursor"].as_str().unwrap();
    allow(&access, &local, b.id, a.id);
    assert!(read(&mut local, &access, b.id, scoped(a.id, Some(cursor), false)).is_err());
    let (next, _) = read(&mut local, &access, b.id, scoped(a.id, Some(cursor), true)).unwrap();
    assert_eq!(next["matches"][0]["session_id"], json!(a.id));
    local
        .ensure_history_access_dependencies(&access, c.id)
        .unwrap();
    let (from_b, only_b) = read(&mut local, &access, c.id, scoped(b.id, None, true)).unwrap();
    assert_eq!(from_b["matches"][0]["session_id"], json!(b.id));
    assert!(
        from_b["matches"][0]["text"]
            .as_str()
            .unwrap()
            .contains("secret copy with reference")
    );
    assert_eq!(only_b.payload["source_session_ids"], json!([b.id]));
    drop(local);

    let mut foreign = Storage::open(&data, &other_path).unwrap();
    let d = foreign.create_session(Uuid::new_v4(), "D").unwrap();
    let access = HistoryAccess::default();
    foreign
        .ensure_history_access_dependencies(&access, d.id)
        .unwrap();
    let allow_foreign = |source, op| {
        access
            .grant_cross_for(
                Uuid::new_v4(),
                d.workspace_id,
                d.id,
                SourcePermission::in_workspace(
                    source,
                    ReadTarget::SessionHistory,
                    a.workspace_id,
                    d.workspace_id,
                ),
                op,
                access.prepare_generation().unwrap(),
            )
            .unwrap();
    };
    let b_op = Uuid::new_v4();
    allow_foreign(b.id, b_op);
    // Scope cannot widen even when a foreign grant is already available.
    assert!(read(&mut foreign, &access, d.id, scoped(b.id, None, true)).is_err());
    // B's own previous opt-in read of A is still foreign provenance here.
    assert!(read(&mut foreign, &access, d.id, scoped(b.id, None, false)).is_err());
    let a_op = Uuid::new_v4();
    allow_foreign(a.id, a_op);
    let (result, audit) = read(&mut foreign, &access, d.id, scoped(b.id, None, false)).unwrap();
    assert_eq!(result["matches"][0]["session_id"], json!(b.id));
    let spent: std::collections::BTreeSet<_> = audit.payload["cross_read_authorizations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|authorization| authorization["operation_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        spent,
        [b_op.to_string(), a_op.to_string()]
            .iter()
            .map(String::as_str)
            .collect()
    );
}
