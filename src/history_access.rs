//! Process-local explicit permission for session-main reads of other sessions.
//!
//! Effective permissions and lifecycle fences are process-local. Dependencies
//! describe already consumed data and must be rehydrated from verified audit
//! before model admission; they never restore a Grant.
pub(crate) mod managed_text;
use crate::image_uploads;
use crate::pdf_preview::{self, Lease, PreviewRequest, Ticket};
use crate::remote_ssh::{CapturedRemoteSsh, RemoteSshGrant, RemoteSshSource};
use crate::wire::{self, RpcError};
use crate::workspace_roots::{
    DOCUMENT_READ_TOOL, IMAGE_READ_TOOL, PreparedRoot, RootAccess, RootGrant, RootOperation,
    RootPermission, RootReadPermission, RootSource,
};
use managed_text::ManagedTextSource;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoteSshPermission {
    ssh: RemoteSshSource,
    access: RemoteSshAccess,
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RemoteSshAccess {
    SshRead,
}
impl SourcePermission {
    pub(crate) fn remote_ssh(ssh: RemoteSshSource) -> Self {
        Self::RemoteSsh(RemoteSshPermission {
            ssh,
            access: RemoteSshAccess::SshRead,
        })
    }
    pub(crate) fn remote_ssh_source(&self) -> Option<&RemoteSshSource> {
        match self {
            Self::RemoteSsh(p) => Some(&p.ssh),
            _ => None,
        }
    }
    pub(crate) fn is_remote_ssh(&self) -> bool {
        matches!(self, Self::RemoteSsh(_))
    }
}

const MAX_GRANTS_PER_CLIENT: usize = 32;
pub(crate) const MAX_SOURCES_PER_CONSUMER: usize = 32;
const HISTORY_LIMIT: usize = 128;

mod global_kb;
pub(crate) use global_kb::{GlobalKbSource, MODEL_KB_TARGET};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReadTarget {
    SessionHistory,
    SessionArtifacts,
}

mod selected;
pub(crate) use selected::SelectedAsset;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionSource {
    pub(crate) session_id: Uuid,
    pub(crate) target: ReadTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) selected: Option<SelectedAsset>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_workspace_id: Option<Uuid>,
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RootDocumentSource {
    root: RootSource,
    access: RootDocumentAccess,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RootDocumentAccess {
    DocumentRead,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RootImageSource {
    root: RootSource,
    access: RootImageAccess,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_session_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RootImageAccess {
    ImageRead,
}

/// Provenance of the source session's own submitted text, not its imported
/// context, artifacts, or the holder of an explicit grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkspaceTextSource {
    pub(crate) workspace_id: Uuid,
    pub(crate) workspace_text_session_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum SourcePermission {
    Session(SessionSource),
    WorkspaceText(WorkspaceTextSource),
    ManagedText(ManagedTextSource),
    Root(RootSource),
    RootDocument(RootDocumentSource),
    RootImage(RootImageSource),
    GlobalKb(GlobalKbSource),
    RemoteSsh(RemoteSshPermission),
}
impl SourcePermission {
    pub(crate) fn root_document(root: RootSource) -> Self {
        Self::RootDocument(RootDocumentSource {
            root,
            access: RootDocumentAccess::DocumentRead,
        })
    }

    pub(crate) fn is_root_document(&self) -> bool {
        matches!(self, Self::RootDocument(_))
    }

    pub(crate) fn root_image(root: RootSource) -> Self {
        Self::RootImage(RootImageSource {
            root,
            access: RootImageAccess::ImageRead,
            owner_session_id: None,
        })
    }

    pub(crate) fn primary_image(root: RootSource, session: Uuid) -> Self {
        Self::RootImage(RootImageSource {
            root,
            access: RootImageAccess::ImageRead,
            owner_session_id: Some(session),
        })
    }

    pub(crate) fn is_root_image(&self) -> bool {
        matches!(self, Self::RootImage(_))
    }

    pub(crate) fn root_image_source(&self) -> Option<&RootSource> {
        match self {
            Self::RootImage(source) => Some(&source.root),
            _ => None,
        }
    }

    pub(crate) fn new(session_id: Uuid, target: ReadTarget) -> Self {
        Self::Session(SessionSource {
            session_id,
            target,
            selected: None,
            source_workspace_id: None,
        })
    }
    pub(crate) fn in_workspace(
        session_id: Uuid,
        target: ReadTarget,
        source_workspace: Uuid,
        consumer_workspace: Uuid,
    ) -> Self {
        Self::Session(SessionSource {
            session_id,
            target,
            selected: None,
            source_workspace_id: (source_workspace != consumer_workspace)
                .then_some(source_workspace),
        })
    }
    pub(crate) fn source_workspace(&self, current: Uuid) -> Option<Uuid> {
        match self {
            Self::Session(s) => Some(s.source_workspace_id.unwrap_or(current)),
            Self::WorkspaceText(s) => Some(s.workspace_id),
            Self::ManagedText(s) => Some(s.source_workspace),
            Self::Root(_)
            | Self::RootDocument(_)
            | Self::RootImage(_)
            | Self::GlobalKb(_)
            | Self::RemoteSsh(_) => None,
        }
    }
    pub(crate) fn rebase(&self, origin: Uuid, consumer_workspace: Uuid) -> Self {
        match self {
            Self::Session(s) => Self::Session(SessionSource {
                source_workspace_id: (s.source_workspace_id.unwrap_or(origin)
                    != consumer_workspace)
                    .then_some(s.source_workspace_id.unwrap_or(origin)),
                ..s.clone()
            }),
            Self::WorkspaceText(s) if s.workspace_id != consumer_workspace => Self::in_workspace(
                s.workspace_text_session_id,
                ReadTarget::SessionHistory,
                s.workspace_id,
                consumer_workspace,
            ),
            Self::WorkspaceText(_)
            | Self::ManagedText(_)
            | Self::Root(_)
            | Self::RootDocument(_)
            | Self::RootImage(_)
            | Self::GlobalKb(_)
            | Self::RemoteSsh(_) => self.clone(),
        }
    }
    pub(crate) fn is_cross_workspace(&self) -> bool {
        matches!(self, Self::Session(s) if s.source_workspace_id.is_some())
    }
    pub(crate) fn session_id(&self) -> Option<Uuid> {
        match self {
            Self::Session(s) => Some(s.session_id),
            Self::WorkspaceText(s) => Some(s.workspace_text_session_id),
            // The foreign worker owns that session. It is never a local history lookup.
            Self::ManagedText(_) => None,
            Self::Root(_)
            | Self::RootDocument(_)
            | Self::RootImage(_)
            | Self::GlobalKb(_)
            | Self::RemoteSsh(_) => None,
        }
    }
    pub(crate) fn valid_for(&self, workspace: Uuid, consumer: Uuid) -> bool {
        match self {
            Self::Session(s) => {
                !workspace.is_nil()
                    && !s.session_id.is_nil()
                    && s.session_id != consumer
                    && s.selected.as_ref().is_none_or(|item| {
                        s.target == ReadTarget::SessionArtifacts
                            && s.source_workspace_id.is_none()
                            && item.valid_source()
                            && crate::document_uploads::sha256_valid(&item.expected_sha256)
                    })
                    && s.source_workspace_id
                        .is_none_or(|source| !source.is_nil() && source != workspace)
            }
            Self::WorkspaceText(s) => {
                !workspace.is_nil()
                    && s.workspace_id == workspace
                    && !s.workspace_text_session_id.is_nil()
                    && s.workspace_text_session_id != consumer
            }
            Self::ManagedText(s) => s.valid(workspace, consumer),
            Self::Root(r) => r.valid_for(workspace),
            Self::RootDocument(source) => source.root.valid_for(workspace),
            Self::RootImage(source) => {
                !consumer.is_nil()
                    && source.root.valid_for(workspace)
                    && source
                        .owner_session_id
                        .is_none_or(|owner| owner == consumer)
            }
            Self::GlobalKb(source) => !workspace.is_nil() && !source.global_scope_id.is_nil(),
            Self::RemoteSsh(source) => !consumer.is_nil() && source.ssh.valid_for(workspace),
        }
    }
    #[cfg(test)]
    pub(crate) fn history(session_id: Uuid) -> Self {
        Self::new(session_id, ReadTarget::SessionHistory)
    }

    pub(crate) fn is_workspace_text(&self) -> bool {
        matches!(self, Self::WorkspaceText(_))
    }

    pub(crate) fn is_global_kb(&self) -> bool {
        matches!(self, Self::GlobalKb(_))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct AccessGrant {
    pub(crate) grant_id: Uuid,
    pub(crate) source: SourcePermission,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct HistoryGrant {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) selected: Option<SelectedAsset>,
    pub(crate) target: ReadTarget,
    pub(crate) grant_id: Uuid,
    pub(crate) created_by: Uuid,
    pub(crate) workspace_id: Uuid,
    pub(crate) consumer_session_id: Uuid,
    pub(crate) source_session_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source_workspace_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) read_operation_id: Option<Uuid>,
    pub(crate) created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) lifetime: Option<&'static str>,
}

impl HistoryGrant {
    fn permission(&self) -> SourcePermission {
        SourcePermission::Session(SessionSource {
            session_id: self.source_session_id,
            target: self.target,
            selected: self.selected.clone(),
            source_workspace_id: self.source_workspace_id,
        })
    }
}

/// The session grant identities available to a Step when it started.
#[derive(Debug, Default)]
pub(crate) struct FrozenHistoryGrants {
    grants: BTreeMap<Uuid, (ReadTarget, Uuid)>,
    managed: BTreeSet<Uuid>,
}

impl FrozenHistoryGrants {
    pub(crate) fn history_sources(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.grants.values().filter_map(|(target, source)| {
            (*target == ReadTarget::SessionHistory).then_some(*source)
        })
    }

    pub(crate) fn has_history(&self) -> bool {
        self.history_sources().next().is_some()
    }

    pub(crate) fn has_history_source(&self, source: Uuid) -> bool {
        self.history_sources().any(|id| id == source)
    }

    pub(crate) fn has_managed(&self) -> bool {
        !self.managed.is_empty()
    }

    fn contains(&self, grant: &HistoryGrant) -> bool {
        self.grants.get(&grant.grant_id) == Some(&(grant.target, grant.source_session_id))
    }
}

#[derive(Clone, Debug, Serialize)]
struct Change {
    event_id: Uuid,
    action: &'static str,
    occurred_at: String,
    actor: String,
    grant: HistoryGrant,
}
#[derive(Default)]
struct Changes {
    events: std::collections::VecDeque<Change>,
    truncated: bool,
}

#[derive(Default)]
struct State {
    managed: BTreeMap<Uuid, managed_text::ManagedGrant>,
    grants: Vec<HistoryGrant>,
    model_kb: global_kb::ModelKbState,
    remote_ssh: crate::remote_ssh::Registry,
    cross_operations: BTreeMap<Uuid, BTreeMap<Uuid, cross_workspace::IssuedGrant>>,
    changes: BTreeMap<Uuid, Changes>,
    dependencies: BTreeMap<Uuid, BTreeSet<SourcePermission>>,
    workspace_text_sources: BTreeSet<WorkspaceTextSource>,
    loaded: BTreeMap<Uuid, Uuid>,
    fences: BTreeMap<Uuid, usize>,
    pdf_previews: pdf_preview::Registry,
    image_uploads: image_uploads::Registry,
    generation: u64,
}

impl State {
    fn record(&mut self, grant: &HistoryGrant, action: &'static str, actor: String) {
        self.record_for(grant.created_by, grant, action, actor);
    }

    fn record_for(
        &mut self,
        client: Uuid,
        grant: &HistoryGrant,
        action: &'static str,
        actor: String,
    ) {
        let changes = self.changes.entry(client).or_default();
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
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
            },
            actor,
            grant: grant.clone(),
        });
    }
}

fn denied(code: &'static str) -> RpcError {
    RpcError::new(wire::CONFLICT, "session history authority is unavailable")
        .with_data(json!({"section":"grant","code":code}))
}

#[derive(Default)]
pub(crate) struct HistoryAccess {
    state: Mutex<State>,
    pdf_preview_changed: tokio::sync::Notify,
    image_upload_changed: tokio::sync::Notify,
    image_upload_sweeper: std::sync::atomic::AtomicBool,
    notifications: Option<tokio::sync::broadcast::Sender<wire::CoreEvent>>,
    roots: OnceLock<Arc<RootAccess>>,
    ssh_connections: OnceLock<BTreeMap<String, Arc<crate::remote_ssh::ResolvedConnection>>>,
}

impl HistoryAccess {
    pub(crate) fn install_remote_ssh(
        &self,
        settings: &crate::remote_ssh::RemoteSshSettings,
    ) -> Result<(), RpcError> {
        self.ssh_connections
            .set(settings.resolve()?)
            .map_err(|_| crate::remote_ssh::denied("ssh_already_configured"))
    }
    pub(crate) fn configured_remote_ssh(&self, workspace: Uuid) -> Vec<RemoteSshSource> {
        self.ssh_connections
            .get()
            .into_iter()
            .flat_map(|connections| connections.values())
            .map(|c| c.source(workspace))
            .collect()
    }
    fn match_remote_ssh<'a>(
        &self,
        state: &'a State,
        workspace: Uuid,
        consumer: Uuid,
        source: &RemoteSshSource,
    ) -> Result<&'a RemoteSshGrant, RpcError> {
        if !source.valid_for(workspace) || state.fences.contains_key(&consumer) {
            return Err(crate::remote_ssh::denied("ssh_grant_required"));
        }
        let current = self
            .ssh_connections
            .get()
            .and_then(|c| c.get(&source.connection_id))
            .ok_or_else(|| crate::remote_ssh::denied("ssh_grant_required"))?;
        if current.source(workspace) != *source {
            return Err(crate::remote_ssh::denied("ssh_configuration_changed"));
        }
        state
            .remote_ssh
            .grants
            .iter()
            .find(|g| {
                g.workspace_id == workspace
                    && g.consumer_session_id == consumer
                    && g.source == *source
            })
            .ok_or_else(|| crate::remote_ssh::denied("ssh_grant_required"))
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn grant_remote_ssh(
        &self,
        creator: Uuid,
        workspace: Uuid,
        consumer: Uuid,
        id: &str,
        expected: &str,
        scopes: &[String],
        generation: u64,
    ) -> Result<RemoteSshGrant, RpcError> {
        if !cfg!(target_os = "linux") || [creator, workspace, consumer].iter().any(Uuid::is_nil) {
            return Err(crate::remote_ssh::denied("ssh_unavailable"));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        if generation == u64::MAX
            || state.generation != generation
            || state.fences.contains_key(&consumer)
        {
            return Err(denied("session_history_lifecycle_changed"));
        }
        let connection = self
            .ssh_connections
            .get()
            .and_then(|c| c.get(id))
            .ok_or_else(|| crate::remote_ssh::denied("ssh_connection_not_found"))?;
        if connection.configuration_sha256 != expected {
            return Err(crate::remote_ssh::denied("ssh_configuration_changed"));
        }
        let source = connection.source(workspace);
        let mut requested: Vec<&str> = scopes.iter().map(String::as_str).collect();
        requested.sort_unstable();
        let mut required = source.required_scopes().to_vec();
        required.sort_unstable();
        if requested != required {
            return Err(crate::remote_ssh::denied("ssh_scope_mismatch"));
        }
        if let Some(grant) = state
            .remote_ssh
            .grants
            .iter()
            .find(|g| g.consumer_session_id == consumer && g.source == source)
        {
            if grant.created_by != creator {
                return Err(crate::remote_ssh::denied(
                    "ssh_grant_owned_by_another_client",
                ));
            }
            return Ok(grant.clone());
        }
        let mut sources = self.active_sources(&state, workspace, consumer)?;
        sources.insert(SourcePermission::remote_ssh(source.clone()));
        if sources.len() > MAX_SOURCES_PER_CONSUMER
            || state
                .remote_ssh
                .grants
                .iter()
                .filter(|g| g.created_by == creator)
                .count()
                >= MAX_GRANTS_PER_CLIENT
        {
            return Err(denied("session_history_source_limit"));
        }
        let grant = RemoteSshGrant {
            grant_id: Uuid::new_v4(),
            target: "remote_ssh",
            scope: source.grant_scope(),
            created_by: creator,
            workspace_id: workspace,
            consumer_session_id: consumer,
            source,
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        state.remote_ssh.grants.push(grant.clone());
        state.remote_ssh.record(&grant, "created");
        Ok(grant)
    }
    pub(crate) fn revoke_remote_ssh(
        &self,
        creator: Uuid,
        id: Uuid,
    ) -> Result<RemoteSshGrant, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let index = state
            .remote_ssh
            .grants
            .iter()
            .position(|g| g.created_by == creator && g.grant_id == id)
            .ok_or_else(|| crate::remote_ssh::denied("ssh_grant_not_found"))?;
        let grant = state.remote_ssh.grants.remove(index);
        state.remote_ssh.record(&grant, "revoked");
        drop(state);
        self.notify_remote_ssh(&grant);
        Ok(grant)
    }
    fn notify_remote_ssh(&self, grant: &RemoteSshGrant) {
        if let Some(sender) = &self.notifications {
            let _=sender.send(wire::CoreEvent {client_ref:grant.created_by,event:wire::notification("grant.revoked",json!({"target":"remote_ssh","grant_id":grant.grant_id,"scope":grant.scope,"consumer_session_id":grant.consumer_session_id}))});
        }
    }
    pub(crate) fn snapshot_remote_ssh(&self, creator: Uuid) -> Result<serde_json::Value, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let grants: Vec<_> = state
            .remote_ssh
            .grants
            .iter()
            .filter(|g| g.created_by == creator)
            .collect();
        let events: Vec<_> = state
            .remote_ssh
            .history
            .get(&creator)
            .into_iter()
            .flat_map(|e| e.iter().rev())
            .collect();
        Ok(
            json!({"version":1,"target":"remote_ssh","scope":"read","grants":grants,"history":{"retention":"current_client_memory","limit":128,"truncated":state.remote_ssh.truncated.contains(&creator),"events":events}}),
        )
    }
    pub(crate) fn remote_ssh_available(&self, consumer: Uuid) -> bool {
        cfg!(target_os = "linux")
            && self.state.lock().is_ok_and(|s| {
                !s.fences.contains_key(&consumer)
                    && s.remote_ssh
                        .grants
                        .iter()
                        .any(|g| g.consumer_session_id == consumer)
            })
    }
    pub(crate) fn remote_ssh_exec_configured(&self) -> bool {
        cfg!(target_os = "linux")
            && self
                .ssh_connections
                .get()
                .is_some_and(|connections| connections.values().any(|c| c.config.allow_execute))
    }
    pub(crate) fn remote_ssh_exec_available(&self, consumer: Uuid) -> bool {
        cfg!(target_os = "linux")
            && self.state.lock().is_ok_and(|s| {
                !s.fences.contains_key(&consumer)
                    && s.remote_ssh
                        .grants
                        .iter()
                        .any(|g| g.consumer_session_id == consumer && g.source.execute)
            })
    }
    pub(crate) fn remote_ssh_write_configured(&self) -> bool {
        cfg!(target_os = "linux")
            && self
                .ssh_connections
                .get()
                .is_some_and(|connections| connections.values().any(|c| c.config.allow_write))
    }
    pub(crate) fn remote_ssh_write_available(&self, consumer: Uuid) -> bool {
        cfg!(target_os = "linux")
            && self.state.lock().is_ok_and(|s| {
                !s.fences.contains_key(&consumer)
                    && s.remote_ssh
                        .grants
                        .iter()
                        .any(|g| g.consumer_session_id == consumer && g.source.write)
            })
    }
    pub(crate) fn remote_ssh_sources(
        &self,
        workspace: Uuid,
        consumer: Uuid,
    ) -> Result<Vec<CapturedRemoteSsh>, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        if !cfg!(target_os = "linux")
            || workspace.is_nil()
            || consumer.is_nil()
            || state.fences.contains_key(&consumer)
        {
            return Err(crate::remote_ssh::denied("ssh_unavailable"));
        }
        let mut result = Vec::new();
        for grant in state
            .remote_ssh
            .grants
            .iter()
            .filter(|g| g.workspace_id == workspace && g.consumer_session_id == consumer)
        {
            self.match_remote_ssh(&state, workspace, consumer, &grant.source)?;
            let connection = self
                .ssh_connections
                .get()
                .and_then(|c| c.get(&grant.source.connection_id))
                .ok_or_else(|| crate::remote_ssh::denied("ssh_grant_required"))?
                .clone();
            result.push(CapturedRemoteSsh {
                source: grant.source.clone(),
                connection,
                grant_id: grant.grant_id,
            });
        }
        Ok(result)
    }
    pub(crate) fn capture_remote_ssh(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        id: &str,
    ) -> Result<CapturedRemoteSsh, RpcError> {
        self.remote_ssh_sources(workspace, consumer)?
            .into_iter()
            .find(|c| c.source.connection_id == id)
            .ok_or_else(|| crate::remote_ssh::denied("ssh_grant_required"))
    }
    fn bound_remote_ssh(
        &self,
        state: &State,
        workspace: Uuid,
        consumer: Uuid,
        capture: &CapturedRemoteSsh,
    ) -> Result<(Vec<AccessGrant>, BTreeSet<SourcePermission>), RpcError> {
        let permission = SourcePermission::remote_ssh(capture.source.clone());
        let (grants, merged) =
            self.check_operation(state, workspace, consumer, &[permission].into(), None)?;
        if capture.connection.source(workspace) != capture.source
            || grants.len() != 1
            || grants[0].grant_id != capture.grant_id
        {
            return Err(crate::remote_ssh::denied("ssh_authority_expired"));
        }
        Ok((grants, merged))
    }
    pub(crate) fn check_bound_remote_ssh(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        capture: &CapturedRemoteSsh,
    ) -> Result<(), RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        self.bound_remote_ssh(&state, workspace, consumer, capture)
            .map(|_| ())
    }
    pub(crate) fn admit_bound_remote_ssh(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        capture: &CapturedRemoteSsh,
    ) -> Result<AccessGrant, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let (mut grants, merged) = self.bound_remote_ssh(&state, workspace, consumer, capture)?;
        let grant = grants
            .pop()
            .ok_or_else(|| crate::remote_ssh::denied("ssh_grant_required"))?;
        state.dependencies.insert(consumer, merged);
        Ok(grant)
    }
    pub(crate) fn new(notifications: tokio::sync::broadcast::Sender<wire::CoreEvent>) -> Self {
        Self {
            state: Mutex::new(State::default()),
            pdf_preview_changed: tokio::sync::Notify::new(),
            image_upload_changed: tokio::sync::Notify::new(),
            image_upload_sweeper: std::sync::atomic::AtomicBool::new(false),
            notifications: Some(notifications),
            roots: OnceLock::new(),
            ssh_connections: OnceLock::new(),
        }
    }

    pub(crate) fn install_roots(&self, primary: Arc<crate::tools::ToolHost>) {
        if let Some(sender) = &self.notifications {
            self.roots
                .get_or_init(|| Arc::new(RootAccess::new(primary, sender.clone())));
        }
    }
    pub(crate) fn roots(&self) -> Result<&Arc<RootAccess>, RpcError> {
        self.roots
            .get()
            .ok_or_else(|| denied("workspace_roots_unavailable"))
    }
    pub(crate) fn roots_available(&self, consumer: Uuid) -> bool {
        self.state.lock().is_ok_and(|s| {
            !s.fences.contains_key(&consumer)
                && self
                    .roots
                    .get()
                    .is_some_and(|roots| roots.available(consumer))
        })
    }
    fn active_sources(
        &self,
        state: &State,
        workspace: Uuid,
        consumer: Uuid,
    ) -> Result<BTreeSet<SourcePermission>, RpcError> {
        let mut sources: BTreeSet<_> = state
            .grants
            .iter()
            .filter(|g| g.consumer_session_id == consumer)
            .map(HistoryGrant::permission)
            .collect();
        sources.extend(
            state
                .remote_ssh
                .grants
                .iter()
                .filter(|g| g.workspace_id == workspace && g.consumer_session_id == consumer)
                .map(|g| SourcePermission::remote_ssh(g.source.clone())),
        );
        if let Some(roots) = self.roots.get() {
            sources.extend(
                roots
                    .sources(workspace, consumer)?
                    .into_iter()
                    .map(SourcePermission::Root),
            );
            sources.extend(
                roots
                    .document_sources(workspace, consumer)?
                    .into_iter()
                    .map(SourcePermission::root_document),
            );
            sources.extend(
                roots
                    .image_sources(workspace, consumer)?
                    .into_iter()
                    .map(SourcePermission::root_image),
            );
        }
        if let Some(consumed) = state.dependencies.get(&consumer) {
            sources.extend(consumed.iter().cloned());
        }
        Ok(sources)
    }
    pub(crate) fn grant_root(
        &self,
        creator: Uuid,
        workspace: Uuid,
        consumer: Uuid,
        root: PreparedRoot,
        generation: u64,
    ) -> Result<RootGrant, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        if generation == u64::MAX
            || state.generation != generation
            || state.fences.contains_key(&consumer)
        {
            return Err(denied("session_history_lifecycle_changed"));
        }
        let mut sources = self.active_sources(&state, workspace, consumer)?;
        sources.insert(SourcePermission::Root(root.source().clone()));
        if root.document_read() {
            sources.insert(SourcePermission::root_document(root.source().clone()));
        }
        if root.image_read() {
            sources.insert(SourcePermission::root_image(root.source().clone()));
        }
        if sources.len() > MAX_SOURCES_PER_CONSUMER {
            return Err(denied("session_history_source_limit"));
        }
        self.roots()?.grant(creator, workspace, consumer, root)
    }
    pub(crate) fn revoke_root(&self, creator: Uuid, id: Uuid) -> Result<RootGrant, RpcError> {
        let _state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        self.roots()?.revoke(creator, id)
    }
    fn notify(&self, grant: &HistoryGrant) {
        if let Some(sender) = &self.notifications {
            let _ = sender.send(wire::CoreEvent { client_ref:grant.created_by,
                event:wire::notification("grant.revoked", json!({"grant_id":grant.grant_id,"scope":"read",
                    "target":grant.target,"consumer_session_id":grant.consumer_session_id,"source_session_id":grant.source_session_id})) });
        }
    }
    /// Capture before source/consumer validation on the blocking worker. A
    /// concurrent lifecycle transition invalidates that validation for commit.
    pub(crate) fn prepare_generation(&self) -> Result<u64, RpcError> {
        let generation = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?
            .generation;
        if generation == u64::MAX {
            return Err(denied("grant_generation_exhausted"));
        }
        Ok(generation)
    }

    /// Typed operator downloads also fence against session archive/restore. The
    /// caller holds Storage at its authority checkpoints; SQLite removes any
    /// durable row before either endpoint can be restored.
    pub(crate) fn check_document_grant_generation(
        &self,
        generation: u64,
        sessions: &[Uuid],
    ) -> Result<(), RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        if state.generation != generation || sessions.iter().any(|id| state.fences.contains_key(id))
        {
            return Err(denied("document_grant_lifecycle_changed"));
        }
        Ok(())
    }

    /// Caller must already have validated both sessions in the same workspace,
    /// and hold Core's client-registration guard through this memory mutation.
    #[cfg(test)]
    pub(crate) fn grant(
        &self,
        creator: Uuid,
        workspace: Uuid,
        consumer: Uuid,
        source: Uuid,
        prepared: u64,
    ) -> Result<HistoryGrant, RpcError> {
        self.grant_for(
            creator,
            workspace,
            consumer,
            SourcePermission::history(source),
            prepared,
        )
    }

    pub(crate) fn grant_for(
        &self,
        creator: Uuid,
        workspace: Uuid,
        consumer: Uuid,
        permission: SourcePermission,
        prepared: u64,
    ) -> Result<HistoryGrant, RpcError> {
        self.grant_for_scope(creator, workspace, consumer, permission, None, prepared)
    }
    /// Restore only explicit session-lifetime grants before admitting any runtime work.
    pub(crate) fn load_session_grants(
        &self,
        store: &crate::storage::Storage,
    ) -> Result<(), RpcError> {
        let grants = store.session_history_grants(128)?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        state.grants.retain(|g| g.lifetime.is_none());
        state.grants.extend(grants);
        Ok(())
    }

    /// Only the trusted operator ingress may call this. The caller holds
    /// Storage and the client registry in that order through the commit.
    pub(crate) fn grant_session_for(
        &self,
        store: &crate::storage::Storage,
        creator: Uuid,
        workspace: Uuid,
        consumer: Uuid,
        permission: SourcePermission,
        generation: u64,
    ) -> Result<HistoryGrant, RpcError> {
        let SourcePermission::Session(source) = &permission else {
            return Err(RpcError::invalid_params(
                "session lifetime requires a history source",
            ));
        };
        if [creator, workspace, consumer, source.session_id]
            .iter()
            .any(Uuid::is_nil)
            || !permission.valid_for(workspace, consumer)
            || source.source_workspace_id.is_some()
            || source.target != ReadTarget::SessionHistory
        {
            return Err(RpcError::invalid_params(
                "session lifetime requires same-workspace history",
            ));
        }
        store.require_workspace_active()?;
        store.validate_history_grant_source(consumer, workspace)?;
        store.validate_history_grant_source(source.session_id, workspace)?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        if generation == u64::MAX
            || generation != state.generation
            || state.fences.contains_key(&consumer)
            || state.fences.contains_key(&source.session_id)
        {
            return Err(denied("session_history_lifecycle_changed"));
        }
        if let Some(existing) = state.grants.iter().find(|g| {
            g.lifetime.is_some()
                && g.workspace_id == workspace
                && g.consumer_session_id == consumer
                && g.permission() == permission
        }) {
            return Ok(existing.clone());
        }
        if state.grants.iter().filter(|g| g.lifetime.is_some()).count() >= 128 {
            return Err(denied("session_history_grant_limit"));
        }
        let mut sources = self.active_sources(&state, workspace, consumer)?;
        sources.insert(permission.clone());
        if sources.len() > MAX_SOURCES_PER_CONSUMER {
            return Err(denied("session_history_source_limit"));
        }
        let grant = HistoryGrant {
            selected: None,
            target: source.target,
            grant_id: Uuid::new_v4(),
            created_by: creator,
            workspace_id: workspace,
            consumer_session_id: consumer,
            source_session_id: source.session_id,
            source_workspace_id: None,
            read_operation_id: None,
            lifetime: Some("session"),
            created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        };
        store.insert_session_history_grant(&grant)?;
        state.grants.push(grant.clone());
        state.record(&grant, "granted", creator.to_string());
        Ok(grant)
    }

    pub(crate) fn revoke_session_grant(
        &self,
        store: &crate::storage::Storage,
        creator: Uuid,
        id: Uuid,
    ) -> Result<HistoryGrant, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let index = state
            .grants
            .iter()
            .position(|g| g.lifetime.is_some() && g.grant_id == id)
            .ok_or_else(|| denied("session_history_grant_not_found"))?;
        store.delete_session_history_grant(id)?;
        let grant = state.grants.remove(index);
        state.record_for(creator, &grant, "revoked", creator.to_string());
        drop(state);
        self.notify(&grant);
        Ok(grant)
    }

    pub(crate) fn revoke(&self, creator: Uuid, id: Uuid) -> Result<HistoryGrant, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let index = state
            .grants
            .iter()
            .position(|g| g.lifetime.is_none() && g.created_by == creator && g.grant_id == id)
            .ok_or_else(|| denied("session_history_grant_not_found"))?;
        let grant = state.grants.remove(index);
        state.record(&grant, "revoked", creator.to_string());
        drop(state);
        self.notify(&grant);
        Ok(grant)
    }

    pub(crate) fn snapshot(&self, creator: Uuid) -> Result<serde_json::Value, RpcError> {
        self.snapshot_for(creator, ReadTarget::SessionHistory)
    }

    pub(crate) fn snapshot_for(
        &self,
        creator: Uuid,
        target: ReadTarget,
    ) -> Result<serde_json::Value, RpcError> {
        self.snapshot_scoped(creator, target, false)
    }

    pub(crate) fn snapshot_with_session_grants(
        &self,
        creator: Uuid,
    ) -> Result<serde_json::Value, RpcError> {
        self.snapshot_scoped(creator, ReadTarget::SessionHistory, true)
    }

    fn snapshot_scoped(
        &self,
        creator: Uuid,
        target: ReadTarget,
        include_session: bool,
    ) -> Result<serde_json::Value, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let grants: Vec<_> = state
            .grants
            .iter()
            .filter(|g| {
                g.target == target
                    && if g.lifetime.is_some() {
                        include_session
                    } else {
                        g.created_by == creator
                    }
            })
            .collect();
        let changes = state.changes.get(&creator);
        let events: Vec<_> = changes
            .into_iter()
            .flat_map(|c| c.events.iter().rev())
            .filter(|event| {
                event.grant.target == target && (include_session || event.grant.lifetime.is_none())
            })
            .collect();
        Ok(
            json!({"version":1,"target":target,"scope":"read","grants":grants,
            "history":{"retention":"current_client_memory","limit":HISTORY_LIMIT,
                "truncated":changes.is_some_and(|c| c.truncated),"events":events}}),
        )
    }

    pub(crate) fn freeze_history_grants(
        &self,
        consumer: Uuid,
    ) -> Result<FrozenHistoryGrants, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        if state.fences.contains_key(&consumer) {
            return Ok(FrozenHistoryGrants::default());
        }
        let grants = state
            .grants
            .iter()
            .filter(|g| {
                g.consumer_session_id == consumer
                    && !state.fences.contains_key(&g.source_session_id)
            })
            .map(|g| (g.grant_id, (g.target, g.source_session_id)))
            .collect();
        let managed = state
            .managed
            .iter()
            .filter(|(_, grant)| grant.source.receiving_session == consumer && grant.next.is_some())
            .map(|(&id, _)| id)
            .collect();
        Ok(FrozenHistoryGrants { grants, managed })
    }

    pub(crate) fn available(&self, consumer: Uuid) -> bool {
        self.available_for(consumer, ReadTarget::SessionHistory)
    }

    pub(crate) fn available_for(&self, consumer: Uuid, target: ReadTarget) -> bool {
        self.state.lock().is_ok_and(|state| {
            !state.fences.contains_key(&consumer)
                && state.grants.iter().any(|g| {
                    g.consumer_session_id == consumer
                        && g.target == target
                        && !state.fences.contains_key(&g.source_session_id)
                })
        })
    }

    pub(crate) fn has_dependencies(&self, consumer: Uuid) -> bool {
        // An unavailable registry must not permit implicit member inheritance.
        self.state.lock().map_or(true, |s| {
            s.dependencies.get(&consumer).is_some_and(|d| !d.is_empty())
        })
    }

    #[cfg(test)]
    pub(crate) fn sources(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        target: ReadTarget,
    ) -> Result<Vec<SourcePermission>, RpcError> {
        self.sources_scoped(workspace, consumer, target, None)
    }

    pub(crate) fn sources_scoped(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        target: ReadTarget,
        frozen: Option<&FrozenHistoryGrants>,
    ) -> Result<Vec<SourcePermission>, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        if state.fences.contains_key(&consumer) {
            return Err(denied("session_history_lifecycle_pending"));
        }
        let sources: BTreeSet<_> = state
            .grants
            .iter()
            .filter(|g| {
                g.workspace_id == workspace
                    && g.consumer_session_id == consumer
                    && g.target == target
                    && !state.fences.contains_key(&g.source_session_id)
                    && frozen.is_none_or(|scope| scope.contains(g))
            })
            .map(HistoryGrant::permission)
            .collect();
        Ok(sources.into_iter().collect())
    }

    /// Only call on the actual DB/filesystem worker, immediately before reading.
    /// The returned metadata records admission; it is never a reusable permit.
    /// The durable dependency audit must commit before exposing any result.
    pub(crate) fn admit_sources(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        sources: &BTreeSet<SourcePermission>,
    ) -> Result<Vec<AccessGrant>, RpcError> {
        self.admit_operation(workspace, consumer, sources, None)
    }
    #[cfg(test)]
    pub(crate) fn admit_root_operation(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        source: &RootSource,
        name: &str,
    ) -> Result<Vec<AccessGrant>, RpcError> {
        self.admit_operation(
            workspace,
            consumer,
            &[SourcePermission::Root(source.clone())].into(),
            Some(RootOperation {
                permission: RootPermission {
                    source,
                    access: RootReadPermission::Ordinary,
                },
                name,
                host: None,
            }),
        )
    }
    pub(crate) fn admit_bound_root_operation(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        source: &RootSource,
        name: &str,
        host: &Arc<crate::tools::ToolHost>,
    ) -> Result<Vec<AccessGrant>, RpcError> {
        self.admit_operation(
            workspace,
            consumer,
            &[SourcePermission::Root(source.clone())].into(),
            Some(RootOperation {
                permission: RootPermission {
                    source,
                    access: RootReadPermission::Ordinary,
                },
                name,
                host: Some(host),
            }),
        )
    }
    /// Recheck a root-bound plan before metadata I/O without consuming any source.
    pub(crate) fn check_bound_root_operation(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        source: &RootSource,
        name: &str,
        host: &Arc<crate::tools::ToolHost>,
    ) -> Result<(), RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        self.check_operation(
            &state,
            workspace,
            consumer,
            &[SourcePermission::Root(source.clone())].into(),
            Some(RootOperation {
                permission: RootPermission {
                    source,
                    access: RootReadPermission::Ordinary,
                },
                name,
                host: Some(host),
            }),
        )?;
        Ok(())
    }

    pub(crate) fn check_bound_root_document(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        source: &RootSource,
        host: &Arc<crate::tools::ToolHost>,
    ) -> Result<(), RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        self.check_operation(
            &state,
            workspace,
            consumer,
            &[SourcePermission::root_document(source.clone())].into(),
            Some(RootOperation {
                permission: RootPermission {
                    source,
                    access: RootReadPermission::Document,
                },
                name: DOCUMENT_READ_TOOL,
                host: Some(host),
            }),
        )?;
        Ok(())
    }

    pub(crate) fn admit_bound_root_document(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        source: &RootSource,
        host: &Arc<crate::tools::ToolHost>,
        cancel: &tokio_util::sync::CancellationToken,
        not_after: std::time::Instant,
    ) -> Result<AccessGrant, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let (mut grants, merged) = self.check_operation(
            &state,
            workspace,
            consumer,
            &[SourcePermission::root_document(source.clone())].into(),
            Some(RootOperation {
                permission: RootPermission {
                    source,
                    access: RootReadPermission::Document,
                },
                name: DOCUMENT_READ_TOOL,
                host: Some(host),
            }),
        )?;
        if cancel.is_cancelled() || std::time::Instant::now() >= not_after {
            return Err(denied("root_document_publication_expired"));
        }
        let grant = grants.pop().ok_or_else(|| denied("root_grant_required"))?;
        debug_assert!(grants.is_empty());
        state.dependencies.insert(consumer, merged);
        Ok(grant)
    }

    pub(crate) fn check_primary_image(
        &self,
        workspace: Uuid,
        session: Uuid,
        source: &RootSource,
        host: &Arc<crate::tools::ToolHost>,
    ) -> Result<(), RpcError> {
        let (primary, current) = self.roots()?.primary_image_host(workspace)?;
        if primary != *source || !Arc::ptr_eq(&current, host) {
            return Err(denied("primary_image_workspace_changed"));
        }
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        self.check_operation(
            &state,
            workspace,
            session,
            &[SourcePermission::primary_image(source.clone(), session)].into(),
            None,
        )?;
        Ok(())
    }

    pub(crate) fn admit_primary_image(
        &self,
        workspace: Uuid,
        session: Uuid,
        source: &RootSource,
        host: &Arc<crate::tools::ToolHost>,
        cancel: &tokio_util::sync::CancellationToken,
        not_after: std::time::Instant,
    ) -> Result<AccessGrant, RpcError> {
        let (primary, current) = self.roots()?.primary_image_host(workspace)?;
        if primary != *source || !Arc::ptr_eq(&current, host) {
            return Err(denied("primary_image_workspace_changed"));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let (mut grants, merged) = self.check_operation(
            &state,
            workspace,
            session,
            &[SourcePermission::primary_image(source.clone(), session)].into(),
            None,
        )?;
        if cancel.is_cancelled() || std::time::Instant::now() >= not_after {
            return Err(denied("root_image_publication_expired"));
        }
        let grant = grants
            .pop()
            .ok_or_else(|| denied("primary_image_unavailable"))?;
        state.dependencies.insert(session, merged);
        Ok(grant)
    }

    pub(crate) fn check_bound_root_image(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        source: &RootSource,
        host: &Arc<crate::tools::ToolHost>,
    ) -> Result<(), RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        self.check_operation(
            &state,
            workspace,
            consumer,
            &[SourcePermission::root_image(source.clone())].into(),
            Some(RootOperation {
                permission: RootPermission {
                    source,
                    access: RootReadPermission::Image,
                },
                name: IMAGE_READ_TOOL,
                host: Some(host),
            }),
        )?;
        Ok(())
    }

    pub(crate) fn admit_bound_root_image(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        source: &RootSource,
        host: &Arc<crate::tools::ToolHost>,
        cancel: &tokio_util::sync::CancellationToken,
        not_after: std::time::Instant,
    ) -> Result<AccessGrant, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let (mut grants, merged) = self.check_operation(
            &state,
            workspace,
            consumer,
            &[SourcePermission::root_image(source.clone())].into(),
            Some(RootOperation {
                permission: RootPermission {
                    source,
                    access: RootReadPermission::Image,
                },
                name: IMAGE_READ_TOOL,
                host: Some(host),
            }),
        )?;
        if cancel.is_cancelled() || std::time::Instant::now() >= not_after {
            return Err(denied("root_image_publication_expired"));
        }
        let grant = grants.pop().ok_or_else(|| denied("root_grant_required"))?;
        debug_assert!(grants.is_empty());
        state.dependencies.insert(consumer, merged);
        Ok(grant)
    }

    /// Validate the exact image provenance needed by public replay without
    /// changing the consumer's existing dependencies or granting new access.
    /// The caller must separately validate the active workspace and session.
    pub(crate) fn check_root_image_sources(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        sources: &BTreeSet<SourcePermission>,
    ) -> Result<(), RpcError> {
        if sources.is_empty() {
            return Ok(());
        }
        if workspace.is_nil()
            || consumer.is_nil()
            || sources.len() > MAX_SOURCES_PER_CONSUMER
            || sources.iter().any(|source| {
                source.root_image_source().is_none() || !source.valid_for(workspace, consumer)
            })
        {
            return Err(denied("root_image_grant_required"));
        }
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        if state.fences.contains_key(&consumer) {
            return Err(denied("session_history_lifecycle_pending"));
        }
        self.match_sources(&state, workspace, consumer, sources)
            .map_err(|_| denied("root_image_grant_required"))?;
        Ok(())
    }

    fn admit_operation(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        sources: &BTreeSet<SourcePermission>,
        operation: Option<RootOperation<'_>>,
    ) -> Result<Vec<AccessGrant>, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let (grants, merged) =
            self.check_operation(&state, workspace, consumer, sources, operation)?;
        state.dependencies.insert(consumer, merged);
        Ok(grants)
    }

    fn check_operation(
        &self,
        state: &State,
        workspace: Uuid,
        consumer: Uuid,
        sources: &BTreeSet<SourcePermission>,
        operation: Option<RootOperation<'_>>,
    ) -> Result<(Vec<AccessGrant>, BTreeSet<SourcePermission>), RpcError> {
        if sources.is_empty()
            || sources.len() > MAX_SOURCES_PER_CONSUMER
            || sources
                .iter()
                .any(|source| !source.valid_for(workspace, consumer))
        {
            return Err(denied("session_history_source_limit"));
        }
        if state.fences.contains_key(&consumer)
            || sources.iter().any(|source| {
                source
                    .session_id()
                    .is_some_and(|id| state.fences.contains_key(&id))
            })
        {
            return Err(denied("session_history_lifecycle_pending"));
        }
        // Include already consumed context in the same authorization instant.
        // A revoke between the caller's context check and this read must not
        // admit a new action derived from now-inaccessible evidence.
        let mut merged = sources.clone();
        if let Some(dependencies) = state.dependencies.get(&consumer) {
            merged.extend(dependencies.iter().cloned());
        }
        if merged.len() > MAX_SOURCES_PER_CONSUMER {
            return Err(denied("session_history_source_limit"));
        }
        let grants = self
            .match_sources_for(state, workspace, consumer, &merged, operation)?
            .into_iter()
            .filter(|grant| sources.contains(&grant.source))
            .collect();
        Ok((grants, merged))
    }

    // Lock order is always HistoryAccess -> RootAccess. Both kinds must be
    // current at one instant; callers retain the outer lock through this check.
    fn match_sources(
        &self,
        state: &State,
        workspace: Uuid,
        consumer: Uuid,
        sources: &BTreeSet<SourcePermission>,
    ) -> Result<Vec<AccessGrant>, RpcError> {
        self.match_sources_for(state, workspace, consumer, sources, None)
    }
    fn match_sources_for(
        &self,
        state: &State,
        workspace: Uuid,
        consumer: Uuid,
        sources: &BTreeSet<SourcePermission>,
        operation: Option<RootOperation<'_>>,
    ) -> Result<Vec<AccessGrant>, RpcError> {
        let mut grants = Vec::new();
        let mut roots = BTreeMap::new();
        for source in sources {
            match source {
                SourcePermission::Session(source) => {
                    if state.fences.contains_key(&source.session_id) {
                        return Err(denied("session_history_lifecycle_pending"));
                    }
                    let grant = state
                        .grants
                        .iter()
                        .find(|g| {
                            g.workspace_id == workspace
                                && g.consumer_session_id == consumer
                                && g.source_session_id == source.session_id
                                && g.selected == source.selected
                                && g.target == source.target
                                && g.source_workspace_id == source.source_workspace_id
                        })
                        .ok_or_else(|| denied("session_history_grant_required"))?;
                    grants.push(AccessGrant {
                        grant_id: grant.grant_id,
                        source: SourcePermission::Session(source.clone()),
                    });
                }
                SourcePermission::ManagedText(item) => {
                    let (&grant_id, _) = state
                        .managed
                        .iter()
                        .find(|(_, grant)| item.valid(workspace, consumer) && grant.source == *item)
                        .ok_or_else(|| denied("managed_text_revoked"))?;
                    grants.push(AccessGrant {
                        grant_id,
                        source: source.clone(),
                    });
                }
                SourcePermission::WorkspaceText(source) => {
                    if source.workspace_id != workspace
                        || state.fences.contains_key(&source.workspace_text_session_id)
                        || !state.workspace_text_sources.contains(source)
                    {
                        return Err(denied("workspace_text_source_unavailable"));
                    }
                }
                SourcePermission::Root(root) => {
                    roots.insert(
                        RootPermission {
                            source: root,
                            access: RootReadPermission::Ordinary,
                        },
                        source,
                    );
                }
                SourcePermission::RootDocument(document) => {
                    roots.insert(
                        RootPermission {
                            source: &document.root,
                            access: RootReadPermission::Document,
                        },
                        source,
                    );
                }
                SourcePermission::RootImage(image) if image.owner_session_id.is_some() => {
                    // A frozen primary image belongs to the persistent workspace
                    // and its original session. The recorded path is historical
                    // provenance, not live filesystem authority. New reads check
                    // the current primary source and host before reaching here.
                    if image.owner_session_id != Some(consumer) || !image.root.valid_for(workspace)
                    {
                        return Err(denied("primary_image_session_required"));
                    }
                    grants.push(AccessGrant {
                        grant_id: image.root.root_id,
                        source: source.clone(),
                    });
                }
                SourcePermission::RootImage(image) => {
                    roots.insert(
                        RootPermission {
                            source: &image.root,
                            access: RootReadPermission::Image,
                        },
                        source,
                    );
                }
                SourcePermission::RemoteSsh(ssh) => {
                    let grant = self.match_remote_ssh(state, workspace, consumer, &ssh.ssh)?;
                    grants.push(AccessGrant {
                        grant_id: grant.grant_id,
                        source: source.clone(),
                    });
                }
                SourcePermission::GlobalKb(source) => {
                    // Global KB is shared read-only content, not another
                    // workspace. Use the verified scope ID as the implicit
                    // read authority identifier in source-aligned audits.
                    grants.push(AccessGrant {
                        grant_id: source.global_scope_id,
                        source: SourcePermission::GlobalKb(source.clone()),
                    });
                }
            }
        }
        if !roots.is_empty() {
            let matched = self.roots()?.admit_operation(
                workspace,
                consumer,
                roots.keys().copied(),
                operation,
            )?;
            grants.extend(
                roots
                    .into_values()
                    .zip(matched)
                    .map(|(source, grant)| AccessGrant {
                        grant_id: grant.grant_id,
                        source: source.clone(),
                    }),
            );
        }
        Ok(grants)
    }

    /// Only Storage can supply the live proof. A journal receipt can name a
    /// dependency, but cannot populate this set or bypass a lifecycle fence.
    pub(crate) fn confirm_workspace_text_source(
        &self,
        witness: crate::storage::WorkspaceTextWitness,
    ) -> Result<(), RpcError> {
        let source = witness.source();
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        if state.fences.contains_key(&source.workspace_text_session_id) {
            return Err(denied("session_history_lifecycle_pending"));
        }
        state.workspace_text_sources.insert(source);
        Ok(())
    }

    pub(crate) fn unconfirmed_workspace_text_sources(
        &self,
        consumer: Uuid,
    ) -> Result<Vec<WorkspaceTextSource>, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        Ok(state
            .dependencies
            .get(&consumer)
            .into_iter()
            .flatten()
            .filter_map(|source| match source {
                SourcePermission::WorkspaceText(source)
                    if !state.workspace_text_sources.contains(source) =>
                {
                    Some(*source)
                }
                _ => None,
            })
            .collect())
    }

    pub(crate) fn dependencies_loaded(&self, consumer: Uuid) -> bool {
        self.state
            .lock()
            .is_ok_and(|s| s.loaded.contains_key(&consumer))
    }

    /// Verified audit is descriptive provenance. Merge rather than replace so
    /// a slow warm-up cannot erase a concurrent newly admitted dependency.
    pub(crate) fn load_dependencies(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        sources: BTreeSet<SourcePermission>,
    ) -> Result<(), RpcError> {
        if workspace.is_nil()
            || consumer.is_nil()
            || sources
                .iter()
                .any(|source| !source.valid_for(workspace, consumer))
        {
            return Err(denied("session_history_provenance_invalid"));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        if state
            .loaded
            .get(&consumer)
            .is_some_and(|loaded| *loaded != workspace)
        {
            return Err(denied("session_history_workspace_changed"));
        }
        let dependencies = state.dependencies.entry(consumer).or_default();
        let merged: BTreeSet<_> = dependencies.union(&sources).cloned().collect();
        if merged.len() > MAX_SOURCES_PER_CONSUMER {
            return Err(denied("session_history_source_limit"));
        }
        *dependencies = merged;
        state.loaded.insert(consumer, workspace);
        Ok(())
    }

    /// Re-run for every main/summary/approval/retry request at actual transport
    /// admission, and for new tools derived from the consumer's history.
    pub(crate) fn check_consumer(&self, workspace: Uuid, consumer: Uuid) -> Result<(), RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        self.check_consumer_state(&state, workspace, consumer)
    }

    fn check_consumer_state(
        &self,
        state: &State,
        workspace: Uuid,
        consumer: Uuid,
    ) -> Result<(), RpcError> {
        if state.loaded.get(&consumer) != Some(&workspace) {
            return Err(denied("session_history_provenance_unloaded"));
        }
        if state.fences.contains_key(&consumer) {
            return Err(denied("session_history_lifecycle_pending"));
        }
        if let Some(sources) = state.dependencies.get(&consumer) {
            self.match_sources(state, workspace, consumer, sources)
                .map_err(|_| denied("session_history_context_revoked"))?;
        }
        Ok(())
    }

    /// Storage already holds its worker lock. A catalog-only receipt has no
    /// admitted sources, but still rechecks the consumer before committing.
    pub(crate) fn commit_history_catalog<T>(
        &self,
        workspace: Uuid,
        consumer: Uuid,
        audit: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        self.check_consumer_state(&state, workspace, consumer)?;
        audit()
    }

    pub(crate) fn check_loaded_consumer(&self, consumer: Uuid) -> Result<(), RpcError> {
        let workspace = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?
            .loaded
            .get(&consumer)
            .copied()
            .ok_or_else(|| denied("session_history_provenance_unloaded"))?;
        self.check_consumer(workspace, consumer)
    }

    pub(crate) fn clear_client(&self, creator: Uuid) {
        if let Ok(mut state) = self.state.lock() {
            state.managed.retain(|_, grant| grant.creator != creator);
            state.pdf_previews.clear_client(creator);
            state.image_uploads.clear_client(creator);
            state
                .grants
                .retain(|g| g.lifetime.is_some() || g.created_by != creator);
            state.changes.remove(&creator);
            state.cross_operations.remove(&creator);
            state.model_kb.clear_client(creator);
            state.remote_ssh.grants.retain(|g| g.created_by != creator);
            state.remote_ssh.history.remove(&creator);
            state.remote_ssh.truncated.remove(&creator);
            if let Some(roots) = self.roots.get() {
                roots.clear_client(creator);
            }
            // Consumed dependencies survive logout, so another model request
            // cannot replay the old content merely because its Grant vanished.
        }
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.managed.clear();
            state.pdf_previews.clear();
            state.image_uploads.clear();
            state.grants.clear();
            state.changes.clear();
            state.cross_operations.clear();
            state.model_kb.clear();
            state.remote_ssh = crate::remote_ssh::Registry::default();
            if let Some(roots) = self.roots.get() {
                roots.clear();
            }
        }
    }

    pub(crate) fn with_image_uploads<T>(
        &self,
        session: Uuid,
        work: impl FnOnce(&mut image_uploads::Registry) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| image_uploads::unavailable())?;
        if state.fences.contains_key(&session) {
            return Err(image_uploads::unavailable());
        }
        work(&mut state.image_uploads)
    }

    #[cfg(test)]
    pub(crate) fn image_upload_entry_count(&self) -> usize {
        self.state.lock().unwrap().image_uploads.entry_count()
    }

    pub(crate) fn list_uploads(
        &self,
        client: Uuid,
        kind: image_uploads::Kind,
    ) -> Result<serde_json::Value, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| image_uploads::unavailable())?;
        Ok(state
            .image_uploads
            .list(client, kind, tokio::time::Instant::now()))
    }

    pub(crate) fn update_image_uploads(&self, work: impl FnOnce(&mut image_uploads::Registry)) {
        if let Ok(mut state) = self.state.lock() {
            work(&mut state.image_uploads);
            self.image_upload_changed.notify_waiters();
        }
    }

    pub(crate) async fn drain_image_uploads(&self, budget: std::time::Duration) -> bool {
        self.drain_image_uploads_with(budget, || async {}).await
    }

    async fn drain_image_uploads_with<F, Fut>(
        &self,
        budget: std::time::Duration,
        mut before_await: F,
    ) -> bool
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        tokio::time::timeout(budget, async {
            loop {
                let changed = self.image_upload_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self
                    .state
                    .lock()
                    .is_ok_and(|state| state.image_uploads.is_settled())
                {
                    break;
                }
                before_await().await;
                changed.await;
            }
        })
        .await
        .is_ok()
    }

    pub(crate) fn start_image_upload_sweeper(
        self: &Arc<Self>,
        stopping: Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::sync::atomic::Ordering;
        if self.image_upload_sweeper.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(15)).await;
                let Some(access) = weak.upgrade() else {
                    break;
                };
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                access.update_image_uploads(|registry| registry.prune(tokio::time::Instant::now()));
            }
        });
    }

    pub(crate) fn begin_preview(
        self: &Arc<Self>,
        client: Uuid,
        request: &PreviewRequest,
        office_ready: bool,
    ) -> Result<Lease, RpcError> {
        let mut state = self.state.lock().map_err(|_| pdf_preview::unavailable())?;
        if state.fences.contains_key(&request.session_id) {
            return Err(pdf_preview::source_unavailable());
        }
        let ticket = state.pdf_previews.start(
            client,
            request.preview_id,
            request.session_id,
            request.wait_budget(office_ready),
        )?;
        Ok(Lease::new(self.clone(), ticket))
    }

    pub(crate) fn cancel_pdf_preview(
        &self,
        client: Uuid,
        id: Uuid,
    ) -> Result<pdf_preview::Cancellation, RpcError> {
        self.state
            .lock()
            .map_err(|_| pdf_preview::unavailable())?
            .pdf_previews
            .cancel(client, id)
    }

    pub(crate) fn finish_pdf_preview(
        &self,
        ticket: &Arc<Ticket>,
        response_deadline: std::time::Instant,
    ) -> Result<(), RpcError> {
        let mut state = self.state.lock().map_err(|_| pdf_preview::unavailable())?;
        state.pdf_previews.check(ticket, response_deadline)?;
        state.pdf_previews.release(ticket);
        self.pdf_preview_changed.notify_waiters();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn check_pdf_preview(
        &self,
        ticket: &Arc<Ticket>,
        response_deadline: std::time::Instant,
    ) -> Result<(), RpcError> {
        self.state
            .lock()
            .map_err(|_| pdf_preview::unavailable())?
            .pdf_previews
            .check(ticket, response_deadline)
    }

    pub(crate) fn release_pdf_preview(&self, ticket: &Arc<Ticket>) {
        if let Ok(mut state) = self.state.lock() {
            state.pdf_previews.release(ticket);
            self.pdf_preview_changed.notify_waiters();
        }
    }

    pub(crate) fn pdf_previews_empty(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.pdf_previews.is_empty())
    }

    pub(crate) async fn drain_pdf_previews(&self, budget: std::time::Duration) -> bool {
        self.drain_pdf_previews_with(budget, || async {}).await
    }

    async fn drain_pdf_previews_with<F, Fut>(
        &self,
        budget: std::time::Duration,
        mut before_await: F,
    ) -> bool
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        tokio::time::timeout(budget, async {
            loop {
                let changed = self.pdf_preview_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.pdf_previews_empty() {
                    break;
                }
                before_await().await;
                changed.await;
            }
        })
        .await
        .is_ok()
    }

    pub(crate) fn fence(self: &Arc<Self>, session: Uuid) -> Result<LifecycleFence, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        state.generation = state
            .generation
            .checked_add(1)
            .ok_or_else(|| denied("grant_generation_exhausted"))?;
        *state.fences.entry(session).or_default() += 1;
        state.pdf_previews.cancel_session(session);
        state.image_uploads.clear_session(session);
        Ok(LifecycleFence {
            access: self.clone(),
            session,
        })
    }
}

