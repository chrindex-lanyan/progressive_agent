//! Session-main global KB access: implicit read, explicit proposal write.
use super::*;

pub(crate) const MODEL_KB_TARGET: &str = "model_global_kb";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GlobalKbSource {
    pub(crate) global_scope_id: Uuid,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ModelKbGrant {
    pub(crate) grant_id: Uuid,
    pub(crate) target: &'static str,
    pub(crate) scope: &'static str,
    pub(crate) created_by: Uuid,
    pub(crate) workspace_id: Uuid,
    pub(crate) consumer_session_id: Uuid,
    pub(crate) source: GlobalKbSource,
    pub(crate) created_at: String,
}

#[derive(Clone, Serialize)]
struct ModelKbChange {
    event_id: Uuid,
    action: &'static str,
    occurred_at: String,
    actor: String,
    grant: ModelKbGrant,
}

#[derive(Default)]
struct ModelKbChanges {
    events: std::collections::VecDeque<ModelKbChange>,
    truncated: bool,
}

#[derive(Default)]
pub(super) struct ModelKbState {
    grants: Vec<ModelKbGrant>,
    changes: BTreeMap<Uuid, ModelKbChanges>,
}

fn kb_denied(code: &'static str) -> RpcError {
    RpcError::new(
        wire::CONFLICT,
        "main-model global KB authority is unavailable",
    )
    .with_data(json!({"section":"grant","target":MODEL_KB_TARGET,"code":code}))
}

impl ModelKbState {
    fn record(&mut self, grant: &ModelKbGrant, action: &'static str, actor: String) {
        let history = self.changes.entry(grant.created_by).or_default();
        if history.events.len() == HISTORY_LIMIT {
            history.events.pop_front();
            history.truncated = true;
        }
        history.events.push_back(ModelKbChange {
            event_id: Uuid::new_v4(),
            action,
            occurred_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            actor,
            grant: grant.clone(),
        });
    }

    fn matching_scope(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        source: &GlobalKbSource,
        scope: &str,
    ) -> Result<&ModelKbGrant, RpcError> {
        self.grants
            .iter()
            .find(|grant| {
                grant.scope == scope
                    && grant.workspace_id == workspace
                    && grant.consumer_session_id == consumer
                    && grant.source == *source
            })
            .ok_or_else(|| kb_denied("kb_model_grant_required"))
    }

    pub(super) fn sources(&self, workspace: Uuid, consumer: Uuid) -> BTreeSet<SourcePermission> {
        self.grants
            .iter()
            .filter(|grant| {
                grant.scope == "read"
                    && grant.workspace_id == workspace
                    && grant.consumer_session_id == consumer
            })
            .map(|grant| SourcePermission::GlobalKb(grant.source.clone()))
            .collect()
    }

    pub(super) fn clear_client(&mut self, creator: Uuid) {
        self.grants.retain(|grant| grant.created_by != creator);
        self.changes.remove(&creator);
    }

    pub(super) fn clear(&mut self) {
        self.grants.clear();
        self.changes.clear();
    }

    pub(super) fn clear_session(&mut self, session: Uuid) -> Vec<ModelKbGrant> {
        let removed = self
            .grants
            .iter()
            .filter(|g| g.consumer_session_id == session)
            .cloned()
            .collect::<Vec<_>>();
        self.grants.retain(|g| g.consumer_session_id != session);
        for grant in &removed {
            self.record(grant, "revoked", "core:session_lifecycle".into());
        }
        removed
    }
}

impl HistoryAccess {
    /// Core validates the active workspace/session before acquiring its client
    /// guard. Generation and fence checks reject intervening lifecycle changes.
    pub(crate) fn grant_model_global_kb(
        &self,
        creator: Uuid,
        workspace: Uuid,
        consumer: Uuid,
        source: GlobalKbSource,
        generation: u64,
    ) -> Result<ModelKbGrant, RpcError> {
        self.grant_model_global_kb_scope(creator, workspace, consumer, source, generation, "read")
    }

    pub(crate) fn grant_model_global_kb_write(
        &self,
        creator: Uuid,
        workspace: Uuid,
        consumer: Uuid,
        source: GlobalKbSource,
        generation: u64,
    ) -> Result<ModelKbGrant, RpcError> {
        self.grant_model_global_kb_scope(creator, workspace, consumer, source, generation, "write")
    }

    fn grant_model_global_kb_scope(
        &self,
        creator: Uuid,
        workspace: Uuid,
        consumer: Uuid,
        source: GlobalKbSource,
        generation: u64,
        scope: &'static str,
    ) -> Result<ModelKbGrant, RpcError> {
        if [creator, workspace, consumer, source.global_scope_id]
            .iter()
            .any(Uuid::is_nil)
        {
            return Err(RpcError::invalid_params(
                "global KB grant identities must be non-nil",
            ));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| kb_denied("grant_registry_unavailable"))?;
        if generation == u64::MAX
            || state.generation != generation
            || state.fences.contains_key(&consumer)
        {
            return Err(kb_denied("kb_model_lifecycle_changed"));
        }
        if let Some(existing) = state.model_kb.grants.iter().find(|g| {
            g.scope == scope
                && g.created_by == creator
                && g.workspace_id == workspace
                && g.consumer_session_id == consumer
                && g.source == source
        }) {
            return Ok(existing.clone());
        }
        if state
            .model_kb
            .grants
            .iter()
            .filter(|g| g.created_by == creator)
            .count()
            >= MAX_GRANTS_PER_CLIENT
        {
            return Err(kb_denied("kb_model_grant_limit"));
        }
        let mut sources = self.active_sources(&state, workspace, consumer)?;
        if scope == "read" {
            sources.insert(SourcePermission::GlobalKb(source.clone()));
        }
        if sources.len() > MAX_SOURCES_PER_CONSUMER {
            return Err(kb_denied("session_history_source_limit"));
        }
        let grant = ModelKbGrant {
            grant_id: Uuid::new_v4(),
            target: MODEL_KB_TARGET,
            scope,
            created_by: creator,
            workspace_id: workspace,
            consumer_session_id: consumer,
            source,
            created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        };
        state
            .model_kb
            .record(&grant, "granted", creator.to_string());
        state.model_kb.grants.push(grant.clone());
        Ok(grant)
    }

    pub(crate) fn model_global_kb_available(&self, consumer: Uuid) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| !state.fences.contains_key(&consumer))
    }

    pub(crate) fn model_global_kb_write_available(&self, consumer: Uuid) -> bool {
        self.state.lock().is_ok_and(|state| {
            !state.fences.contains_key(&consumer)
                && state
                    .model_kb
                    .grants
                    .iter()
                    .any(|g| g.scope == "write" && g.consumer_session_id == consumer)
        })
    }

    pub(crate) fn snapshot_model_global_kb(
        &self,
        creator: Uuid,
    ) -> Result<serde_json::Value, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| kb_denied("grant_registry_unavailable"))?;
        let grants = state
            .model_kb
            .grants
            .iter()
            .filter(|g| g.created_by == creator)
            .collect::<Vec<_>>();
        let history = state.model_kb.changes.get(&creator);
        let events = history
            .into_iter()
            .flat_map(|h| h.events.iter().rev())
            .collect::<Vec<_>>();
        Ok(
            json!({"grants":grants,"history":{"version":1,"retention":"current_client_memory",
            "limit":HISTORY_LIMIT,"truncated":history.is_some_and(|h|h.truncated),"events":events}}),
        )
    }

    pub(crate) fn revoke_model_global_kb(
        &self,
        creator: Uuid,
        id: Uuid,
    ) -> Result<ModelKbGrant, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| kb_denied("grant_registry_unavailable"))?;
        let index = state
            .model_kb
            .grants
            .iter()
            .position(|g| g.created_by == creator && g.grant_id == id)
            .ok_or_else(|| kb_denied("kb_model_grant_not_found"))?;
        let grant = state.model_kb.grants.remove(index);
        state
            .model_kb
            .record(&grant, "revoked", creator.to_string());
        drop(state);
        self.notify_model_global_kb(&grant);
        Ok(grant)
    }

    pub(super) fn notify_model_global_kb(&self, grant: &ModelKbGrant) {
        if let Some(sender) = &self.notifications {
            let _ = sender.send(wire::CoreEvent {
                client_ref: grant.created_by,
                event: wire::notification("grant.revoked", json!({"grant_id":grant.grant_id,
                    "scope":grant.scope,"target":MODEL_KB_TARGET,"consumer_session_id":grant.consumer_session_id})),
            });
        }
    }

    /// Caller holds Storage before this registry lock, matching provenance
    /// loading's lock order. The bounded read and durable audit stay ordered
    /// with revoke; no closure may acquire another Storage or HistoryAccess lock.
    pub(crate) fn with_model_global_kb_read<T>(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        source: GlobalKbSource,
        work: impl FnOnce(&AccessGrant) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        self.with_model_global_kb_access(workspace, consumer, source, false, |grant, _| work(grant))
    }

    pub(crate) fn with_model_global_kb_write<T>(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        source: GlobalKbSource,
        work: impl FnOnce(&AccessGrant, Uuid) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        self.with_model_global_kb_access(workspace, consumer, source, true, |grant, write| {
            work(grant, write.expect("write grant checked"))
        })
    }

    fn with_model_global_kb_access<T>(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        source: GlobalKbSource,
        write: bool,
        work: impl FnOnce(&AccessGrant, Option<Uuid>) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| kb_denied("grant_registry_unavailable"))?;
        if state.loaded.get(&consumer) != Some(&workspace) {
            return Err(kb_denied("session_history_provenance_unloaded"));
        }
        if state.fences.contains_key(&consumer) {
            return Err(kb_denied("kb_model_lifecycle_changed"));
        }
        let writer = if write {
            Some(
                state
                    .model_kb
                    .matching_scope(workspace, consumer, &source, "write")?
                    .grant_id,
            )
        } else {
            None
        };
        let permission = SourcePermission::GlobalKb(source);
        let mut merged = state
            .dependencies
            .get(&consumer)
            .cloned()
            .unwrap_or_default();
        merged.insert(permission.clone());
        if merged.len() > MAX_SOURCES_PER_CONSUMER {
            return Err(kb_denied("session_history_source_limit"));
        }
        let grants = self.match_sources(&state, workspace, consumer, &merged)?;
        let grant = grants
            .iter()
            .find(|g| g.source == permission)
            .ok_or_else(|| kb_denied("kb_model_grant_required"))?;
        // Retain conservative provenance even if the worker fails after it
        // read data. A failure never restores authority or skips future checks.
        state.dependencies.insert(consumer, merged);
        work(grant, writer)
    }
}
