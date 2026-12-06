use super::*;
use crate::history_access::{
    HistoryAccess, HistoryQuery, ReadContext, ReadTarget, SourcePermission,
};
use crate::pdf_preview::{MAX_SOURCE_BYTES, PreviewArgs};
use crate::pdf_preview::{PreviewKind, SourceFormat};
use std::collections::BTreeSet;

fn allow(
    access: &HistoryAccess,
    store: &Storage,
    consumer: Uuid,
    source: Uuid,
    target: ReadTarget,
) -> crate::history_access::HistoryGrant {
    let workspace = store.get_session(consumer).unwrap().workspace_id;
    access
        .load_dependencies(
            workspace,
            consumer,
            store.history_dependencies(consumer).unwrap(),
        )
        .unwrap();
    access
        .grant_for(
            Uuid::new_v4(),
            workspace,
            consumer,
            SourcePermission::new(source, target),
            access.prepare_generation().unwrap(),
        )
        .unwrap()
}
fn read(
    store: &mut Storage,
    access: &HistoryAccess,
    consumer: Uuid,
    run: Uuid,
    query: HistoryQuery,
) -> std::result::Result<(Value, JournalEvent), RpcError> {
    store.read_session_history(
        ReadContext {
            consumer,
            run,
            step: Uuid::new_v4(),
            call: Uuid::new_v4(),
            query,
        },
        access,
        &|| Ok(()),
    )
}
fn list(session: Uuid, cursor: Option<String>, limit: usize) -> HistoryQuery {
    HistoryQuery::ArtifactList(
        serde_json::from_value(json!({"session_id":session,"cursor":cursor,"limit":limit}))
            .unwrap(),
    )
}
fn get(
    session: Uuid,
    event: Uuid,
    index: usize,
    hash: &str,
    offset: usize,
    max: usize,
) -> HistoryQuery {
    HistoryQuery::ArtifactGet(serde_json::from_value(json!({"session_id":session,"event_id":event,"artifact_index":index,"expected_sha256":hash,"offset":offset,"max_bytes":max})).unwrap())
}
fn search(session: Uuid) -> HistoryQuery {
    HistoryQuery::Search(
        serde_json::from_value(json!({"session_id":session,"query":"secret"})).unwrap(),
    )
}
pub(super) fn tool_result(
    store: &mut Storage,
    session: Uuid,
    entries: Value,
    nested: Value,
) -> JournalEvent {
    settled_tool_result(store, session, "command.execute", "none", entries, nested)
}

fn settled_tool_result(
    store: &mut Storage,
    session: Uuid,
    name: &str,
    effect: &str,
    entries: Value,
    nested: Value,
) -> JournalEvent {
    let (call, run, step) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let hash = "a".repeat(64);
    committed(
        store,
        draft(
            session,
            "tool.intent",
            json!({"run_id":run,"step_id":step,"call_id":call,"plan_hash":hash,"plan":{"call_id":call,"name":name,"plan_hash":hash}}),
        ),
    );
    committed(
        store,
        draft(
            session,
            "tool.started",
            json!({"run_id":run,"step_id":step,"call_id":call,"plan_hash":hash}),
        ),
    );
    let event = Uuid::new_v4();
    let mut d = draft(
        session,
        "tool.result",
        json!({"call_id":call,"primary_result_event_id":event,"status":"completed","effect":effect,
        "message":{"role":"tool","tool_call_id":call,"content":json!({"status":"completed","effect":effect,"result":nested,"artifacts":entries}).to_string()}}),
    );
    d.event_id = event;
    committed(store, d)
}
pub(super) fn artifact(store: &mut Storage, bytes: &[u8], media: &str) -> Value {
    json!({"asset":store.put_asset(bytes).unwrap(),"media_type":media})
}

#[test]
fn transcript_artifacts_project_only_core_envelope_and_use_safe_download_names() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "downloads")
        .unwrap()
        .id;
    let entry = artifact(
        &mut store,
        b"<script>untrusted</script>",
        "text/plain; charset=utf-8",
    );
    let binary = artifact(&mut store, b"binary", "text/html");
    let event = tool_result(
        &mut store,
        session,
        json!([entry, binary]),
        json!({"artifacts":[entry],"filename":"../../executable.exe"}),
    );
    let journal = store.observed_journal(session).unwrap();
    let origins = transcript_artifact_origins(&journal, &[&event]);
    assert_eq!(origins.get(&event.event_id), Some(&"command.execute"));
    let display = transcript_artifacts(origins[&event.event_id], &event, &event.payload["message"]);
    assert_eq!(display["version"], 1);
    assert_eq!(display["items"].as_array().unwrap().len(), 2);
    assert_eq!(display["items"][0]["asset"], entry["asset"]);
    assert!(
        display["items"][0]["filename"]
            .as_str()
            .unwrap()
            .ends_with("-1.txt")
    );
    assert_eq!(
        display["items"][1]["media_type"],
        "application/octet-stream"
    );
    assert!(
        display["items"][1]["filename"]
            .as_str()
            .unwrap()
            .ends_with("-2.bin")
    );
    assert_eq!(display["items"][1]["artifact_index"], 1);
    assert!(display["items"][0]["source_path"].is_null());
}