pub(crate) struct LifecycleFence {
    access: Arc<HistoryAccess>,
    session: Uuid,
}
impl LifecycleFence {
    pub(crate) fn commit(&mut self) -> Result<Vec<HistoryGrant>, RpcError> {
        let mut state = self
            .access
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        state
            .managed
            .retain(|_, grant| grant.source.receiving_session != self.session);
        let removed: Vec<_> = state
            .grants
            .iter()
            .filter(|g| {
                g.consumer_session_id == self.session || g.source_session_id == self.session
            })
            .cloned()
            .collect();
        state.grants.retain(|g| {
            g.consumer_session_id != self.session && g.source_session_id != self.session
        });
        state
            .workspace_text_sources
            .retain(|s| s.workspace_text_session_id != self.session);
        for grant in &removed {
            if grant.lifetime.is_none() || state.changes.contains_key(&grant.created_by) {
                state.record(grant, "revoked", "core:session_lifecycle".into());
            }
        }
        if let Some(roots) = self.access.roots.get() {
            roots.clear_session(self.session)?;
        }
        let removed_ssh: Vec<_> = state
            .remote_ssh
            .grants
            .iter()
            .filter(|g| g.consumer_session_id == self.session)
            .cloned()
            .collect();
        state
            .remote_ssh
            .grants
            .retain(|g| g.consumer_session_id != self.session);
        for grant in &removed_ssh {
            state.remote_ssh.record(grant, "revoked");
        }
        let global_removed = state.model_kb.clear_session(self.session);
        drop(state);
        for grant in &removed_ssh {
            self.access.notify_remote_ssh(grant);
        }
        for grant in &global_removed {
            self.access.notify_model_global_kb(grant);
        }
        for grant in &removed {
            self.access.notify(grant);
        }
        Ok(removed)
    }
}
impl Drop for LifecycleFence {
    fn drop(&mut self) {
        if let Ok(mut state) = self.access.state.lock() {
            if let Some(count) = state.fences.get_mut(&self.session) {
                *count -= 1;
                if *count == 0 {
                    state.fences.remove(&self.session);
                }
            }
            // Even a failed transition invalidates preflight snapshots taken
            // while it was pending. Effective grants survive failed changes.
            state.generation = state.generation.saturating_add(1);
        }
    }
}

