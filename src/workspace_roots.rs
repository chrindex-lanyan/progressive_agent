//! Explicit, process-local root permissions for a main session.
//! Catalog observations and historical root IDs never reopen a directory.
use crate::tools::ToolHost;
use crate::wire::{self, RpcError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Component, Path};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/unit/workspace_roots.rs"]
mod tests;

pub(crate) const MAX_ROOTS_PER_CONSUMER: usize = 8;
const MAX_GRANTS_PER_CLIENT: usize = 16;
const HISTORY_LIMIT: usize = 128;
pub(crate) const READ_NAMES: [&str; 4] = ["file.read", "file.list", "file.glob", "file.search"];

/// Read is required for every attached root. Write and execution are separate
/// explicit permissions; neither implies jobs, delegation or OS confinement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RootScope {
    #[default]
    Read,
    ReadWrite,
    ReadExecute,
    ReadWriteExecute,
}
impl RootScope {
    pub(crate) fn parse(scopes: &[String]) -> Result<Self, RpcError> {
        let set: BTreeSet<_> = scopes.iter().map(String::as_str).collect();
        if set.len() != scopes.len()
            || !set.contains("read")
            || set
                .iter()
                .any(|s| !["read", "write", "execute"].contains(s))
        {
            return Err(RpcError::invalid_params(
                "root scopes require read, with optional write and execute",
            ));
        }
        Ok(match (set.contains("write"), set.contains("execute")) {
            (false, false) => Self::Read,
            (true, false) => Self::ReadWrite,
            (false, true) => Self::ReadExecute,
            (true, true) => Self::ReadWriteExecute,
        })
    }
    pub(crate) fn write(self) -> bool {
        matches!(self, Self::ReadWrite | Self::ReadWriteExecute)
    }
    pub(crate) fn execute(self) -> bool {
        matches!(self, Self::ReadExecute | Self::ReadWriteExecute)
    }
    pub(crate) fn effects(self) -> bool {
        self.write() || self.execute()
    }
    pub(crate) fn allows(self, name: &str) -> bool {
        READ_NAMES.contains(&name)
            || (self.effects() && name == "instructions")
            || (self.write() && matches!(name, "file.write" | "file.edit"))
            || (self.execute() && name == "command.execute")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RootSource {
    pub(crate) root_id: Uuid,
    pub(crate) root_path: String,
}

fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.chars().any(char::is_control)
        && !path.contains('\\')
        && Path::new(path).is_absolute()
        && Path::new(path).parent().is_some()
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}

impl RootSource {
    fn new(workspace: Uuid, path: String) -> Self {
        // Stable logical path scope for explicit regrant after restart. This
        // digest is not authority or filesystem identity; live Dir checks are.
        let mut digest = Sha256::new();
        digest.update(b"progressive-agent/workspace-root/v1\0");
        digest.update(workspace.as_bytes());
        digest.update(path.as_bytes());
        let bytes: [u8; 16] = digest.finalize()[..16].try_into().expect("sha256 prefix");
        Self {
            root_id: Uuid::from_bytes(bytes),
            root_path: path,
        }
    }
    pub(crate) fn primary(workspace: Uuid, path: &Path) -> Option<Self> {
        let source = Self::new(workspace, path.to_str()?.to_owned());
        source.valid_for(workspace).then_some(source)
    }

    pub(crate) fn valid_for(&self, workspace: Uuid) -> bool {
        !workspace.is_nil()
            && !self.root_id.is_nil()
            && valid_path(&self.root_path)
            && Self::new(workspace, self.root_path.clone()) == *self
    }
}

pub(crate) const DOCUMENT_READ_TOOL: &str = "document.inspect";
pub(crate) const IMAGE_READ_TOOL: &str = "image.read";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RootReadPermission {
    Ordinary,
    Document,
    Image,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RootPermission<'a> {
    pub(crate) source: &'a RootSource,
    pub(crate) access: RootReadPermission,
}

#[derive(Clone, Copy)]
pub(crate) struct RootOperation<'a> {
    pub(crate) permission: RootPermission<'a>,
    pub(crate) name: &'a str,
    pub(crate) host: Option<&'a Arc<ToolHost>>,
}

