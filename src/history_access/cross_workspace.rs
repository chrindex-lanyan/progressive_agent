//! Per-read manual authorizations for sources outside the consumer workspace.
use super::*;

#[cfg(test)]
#[path = "../../tests/unit/history_access_cross_workspace.rs"]
mod tests;

const MAX_CROSS_OPERATIONS_PER_CLIENT: usize = 128;

pub(super) struct IssuedGrant {
    workspace: Uuid,
    consumer: Uuid,
    permission: SourcePermission,
    grant_id: Uuid,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CrossReadAuthorization {
    pub(crate) source: SessionSource,
    pub(crate) grant_id: Uuid,
    pub(crate) operation_id: Uuid,
}

impl HistoryAccess {
    /// Core must validate the canonical source identity and explicit human
    /// confirmation before calling, retaining its client-registration guard.
    pub(crate) fn grant_cross_for(
        &self,
        creator: Uuid,
        workspace: Uuid,
        consumer: Uuid,
        permission: SourcePermission,
        operation_id: Uuid,
        prepared: u64,
    ) -> Result<HistoryGrant, RpcError> {
        self.grant_for_scope(
            creator,
            workspace,
            consumer,
            permission,
            Some(operation_id),
            prepared,
        )
    }

    pub(super) fn grant_for_scope(
        &self,
        creator: Uuid,
        workspace: Uuid,
        consumer: Uuid,
        permission: SourcePermission,
        operation_id: Option<Uuid>,
        prepared: u64,
    ) -> Result<HistoryGrant, RpcError> {
        let SourcePermission::Session(source) = &permission else {
            return Err(RpcError::invalid_params(
                "invalid session source permission",
            ));
        };
        if [creator, workspace, consumer, source.session_id]
            .iter()
            .any(Uuid::is_nil)
            || !permission.valid_for(workspace, consumer)
            || operation_id.is_some_and(|id| id.is_nil())
            || operation_id.is_some() != source.source_workspace_id.is_some()
        {
            return Err(RpcError::invalid_params(
                "invalid session history grant target",
            ));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        if prepared == u64::MAX
            || prepared != state.generation
            || state.fences.contains_key(&consumer)
            || state.fences.contains_key(&source.session_id)
        {
            return Err(denied("session_history_lifecycle_changed"));
        }

        if let Some(operation_id) = operation_id {
            let previous = state
                .cross_operations
                .get(&creator)
                .and_then(|ops| ops.get(&operation_id));
            if let Some(previous) = previous {
                if previous.workspace != workspace
                    || previous.consumer != consumer
                    || previous.permission != permission
                {
                    return Err(denied("cross_workspace_operation_conflict"));
                }
                // Repeating a manual confirmation never replenishes a spent
                // credit and never recreates a revoked/lifecycle-cleared Grant.
                return state
                    .grants
                    .iter()
                    .find(|g| g.grant_id == previous.grant_id)
                    .cloned()
                    .ok_or_else(|| denied("cross_workspace_operation_used"));
            }
            if state
                .cross_operations
                .get(&creator)
                .map_or(0, BTreeMap::len)
                >= MAX_CROSS_OPERATIONS_PER_CLIENT
            {
                return Err(denied("cross_workspace_confirmation_limit"));
            }
        }

        let existing = state.grants.iter().position(|g| {
            g.lifetime.is_none()
                && g.created_by == creator
                && g.workspace_id == workspace
                && g.consumer_session_id == consumer
                && g.permission() == permission
        });
        if operation_id.is_none()
            && let Some(index) = existing
        {
            return Ok(state.grants[index].clone());
        }
        if existing.is_none()
            && state
                .grants
                .iter()
                .filter(|g| g.lifetime.is_none() && g.created_by == creator)
                .count()
                >= MAX_GRANTS_PER_CLIENT
        {
            return Err(denied("session_history_grant_limit"));
        }
        let mut sources = self.active_sources(&state, workspace, consumer)?;
        sources.insert(permission.clone());
        if sources.len() > MAX_SOURCES_PER_CONSUMER {
            return Err(denied("session_history_source_limit"));
        }

        let grant = if let Some(index) = existing {
            if state.grants[index].read_operation_id.is_none() {
                state.grants[index].read_operation_id = operation_id;
                let renewed = state.grants[index].clone();
                state.record(&renewed, "read_authorized", creator.to_string());
            }
            // A second confirmation while one credit is pending is not a
            // credit bank. Its operation is still remembered as already used.
            state.grants[index].clone()
        } else {
            let grant = HistoryGrant {
                target: source.target,
                selected: source.selected.clone(),
                grant_id: Uuid::new_v4(),
                created_by: creator,
                workspace_id: workspace,
                consumer_session_id: consumer,
                source_session_id: source.session_id,
                source_workspace_id: source.source_workspace_id,
                read_operation_id: operation_id,
                lifetime: None,
                created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            };
            state.grants.push(grant.clone());
            state.record(&grant, "granted", creator.to_string());
            grant
        };
        if let Some(operation_id) = operation_id {
            state.cross_operations.entry(creator).or_default().insert(
                operation_id,
                IssuedGrant {
                    workspace,
                    consumer,
                    permission,
                    grant_id: grant.grant_id,
                },
            );
        }
        Ok(grant)
    }

    pub(crate) fn source_permission(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        source: Uuid,
        target: ReadTarget,
        frozen: Option<&FrozenHistoryGrants>,
        artifact: Option<&crate::storage::ReadSessionArtifact>,
    ) -> Result<SourcePermission, RpcError> {
        self.sources_scoped(workspace, consumer, target, frozen)?
            .into_iter()
            .filter(|permission| matches!(permission, SourcePermission::Session(p) if p.session_id == source
                && p.selected.as_ref().is_none_or(|item| artifact.is_some_and(|args|
                    item.source.source_id == args.event_id && usize::from(item.source.ordinal) == args.artifact_index
                        && item.expected_sha256 == args.expected_sha256))))
            .max_by_key(|p| matches!(p, SourcePermission::Session(s) if s.selected.is_some()))
            .ok_or_else(|| denied("session_history_grant_required"))
    }

    /// Check before private provenance or content I/O, without adding
    /// dependencies or spending any authorizations.
    pub(crate) fn check_history_sources(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        sources: &BTreeSet<SourcePermission>,
        content: bool,
        frozen: Option<&FrozenHistoryGrants>,
    ) -> Result<(), RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let (mut grants, _) = self.check_operation(&state, workspace, consumer, sources, None)?;
        Self::select_history_grants(&state, workspace, consumer, &mut grants, content, frozen)?;
        Ok(())
    }

