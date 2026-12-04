use super::*;
use crate::history_access::{
    HistoryAccess, HistoryQuery, ReadContext, ReadTarget, SourcePermission,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::collections::BTreeSet;

struct Fixture {
    _root: TempDir,
    data: PathBuf,
    current_path: PathBuf,
    foreign_path: PathBuf,
    workspace: Uuid,
    foreign: Uuid,
    consumer: Uuid,
    source: Uuid,
    event: Uuid,
    creator: Uuid,
    store: Storage,
    access: HistoryAccess,
}
fn message(store: &mut Storage, session: Uuid, text: &str) -> JournalEvent {
    committed(
        store,
        draft(
            session,
            "user.message",
            json!({
                "input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),"injected_at":now_timestamp(),
                "message":{"role":"user","content":text}
            }),
        ),
    )
}
fn search(source: Uuid, cursor: Option<&str>) -> HistoryQuery {
    HistoryQuery::Search(serde_json::from_value(json!({"session_id":source,"query":"secret","limit":1,"snippet_bytes":64,"cursor":cursor})).unwrap())
}
fn read(
    store: &mut Storage,
    access: &HistoryAccess,
    consumer: Uuid,
    query: HistoryQuery,
) -> std::result::Result<(Value, JournalEvent), RpcError> {
    store.read_session_history(
        ReadContext {
            consumer,
            run: Uuid::new_v4(),
            step: Uuid::new_v4(),
            call: Uuid::new_v4(),
            query,
        },
        access,
        &|| Ok(()),
    )
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let foreign_path = root.path().join("source-workspace");
        let current_path = root.path().join("consumer-workspace");
        fs::create_dir(&foreign_path).unwrap();
        fs::create_dir(&current_path).unwrap();
        let mut origin = Storage::open(&data, &foreign_path).unwrap();
        let foreign = origin.workspace_id;
        let source = origin
            .create_session(Uuid::new_v4(), "foreign visible source")
            .unwrap()
            .id;
        let event = message(&mut origin, source, "secret α first; secret second").event_id;
        drop(origin);
        let mut store = Storage::open(&data, &current_path).unwrap();
        let workspace = store.workspace_id;
        let consumer = store.create_session(Uuid::new_v4(), "consumer").unwrap().id;
        let access = HistoryAccess::default();
        access
            .load_dependencies(workspace, consumer, BTreeSet::new())
            .unwrap();
        Self {
            _root: root,
            data,
            current_path,
            foreign_path,
            workspace,
            foreign,
            consumer,
            source,
            event,
            creator: Uuid::new_v4(),
            store,
            access,
        }
    }
    fn allow(
        &self,
        source: Uuid,
        target: ReadTarget,
        operation: Uuid,
    ) -> crate::history_access::HistoryGrant {
        self.store
            .validate_history_grant_source(source, self.foreign)
            .unwrap();
        self.access
            .grant_cross_for(
                self.creator,
                self.workspace,
                self.consumer,
                SourcePermission::in_workspace(source, target, self.foreign, self.workspace),
                operation,
                self.access.prepare_generation().unwrap(),
            )
            .unwrap()
    }
    fn read(
        &mut self,
        query: HistoryQuery,
    ) -> std::result::Result<(Value, JournalEvent), RpcError> {
        read(&mut self.store, &self.access, self.consumer, query)
    }
    fn pending(&self, grant: Uuid) -> bool {
        self.access
            .snapshot_for(self.creator, ReadTarget::SessionHistory)
            .unwrap()["grants"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["grant_id"] == grant.to_string())
            .is_some_and(|g| g["read_operation_id"].is_string())
    }
}