pub(crate) const AUDIT_ACTION: &str = "session_history_read";

#[cfg(test)]
#[path = "../tests/unit/history_access_global_kb.rs"]
mod global_kb_tests;
#[cfg(test)]
#[path = "../tests/unit/history_access.rs"]
mod tests;

#[cfg(test)]
mod drain_wakeup_tests {
    use super::*;
    use std::sync::{Mutex, atomic::AtomicBool};
    use std::time::Duration;

    #[tokio::test]
    async fn drain_image_uploads_does_not_lose_wakeup_between_state_check_and_await() {
        let access = Arc::new(HistoryAccess::default());
        let mut clients = crate::clients::ClientRegistry::new(8);
        let client = clients.open(Uuid::new_v4(), "drain-test").unwrap();
        let owner = crate::image_uploads::Owner {
            client,
            clients: Arc::new(Mutex::new(clients)),
            history: access.clone(),
            stopping: Arc::new(AtomicBool::new(false)),
        };
        let lease = owner
            .reserve_submit(Uuid::new_v4(), Uuid::new_v4())
            .unwrap();
        let mut lease = Some(lease);
        let drained = access
            .drain_image_uploads_with(Duration::from_millis(100), || {
                // Fire notify_waiters() strictly AFTER is_settled() returned false
                // and BEFORE changed.await is polled.
                drop(lease.take());
                async {}
            })
            .await;
        assert!(
            drained,
            "drain_image_uploads must observe notifications fired after unlocking state"
        );
    }

