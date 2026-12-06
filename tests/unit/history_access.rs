use super::*;

#[test]
fn session_artifact_grants_keep_targets_distinct_through_revoke_and_lifecycle() {
    let access = Arc::new(HistoryAccess::default());
    let [client, workspace, consumer, source] = std::array::from_fn(|_| Uuid::new_v4());
    let history = grant(&access, client, workspace, consumer, source);
    let permission = SourcePermission::new(source, ReadTarget::SessionArtifacts);
    let artifact = access
        .grant_for(
            client,
            workspace,
            consumer,
            permission.clone(),
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    assert_ne!(artifact.grant_id, history.grant_id);
    assert_eq!(
        access
            .grant_for(
                client,
                workspace,
                consumer,
                permission.clone(),
                access.prepare_generation().unwrap()
            )
            .unwrap()
            .grant_id,
        artifact.grant_id
    );
    for target in [ReadTarget::SessionHistory, ReadTarget::SessionArtifacts] {
        let snapshot = access.snapshot_for(client, target).unwrap();
        assert_eq!(snapshot["grants"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["history"]["events"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["grants"][0]["target"], json!(target));
    }
    access
        .load_dependencies(workspace, consumer, BTreeSet::new())
        .unwrap();
    access
        .admit_sources(
            workspace,
            consumer,
            &[SourcePermission::history(source), permission.clone()].into(),
        )
        .unwrap();
    access.revoke(client, artifact.grant_id).unwrap();
    assert!(access.available(consumer));
    assert!(!access.available_for(consumer, ReadTarget::SessionArtifacts));
    assert!(access.check_consumer(workspace, consumer).is_err());
    access
        .grant_for(
            client,
            workspace,
            consumer,
            permission.clone(),
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    access.check_consumer(workspace, consumer).unwrap();
    let mut fence = access.fence(source).unwrap();
    assert!(!access.available(consumer));
    assert!(!access.available_for(consumer, ReadTarget::SessionArtifacts));
    assert_eq!(fence.commit().unwrap().len(), 2);
    drop(fence);
    assert!(access.check_consumer(workspace, consumer).is_err());
    for target in [ReadTarget::SessionHistory, ReadTarget::SessionArtifacts] {
        assert_eq!(
            access.snapshot_for(client, target).unwrap()["history"]["events"][0]["actor"],
            "core:session_lifecycle"
        );
    }
}

#[test]
fn session_artifact_and_history_permissions_share_bounded_consumer_capacity() {
    let access = HistoryAccess::default();
    let [workspace, consumer] = std::array::from_fn(|_| Uuid::new_v4());
    for _ in 0..16 {
        let source = Uuid::new_v4();
        for target in [ReadTarget::SessionHistory, ReadTarget::SessionArtifacts] {
            access
                .grant_for(
                    Uuid::new_v4(),
                    workspace,
                    consumer,
                    SourcePermission::new(source, target),
                    access.prepare_generation().unwrap(),
                )
                .unwrap();
        }
    }
    assert!(
        access
            .grant_for(
                Uuid::new_v4(),
                workspace,
                consumer,
                SourcePermission::history(Uuid::new_v4()),
                access.prepare_generation().unwrap()
            )
            .is_err()
    );
}

fn grant(
    access: &HistoryAccess,
    client: Uuid,
    workspace: Uuid,
    consumer: Uuid,
    source: Uuid,
) -> HistoryGrant {
    access
        .grant(
            client,
            workspace,
            consumer,
            source,
            access.prepare_generation().unwrap(),
        )
        .unwrap()
}

#[test]
fn session_history_grants_bind_creator_consumer_source_workspace_and_expire() {
    let access = HistoryAccess::default();
    let [client, other, workspace, consumer, source] = std::array::from_fn(|_| Uuid::new_v4());
    let first = grant(&access, client, workspace, consumer, source);
    assert_eq!(
        grant(&access, client, workspace, consumer, source).grant_id,
        first.grant_id
    );
    assert_eq!(
        access.snapshot(client).unwrap()["history"]["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(access.revoke(other, first.grant_id).is_err());
    assert_eq!(access.snapshot(other).unwrap()["grants"], json!([]));
    for (w, c, s) in [
        (other, consumer, source),
        (workspace, other, source),
        (workspace, consumer, other),
    ] {
        assert!(
            access
                .admit_sources(w, c, &[s].map(SourcePermission::history).into())
                .is_err()
        );
    }
    access
        .load_dependencies(workspace, consumer, BTreeSet::new())
        .unwrap();
    access
        .admit_sources(
            workspace,
            consumer,
            &[SourcePermission::history(source)].into(),
        )
        .unwrap();
    access.check_consumer(workspace, consumer).unwrap();
    access.clear_client(client);
    assert!(!access.available(consumer));
    assert!(access.has_dependencies(consumer));
    assert!(access.check_consumer(workspace, consumer).is_err());
    assert_eq!(
        access.snapshot(client).unwrap()["history"]["events"],
        json!([])
    );
    grant(&access, client, workspace, consumer, source);
    access.check_consumer(workspace, consumer).unwrap();
    assert!(
        access
            .load_dependencies(other, consumer, BTreeSet::new())
            .is_err()
    );
}

#[test]
fn session_history_composite_admission_requires_simultaneous_grants() {
    let access = HistoryAccess::default();
    let [client, workspace, consumer, a, b] = std::array::from_fn(|_| Uuid::new_v4());
    let ga = grant(&access, client, workspace, consumer, a);
    assert!(
        access
            .admit_sources(
                workspace,
                consumer,
                &[a, b].map(SourcePermission::history).into()
            )
            .is_err()
    );
    assert!(!access.has_dependencies(consumer));
    grant(&access, client, workspace, consumer, b);
    access.revoke(client, ga.grant_id).unwrap();
    assert!(
        access
            .admit_sources(
                workspace,
                consumer,
                &[a, b].map(SourcePermission::history).into()
            )
            .is_err()
    );
    grant(&access, client, workspace, consumer, a);
    assert_eq!(
        access
            .admit_sources(
                workspace,
                consumer,
                &[a, b].map(SourcePermission::history).into()
            )
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn session_history_lifecycle_fences_invalidate_queued_preflight_and_revoke_on_commit() {
    let access = Arc::new(HistoryAccess::default());
    let [client, workspace, consumer, source] = std::array::from_fn(|_| Uuid::new_v4());
    grant(&access, client, workspace, consumer, source);
    let before = access.prepare_generation().unwrap();
    let mut fence = access.fence(source).unwrap();
    assert!(!access.available(consumer));
    assert!(
        access
            .grant(client, workspace, consumer, source, before)
            .is_err()
    );
    assert!(
        access
            .admit_sources(
                workspace,
                consumer,
                &[SourcePermission::history(source)].into()
            )
            .is_err()
    );
    assert_eq!(fence.commit().unwrap().len(), 1);
    drop(fence);
    assert!(!access.available(consumer));
    assert!(
        access
            .grant(client, workspace, consumer, source, before)
            .is_err()
    );
    grant(&access, client, workspace, consumer, source);
    let failed = access.fence(source).unwrap();
    drop(failed);
    assert!(
        access.available(consumer),
        "failed lifecycle preserves existing authority"
    );
}

#[test]
fn session_history_records_are_bounded_and_never_restore_authority() {
    let access = HistoryAccess::default();
    let [client, workspace, consumer, source] = std::array::from_fn(|_| Uuid::new_v4());
    for _ in 0..70 {
        let g = grant(&access, client, workspace, consumer, source);
        access.revoke(client, g.grant_id).unwrap();
    }
    let snapshot = access.snapshot(client).unwrap();
    assert_eq!(
        snapshot["history"]["events"].as_array().unwrap().len(),
        HISTORY_LIMIT
    );
    assert_eq!(snapshot["history"]["truncated"], true);
    access
        .load_dependencies(
            workspace,
            consumer,
            [SourcePermission::history(source)].into(),
        )
        .unwrap();
    assert!(access.check_loaded_consumer(consumer).is_err());
    let other = Uuid::new_v4();
    for _ in 0..MAX_GRANTS_PER_CLIENT {
        grant(&access, client, workspace, other, Uuid::new_v4());
    }
    assert!(
        access
            .grant(
                client,
                workspace,
                other,
                Uuid::new_v4(),
                access.prepare_generation().unwrap()
            )
            .is_err()
    );
}

#[test]
fn model_input_document_requires_discovery_and_current_item_authority() {
    let access = HistoryAccess::default();
    let [creator, workspace, consumer, source, document] = std::array::from_fn(|_| Uuid::new_v4());
    let digest = "a".repeat(64);
    let permission: SourcePermission = serde_json::from_value(serde_json::json!({
        "target":"session_artifacts","session_id":source,"selected":{
            "source":{"kind":"input_document","document_id":document},
            "expected_sha256":digest,"format":"pdf"}}))
    .unwrap();
    let grant = access
        .grant_for(
            creator,
            workspace,
            consumer,
            permission.clone(),
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    access
        .load_dependencies(workspace, consumer, Default::default())
        .unwrap();
    assert!(
        access
            .discovered_document(consumer, document)
            .unwrap()
            .is_none()
    );
    access
        .load_dependencies(workspace, consumer, [permission].into())
        .unwrap();
    assert_eq!(
        access.discovered_document(consumer, document).unwrap(),
        Some((source, digest))
    );
    assert!(
        access
            .discovered_document(consumer, Uuid::new_v4())
            .unwrap()
            .is_none()
    );
    access.revoke(creator, grant.grant_id).unwrap();
    assert!(access.discovered_document(consumer, document).is_err());
}