#[test]
fn published_document_artifacts_are_projected_only_for_operator_download() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "documents")
        .unwrap()
        .id;
    for (format, media_type) in [
        (
            "docx",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        ),
        ("pdf", "application/pdf"),
    ] {
        let path = format!("exports/result.{format}");
        let entry = artifact(&mut store, format.as_bytes(), media_type);
        let digest = entry["asset"]["sha256"].as_str().unwrap();
        let event = settled_tool_result(
            &mut store,
            session,
            "document.write",
            "confirmed",
            json!([entry]),
            json!({
                "path":path,"format":format,"created":true,
                "sha256":digest,"size":entry["asset"]["bytes"],
                "source":{"path":format!("original.{format}")},"filename":"../../unsafe.exe"
            }),
        );
        let journal = store.observed_journal(session).unwrap();
        let origins = transcript_artifact_origins(&journal, &[&event]);
        assert_eq!(origins.get(&event.event_id), Some(&"document.write"));
        let display = transcript_artifacts("document.write", &event, &event.payload["message"]);
        assert_eq!(display["items"].as_array().unwrap().len(), 1);
        assert_eq!(display["items"][0]["source_path"], path);
        assert_eq!(display["items"][0]["asset"], entry["asset"]);
        assert_eq!(
            display["items"][0]["filename"],
            format!("document-write-{}-1.{format}", &digest[..12])
        );
        let mut message = event.payload["message"].clone();
        let mut body: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
        assert_eq!(display["items"][0]["media_type"], media_type);
        body["result"]["sha256"] = json!("0".repeat(64));
        message["content"] = json!(body.to_string());
        assert_eq!(
            transcript_artifacts("document.write", &event, &message)["items"],
            json!([])
        );
        let HistoryQuery::ArtifactList(args) = list(session, None, 5) else {
            unreachable!()
        };
        assert_eq!(
            store.session_artifact_list(args, &|| Ok(())).unwrap()["artifacts"],
            json!([])
        );
        let HistoryQuery::ArtifactGet(args) = get(session, event.event_id, 0, digest, 0, 4096)
        else {
            unreachable!()
        };
        assert!(store.session_artifact_get(args, &|| Ok(())).is_err());
    }
}

#[test]
fn transcript_artifacts_reject_missing_mismatched_duplicate_or_non_primary_provenance() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "provenance")
        .unwrap()
        .id;
    let entry = artifact(&mut store, b"text", "text/plain; charset=utf-8");
    let event = tool_result(&mut store, session, json!([entry]), json!({}));
    let base = store.events(session, 0, 1000).unwrap();
    for case in 0..9 {
        let mut history = base.clone();
        match case {
            0 => history.retain(|e| e.kind != "tool.intent"),
            1 => history.retain(|e| e.kind != "tool.started"),
            2 | 3 => {
                let index = history
                    .iter()
                    .position(|e| {
                        e.kind
                            == if case == 2 {
                                "tool.intent"
                            } else {
                                "tool.started"
                            }
                    })
                    .unwrap();
                history.insert(index, history[index].clone());
            }
            4 => {
                history
                    .iter_mut()
                    .find(|e| e.kind == "tool.started")
                    .unwrap()
                    .payload["plan_hash"] = json!("b".repeat(64))
            }
            5 => {
                history
                    .iter_mut()
                    .find(|e| e.kind == "tool.started")
                    .unwrap()
                    .payload["step_id"] = json!(Uuid::new_v4())
            }
            6 => {
                history.last_mut().unwrap().payload["primary_result_event_id"] =
                    json!(Uuid::new_v4())
            }
            7 => history.last_mut().unwrap().kind = "tool.late_result".into(),
            8 => {
                history
                    .iter_mut()
                    .find(|e| e.kind == "tool.intent")
                    .unwrap()
                    .kind = "team.member.tool.intent".into()
            }
            _ => unreachable!(),
        }
        assert!(
            !super::super::session_artifacts::origins(&history, &|| Ok(()), true)
                .unwrap()
                .contains_key(&event.event_id),
            "case {case}"
        );
    }
}

#[test]
fn transcript_artifact_metadata_is_bounded_and_cannot_be_minted_from_message_text() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store.create_session(Uuid::new_v4(), "metadata").unwrap().id;
    let entry = artifact(&mut store, b"text", "text/plain; charset=utf-8");
    let event = tool_result(&mut store, session, json!([entry]), json!({}));
    for case in 0..9 {
        let mut changed = event.clone();
        let mut message = event.payload["message"].clone();
        let mut body: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
        match case {
            0 => message["role"] = json!("assistant"),
            1 => changed.kind = "user.message".into(),
            2 => body["status"] = json!("forged"),
            3 => body["effect"] = json!("forged"),
            4 => {
                body["result"]["artifacts"] = body["artifacts"].clone();
                body["artifacts"] = json!([]);
            }
            5 => body["artifacts"] = json!(vec![entry.clone(); 129]),
            6 => body["artifacts"][0]["asset"]["bytes"] = json!(16 * 1024 * 1024 + 1),
            7 => body["artifacts"][0]["asset"]["sha256"] = json!("../bad"),
            8 => body["padding"] = json!("x".repeat(1024 * 1024)),
            _ => unreachable!(),
        }
        message["content"] = json!(body.to_string());
        assert!(
            transcript_artifacts("command.execute", &changed, &message)["items"]
                .as_array()
                .unwrap()
                .is_empty(),
            "case {case}"
        );
    }
}

