//! Process-local global KB authority and its bounded current-client history.
//!
//! History is descriptive metadata. Authorization consults only active grants;
//! closing a client or Core clears both, and neither is restored from storage.
use super::*;
use std::collections::{BTreeMap, VecDeque};

const HISTORY_LIMIT: usize = 128;

#[path = "source_grants.rs"]
mod sources;
pub(crate) use sources::{SourceGrantBinding, WorkspaceKbGrant};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct KbGrant {
    pub grant_id: Uuid,
    pub subject: String,
    pub scope: KbGrantScope,
    pub target: String,
    pub created_at: String,
    pub created_by: String,
}

#[derive(Clone, Debug, Serialize)]
struct GrantChange {
    event_id: Uuid,
    action: &'static str,
    occurred_at: String,
    actor: String,
    grant: KbGrant,
}

#[derive(Default)]
struct GrantHistory {
    events: VecDeque<GrantChange>,
    truncated: bool,
}

#[derive(Default)]
struct GrantState {
    active: Vec<KbGrant>,
    sources: sources::SourceGrantRegistry,
    // Only live clients can create records through Core. Client capacity bounds
    // the map; each history is independently bounded and removed on close.
    histories: BTreeMap<String, GrantHistory>,
}

impl GrantState {
    fn record(&mut self, grant: &KbGrant, action: &'static str, actor: &str) {
        let history = self.histories.entry(grant.subject.clone()).or_default();
        if history.events.len() == HISTORY_LIMIT {
            history.events.pop_front();
            history.truncated = true;
        }
        history.events.push_back(GrantChange {
            event_id: Uuid::new_v4(),
            action,
            occurred_at: if action == "granted" {
                grant.created_at.clone()
            } else {
                now()
            },
            actor: actor.trim().to_owned(),
            grant: grant.clone(),
        });
    }
}

#[derive(Default)]
pub struct KbGrants {
    state: Mutex<GrantState>,
}

impl KbGrants {
    pub fn grant(
        &self,
        subject: &str,
        scope: KbGrantScope,
        created_by: &str,
    ) -> Result<KbGrant, RpcError> {
        let subject = subject.trim();
        if subject.is_empty() {
            return Err(invalid(
                KbScope::Global,
                "subject",
                "kb_grant_subject_required",
                "grant subject is required",
            ));
        }
        let mut state = self.state.lock().map_err(|_| internal())?;
        if let Some(existing) = state.active.iter().find(|grant| {
            grant.subject == subject && grant.scope == scope && grant.target == GLOBAL_TARGET
        }) {
            return Ok(existing.clone());
        }
        let grant = KbGrant {
            grant_id: Uuid::new_v4(),
            subject: subject.to_owned(),
            scope,
            target: GLOBAL_TARGET.to_owned(),
            created_at: now(),
            created_by: created_by.trim().to_owned(),
        };
        state.active.push(grant.clone());
        state.record(&grant, "granted", created_by);
        Ok(grant)
    }

    pub fn list(&self, subject: &str) -> Result<Vec<KbGrant>, RpcError> {
        let state = self.state.lock().map_err(|_| internal())?;
        Ok(state
            .active
            .iter()
            .filter(|grant| grant.subject == subject.trim())
            .cloned()
            .collect())
    }

    pub(crate) fn snapshot(&self, subject: &str) -> Result<Value, RpcError> {
        let state = self.state.lock().map_err(|_| internal())?;
        let subject = subject.trim();
        let grants: Vec<_> = state
            .active
            .iter()
            .filter(|grant| grant.subject == subject)
            .collect();
        let history = state.histories.get(subject);
        let events: Vec<_> = history
            .into_iter()
            .flat_map(|history| history.events.iter().rev())
            .collect();
        // One lock yields a consistent active/history snapshot. History cannot
        // be used as a fallback authority when the active grant is absent.
        Ok(
            json!({"grants":grants,"workspace_kb":state.sources.snapshot(subject),"history":{
                "version":1,"retention":"current_client_memory","limit":HISTORY_LIMIT,
                "truncated":history.is_some_and(|history| history.truncated),"events":events
            }}),
        )
    }

