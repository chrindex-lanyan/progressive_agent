use super::*;

// Simulate a successful audit so the registry tests exercise the production
// check/consume/commit boundary without needing a Storage fixture.
fn finish_content_read(
    access: &HistoryAccess,
    workspace: Uuid,
    consumer: Uuid,
    sources: &BTreeSet<SourcePermission>,
) -> Result<(Vec<AccessGrant>, Vec<CrossReadAuthorization>), RpcError> {
    access.commit_history_read(workspace, consumer, sources, true, None, |grants, used| {
        Ok((grants, used))
    })
}

struct Fixture {
    access: Arc<HistoryAccess>,
    creator: Uuid,
    workspace: Uuid,
    foreign: Uuid,
    consumer: Uuid,
    source: Uuid,
}
impl Fixture {
    fn new() -> Self {
        let f = Self {
            access: Arc::new(HistoryAccess::default()),
            creator: Uuid::new_v4(),
            workspace: Uuid::new_v4(),
            foreign: Uuid::new_v4(),
            consumer: Uuid::new_v4(),
            source: Uuid::new_v4(),
        };
        f.access
            .load_dependencies(f.workspace, f.consumer, BTreeSet::new())
            .unwrap();
        f
    }
    fn permission(&self) -> SourcePermission {
        SourcePermission::in_workspace(
            self.source,
            ReadTarget::SessionHistory,
            self.foreign,
            self.workspace,
        )
    }
    fn sources(&self) -> BTreeSet<SourcePermission> {
        [self.permission()].into()
    }
    fn allow(&self, operation: Uuid) -> HistoryGrant {
        self.access
            .grant_cross_for(
                self.creator,
                self.workspace,
                self.consumer,
                self.permission(),
                operation,
                self.access.prepare_generation().unwrap(),
            )
            .unwrap()
    }
}

