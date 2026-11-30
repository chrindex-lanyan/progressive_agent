//! Process-local authority for explicitly selected foreign workspace KB sources.
use super::*;

const SOURCE_TARGET: &str = "workspace_kb";
const SOURCE_ACTIVE_LIMIT: usize = 64;
const SOURCE_OPERATION_LIMIT: usize = 128;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct SourceGrantBinding {
    pub(crate) consumer_workspace_id: Uuid,
    pub(crate) source_workspace_id: Uuid,
    pub(crate) source_scope_id: Uuid,
    pub(crate) source_workspace_revision: u64,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct WorkspaceKbGrant {
    pub(crate) grant_id: Uuid,
    pub(crate) subject: String,
    pub(crate) scope: KbGrantScope,
    pub(crate) target: &'static str,
    #[serde(flatten)]
    pub(crate) binding: SourceGrantBinding,
    pub(crate) created_at: String,
    pub(crate) created_by: String,
}

struct SourceGrantOperation {
    binding: SourceGrantBinding,
    grant_id: Uuid,
}

#[derive(Serialize)]
struct SourceGrantChange {
    event_id: Uuid,
    action: &'static str,
    occurred_at: String,
    actor: String,
    grant: WorkspaceKbGrant,
}

#[derive(Default)]
struct SourceClient {
    active: Vec<WorkspaceKbGrant>,
    operations: BTreeMap<Uuid, SourceGrantOperation>,
    events: VecDeque<SourceGrantChange>,
    truncated: bool,
}

impl SourceClient {
    fn record(&mut self, grant: &WorkspaceKbGrant, action: &'static str, actor: &str) {
        if self.events.len() == HISTORY_LIMIT {
            self.events.pop_front();
            self.truncated = true;
        }
        self.events.push_back(SourceGrantChange {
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
pub(super) struct SourceGrantRegistry {
    // Core's live client registry bounds subjects. Closing a client clears this map entry.
    clients: BTreeMap<String, SourceClient>,
}

fn source_grant_error(code: &str, message: &str) -> RpcError {
    RpcError::new(wire::CONFLICT, message).with_data(json!({"section":"kb","scope":"workspace",
        "target":SOURCE_TARGET,"code":code}))
}

impl SourceGrantRegistry {
    /// Only after Core verified the source metadata and explicit confirmation,
    /// then rechecked this client's registration under its short registry lock.
    pub(super) fn issue(
        &mut self,
        subject: &str,
        binding: SourceGrantBinding,
        operation_id: Uuid,
    ) -> Result<WorkspaceKbGrant, RpcError> {
        let subject = subject.trim();
        if subject.is_empty()
            || operation_id.is_nil()
            || binding.consumer_workspace_id.is_nil()
            || binding.source_workspace_id.is_nil()
            || binding.source_scope_id.is_nil()
            || binding.consumer_workspace_id == binding.source_workspace_id
            || binding.source_workspace_revision == 0
            || binding.source_workspace_revision > i64::MAX as u64
        {
            return Err(RpcError::invalid_params(
                "invalid workspace KB read grant binding",
            ));
        }
        let client = self.clients.entry(subject.to_owned()).or_default();
        if let Some(prior) = client.operations.get(&operation_id) {
            if prior.binding != binding {
                return Err(source_grant_error(
                    "kb_source_grant_operation_conflict",
                    "confirmation operation has different source parameters",
                ));
            }
            return client
                .active
                .iter()
                .find(|g| g.grant_id == prior.grant_id)
                .cloned()
                .ok_or_else(|| {
                    source_grant_error(
                        "kb_source_grant_operation_used",
                        "confirmation was revoked; confirm a new operation",
                    )
                });
        }
        if client.operations.len() >= SOURCE_OPERATION_LIMIT {
            return Err(source_grant_error(
                "kb_source_grant_limit",
                "workspace KB confirmation limit reached for this login",
            ));
        }
        let existing = client
            .active
            .iter()
            .find(|g| {
                g.binding.consumer_workspace_id == binding.consumer_workspace_id
                    && g.binding.source_workspace_id == binding.source_workspace_id
                    && g.binding.source_scope_id == binding.source_scope_id
            })
            .cloned();
        let grant = if let Some(existing) = existing {
            existing
        } else {
            if client.active.len() >= SOURCE_ACTIVE_LIMIT {
                return Err(source_grant_error(
                    "kb_source_grant_limit",
                    "workspace KB active source limit reached for this login",
                ));
            }
            let grant = WorkspaceKbGrant {
                grant_id: Uuid::new_v4(),
                subject: subject.to_owned(),
                scope: KbGrantScope::Read,
                target: SOURCE_TARGET,
                binding: binding.clone(),
                created_at: now(),
                created_by: subject.to_owned(),
            };
            client.active.push(grant.clone());
            client.record(&grant, "granted", subject);
            grant
        };
        client.operations.insert(
            operation_id,
            SourceGrantOperation {
                binding,
                grant_id: grant.grant_id,
            },
        );
        Ok(grant)
    }

    pub(super) fn allows(&self, subject: &str, consumer: Uuid, source: Uuid, scope: Uuid) -> bool {
        self.clients.get(subject.trim()).is_some_and(|client| {
            client.active.iter().any(|g| {
                g.binding.consumer_workspace_id == consumer
                    && g.binding.source_workspace_id == source
                    && g.binding.source_scope_id == scope
            })
        })
    }

    pub(super) fn revoke(&mut self, subject: &str, id: Uuid) -> Option<WorkspaceKbGrant> {
        let subject = subject.trim();
        let client = self.clients.get_mut(subject)?;
        let index = client.active.iter().position(|g| g.grant_id == id)?;
        let grant = client.active.remove(index);
        client.record(&grant, "revoked", subject);
        Some(grant)
    }

    pub(super) fn snapshot(&self, subject: &str) -> Value {
        let client = self.clients.get(subject.trim());
        let active: Vec<_> = client.into_iter().flat_map(|c| c.active.iter()).collect();
        let events: Vec<_> = client
            .into_iter()
            .flat_map(|c| c.events.iter().rev())
            .collect();
        json!({"grants":active,"history":{"version":1,"retention":"current_client_memory","limit":HISTORY_LIMIT,
            "truncated":client.is_some_and(|c|c.truncated),"events":events}})
    }

    pub(super) fn clear_subject(&mut self, subject: &str) {
        self.clients.remove(subject.trim());
    }
    pub(super) fn clear(&mut self) {
        self.clients.clear();
    }
    pub(super) fn len(&self) -> usize {
        self.clients.values().map(|c| c.active.len()).sum()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/kb_source_grants.rs"]
mod tests;