#[test]
fn session_artifacts_require_independent_scope_and_audit_before_bounded_utf8_read() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let source = store.create_session(Uuid::new_v4(), "source").unwrap().id;
    let consumer = store.create_session(Uuid::new_v4(), "consumer").unwrap().id;
    let entry = artifact(
        &mut store,
        "秘密 source-secret".as_bytes(),
        "text/plain; charset=utf-8",
    );
    let event = tool_result(&mut store, source, json!([entry]), json!({}));
    let access = HistoryAccess::default();
    let run = Uuid::new_v4();
    let history = allow(
        &access,
        &store,
        consumer,
        source,
        ReadTarget::SessionHistory,
    );
    assert!(read(&mut store, &access, consumer, run, list(source, None, 5)).is_err());
    assert!(store.history_dependencies(consumer).unwrap().is_empty());
    access.revoke(history.created_by, history.grant_id).unwrap();
    let grant = allow(
        &access,
        &store,
        consumer,
        source,
        ReadTarget::SessionArtifacts,
    );
    assert!(!access.available(consumer));
    assert!(read(&mut store, &access, consumer, run, search(source)).is_err());
    let (rows, audit) = read(&mut store, &access, consumer, run, list(source, None, 5)).unwrap();
    assert_eq!(rows["artifacts"][0]["event_id"], json!(event.event_id));
    assert_eq!(audit.payload["version"], 2);
    assert_eq!(
        audit.payload["source_permissions"],
        json!([{"session_id":source,"target":"session_artifacts"}])
    );
    let hash = entry["asset"]["sha256"].as_str().unwrap();
    for (offset, max) in [(1, 4), (0, 2), (0, 4097)] {
        assert!(
            read(
                &mut store,
                &access,
                consumer,
                run,
                get(source, event.event_id, 0, hash, offset, max)
            )
            .is_err()
        );
    }
    let (first, _) = read(
        &mut store,
        &access,
        consumer,
        run,
        get(source, event.event_id, 0, hash, 0, 4),
    )
    .unwrap();
    assert_eq!(first["text"], "秘");
    assert_eq!(first["next_offset"], 3);
    let (rest, _) = read(
        &mut store,
        &access,
        consumer,
        run,
        get(source, event.event_id, 0, hash, 3, 4096),
    )
    .unwrap();
    assert_eq!(rest["text"], "密 source-secret");
    assert_eq!(rest["has_more"], false);
    allow(
        &access,
        &store,
        consumer,
        source,
        ReadTarget::SessionHistory,
    );
    read(&mut store, &access, consumer, run, HistoryQuery::Sources).unwrap();
    assert!(read(&mut store, &access, consumer, run, list(source, None, 5)).is_err());
    access.revoke(grant.created_by, grant.grant_id).unwrap();
    let workspace_id = store.get_session(consumer).unwrap().workspace_id;
    assert!(access.check_consumer(workspace_id, consumer).is_err());
    drop(store);
    let store = Storage::open(&data, &workspace).unwrap();
    let restored = HistoryAccess::default();
    allow(
        &restored,
        &store,
        consumer,
        source,
        ReadTarget::SessionHistory,
    );
    assert!(restored.check_consumer(workspace_id, consumer).is_err());
    allow(
        &restored,
        &store,
        consumer,
        source,
        ReadTarget::SessionArtifacts,
    );
    restored.check_consumer(workspace_id, consumer).unwrap();
}

#[test]
fn session_artifacts_reject_forged_origins_nested_refs_binary_and_wrong_fingerprints() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let source = store.create_session(Uuid::new_v4(), "source").unwrap().id;
    let other = store.create_session(Uuid::new_v4(), "other").unwrap().id;
    let text = artifact(&mut store, b"secret", "text/plain; charset=utf-8");
    let binary = artifact(&mut store, &[0xff, 0xfe], "application/octet-stream");
    let malformed_text = artifact(&mut store, &[0xff], "text/plain; charset=utf-8");
    let hash = text["asset"]["sha256"].as_str().unwrap();
    let nested = tool_result(&mut store, source, json!([]), json!({"artifacts":[text]}));
    let valid = tool_result(
        &mut store,
        source,
        json!([binary, text, malformed_text]),
        json!({}),
    );
    for kind in [
        "user.message",
        "model.response",
        "member.tool.result",
        "tool.late_evidence",
        "tool.result",
    ] {
        let mut d = draft(
            source,
            kind,
            json!({"call_id":Uuid::new_v4(),"message":{"role":"tool","content":json!({"status":"completed","effect":"none","artifacts":[text]}).to_string()}}),
        );
        d.payload["primary_result_event_id"] = json!(d.event_id);
        if kind == "member.tool.result" {
            // Member tool results live in their own SQLite evidence store;
            // even a forged journal event with that kind is rejected on write.
            assert!(matches!(
                store.append(d),
                AppendOutcome::RejectedBeforeWrite(_)
            ));
            continue;
        }
        let event = committed(&mut store, d);
        assert!(store.session_artifact_get(serde_json::from_value(json!({"session_id":source,"event_id":event.event_id,"artifact_index":0,"expected_sha256":hash})).unwrap(), &|| Ok(())).is_err());
    }
    for (session, event, index, digest) in [
        (source, nested.event_id, 0, hash),
        (source, valid.event_id, 0, hash),
        (other, valid.event_id, 1, hash),
        (source, valid.event_id, 1, &"b".repeat(64)),
        (
            source,
            valid.event_id,
            2,
            malformed_text["asset"]["sha256"].as_str().unwrap(),
        ),
    ] {
        let HistoryQuery::ArtifactGet(args) = get(session, event, index, digest, 0, 4096) else {
            unreachable!()
        };
        assert!(store.session_artifact_get(args, &|| Ok(())).is_err());
    }
    let HistoryQuery::ArtifactGet(args) = get(source, valid.event_id, 1, hash, 0, 4096) else {
        unreachable!()
    };
    assert_eq!(
        store.session_artifact_get(args, &|| Ok(())).unwrap()["text"],
        "secret"
    );
    let HistoryQuery::ArtifactList(args) = list(source, None, 5) else {
        unreachable!()
    };
    let listed = store.session_artifact_list(args, &|| Ok(())).unwrap();
    assert_eq!(listed["artifacts"].as_array().unwrap().len(), 2);
    assert_eq!(listed["artifacts"][0]["artifact_index"], 1);
    fs::remove_file(store.asset_directory().join(hash)).unwrap();
    let HistoryQuery::ArtifactGet(args) = get(source, valid.event_id, 1, hash, 0, 4096) else {
        unreachable!()
    };
    assert_eq!(
        store
            .session_artifact_get(args, &|| Ok(()))
            .unwrap_err()
            .code,
        STORAGE_ERROR
    );
}