#[test]
fn cross_workspace_history_read_preserves_public_scope_and_requires_manual_renewal_for_each_page() {
    let mut f = Fixture::new();
    assert!(f.read(search(f.source, None)).is_err());
    let operation = Uuid::new_v4();
    let grant = f.allow(f.source, ReadTarget::SessionHistory, operation);
    let (sources, metadata_audit) = f.read(HistoryQuery::Sources).unwrap();
    assert_eq!(sources["sources"][0]["workspace_id"], json!(f.foreign));
    assert_eq!(sources["local_candidates"], json!([]));
    assert_eq!(metadata_audit.payload["version"], 4);
    assert_eq!(
        metadata_audit.payload["cross_read_authorizations"],
        json!([])
    );
    assert!(f.pending(grant.grant_id));
    let (page, audit) = f.read(search(f.source, None)).unwrap();
    assert_eq!(page["matches"][0]["session_id"], json!(f.source));
    assert_eq!(audit.payload["version"], 4);
    assert_eq!(
        audit.payload["cross_read_authorizations"][0]["operation_id"],
        json!(operation)
    );
    let cursor = page["next_cursor"].as_str().unwrap().to_owned();
    assert!(!f.pending(grant.grant_id));
    assert!(f.read(search(f.source, Some(&cursor))).is_err());
    assert_eq!(
        f.allow(f.source, ReadTarget::SessionHistory, operation)
            .read_operation_id,
        None
    );
    f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
    let (next, _) = f.read(search(f.source, Some(&cursor))).unwrap();
    assert!(
        next["matches"][0]["match_start"].as_u64().unwrap()
            > page["matches"][0]["match_start"].as_u64().unwrap()
    );
    assert!(f.store.get_session(f.source).is_err());
    assert!(f.store.session_metadata(f.source).is_err());
    assert!(
        f.store
            .session_search(
                serde_json::from_value(json!({"session_id":f.source,"query":"secret"})).unwrap()
            )
            .is_err()
    );
    assert!(
        f.store
            .session_event_get(
                serde_json::from_value(json!({"session_id":f.source,"event_id":f.event})).unwrap()
            )
            .is_err()
    );
    let current = f
        .store
        .workspace_history_search(serde_json::from_value(json!({"query":"secret"})).unwrap())
        .unwrap();
    assert!(current["matches"].as_array().unwrap().is_empty());
    f.access.check_consumer(f.workspace, f.consumer).unwrap();
    f.access.revoke(f.creator, grant.grant_id).unwrap();
    assert!(f.access.check_consumer(f.workspace, f.consumer).is_err());
}