#[test]
fn cross_workspace_grant_each_content_read_needs_manual_credit_but_context_remains_revocable() {
    let f = Fixture::new();
    assert!(
        f.access
            .check_history_sources(f.workspace, f.consumer, &f.sources(), true, None)
            .is_err()
    );
    let operation = Uuid::new_v4();
    let grant = f.allow(operation);
    assert_eq!(grant.read_operation_id, Some(operation));
    f.access
        .check_history_sources(f.workspace, f.consumer, &f.sources(), true, None)
        .unwrap();
    assert!(!f.access.has_dependencies(f.consumer));
    let (admitted, spent) =
        finish_content_read(&f.access, f.workspace, f.consumer, &f.sources()).unwrap();
    assert_eq!(admitted[0].grant_id, grant.grant_id);
    assert_eq!(spent.len(), 1);
    assert_eq!(spent[0].operation_id, operation);
    assert_eq!(spent[0].source.source_workspace_id, Some(f.foreign));
    assert!(
        f.access
            .check_history_sources(f.workspace, f.consumer, &f.sources(), true, None)
            .is_err()
    );
    f.access.check_consumer(f.workspace, f.consumer).unwrap();
    let replay = f.allow(operation);
    assert_eq!(replay.grant_id, grant.grant_id);
    assert_eq!(replay.read_operation_id, None);

    let renewal = Uuid::new_v4();
    let next = f.allow(renewal);
    assert_eq!(next.grant_id, grant.grant_id);
    assert_eq!(next.read_operation_id, Some(renewal));
    f.access.revoke(f.creator, grant.grant_id).unwrap();
    assert!(f.access.check_consumer(f.workspace, f.consumer).is_err());
    assert!(
        f.access
            .grant_cross_for(
                f.creator,
                f.workspace,
                f.consumer,
                f.permission(),
                renewal,
                f.access.prepare_generation().unwrap()
            )
            .is_err()
    );
    assert!(
        f.access.snapshot(f.creator).unwrap()["grants"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn frozen_cross_workspace_grants_allow_renewal_but_not_replacement() {
    let f = Fixture::new();
    let first_operation = Uuid::new_v4();
    let first = f.allow(first_operation);
    let frozen = f.access.freeze_history_grants(f.consumer).unwrap();
    let sources = f.sources();
    let read = |scope: &FrozenHistoryGrants| {
        f.access.commit_history_read(
            f.workspace,
            f.consumer,
            &sources,
            true,
            Some(scope),
            |grants, used| Ok((grants, used)),
        )
    };
    let list = |scope: &FrozenHistoryGrants| {
        f.access
            .sources_scoped(
                f.workspace,
                f.consumer,
                ReadTarget::SessionHistory,
                Some(scope),
            )
            .unwrap()
    };

    assert!(frozen.has_history());
    assert!(frozen.has_history_source(f.source));
    assert_eq!(read(&frozen).unwrap().1[0].operation_id, first_operation);
    assert!(read(&frozen).is_err());
    assert_eq!(list(&frozen), vec![f.permission()]);
    let renewed_operation = Uuid::new_v4();
    assert_eq!(f.allow(renewed_operation).grant_id, first.grant_id);
    assert_eq!(read(&frozen).unwrap().1[0].operation_id, renewed_operation);

    f.access.revoke(f.creator, first.grant_id).unwrap();
    let replacement_operation = Uuid::new_v4();
    let replacement = f.allow(replacement_operation);
    assert_ne!(first.grant_id, replacement.grant_id);
    // Earlier dependencies can still pass generic checks, but cannot give
    // this Step new admissions under an ID absent from its snapshot.
    f.access.check_consumer(f.workspace, f.consumer).unwrap();
    assert!(list(&frozen).is_empty());
    for content in [false, true] {
        assert!(
            f.access
                .check_history_sources(f.workspace, f.consumer, &sources, content, Some(&frozen))
                .is_err()
        );
    }
    assert!(read(&frozen).is_err());
    let next = f.access.freeze_history_grants(f.consumer).unwrap();
    let (grants, used) = read(&next).unwrap();
    assert_eq!(grants[0].grant_id, replacement.grant_id);
    assert_eq!(used[0].operation_id, replacement_operation);
}

#[test]
fn cross_workspace_grant_all_transitive_credits_are_checked_before_any_are_spent() {
    let f = Fixture::new();
    let second = SourcePermission::in_workspace(
        Uuid::new_v4(),
        ReadTarget::SessionArtifacts,
        Uuid::new_v4(),
        f.workspace,
    );
    f.allow(Uuid::new_v4());
    let root_only = f.access.freeze_history_grants(f.consumer).unwrap();
    let second_operation = Uuid::new_v4();
    let second_grant = f
        .access
        .grant_cross_for(
            f.creator,
            f.workspace,
            f.consumer,
            second.clone(),
            second_operation,
            f.access.prepare_generation().unwrap(),
        )
        .unwrap();
    let both = [f.permission(), second].into();
    let read_both = |scope: &FrozenHistoryGrants| {
        f.access.commit_history_read(
            f.workspace,
            f.consumer,
            &both,
            true,
            Some(scope),
            |grants, used| Ok((grants, used)),
        )
    };
    // An available credit for a late transitive source is not sufficient.
    assert!(read_both(&root_only).is_err());
    assert!(!f.access.has_dependencies(f.consumer));
    let both_captured = f.access.freeze_history_grants(f.consumer).unwrap();
    // The denied attempt must not have spent the root's credit.
    finish_content_read(&f.access, f.workspace, f.consumer, &f.sources()).unwrap();
    assert!(read_both(&both_captured).is_err());
    assert_eq!(
        f.access
            .state
            .lock()
            .unwrap()
            .grants
            .iter()
            .find(|g| g.grant_id == second_grant.grant_id)
            .unwrap()
            .read_operation_id,
        Some(second_operation)
    );
    f.allow(Uuid::new_v4());
    let (_, spent) = read_both(&both_captured).unwrap();
    assert_eq!(spent.len(), 2);
    assert!(
        f.access
            .state
            .lock()
            .unwrap()
            .grants
            .iter()
            .all(|g| g.read_operation_id.is_none())
    );
}

#[test]
fn cross_workspace_grant_pending_confirmations_do_not_stack_and_replays_cannot_refill() {
    let f = Fixture::new();
    let first = Uuid::new_v4();
    let redundant = Uuid::new_v4();
    f.allow(first);
    assert_eq!(f.allow(redundant).read_operation_id, Some(first));
    finish_content_read(&f.access, f.workspace, f.consumer, &f.sources()).unwrap();
    assert_eq!(f.allow(redundant).read_operation_id, None);
    assert!(
        f.access
            .grant_cross_for(
                f.creator,
                f.workspace,
                f.consumer,
                SourcePermission::in_workspace(
                    f.source,
                    ReadTarget::SessionArtifacts,
                    f.foreign,
                    f.workspace
                ),
                first,
                f.access.prepare_generation().unwrap()
            )
            .is_err()
    );
    for _ in 2..MAX_CROSS_OPERATIONS_PER_CLIENT {
        f.allow(Uuid::new_v4());
    }
    assert!(
        f.access
            .grant_cross_for(
                f.creator,
                f.workspace,
                f.consumer,
                f.permission(),
                Uuid::new_v4(),
                f.access.prepare_generation().unwrap()
            )
            .is_err()
    );
    assert_eq!(
        f.access.state.lock().unwrap().cross_operations[&f.creator].len(),
        MAX_CROSS_OPERATIONS_PER_CLIENT
    );
    f.access.clear_client(f.creator);
    assert!(
        !f.access
            .state
            .lock()
            .unwrap()
            .cross_operations
            .contains_key(&f.creator)
    );
    assert!(f.access.check_consumer(f.workspace, f.consumer).is_err());
}

#[test]
fn cross_workspace_grant_concurrent_reads_spend_exactly_one_credit() {
    let f = Fixture::new();
    f.allow(Uuid::new_v4());
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let access = f.access.clone();
            let barrier = barrier.clone();
            let workspace = f.workspace;
            let consumer = f.consumer;
            let sources = f.sources();
            std::thread::spawn(move || {
                barrier.wait();
                finish_content_read(&access, workspace, consumer, &sources).is_ok()
            })
        })
        .collect();
    barrier.wait();
    assert_eq!(
        workers
            .into_iter()
            .map(|worker| usize::from(worker.join().unwrap()))
            .sum::<usize>(),
        1
    );
    let snapshot = f.access.snapshot(f.creator).unwrap();
    assert_eq!(
        snapshot["history"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["action"] == "read_consumed")
            .count(),
        1
    );
}

#[test]
fn cross_workspace_grant_uses_an_available_creator_and_never_lends_between_scopes() {
    let f = Fixture::new();
    let first = f.allow(Uuid::new_v4());
    finish_content_read(&f.access, f.workspace, f.consumer, &f.sources()).unwrap();
    let other_creator = Uuid::new_v4();
    let other = f
        .access
        .grant_cross_for(
            other_creator,
            f.workspace,
            f.consumer,
            f.permission(),
            Uuid::new_v4(),
            f.access.prepare_generation().unwrap(),
        )
        .unwrap();
    let (admitted, _) =
        finish_content_read(&f.access, f.workspace, f.consumer, &f.sources()).unwrap();
    assert_eq!(admitted[0].grant_id, other.grant_id);
    assert_ne!(admitted[0].grant_id, first.grant_id);
    let artifact = [SourcePermission::in_workspace(
        f.source,
        ReadTarget::SessionArtifacts,
        f.foreign,
        f.workspace,
    )]
    .into();
    assert!(
        f.access
            .check_history_sources(f.workspace, f.consumer, &artifact, true, None)
            .is_err()
    );
    let different_workspace = [SourcePermission::in_workspace(
        f.source,
        ReadTarget::SessionHistory,
        Uuid::new_v4(),
        f.workspace,
    )]
    .into();
    assert!(
        f.access
            .admit_sources(f.workspace, f.consumer, &different_workspace)
            .is_err()
    );
    assert!(
        f.access
            .grant_for(
                f.creator,
                f.workspace,
                f.consumer,
                f.permission(),
                f.access.prepare_generation().unwrap()
            )
            .is_err()
    );
}

#[test]
fn cross_workspace_grant_lifecycle_fences_and_clear_never_restore_authorization() {
    let f = Fixture::new();
    let grant = f.allow(Uuid::new_v4());
    finish_content_read(&f.access, f.workspace, f.consumer, &f.sources()).unwrap();
    f.allow(Uuid::new_v4());
    let old_generation = f.access.prepare_generation().unwrap();
    let mut fence = f.access.fence(f.source).unwrap();
    assert!(finish_content_read(&f.access, f.workspace, f.consumer, &f.sources()).is_err());
    assert!(
        f.access
            .grant_cross_for(
                f.creator,
                f.workspace,
                f.consumer,
                f.permission(),
                Uuid::new_v4(),
                old_generation
            )
            .is_err()
    );
    assert_eq!(fence.commit().unwrap().len(), 1);
    drop(fence);
    assert!(f.access.check_consumer(f.workspace, f.consumer).is_err());
    assert!(
        f.access
            .state
            .lock()
            .unwrap()
            .grants
            .iter()
            .all(|g| g.grant_id != grant.grant_id)
    );
    f.allow(Uuid::new_v4());
    f.access.clear();
    let state = f.access.state.lock().unwrap();
    assert!(state.grants.is_empty() && state.cross_operations.is_empty());
    assert!(!state.dependencies[&f.consumer].is_empty());
}

#[test]
fn cross_workspace_grant_rebases_relative_sources_and_rejects_noncanonical_scope() {
    let f = Fixture::new();
    let relative = SourcePermission::new(f.source, ReadTarget::SessionHistory);
    let imported = relative.rebase(f.foreign, f.workspace);
    assert_eq!(imported, f.permission());
    assert_eq!(imported.rebase(f.workspace, f.foreign), relative);
    for permission in [
        SourcePermission::in_workspace(
            f.source,
            ReadTarget::SessionHistory,
            Uuid::nil(),
            f.workspace,
        ),
        SourcePermission::in_workspace(
            f.consumer,
            ReadTarget::SessionHistory,
            f.foreign,
            f.workspace,
        ),
        relative,
    ] {
        assert!(
            f.access
                .grant_cross_for(
                    f.creator,
                    f.workspace,
                    f.consumer,
                    permission,
                    Uuid::new_v4(),
                    f.access.prepare_generation().unwrap()
                )
                .is_err()
        );
    }
    assert!(f.access.state.lock().unwrap().grants.is_empty());
}