#[test]
fn session_artifact_cursors_freeze_source_and_resume_inside_result() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let source = store.create_session(Uuid::new_v4(), "source").unwrap().id;
    let entry = artifact(&mut store, b"secret", "text/plain; charset=utf-8");
    let original = tool_result(&mut store, source, json!(vec![entry.clone(); 7]), json!({}));
    let HistoryQuery::ArtifactList(args) = list(source, None, 5) else {
        unreachable!()
    };
    let first = store.session_artifact_list(args, &|| Ok(())).unwrap();
    assert_eq!(first["artifacts"].as_array().unwrap().len(), 5);
    let cursor = first["next_cursor"].as_str().unwrap();
    tool_result(&mut store, source, json!([entry]), json!({}));
    let HistoryQuery::ArtifactList(args) = list(source, Some(cursor.into()), 5) else {
        unreachable!()
    };
    let rest = store.session_artifact_list(args, &|| Ok(())).unwrap();
    assert_eq!(rest["artifacts"].as_array().unwrap().len(), 2);
    assert_eq!(rest["artifacts"][0]["artifact_index"], 5);
    assert_eq!(rest["artifacts"][0]["event_id"], json!(original.event_id));
    assert_eq!(rest["has_more"], false);
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    for (key, value) in [
        ("session", json!(Uuid::new_v4())),
        ("workspace", json!(Uuid::new_v4())),
        ("head_digest", json!("0".repeat(64))),
        ("next_seq", json!("0")),
        ("artifact_index", json!(999)),
        ("version", json!(2)),
    ] {
        let mut c: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(cursor).unwrap()).unwrap();
        c[key] = value;
        let HistoryQuery::ArtifactList(args) = list(
            source,
            Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&c).unwrap())),
            5,
        ) else {
            unreachable!()
        };
        assert!(
            store.session_artifact_list(args, &|| Ok(())).is_err(),
            "{key}"
        );
    }
    let HistoryQuery::ArtifactList(args) = list(source, None, 5) else {
        unreachable!()
    };
    assert!(
        store
            .session_artifact_list(args, &|| Err(RpcError::new(CONFLICT, "cancelled")))
            .is_err()
    );
}

#[test]
fn session_artifact_transitive_provenance_preserves_both_permission_types() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let a = store.create_session(Uuid::new_v4(), "A").unwrap().id;
    let b = store.create_session(Uuid::new_v4(), "B").unwrap().id;
    let c = store.create_session(Uuid::new_v4(), "C").unwrap().id;
    let entry = artifact(&mut store, b"secret", "text/plain; charset=utf-8");
    tool_result(&mut store, a, json!([entry]), json!({}));
    let access = HistoryAccess::default();
    allow(&access, &store, b, a, ReadTarget::SessionArtifacts);
    read(&mut store, &access, b, Uuid::new_v4(), list(a, None, 5)).unwrap();
    committed(
        &mut store,
        draft(
            b,
            "model.response",
            json!({"purpose":"main","message":{"role":"assistant","content":"secret derived from artifact"}}),
        ),
    );
    allow(&access, &store, c, b, ReadTarget::SessionHistory);
    allow(&access, &store, c, a, ReadTarget::SessionHistory);
    assert!(read(&mut store, &access, c, Uuid::new_v4(), search(b)).is_err());
    assert!(store.history_dependencies(c).unwrap().is_empty());
    let artifacts = allow(&access, &store, c, a, ReadTarget::SessionArtifacts);
    let (body, _) = read(&mut store, &access, c, Uuid::new_v4(), search(b)).unwrap();
    assert_eq!(body["matches"].as_array().unwrap().len(), 1);
    let deps = store.history_dependencies(c).unwrap();
    assert_eq!(
        deps,
        [
            SourcePermission::history(b),
            SourcePermission::new(a, ReadTarget::SessionArtifacts)
        ]
        .into()
    );
    let workspace_id = store.get_session(c).unwrap().workspace_id;
    access
        .revoke(artifacts.created_by, artifacts.grant_id)
        .unwrap();
    assert!(access.check_consumer(workspace_id, c).is_err());
    assert!(read(&mut store, &access, c, Uuid::new_v4(), search(b)).is_err());
}