    /// Caller already holds Storage. Keep the final check, audit and dependency
    /// update together so concurrent admissions cannot alter the checked union.
    /// The audit closure must not acquire Storage or HistoryAccess again.
    pub(crate) fn commit_history_read<T>(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        sources: &BTreeSet<SourcePermission>,
        content: bool,
        frozen: Option<&FrozenHistoryGrants>,
        audit: impl FnOnce(Vec<AccessGrant>, Vec<CrossReadAuthorization>) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let (mut grants, merged) =
            self.check_operation(&state, workspace, consumer, sources, None)?;
        // Check all credits before spending any. A later audit failure
        // does not refund them; the operator must confirm another read.
        let pending =
            Self::select_history_grants(&state, workspace, consumer, &mut grants, content, frozen)?;
        let mut used = Vec::with_capacity(pending.len());
        for (index, authorization) in pending {
            let before = state.grants[index].clone();
            state.grants[index].read_operation_id = None;
            state.record(&before, "read_consumed", before.created_by.to_string());
            used.push(authorization);
        }
        let receipt = audit(grants, used)?;
        state.dependencies.insert(consumer, merged);
        Ok(receipt)
    }

    // check_operation verifies existing dependencies as well, but returns
    // only the grants in this read's closure for scoped selection.
    fn select_history_grants(
        state: &State,
        workspace: Uuid,
        consumer: Uuid,
        grants: &mut [AccessGrant],
        content: bool,
        frozen: Option<&FrozenHistoryGrants>,
    ) -> Result<Vec<(usize, CrossReadAuthorization)>, RpcError> {
        let mut pending = Vec::new();
        for admitted in grants {
            let SourcePermission::Session(source) = &admitted.source else {
                continue;
            };
            let needs_credit = content && source.source_workspace_id.is_some();
            if frozen.is_none() && !needs_credit {
                continue;
            }
            // Multiple creators can grant the same source. Select a current
            // matching credit, rather than the first exhausted Grant.
            let (index, grant) = state
                .grants
                .iter()
                .enumerate()
                .find(|(_, g)| {
                    g.workspace_id == workspace
                        && g.consumer_session_id == consumer
                        && g.permission() == admitted.source
                        && frozen.is_none_or(|scope| scope.contains(g))
                        && (!needs_credit || g.read_operation_id.is_some())
                })
                .ok_or_else(|| {
                    denied(if needs_credit {
                        "cross_workspace_manual_authorization_required"
                    } else {
                        "session_history_grant_required"
                    })
                })?;
            admitted.grant_id = grant.grant_id;
            if needs_credit && let Some(operation_id) = grant.read_operation_id {
                pending.push((
                    index,
                    CrossReadAuthorization {
                        source: source.clone(),
                        grant_id: grant.grant_id,
                        operation_id,
                    },
                ));
            }
        }
        Ok(pending)
    }
}