    #[tokio::test]
    async fn drain_pdf_previews_does_not_lose_wakeup_between_state_check_and_await() {
        let access = Arc::new(HistoryAccess::default());
        let ticket = access
            .state
            .lock()
            .unwrap()
            .pdf_previews
            .start(
                Uuid::new_v4(),
                Uuid::new_v4(),
                Uuid::new_v4(),
                Duration::from_secs(5),
            )
            .unwrap();
        let mut ticket = Some(ticket);
        let access_for_hook = access.clone();
        let drained = access
            .drain_pdf_previews_with(Duration::from_millis(100), || {
                if let Some(t) = ticket.take() {
                    access_for_hook.release_pdf_preview(&t);
                }
                async {}
            })
            .await;
        assert!(
            drained,
            "drain_pdf_previews must observe notifications fired after unlocking state"
        );
    }
}

pub(crate) enum HistoryQuery {
    Sources,
    Search(crate::storage::SearchSession),
    Event(crate::storage::ReadSessionEvent),
    WorkspaceText(WorkspaceTextQuery),
    ArtifactSources,
    ManagedSources,
    ManagedPage(ManagedReadArgs),
    ArtifactList(crate::storage::ListSessionArtifacts),
    ArtifactGet(crate::storage::ReadSessionArtifact),
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedReadArgs {
    pub(crate) grant_id: Uuid,
    #[serde(default)]
    pub(crate) offset: usize,
    pub(crate) max_bytes: Option<usize>,
}

pub(crate) enum WorkspaceTextQuery {
    Search(crate::storage::SearchSession),
    Event(crate::storage::ReadSessionEvent),
}

impl HistoryQuery {
    pub(crate) fn target(&self) -> ReadTarget {
        match self {
            Self::ArtifactSources | Self::ArtifactList(_) | Self::ArtifactGet(_) => {
                ReadTarget::SessionArtifacts
            }
            _ => ReadTarget::SessionHistory,
        }
    }
    pub(crate) fn method(&self) -> &'static str {
        match self {
            Self::Sources => "history.sources",
            Self::Search(_) | Self::WorkspaceText(WorkspaceTextQuery::Search(_)) => {
                "history.search"
            }
            Self::Event(_) | Self::WorkspaceText(WorkspaceTextQuery::Event(_)) => {
                "history.event.get"
            }
            Self::ManagedSources => managed_text::SOURCES,
            Self::ManagedPage(_) => managed_text::READ,
            Self::ArtifactSources => "history.artifact.sources",
            Self::ArtifactList(_) => "history.artifact.list",
            Self::ArtifactGet(_) => "history.artifact.get",
        }
    }
}
pub(crate) struct ReadContext {
    pub(crate) consumer: Uuid,
    pub(crate) run: Uuid,
    pub(crate) step: Uuid,
    pub(crate) call: Uuid,
    pub(crate) query: HistoryQuery,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccessAudit {
    pub(crate) action: String,
    pub(crate) version: u32,
    pub(crate) workspace_id: Uuid,
    pub(crate) consumer_session_id: Uuid,
    pub(crate) source_session_ids: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_permissions: Option<Vec<SourcePermission>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cross_read_authorizations: Option<Vec<CrossReadAuthorization>>,
    pub(crate) grant_ids: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) write_grant_id: Option<Uuid>,
    pub(crate) run_id: Uuid,
    pub(crate) step_id: Uuid,
    pub(crate) call_id: Uuid,
    pub(crate) method: String,
    pub(crate) result_bytes: u64,
    pub(crate) result_sha256: String,
}

mod cross_workspace;
pub(crate) use cross_workspace::CrossReadAuthorization;