    pub fn revoke(&self, subject: &str, grant_id: Uuid) -> Result<KbGrant, RpcError> {
        let subject = subject.trim();
        let mut state = self.state.lock().map_err(|_| internal())?;
        let index = state
            .active
            .iter()
            .position(|grant| grant.grant_id == grant_id && grant.subject == subject)
            .ok_or_else(|| {
                not_found(
                    KbScope::Global,
                    "grant_id",
                    "kb_grant_not_found",
                    "grant not found",
                )
            })?;
        let grant = state.active.remove(index);
        state.record(&grant, "revoked", subject);
        Ok(grant)
    }

    pub fn allows(&self, subject: &str, scope: KbGrantScope) -> bool {
        let Ok(state) = self.state.lock() else {
            return false;
        };
        state.active.iter().any(|grant| {
            grant.subject == subject.trim() && grant.scope == scope && grant.target == GLOBAL_TARGET
        })
    }

    /// Serialize authority with the bounded KB operation. Never hold this guard
    /// across an await or restore authority from descriptive history.
    pub(crate) fn with_authorization<T>(
        &self,
        subject: &str,
        access: KbGrantScope,
        work: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        self.with_merge_authorization(subject, None, Some(access), work)
    }

    pub(crate) fn issue_source(
        &self,
        subject: &str,
        binding: SourceGrantBinding,
        operation: Uuid,
    ) -> Result<WorkspaceKbGrant, RpcError> {
        self.state
            .lock()
            .map_err(|_| internal())?
            .sources
            .issue(subject, binding, operation)
    }

    pub(crate) fn revoke_source(
        &self,
        subject: &str,
        id: Uuid,
    ) -> Result<Option<WorkspaceKbGrant>, RpcError> {
        Ok(self
            .state
            .lock()
            .map_err(|_| internal())?
            .sources
            .revoke(subject, id))
    }

    /// The single authority lock orders both source and target rights with each
    /// bounded storage operation. Never call another grant method in work.
    pub(crate) fn with_merge_authorization<T>(
        &self,
        subject: &str,
        source: Option<&SourceGrantBinding>,
        global: Option<KbGrantScope>,
        work: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        self.with_merge_authorizations(subject, source, global.as_slice(), work)
    }

    pub(crate) fn with_merge_authorizations<T>(
        &self,
        subject: &str,
        source: Option<&SourceGrantBinding>,
        global: &[KbGrantScope],
        work: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let state = self.state.lock().map_err(|_| internal())?;
        let subject = subject.trim();
        if let Some(source) = source
            && !state.sources.allows(
                subject,
                source.consumer_workspace_id,
                source.source_workspace_id,
                source.source_scope_id,
            )
        {
            return Err(RpcError::new(wire::CONFLICT,"workspace KB source requires a read grant")
                .with_data(json!({"section":"kb","scope":"workspace","target":"workspace_kb",
                    "code":"kb_source_grant_denied","source_workspace_id":source.source_workspace_id})));
        }
        if global.iter().any(|access| {
            !state
                .active
                .iter()
                .any(|g| g.subject == subject && g.scope == *access && g.target == GLOBAL_TARGET)
        }) {
            return Err(RpcError::new(
                wire::CONFLICT,
                "global knowledge base access requires a grant",
            )
            .with_data(json!({"section":"kb","scope":"global",
                    "code":if subject.is_empty(){"kb_grant_required"}else{"kb_grant_denied"}})));
        }
        work()
    }

    pub fn clear_subject(&self, subject: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.active.retain(|grant| grant.subject != subject.trim());
            state.histories.remove(subject.trim());
            state.sources.clear_subject(subject.trim());
        }
    }

    pub fn clear(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.active.clear();
            state.histories.clear();
            state.sources.clear();
        }
    }

    pub fn len(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.active.len() + state.sources.len())
            .unwrap_or_default()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
#[path = "../../tests/unit/kb_grants.rs"]
mod tests;