pub(crate) struct PreparedRoot {
    source: RootSource,
    scope: RootScope,
    document_read: bool,
    image_read: bool,
    tools: Arc<ToolHost>,
}
impl PreparedRoot {
    pub(crate) fn source(&self) -> &RootSource {
        &self.source
    }
    pub(crate) fn document_read(&self) -> bool {
        self.document_read
    }
    pub(crate) fn image_read(&self) -> bool {
        self.image_read
    }
}

#[derive(Clone, Serialize)]
pub(crate) struct RootGrant {
    pub(crate) grant_id: Uuid,
    pub(crate) created_by: Uuid,
    pub(crate) workspace_id: Uuid,
    pub(crate) consumer_session_id: Uuid,
    #[serde(flatten)]
    pub(crate) source: RootSource,
    pub(crate) created_at: String,
    pub(crate) target: &'static str,
    pub(crate) scope: RootScope,
    pub(crate) document_read: bool,
    pub(crate) image_read: bool,
    #[serde(skip)]
    tools: Arc<ToolHost>,
}
impl RootGrant {
    fn allows(&self, name: &str) -> bool {
        match name {
            DOCUMENT_READ_TOOL => self.document_read,
            IMAGE_READ_TOOL => self.image_read,
            _ => self.scope.allows(name),
        }
    }
    fn allows_read(&self, access: RootReadPermission) -> bool {
        match access {
            RootReadPermission::Ordinary => true,
            RootReadPermission::Document => self.document_read,
            RootReadPermission::Image => self.image_read,
        }
    }
}

#[derive(Serialize)]
struct Change {
    event_id: Uuid,
    action: &'static str,
    occurred_at: String,
    actor: String,
    grant: Value,
}
#[derive(Default)]
struct Changes {
    events: VecDeque<Change>,
    truncated: bool,
}
#[derive(Default)]
struct State {
    grants: Vec<RootGrant>,
    changes: BTreeMap<Uuid, Changes>,
}
impl State {
    fn record(&mut self, grant: &RootGrant, action: &'static str, actor: String) {
        let changes = self.changes.entry(grant.created_by).or_default();
        if changes.events.len() == HISTORY_LIMIT {
            changes.events.pop_front();
            changes.truncated = true;
        }
        changes.events.push_back(Change {
            event_id: Uuid::new_v4(),
            action,
            occurred_at: if action == "granted" {
                grant.created_at.clone()
            } else {
                now()
            },
            actor,
            grant: json!(grant),
        });
    }
}
fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}
fn denied(code: &'static str) -> RpcError {
    RpcError::new(wire::CONFLICT, "workspace root permission is unavailable")
        .with_data(json!({"section":"grant","code":code}))
}

pub(crate) struct RootAccess {
    primary: Arc<ToolHost>,
    state: Mutex<State>,
    notifications: tokio::sync::broadcast::Sender<wire::CoreEvent>,
}
impl RootAccess {
    pub(crate) fn primary_image_host(
        &self,
        workspace: Uuid,
    ) -> Result<(RootSource, Arc<ToolHost>), RpcError> {
        let source = RootSource::primary(workspace, self.primary.workspace_root())
            .ok_or_else(|| denied("primary_image_unavailable"))?;
        Ok((source, self.primary.clone()))
    }