#[test]
fn session_artifact_provenance_reads_v1_but_rejects_unknown_or_ambiguous_v2() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let a = store.create_session(Uuid::new_v4(), "A").unwrap().id;
    let b = store.create_session(Uuid::new_v4(), "B").unwrap().id;
    let access = HistoryAccess::default();
    allow(&access, &store, b, a, ReadTarget::SessionHistory);
    let (_, audit) = read(
        &mut store,
        &access,
        b,
        Uuid::new_v4(),
        HistoryQuery::Sources,
    )
    .unwrap();
    for kind in [
        "legacy",
        "current_v3",
        "missing_permissions",
        "legacy_artifact",
        "duplicate",
        "different_source",
        "unknown_target",
        "future",
        "both_scopes",
    ] {
        let consumer = store.create_session(Uuid::new_v4(), kind).unwrap().id;
        let mut payload = audit.payload.clone();
        payload["consumer_session_id"] = json!(consumer);
        match kind {
            "legacy" => {
                payload["version"] = json!(1);
                payload
                    .as_object_mut()
                    .unwrap()
                    .remove("source_permissions");
            }
            "missing_permissions" => {
                payload
                    .as_object_mut()
                    .unwrap()
                    .remove("source_permissions");
            }
            "legacy_artifact" => {
                payload["version"] = json!(1);
                payload["method"] = json!("history.artifact.list");
                payload
                    .as_object_mut()
                    .unwrap()
                    .remove("source_permissions");
            }
            "duplicate" => {
                let p = payload["source_permissions"][0].clone();
                payload["source_permissions"]
                    .as_array_mut()
                    .unwrap()
                    .push(p);
            }
            "different_source" => {
                payload["source_permissions"][0]["session_id"] = json!(Uuid::new_v4())
            }
            "unknown_target" => payload["source_permissions"][0]["target"] = json!("all_assets"),
            "future" => payload["version"] = json!(u32::MAX),
            "current_v3" => payload["version"] = json!(3),
            "both_scopes" => {
                payload["source_permissions"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"session_id":a,"target":"session_artifacts"}));
                payload["grant_ids"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!(Uuid::new_v4()));
            }
            _ => unreachable!(),
        }
        committed(&mut store, draft(consumer, "audit.note", payload));
        let result = store.history_dependencies(consumer);
        if matches!(kind, "legacy" | "current_v3") {
            assert_eq!(result.unwrap(), [SourcePermission::history(a)].into());
        } else if kind == "both_scopes" {
            assert_eq!(
                result.unwrap(),
                [
                    SourcePermission::history(a),
                    SourcePermission::new(a, ReadTarget::SessionArtifacts)
                ]
                .into()
            );
        } else {
            assert!(result.is_err(), "{kind}");
        }
    }
    // Recovery never creates effective permissions from either audit version.
    let restored = HistoryAccess::default();
    restored
        .load_dependencies(
            store.get_session(b).unwrap().workspace_id,
            b,
            store.history_dependencies(b).unwrap(),
        )
        .unwrap();
    assert!(!restored.available(b));
    assert!(restored.has_dependencies(b));
    assert_ne!(store.history_dependencies(b).unwrap(), BTreeSet::new());
}

#[test]
fn pdf_preview_source_is_bound_to_the_primary_top_level_artifact() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store.create_session(Uuid::new_v4(), "PDF").unwrap().id;
    let other = store.create_session(Uuid::new_v4(), "other").unwrap().id;
    // Source admission only reads immutable bytes. The worker owns PDF parsing.
    let bytes = b"%PDF-1.4\nfixture";
    let entry = artifact(&mut store, bytes, "application/pdf");
    let expected_sha256 = entry["asset"]["sha256"].as_str().unwrap().to_owned();
    let mut args = PreviewArgs {
        preview_id: Uuid::new_v4(),
        session_id: session,
        event_id: Uuid::nil(),
        artifact_index: 0,
        expected_sha256: expected_sha256.clone(),
        page: 1,
    };
    let inspect = json!({
        "format":"pdf","source":{"path":"original.pdf","media_type":"application/pdf",
        "sha256":expected_sha256,"bytes":bytes.len()}
    });
    let write = json!({
        "format":"pdf","created":true,"sha256":expected_sha256,"size":bytes.len()
    });
    let mut oversized = entry.clone();
    oversized["asset"]["bytes"] = json!(MAX_SOURCE_BYTES + 1);
    let mut forged = inspect.clone();
    forged["source"]["sha256"] = json!("b".repeat(64));
    for (tool, effect, entries, result, accepted) in [
        (
            "document.inspect",
            "none",
            json!([entry]),
            inspect.clone(),
            true,
        ),
        (
            "document.write",
            "confirmed",
            json!([entry]),
            write.clone(),
            true,
        ),
        ("document.inspect", "none", json!([entry]), forged, false),
        (
            "document.inspect",
            "confirmed",
            json!([entry]),
            inspect.clone(),
            false,
        ),
        (
            "document.inspect",
            "none",
            json!([]),
            json!({"artifacts":[entry]}),
            false,
        ),
        (
            "document.inspect",
            "none",
            json!([oversized]),
            inspect,
            false,
        ),
        ("document.write", "none", json!([entry]), write, false),
        ("command.execute", "none", json!([entry]), json!({}), false),
    ] {
        let event = settled_tool_result(&mut store, session, tool, effect, entries, result);
        args.event_id = event.event_id;
        let read = store.read_preview_source(&args, PreviewKind::Pdf, &|| Ok(()));
        if accepted {
            let (format, read) = read.unwrap();
            assert_eq!(format, SourceFormat::Pdf);
            assert_eq!(read.as_slice(), bytes);
            args.session_id = other;
            assert_eq!(
                store
                    .read_preview_source(&args, PreviewKind::Pdf, &|| Ok(()))
                    .unwrap_err()
                    .code,
                NOT_FOUND
            );
            args.session_id = session;
            args.artifact_index = 1;
            assert_eq!(
                store
                    .read_preview_source(&args, PreviewKind::Pdf, &|| Ok(()))
                    .unwrap_err()
                    .code,
                NOT_FOUND
            );
            args.artifact_index = 0;
            args.expected_sha256 = "b".repeat(64);
            assert_eq!(
                store
                    .read_preview_source(&args, PreviewKind::Pdf, &|| Ok(()))
                    .unwrap_err()
                    .code,
                NOT_FOUND
            );
            args.expected_sha256.clone_from(&expected_sha256);
        } else {
            assert_eq!(read.unwrap_err().code, NOT_FOUND, "{tool} {effect}");
        }
    }
}