#[test]
fn cross_workspace_history_cursor_fingerprint_and_wrong_source_never_spend_authorization() {
    let mut f = Fixture::new();
    let grant = f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
    let (page, _) = f.read(search(f.source, None)).unwrap();
    f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
    let mut cursor: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(page["next_cursor"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    cursor["workspace_id"] = json!(f.workspace);
    let forged = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).unwrap());
    assert!(f.read(search(f.source, Some(&forged))).is_err());
    assert!(f.pending(grant.grant_id));
    let wrong = HistoryQuery::Event(
        serde_json::from_value(
            json!({"session_id":f.source,"event_id":f.event,"expected_text_sha256":"0".repeat(64)}),
        )
        .unwrap(),
    );
    assert!(f.read(wrong).is_err());
    assert!(f.pending(grant.grant_id));
    assert!(f.read(search(Uuid::new_v4(), None)).is_err());
    assert!(f.pending(grant.grant_id));
    let exact=HistoryQuery::Event(serde_json::from_value(json!({"session_id":f.source,"event_id":f.event,"expected_text_sha256":page["matches"][0]["text_sha256"]})).unwrap());
    let (text, audit) = f.read(exact).unwrap();
    assert_eq!(text["text"], "secret α first; secret second");
    assert_eq!(
        audit.payload["cross_read_authorizations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(!f.pending(grant.grant_id));
}

#[test]
fn cross_workspace_history_imports_relative_provenance_with_canonical_source_workspace() {
    let mut f = Fixture::new();
    drop(f.store);
    let mut origin = Storage::open(&f.data, &f.foreign_path).unwrap();
    let indirect = origin
        .create_session(Uuid::new_v4(), "indirect")
        .unwrap()
        .id;
    message(&mut origin, indirect, "secret indirect");
    let origin_access = HistoryAccess::default();
    origin_access
        .load_dependencies(f.foreign, f.source, BTreeSet::new())
        .unwrap();
    origin_access
        .grant(
            Uuid::new_v4(),
            f.foreign,
            f.source,
            indirect,
            origin_access.prepare_generation().unwrap(),
        )
        .unwrap();
    let (_, old_audit) = read(
        &mut origin,
        &origin_access,
        f.source,
        search(indirect, None),
    )
    .unwrap();
    assert_eq!(old_audit.payload["version"], 2);
    drop(origin);
    f.store = Storage::open(&f.data, &f.current_path).unwrap();
    let direct = f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
    assert!(f.read(search(f.source, None)).is_err());
    assert!(f.pending(direct.grant_id));
    f.allow(indirect, ReadTarget::SessionHistory, Uuid::new_v4());
    let (_, audit) = f.read(search(f.source, None)).unwrap();
    assert_eq!(
        audit.payload["cross_read_authorizations"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let dependencies = f.store.history_dependencies(f.consumer).unwrap();
    assert_eq!(
        dependencies,
        [
            SourcePermission::in_workspace(
                f.source,
                ReadTarget::SessionHistory,
                f.foreign,
                f.workspace
            ),
            SourcePermission::in_workspace(
                indirect,
                ReadTarget::SessionHistory,
                f.foreign,
                f.workspace
            ),
        ]
        .into()
    );
    assert!(
        dependencies
            .iter()
            .all(SourcePermission::is_cross_workspace)
    );
}

#[test]
fn cross_workspace_history_same_workspace_intermediate_cannot_reuse_spent_foreign_credit() {
    let mut f = Fixture::new();
    let foreign = f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
    f.read(search(f.source, None)).unwrap();
    let intermediary = f
        .store
        .create_session(Uuid::new_v4(), "same workspace intermediary")
        .unwrap()
        .id;
    message(&mut f.store, intermediary, "secret derived view");
    f.access
        .load_dependencies(f.workspace, intermediary, BTreeSet::new())
        .unwrap();
    f.access
        .grant_cross_for(
            f.creator,
            f.workspace,
            intermediary,
            SourcePermission::in_workspace(
                f.source,
                ReadTarget::SessionHistory,
                f.foreign,
                f.workspace,
            ),
            Uuid::new_v4(),
            f.access.prepare_generation().unwrap(),
        )
        .unwrap();
    read(
        &mut f.store,
        &f.access,
        intermediary,
        search(f.source, None),
    )
    .unwrap();
    f.access
        .grant(
            f.creator,
            f.workspace,
            f.consumer,
            intermediary,
            f.access.prepare_generation().unwrap(),
        )
        .unwrap();
    assert!(f.read(search(intermediary, None)).is_err());
    assert!(!f.pending(foreign.grant_id));
    f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
    let (_, audit) = f.read(search(intermediary, None)).unwrap();
    assert_eq!(
        audit.payload["cross_read_authorizations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        audit.payload["cross_read_authorizations"][0]["source"]["session_id"],
        json!(f.source)
    );
    assert!(!f.pending(foreign.grant_id));
}

#[test]
fn cross_workspace_failed_audit_does_not_admit_history_or_refund_credit() {
    let mut f = Fixture::new();
    let grant = f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
    // Fail at the actual journal receipt, after final authorization consumed the credit.
    f.store
        .db
        .execute_batch(
            "CREATE TEMP TRIGGER reject_history_audit BEFORE INSERT ON event_index
         BEGIN SELECT RAISE(ABORT, 'fixture history audit failure'); END;",
        )
        .unwrap();
    let error = f.read(search(f.source, None)).unwrap_err();
    assert_eq!(error.code, STORAGE_ERROR);
    assert_eq!(error.data.unwrap()["certainty"], "unknown");
    assert!(f.store.is_poisoned());
    assert!(!f.pending(grant.grant_id));
    f.access.revoke(f.creator, grant.grant_id).unwrap();
    f.access
        .check_consumer(f.workspace, f.consumer)
        .expect("failed audit must not leave a dependency on the revoked source");
    assert!(!f.access.has_dependencies(f.consumer));
}

#[test]
fn cross_workspace_history_recovery_restores_dependencies_without_grants_or_credits() {
    let mut f = Fixture::new();
    f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
    f.read(search(f.source, None)).unwrap();
    let dependencies = f.store.history_dependencies(f.consumer).unwrap();
    drop(f.store);
    f.store = Storage::open(&f.data, &f.current_path).unwrap();
    f.access = HistoryAccess::default();
    f.access
        .load_dependencies(
            f.workspace,
            f.consumer,
            f.store.history_dependencies(f.consumer).unwrap(),
        )
        .unwrap();
    assert_eq!(
        f.store.history_dependencies(f.consumer).unwrap(),
        dependencies
    );
    assert!(f.access.check_consumer(f.workspace, f.consumer).is_err());
    assert!(f.read(search(f.source, None)).is_err());
    f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
    f.read(search(f.source, None)).unwrap();
    assert!(f.read(search(f.source, None)).is_err());
}

#[test]
fn cross_workspace_history_canonical_lifecycle_refuses_a_stale_in_memory_grant() {
    for deleted in [false, true] {
        let mut f = Fixture::new();
        let grant = f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
        drop(f.store);
        let mut origin = Storage::open(&f.data, &f.foreign_path).unwrap();
        origin
            .apply_session_action(
                f.source,
                Uuid::new_v4(),
                if deleted {
                    SessionAction::Delete
                } else {
                    SessionAction::Archive
                },
            )
            .unwrap();
        drop(origin);
        f.store = Storage::open(&f.data, &f.current_path).unwrap();
        assert!(
            f.store
                .validate_history_grant_source(f.source, f.foreign)
                .is_err()
        );
        assert!(f.read(search(f.source, None)).is_err());
        assert!(f.pending(grant.grant_id));
        assert!(f.store.history_dependencies(f.consumer).unwrap().is_empty());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn cross_workspace_history_source_workspace_archive_denies_new_content() {
    let mut f = Fixture::new();
    f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
    drop(f.store);
    let mut origin = Storage::open(&f.data, &f.foreign_path).unwrap();
    let args = WorkspaceActionArgs {
        workspace_id: f.foreign,
        operation_id: Uuid::new_v4(),
        expected_revision: origin.workspace_info().unwrap()["revision"]
            .as_u64()
            .unwrap(),
        confirm: true,
    };
    let transition = origin.change_workspace(args, true, "operator").unwrap();
    if let Some(guard) = transition.guard {
        guard.finish().unwrap();
    }
    assert_eq!(
        origin.session_metadata(f.source).unwrap().lifecycle,
        SessionLifecycle::Active
    );
    drop(origin);
    f.store = Storage::open(&f.data, &f.current_path).unwrap();
    assert!(
        f.store
            .validate_history_grant_source(f.source, f.foreign)
            .is_err()
    );
    assert!(f.read(search(f.source, None)).is_err());
}

#[test]
fn cross_workspace_history_v4_rejects_missing_ambiguous_or_downgraded_authorizations() {
    for mutation in 0..7 {
        let mut f = Fixture::new();
        f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
        let (_, audit) = f.read(search(f.source, None)).unwrap();
        let mut invalid = audit.payload;
        match mutation {
            0 => {
                invalid
                    .as_object_mut()
                    .unwrap()
                    .remove("cross_read_authorizations");
            }
            1 => invalid["cross_read_authorizations"] = json!([]),
            2 => invalid["cross_read_authorizations"][0]["operation_id"] = json!(Uuid::nil()),
            3 => invalid["cross_read_authorizations"][0]["grant_id"] = json!(Uuid::new_v4()),
            4 => {
                invalid["cross_read_authorizations"][0]["source"]["source_workspace_id"] =
                    json!(Uuid::new_v4())
            }
            5 => {
                let duplicate = invalid["cross_read_authorizations"][0].clone();
                invalid["cross_read_authorizations"]
                    .as_array_mut()
                    .unwrap()
                    .push(duplicate);
            }
            6 => {
                invalid["version"] = json!(3);
                invalid
                    .as_object_mut()
                    .unwrap()
                    .remove("cross_read_authorizations");
            }
            _ => unreachable!(),
        }
        committed(&mut f.store, draft(f.consumer, "audit.note", invalid));
        assert!(
            f.store.history_dependencies(f.consumer).is_err(),
            "mutation {mutation}"
        );
        assert!(
            f.read(search(f.source, None)).is_err(),
            "mutation {mutation}"
        );
    }
}

#[test]
fn cross_workspace_history_artifact_scope_and_each_fragment_require_separate_manual_authorization()
{
    use super::session_artifact_tests::{artifact, tool_result};
    let mut f = Fixture::new();
    drop(f.store);
    let mut origin = Storage::open(&f.data, &f.foreign_path).unwrap();
    let entry = artifact(
        &mut origin,
        "foreign 工具产物".as_bytes(),
        "text/plain; charset=utf-8",
    );
    let event = tool_result(&mut origin, f.source, json!([entry]), json!({}));
    drop(origin);
    f.store = Storage::open(&f.data, &f.current_path).unwrap();
    f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
    let source = f.source;
    let list = || {
        HistoryQuery::ArtifactList(
            serde_json::from_value(json!({"session_id":source,"limit":5})).unwrap(),
        )
    };
    assert!(f.read(list()).is_err());
    f.allow(f.source, ReadTarget::SessionArtifacts, Uuid::new_v4());
    let (page, audit) = f.read(list()).unwrap();
    assert_eq!(
        audit.payload["cross_read_authorizations"][0]["source"]["target"],
        "session_artifacts"
    );
    let item = &page["artifacts"][0];
    let get = || {
        HistoryQuery::ArtifactGet(serde_json::from_value(json!({"session_id":source,"event_id":event.event_id,"artifact_index":0,"expected_sha256":item["sha256"],"max_bytes":4096})).unwrap())
    };
    assert!(f.read(get()).is_err());
    f.allow(f.source, ReadTarget::SessionArtifacts, Uuid::new_v4());
    let (body, _) = f.read(get()).unwrap();
    assert_eq!(body["text"], "foreign 工具产物");
}

#[test]
fn cross_workspace_history_assets_use_exact_source_directory_without_current_workspace_fallback() {
    for corrupt in [false, true] {
        let mut f = Fixture::new();
        let text = "secret 外部消息 α\n".repeat(3000);
        let bytes = serde_json::to_vec(&json!({"role":"user","content":text})).unwrap();
        drop(f.store);
        let mut origin = Storage::open(&f.data, &f.foreign_path).unwrap();
        let asset = origin.put_asset(&bytes).unwrap();
        let event = committed(
            &mut origin,
            draft(
                f.source,
                "user.message",
                json!({
                    "input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),"injected_at":now_timestamp(),"message_asset":asset
                }),
            ),
        );
        drop(origin);
        f.store = Storage::open(&f.data, &f.current_path).unwrap();
        let local = f.store.put_asset(&bytes).unwrap();
        assert_eq!(local.sha256, asset.sha256);
        let grant = f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
        let source = f.source;
        let get = || {
            HistoryQuery::Event(
                serde_json::from_value(json!({
                    "session_id":source,"event_id":event.event_id,"max_bytes":512
                }))
                .unwrap(),
            )
        };
        let (body, _) = f.read(get()).unwrap();
        assert!(
            body["text"]
                .as_str()
                .unwrap()
                .starts_with("secret 外部消息 α")
        );
        f.allow(f.source, ReadTarget::SessionHistory, Uuid::new_v4());
        let origin_asset = f
            .data
            .join("assets")
            .join(f.foreign.to_string())
            .join(&asset.sha256);
        if corrupt {
            let mut invalid = bytes.clone();
            invalid[0] = b'!';
            fs::write(&origin_asset, invalid).unwrap();
        } else {
            fs::remove_file(&origin_asset).unwrap();
        }
        assert!(f.read(get()).is_err(), "corrupt={corrupt}");
        assert!(f.pending(grant.grant_id));
        assert_eq!(f.store.read_asset(&local).unwrap(), bytes);
    }
}
