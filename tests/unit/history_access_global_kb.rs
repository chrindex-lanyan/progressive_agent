use super::*;

fn source() -> GlobalKbSource {
    GlobalKbSource {
        global_scope_id: Uuid::new_v4(),
    }
}

#[test]
fn global_kb_write_requires_only_write_grant_and_revocation_preserves_implicit_read() {
    let access = HistoryAccess::default();
    let [client, workspace, consumer] = std::array::from_fn(|_| Uuid::new_v4());
    let source = source();
    access
        .load_dependencies(workspace, consumer, BTreeSet::new())
        .unwrap();
    let writer = access
        .grant_model_global_kb_write(
            client,
            workspace,
            consumer,
            source.clone(),
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    assert!(access.model_global_kb_available(consumer));
    assert!(access.model_global_kb_write_available(consumer));
    access
        .with_model_global_kb_write(workspace, consumer, source.clone(), |read, write| {
            assert_eq!(read.grant_id, source.global_scope_id);
            assert_eq!(write, writer.grant_id);
            Ok(())
        })
        .unwrap();
    access
        .revoke_model_global_kb(client, writer.grant_id)
        .unwrap();
    assert!(access.model_global_kb_available(consumer));
    assert!(!access.model_global_kb_write_available(consumer));
    access.check_consumer(workspace, consumer).unwrap();
    access
        .with_model_global_kb_read(workspace, consumer, source.clone(), |_| Ok(()))
        .unwrap();
    assert!(
        access
            .with_model_global_kb_write::<()>(workspace, consumer, source, |_, _| panic!(
                "revoked write reached worker"
            ))
            .is_err()
    );
}

#[test]
fn global_kb_write_grants_bind_creator_and_implicit_read_checks_consumer() {
    let access = HistoryAccess::default();
    let [client, other, workspace, consumer] = std::array::from_fn(|_| Uuid::new_v4());
    let source = source();
    let global_scope_id = source.global_scope_id;
    let permission = SourcePermission::GlobalKb(source.clone());
    assert!(access.model_global_kb_available(consumer));
    assert!(
        access
            .admit_sources(workspace, consumer, &[permission.clone()].into())
            .is_ok()
    );
    let grant = access
        .grant_model_global_kb_write(
            client,
            workspace,
            consumer,
            source.clone(),
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    assert_eq!(
        access
            .grant_model_global_kb_write(
                client,
                workspace,
                consumer,
                source.clone(),
                access.prepare_generation().unwrap()
            )
            .unwrap()
            .grant_id,
        grant.grant_id
    );
    access
        .load_dependencies(workspace, consumer, BTreeSet::new())
        .unwrap();
    assert!(
        access
            .with_model_global_kb_read(Uuid::new_v4(), consumer, source.clone(), |_| Ok(()))
            .is_err()
    );
    assert!(
        access
            .with_model_global_kb_read(workspace, Uuid::new_v4(), source.clone(), |_| Ok(()))
            .is_err()
    );
    assert!(
        access
            .revoke_model_global_kb(other, grant.grant_id)
            .is_err()
    );
    assert_eq!(
        access.snapshot_model_global_kb(other).unwrap()["grants"],
        json!([])
    );
    access
        .with_model_global_kb_read(workspace, consumer, source, |admitted| {
            assert_eq!(admitted.grant_id, global_scope_id);
            Ok(())
        })
        .unwrap();
    access
        .revoke_model_global_kb(client, grant.grant_id)
        .unwrap();
    access.check_consumer(workspace, consumer).unwrap();
    assert!(access.has_dependencies(consumer));
    assert!(
        serde_json::from_value::<SourcePermission>(
            json!({"global_scope_id":Uuid::new_v4(),"session_id":consumer})
        )
        .unwrap_err()
        .is_data()
    );
}

#[test]
fn global_kb_lifecycle_clears_write_grants_but_restart_can_read() {
    let access = Arc::new(HistoryAccess::default());
    let [client, workspace, consumer] = std::array::from_fn(|_| Uuid::new_v4());
    let source = source();
    let generation = access.prepare_generation().unwrap();
    let mut fence = access.fence(consumer).unwrap();
    assert!(
        access
            .grant_model_global_kb_write(client, workspace, consumer, source.clone(), generation)
            .is_err()
    );
    fence.commit().unwrap();
    drop(fence);
    assert!(
        access
            .grant_model_global_kb_write(client, workspace, consumer, source.clone(), generation)
            .is_err()
    );
    access
        .grant_model_global_kb_write(
            client,
            workspace,
            consumer,
            source.clone(),
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let required = BTreeSet::from([SourcePermission::GlobalKb(source.clone())]);
    access
        .load_dependencies(workspace, consumer, required.clone())
        .unwrap();
    access.check_consumer(workspace, consumer).unwrap();
    access.clear_client(client);
    assert!(!access.model_global_kb_write_available(consumer));
    let recovered = HistoryAccess::default();
    recovered
        .load_dependencies(workspace, consumer, required)
        .unwrap();
    recovered.check_consumer(workspace, consumer).unwrap();
    assert!(!recovered.model_global_kb_write_available(consumer));
    access
        .grant_model_global_kb_write(
            client,
            workspace,
            consumer,
            source,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let mut fence = access.fence(consumer).unwrap();
    fence.commit().unwrap();
    drop(fence);
    assert!(!access.model_global_kb_write_available(consumer));
    assert!(!access.model_global_kb_write_available(consumer));
    assert_eq!(
        access.snapshot_model_global_kb(client).unwrap()["history"]["events"][0]["actor"],
        "core:session_lifecycle"
    );
}

#[test]
fn global_kb_limits_and_history_stay_bounded_and_do_not_authorize() {
    let access = HistoryAccess::default();
    let [client, workspace, consumer] = std::array::from_fn(|_| Uuid::new_v4());
    let source = source();
    for _ in 0..MAX_GRANTS_PER_CLIENT {
        access
            .grant_model_global_kb_write(
                client,
                workspace,
                Uuid::new_v4(),
                source.clone(),
                access.prepare_generation().unwrap(),
            )
            .unwrap();
    }
    let error = access
        .grant_model_global_kb_write(
            client,
            workspace,
            consumer,
            source.clone(),
            access.prepare_generation().unwrap(),
        )
        .unwrap_err();
    assert_eq!(error.data.unwrap()["code"], "kb_model_grant_limit");
    access.clear_client(client);
    for _ in 0..70 {
        let grant = access
            .grant_model_global_kb_write(
                client,
                workspace,
                consumer,
                source.clone(),
                access.prepare_generation().unwrap(),
            )
            .unwrap();
        access
            .revoke_model_global_kb(client, grant.grant_id)
            .unwrap();
    }
    let snapshot = access.snapshot_model_global_kb(client).unwrap();
    assert_eq!(snapshot["grants"], json!([]));
    assert_eq!(
        snapshot["history"]["events"].as_array().unwrap().len(),
        HISTORY_LIMIT
    );
    assert_eq!(snapshot["history"]["truncated"], true);
    assert!(access.model_global_kb_available(consumer));
}

#[test]
fn global_kb_write_serializes_revoke_through_its_audit_boundary() {
    let access = Arc::new(HistoryAccess::default());
    let [client, workspace, consumer] = std::array::from_fn(|_| Uuid::new_v4());
    let source = source();
    let grant = access
        .grant_model_global_kb_write(
            client,
            workspace,
            consumer,
            source.clone(),
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    access
        .load_dependencies(workspace, consumer, BTreeSet::new())
        .unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let reader = access.clone();
    let read = std::thread::spawn(move || {
        reader
            .with_model_global_kb_write(workspace, consumer, source, |_, _| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
            .unwrap()
    });
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let revoker = access.clone();
    let revoke = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        revoker
            .revoke_model_global_kb(client, grant.grant_id)
            .unwrap();
        done_tx.send(()).unwrap();
    });
    started_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    assert!(
        done_rx
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_err()
    );
    release_tx.send(()).unwrap();
    read.join().unwrap();
    revoke.join().unwrap();
    done_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();
    assert!(!access.model_global_kb_write_available(consumer));
    access.check_consumer(workspace, consumer).unwrap();
}