#[test]
fn office_preview_derives_format_from_the_saved_primary_artifact() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "Office preview")
        .unwrap()
        .id;
    for (name, mime, format) in [
        (
            "docx",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            SourceFormat::Docx,
        ),
        (
            "xlsx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            SourceFormat::Xlsx,
        ),
        (
            "pptx",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            SourceFormat::Pptx,
        ),
    ] {
        let original = name.as_bytes();
        let entry = artifact(&mut store, original, mime);
        let sha = entry["asset"]["sha256"].as_str().unwrap().to_owned();
        let inspect = json!({
            "format":name,"source":{"path":"original.office","media_type":mime,
            "sha256":sha,"bytes":original.len()}
        });
        let write = json!({
            "format":name,"path":"edited.office","created":true,"sha256":sha,"size":original.len()
        });
        let mut wrong_format = inspect.clone();
        wrong_format["format"] = json!("pdf");
        let mut wrong_source_mime = inspect.clone();
        wrong_source_mime["source"]["media_type"] = json!("application/pdf");
        let mut unconfirmed = write.clone();
        unconfirmed["created"] = json!(false);
        for (tool, effect, result, accepted) in [
            ("document.inspect", "none", inspect, true),
            ("document.write", "confirmed", write, true),
            ("document.inspect", "none", wrong_format, false),
            ("document.inspect", "none", wrong_source_mime, false),
            ("document.write", "confirmed", unconfirmed, false),
        ] {
            let event =
                settled_tool_result(&mut store, session, tool, effect, json!([entry]), result);
            let args = PreviewArgs {
                preview_id: Uuid::new_v4(),
                session_id: session,
                event_id: event.event_id,
                artifact_index: 0,
                expected_sha256: sha.clone(),
                page: 1,
            };
            let office = store.read_preview_source(&args, PreviewKind::Office, &|| Ok(()));
            if accepted {
                let (resolved, bytes) = office.unwrap();
                assert_eq!(resolved, format);
                assert_eq!(bytes.as_slice(), original);
                assert_eq!(
                    store
                        .read_preview_source(&args, PreviewKind::Pdf, &|| Ok(()))
                        .unwrap_err()
                        .code,
                    NOT_FOUND
                );
            } else {
                assert_eq!(office.unwrap_err().code, NOT_FOUND);
            }
        }
    }
}

#[test]
fn observation_artifact_witnesses_handle_results_before_intent_and_duplicates() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "witnesses")
        .unwrap()
        .id;
    for case in [
        "before_intent",
        "duplicate_intent",
        "duplicate_start",
        "first_result",
    ] {
        let (call, run, step, result) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let hash = "a".repeat(64);
        let intent = json!({"run_id":run,"step_id":step,"call_id":call,"plan_hash":hash,"plan":{"call_id":call,"name":"command.execute","plan_hash":hash}});
        let start = json!({"run_id":run,"step_id":step,"call_id":call,"plan_hash":hash});
        let intervening_result = json!({"call_id":call,"primary_result_event_id":Uuid::new_v4()});
        if case == "before_intent" {
            committed(
                &mut store,
                draft(session, "tool.result", intervening_result.clone()),
            );
        }
        committed(&mut store, draft(session, "tool.intent", intent.clone()));
        committed(&mut store, draft(session, "tool.started", start.clone()));
        match case {
            "duplicate_intent" => {
                committed(&mut store, draft(session, "tool.intent", intent));
            }
            "duplicate_start" => {
                committed(&mut store, draft(session, "tool.started", start));
            }
            "first_result" => {
                committed(
                    &mut store,
                    draft(session, "tool.result", intervening_result),
                );
            }
            _ => {}
        }
        let mut result_draft = draft(
            session,
            "tool.result",
            json!({"call_id":call,"primary_result_event_id":result}),
        );
        result_draft.event_id = result;
        let event = committed(&mut store, result_draft);
        let journal = store.observed_journal(session).unwrap();
        let observed = transcript_artifact_origins(&journal, &[&event]);
        assert_eq!(
            observed.get(&result).copied(),
            (case == "before_intent").then_some("command.execute"),
            "{case}"
        );
    }
}