    pub(crate) fn new(
        primary: Arc<ToolHost>,
        notifications: tokio::sync::broadcast::Sender<wire::CoreEvent>,
    ) -> Self {
        Self {
            primary,
            state: Mutex::new(State::default()),
            notifications,
        }
    }
    /// Only during authenticated Core preflight, before client/state locks.
    #[cfg(test)]
    pub(crate) fn prepare(&self, workspace: Uuid, path: &str) -> Result<PreparedRoot, RpcError> {
        self.prepare_scoped(workspace, path, RootScope::Read)
    }
    pub(crate) fn prepare_scoped(
        &self,
        workspace: Uuid,
        path: &str,
        scope: RootScope,
    ) -> Result<PreparedRoot, RpcError> {
        self.prepare_scoped_with_document_read(workspace, path, scope, false)
    }
    pub(crate) fn prepare_scoped_with_document_read(
        &self,
        workspace: Uuid,
        path: &str,
        scope: RootScope,
        document_read: bool,
    ) -> Result<PreparedRoot, RpcError> {
        self.prepare_scoped_with_reads(workspace, path, scope, document_read, false)
    }
    pub(crate) fn prepare_scoped_with_reads(
        &self,
        workspace: Uuid,
        path: &str,
        scope: RootScope,
        document_read: bool,
        image_read: bool,
    ) -> Result<PreparedRoot, RpcError> {
        if workspace.is_nil() || !valid_path(path) {
            return Err(RpcError::invalid_params(
                "an absolute non-root directory is required",
            ));
        }
        let tools = if image_read {
            self.primary
                .attached_root_with_image_read(Path::new(path), scope, document_read)
        } else if document_read {
            self.primary
                .attached_root_with_document_read(Path::new(path), scope)
        } else {
            self.primary.attached_root(Path::new(path), scope)
        }
        .map_err(|error| denied(error.code))?;
        let canonical = tools
            .workspace_root()
            .to_str()
            .ok_or_else(|| denied("root_path_not_utf8"))?
            .to_owned();
        if !valid_path(&canonical) {
            return Err(denied("invalid_root_path"));
        }
        Ok(PreparedRoot {
            source: RootSource::new(workspace, canonical),
            scope,
            document_read,
            image_read,
            tools: Arc::new(tools),
        })
    }
    /// Caller holds the HistoryAccess generation/fence guard and Core's
    /// authenticated-client guard. No filesystem operation occurs here.
    pub(crate) fn grant(
        &self,
        creator: Uuid,
        workspace: Uuid,
        consumer: Uuid,
        prepared: PreparedRoot,
    ) -> Result<RootGrant, RpcError> {
        if [creator, workspace, consumer].iter().any(Uuid::is_nil)
            || !prepared.source.valid_for(workspace)
        {
            return Err(denied("invalid_root_identity"));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("root_registry_unavailable"))?;
        if let Some(grant) = state.grants.iter().find(|g| {
            g.created_by == creator
                && g.workspace_id == workspace
                && g.consumer_session_id == consumer
                && g.source == prepared.source
                && g.scope == prepared.scope
                && g.document_read == prepared.document_read
                && g.image_read == prepared.image_read
        }) {
            return Ok(grant.clone());
        }
        if state
            .grants
            .iter()
            .filter(|g| g.created_by == creator)
            .count()
            >= MAX_GRANTS_PER_CLIENT
        {
            return Err(denied("root_grant_limit"));
        }
        let mut roots: BTreeSet<_> = state
            .grants
            .iter()
            .filter(|g| g.consumer_session_id == consumer)
            .map(|g| g.source.clone())
            .collect();
        roots.insert(prepared.source.clone());
        if roots.len() > MAX_ROOTS_PER_CONSUMER {
            return Err(denied("root_source_limit"));
        }
        let path = Path::new(&prepared.source.root_path);
        if state.grants.iter().any(|g| {
            g.consumer_session_id == consumer
                && g.source != prepared.source
                && (path.starts_with(&g.source.root_path)
                    || Path::new(&g.source.root_path).starts_with(path))
        }) {
            return Err(denied("root_overlap"));
        }
        let grant = RootGrant {
            grant_id: Uuid::new_v4(),
            created_by: creator,
            workspace_id: workspace,
            consumer_session_id: consumer,
            source: prepared.source,
            created_at: now(),
            target: "workspace_root",
            scope: prepared.scope,
            document_read: prepared.document_read,
            image_read: prepared.image_read,
            tools: prepared.tools,
        };
        state.grants.push(grant.clone());
        state.record(&grant, "granted", creator.to_string());
        Ok(grant)
    }
    pub(crate) fn available(&self, consumer: Uuid) -> bool {
        self.state
            .lock()
            .is_ok_and(|s| s.grants.iter().any(|g| g.consumer_session_id == consumer))
    }
    pub(crate) fn effects_available(&self, consumer: Uuid, execute: bool) -> bool {
        self.state.lock().is_ok_and(|s| {
            s.grants.iter().any(|g| {
                g.consumer_session_id == consumer
                    && if execute {
                        g.scope.execute()
                    } else {
                        g.scope.write()
                    }
            })
        })
    }
    pub(crate) fn sources(
        &self,
        workspace: Uuid,
        consumer: Uuid,
    ) -> Result<BTreeSet<RootSource>, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("root_registry_unavailable"))?;
        Ok(state
            .grants
            .iter()
            .filter(|g| g.workspace_id == workspace && g.consumer_session_id == consumer)
            .map(|g| g.source.clone())
            .collect())
    }
    pub(crate) fn document_available(&self, consumer: Uuid) -> bool {
        self.state.lock().is_ok_and(|state| {
            state
                .grants
                .iter()
                .any(|grant| grant.consumer_session_id == consumer && grant.document_read)
        })
    }

    pub(crate) fn document_sources(
        &self,
        workspace: Uuid,
        consumer: Uuid,
    ) -> Result<BTreeSet<RootSource>, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("root_registry_unavailable"))?;
        Ok(state
            .grants
            .iter()
            .filter(|grant| {
                grant.workspace_id == workspace
                    && grant.consumer_session_id == consumer
                    && grant.document_read
            })
            .map(|grant| grant.source.clone())
            .collect())
    }

    #[cfg(test)]
    pub(crate) fn image_available(&self, consumer: Uuid) -> bool {
        self.state.lock().is_ok_and(|state| {
            state
                .grants
                .iter()
                .any(|grant| grant.consumer_session_id == consumer && grant.image_read)
        })
    }

    pub(crate) fn image_sources(
        &self,
        workspace: Uuid,
        consumer: Uuid,
    ) -> Result<BTreeSet<RootSource>, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("root_registry_unavailable"))?;
        Ok(state
            .grants
            .iter()
            .filter(|grant| {
                grant.workspace_id == workspace
                    && grant.consumer_session_id == consumer
                    && grant.image_read
            })
            .map(|grant| grant.source.clone())
            .collect())
    }

    /// One root lock checks the complete set at the same instant. Caller may
    /// hold HistoryAccess's lock; no path here ever acquires it in reverse.
    pub(crate) fn admit_operation<'a>(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        sources: impl IntoIterator<Item = RootPermission<'a>>,
        operation: Option<RootOperation<'_>>,
    ) -> Result<Vec<RootGrant>, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("root_registry_unavailable"))?;
        sources
            .into_iter()
            .map(|permission| {
                state
                    .grants
                    .iter()
                    .find(|g| {
                        g.workspace_id == workspace
                            && g.consumer_session_id == consumer
                            && &g.source == permission.source
                            && g.allows_read(permission.access)
                            && operation.is_none_or(|op| {
                                op.permission != permission
                                    || (g.allows(op.name)
                                        && op.host.is_none_or(|host| Arc::ptr_eq(host, &g.tools)))
                            })
                    })
                    .cloned()
                    .ok_or_else(|| denied("root_grant_required"))
            })
            .collect()
    }
    pub(crate) fn source_scopes(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        root: Uuid,
    ) -> Result<Vec<&'static str>, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("root_registry_unavailable"))?;
        let matching: Vec<_> = state
            .grants
            .iter()
            .filter(|g| {
                g.workspace_id == workspace
                    && g.consumer_session_id == consumer
                    && g.source.root_id == root
            })
            .collect();
        let mut scopes = Vec::new();
        if !matching.is_empty() {
            scopes.push("read");
        }
        if matching.iter().any(|g| g.scope.write()) {
            scopes.push("write");
        }
        if matching.iter().any(|g| g.scope.execute()) {
            scopes.push("execute");
        }
        Ok(scopes)
    }
    pub(crate) fn effect_sources(
        &self,
        workspace: Uuid,
        consumer: Uuid,
    ) -> Result<BTreeSet<RootSource>, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("root_registry_unavailable"))?;
        Ok(state
            .grants
            .iter()
            .filter(|g| {
                g.workspace_id == workspace
                    && g.consumer_session_id == consumer
                    && g.scope.effects()
            })
            .map(|g| g.source.clone())
            .collect())
    }
    pub(crate) fn tool_host(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        root: Uuid,
    ) -> Result<(RootSource, Arc<ToolHost>), RpcError> {
        self.tool_host_for(workspace, consumer, root, "file.read")
    }
    pub(crate) fn tool_host_for(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        root: Uuid,
        name: &str,
    ) -> Result<(RootSource, Arc<ToolHost>), RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("root_registry_unavailable"))?;
        let grant = state
            .grants
            .iter()
            .find(|g| {
                g.workspace_id == workspace
                    && g.consumer_session_id == consumer
                    && g.source.root_id == root
                    && g.allows(name)
            })
            .ok_or_else(|| denied("root_grant_required"))?;
        Ok((grant.source.clone(), grant.tools.clone()))
    }
    pub(crate) fn definitions(&self, scope: RootScope) -> Vec<Value> {
        self.primary.root_definitions(scope)
    }
    pub(crate) fn snapshot(&self, creator: Uuid) -> Result<Value, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("root_registry_unavailable"))?;
        let grants: Vec<_> = state
            .grants
            .iter()
            .filter(|g| g.created_by == creator)
            .collect();
        let changes = state.changes.get(&creator);
        let events: Vec<_> = changes
            .into_iter()
            .flat_map(|c| c.events.iter().rev())
            .collect();
        Ok(
            json!({"version":4,"target":"workspace_root","scope":"explicit","grants":grants,"history":{"retention":"current_client_memory","limit":HISTORY_LIMIT,"truncated":changes.is_some_and(|c| c.truncated),"events":events}}),
        )
    }
    fn notify(&self, grant: &RootGrant) {
        let _ = self.notifications.send(wire::CoreEvent { client_ref: grant.created_by, event: wire::notification("grant.revoked", json!({"grant_id":grant.grant_id,"target":"workspace_root","scope":grant.scope,"consumer_session_id":grant.consumer_session_id,"root_id":grant.source.root_id})) });
    }
    pub(crate) fn revoke(&self, creator: Uuid, id: Uuid) -> Result<RootGrant, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("root_registry_unavailable"))?;
        let index = state
            .grants
            .iter()
            .position(|g| g.created_by == creator && g.grant_id == id)
            .ok_or_else(|| denied("root_grant_not_found"))?;
        let grant = state.grants.remove(index);
        state.record(&grant, "revoked", creator.to_string());
        drop(state);
        self.notify(&grant);
        Ok(grant)
    }
    pub(crate) fn clear_client(&self, creator: Uuid) {
        if let Ok(mut state) = self.state.lock() {
            state.grants.retain(|g| g.created_by != creator);
            state.changes.remove(&creator);
        }
    }
    pub(crate) fn clear(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.grants.clear();
            state.changes.clear();
        }
    }
    pub(crate) fn clear_session(&self, consumer: Uuid) -> Result<(), RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("root_registry_unavailable"))?;
        let removed: Vec<_> = state
            .grants
            .iter()
            .filter(|g| g.consumer_session_id == consumer)
            .cloned()
            .collect();
        state.grants.retain(|g| g.consumer_session_id != consumer);
        for grant in &removed {
            state.record(grant, "revoked", "core:session_lifecycle".into());
        }
        drop(state);
        for grant in &removed {
            self.notify(grant);
        }
        Ok(())
    }
}