#[test]
fn disk_usage_reads_only_the_captured_committed_prefix() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store.create_session(Uuid::new_v4(), "usage").unwrap().id;
    let first = store.put_asset(b"first request").unwrap();
    committed(
        &mut store,
        draft(
            session,
            "request.snapshot",
            json!({"request_body_asset":first}),
        ),
    );
    let path = data
        .join("sessions")
        .join(session.to_string())
        .join("events.jsonl");
    let before = fs::metadata(&path).unwrap().len();
    let captured = store.prepare_disk_usage(session).unwrap();
    let later = store.put_asset(b"second request").unwrap();
    committed(
        &mut store,
        draft(
            session,
            "request.snapshot",
            json!({"request_body_asset":later}),
        ),
    );
    let old = captured.measure(|| false).unwrap();
    assert_eq!(old["runtime_assets_complete"], true);
    assert_eq!(old["journal_bytes"], before);
    assert_eq!(old["scanned_journal_bytes"], before);
    assert_eq!(old["runtime_asset_bytes"], first.bytes);
    let all = store
        .prepare_disk_usage(session)
        .unwrap()
        .measure(|| false)
        .unwrap();
    assert_eq!(all["runtime_asset_bytes"], first.bytes + later.bytes);
    let mut calls = 0;
    let partial = store
        .prepare_disk_usage(session)
        .unwrap()
        .measure(|| {
            calls += 1;
            calls > 2
        })
        .unwrap();
    assert_eq!(partial["runtime_assets_complete"], false);
    assert_eq!(partial["scanned_journal_bytes"], before);
    assert_eq!(partial["runtime_asset_bytes"], first.bytes);
    assert_eq!(partial["journal_bytes"], all["journal_bytes"]);
    // This is a physical-size observation, including if a blob's length has changed.
    fs::write(store.asset_directory().join(&later.sha256), b"x").unwrap();
    let resized = store
        .prepare_disk_usage(session)
        .unwrap()
        .measure(|| false)
        .unwrap();
    assert_eq!(resized["runtime_asset_bytes"], first.bytes + 1);
    #[cfg(unix)]
    {
        let old = store.prepare_disk_usage(session).unwrap();
        let other = path.with_extension("previous");
        fs::rename(&path, &other).unwrap();
        fs::copy(other, &path).unwrap();
        assert!(old.measure(|| false).is_err());
    }
}

#[test]
fn independent_tool_asset_sources_survive_revoke_and_v36_reindex() {
    let (_root, data, workspace) = setup();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let a = store.create_session(Uuid::new_v4(), "source").unwrap().id;
    let b = store
        .create_session(Uuid::new_v4(), "independent")
        .unwrap()
        .id;
    let c = store.create_session(Uuid::new_v4(), "receiver").unwrap().id;
    let image_owner = store
        .create_session(Uuid::new_v4(), "independent original")
        .unwrap()
        .id;
    let png = crate::images::tests::png_bytes(2, 3, false);
    let asset = store.put_asset(&png).unwrap();
    let image = crate::images::LoadedImage {
        source: crate::images::InputImageSource::upload(Uuid::new_v4()),
        info: crate::images::inspect(&png).unwrap(),
        bytes: Arc::new(png),
    };
    let pending = store
        .prepare_loaded_attachment_input(
            image_owner,
            Uuid::new_v4(),
            "original",
            std::slice::from_ref(&image),
            &[],
        )
        .unwrap();
    store
        .persist_loaded_attachment_input(pending, &[image], &[])
        .unwrap();
    let item = json!([{"asset":asset,"media_type":"text/plain; charset=utf-8"}]);
    let empty = settled_tool_result(
        &mut store,
        a,
        "file.read",
        "none",
        json!([]),
        json!({"text":"small"}),
    );
    assert_eq!(
        session_artifacts::artifact_result_call(
            &empty.kind,
            empty.event_id,
            &empty.payload,
            &|r| store.read_asset(r)
        ),
        None
    );
    let one = tool_result(&mut store, a, item.clone(), json!({}));
    assert!(
        session_artifacts::artifact_result_call(&one.kind, one.event_id, &one.payload, &|r| store
            .read_asset(r))
        .is_some()
    );
    tool_result(&mut store, b, item.clone(), json!({}));
    tool_result(&mut store, b, item, json!({}));
    let key = json!({"kind":"tool_artifact","source_id":one.event_id,"ordinal":0});
    // Recreate the last released on-disk schema while retaining the original journals, inputs and CAS.
    crate::storage::legacy_schema::demote_schema_to(&store.db, 36, "PRAGMA user_version=36;")
        .unwrap();
    drop(store);
    let store = Storage::open(&data, &workspace).unwrap();
    assert_eq!(
        store.asset_grant_sources(a, None).unwrap()["items"][0]["source"],
        key
    );
    assert_eq!(
        store.asset_grant_sources(b, None).unwrap()["items"][0]["reference"],
        json!(asset)
    );
    let grant = store
        .create_asset_grant(
            a,
            c,
            serde_json::from_value(key).unwrap(),
            &asset.sha256,
            Uuid::new_v4(),
            &|| Ok(()),
        )
        .unwrap();
    assert_eq!(
        store
            .asset_grant(c, grant.grant_id)
            .unwrap()
            .asset
            .reference,
        asset
    );
    let usage = store
        .prepare_disk_usage(b)
        .unwrap()
        .measure(|| false)
        .unwrap();
    assert_eq!(usage["referenced_asset_count"], 1);
    assert_eq!(usage["referenced_asset_bytes"], asset.bytes);
    assert_eq!(
        store
            .prepare_disk_usage(c)
            .unwrap()
            .measure(|| false)
            .unwrap()["referenced_asset_bytes"],
        0
    );
    assert!(store.revoke_asset_grant(c, grant.grant_id).unwrap());
    assert!(store.asset_grant(c, grant.grant_id).is_err());
    assert!(store.check_input_document_asset_scope(b, &asset).is_ok());
    assert!(
        store
            .check_input_document_asset_scope(image_owner, &asset)
            .is_ok()
    );
    assert_eq!(
        store.asset_grant_sources(image_owner, None).unwrap()["items"],
        json!([])
    );
    assert_eq!(
        store
            .check_input_document_asset_scope(c, &asset)
            .unwrap_err()
            .code,
        NOT_FOUND
    );
}

#[test]
fn managed_pages_share_one_grant_but_its_persisted_dependency_cannot_be_delegated() {
    use crate::history_access::{
        ManagedReadArgs,
        managed_text::{ManagedTextRoute, ManagedTextSource},
    };
    let (_root, data, path) = setup();
    let mut store = Storage::open(&data, &path).unwrap();
    let info = store.create_session(Uuid::new_v4(), "receiver").unwrap();
    let other = store.create_session(Uuid::new_v4(), "other").unwrap().id;
    let body = "\u{1}".repeat(4096) + "好!xyz";
    let source = ManagedTextSource {
        receiving_workspace: info.workspace_id,
        receiving_session: info.id,
        source_workspace: Uuid::new_v4(),
        source_session: Uuid::new_v4(),
        file_read_event: Uuid::new_v4(),
        ordinal: 0,
        sha256: crate::compaction::digest(body.as_bytes()),
        bytes: body.len() as u64,
    };
    let id = Uuid::new_v4();
    let creator = Uuid::new_v4();
    let access = HistoryAccess::default();
    store
        .ensure_history_access_dependencies(&access, info.id)
        .unwrap();
    access
        .bind_managed_text(
            creator,
            source.clone(),
            ManagedTextRoute {
                socket: path.join("unused.sock"),
                host_pid: 1,
                owner: creator,
                operation_id: id,
                workspace_id: info.workspace_id,
            },
        )
        .unwrap();
    let frozen = access.freeze_history_grants(info.id).unwrap();
    for (recipient, grant) in [(info.id, Uuid::new_v4()), (other, id)] {
        let err = access
            .managed_page(&frozen, recipient, grant, 0, 3)
            .unwrap_err();
        assert_eq!(err.data.unwrap()["code"], "managed_text_unavailable");
    }
    let run = Uuid::new_v4();
    for (offset, end) in [
        (0, 4096),
        (4096, 4099),
        (4099, 4100),
        (4100, 4101),
        (4101, 4102),
        (4102, 4103),
    ] {
        let text = &body[offset..end];
        let next = (end < body.len()).then_some(end);
        let page = json!({"text":text,"offset":offset,"end":end,"next_offset":next,"has_more":next.is_some()});
        let context = ReadContext {
            consumer: info.id,
            run,
            step: Uuid::new_v4(),
            call: Uuid::new_v4(),
            query: HistoryQuery::ManagedPage(ManagedReadArgs {
                grant_id: id,
                offset,
                max_bytes: Some(end - offset),
            }),
        };
        let (returned, audit) = store
            .read_session_history_scoped(
                context,
                &access,
                Some(&frozen),
                None,
                Some((source.clone(), page.clone())),
                &|| Ok(()),
            )
            .unwrap();
        assert_eq!(returned, page);
        assert_eq!(audit.payload["version"], 7);
        assert_eq!(audit.payload["grant_ids"], json!([id]));
        if offset == 4099 {
            // Legacy whole-session tools retain their own allowance in this same run.
            for attempt in 0..5 {
                let query = ReadContext {
                    consumer: info.id,
                    run,
                    step: Uuid::new_v4(),
                    call: Uuid::new_v4(),
                    query: HistoryQuery::Sources,
                };
                let reply = store.read_session_history_scoped(
                    query,
                    &access,
                    Some(&frozen),
                    None,
                    None,
                    &|| Ok(()),
                );
                if attempt < 4 {
                    reply.unwrap();
                } else {
                    assert_eq!(
                        reply.unwrap_err().message,
                        "session history run quota exhausted"
                    );
                }
            }
        }
    }
    assert!(
        access.managed_sources(&frozen, info.id).unwrap()["sources"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let deps = store.history_dependencies(info.id).unwrap();
    assert_eq!(
        deps,
        BTreeSet::from([SourcePermission::ManagedText(source)])
    );
    assert!(
        access
            .load_dependencies(info.workspace_id, other, deps.clone())
            .is_err()
    );
    access.revoke_managed_text(creator, id);
    assert!(access.check_consumer(info.workspace_id, info.id).is_err());
    let reopened = HistoryAccess::default();
    reopened
        .load_dependencies(info.workspace_id, info.id, deps)
        .unwrap();
    assert!(reopened.check_consumer(info.workspace_id, info.id).is_err());
}
