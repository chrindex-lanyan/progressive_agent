//! Process-local single-session upload staging, lifecycle fences, and
//! replay-only audit deserialization types for legacy journals.
use crate::document_uploads::DocumentFormat;
use crate::image_uploads;
use crate::remote_ssh::RemoteSshSource;
use crate::wire::{self, RpcError};
use crate::workspace_roots::RootSource;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use uuid::Uuid;

pub(crate) const AUDIT_ACTION: &str = "session_history_read";
pub(crate) const MAX_SOURCES_PER_CONSUMER: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReadTarget {
    SessionHistory,
    SessionArtifacts,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum SelectedSource {
    ToolArtifact { source_id: Uuid, ordinal: u8 },
    InputImage { source_id: Uuid, ordinal: u8 },
    InputDocument { document_id: Uuid },
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SelectedAsset {
    pub(crate) source: SelectedSource,
    pub(crate) expected_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) format: Option<DocumentFormat>,
}

impl SelectedAsset {
    fn valid_source(&self) -> bool {
        match self.source {
            SelectedSource::ToolArtifact { source_id, ordinal }
            | SelectedSource::InputImage { source_id, ordinal } => {
                !source_id.is_nil() && ordinal < 128 && self.format.is_none()
            }
            SelectedSource::InputDocument { document_id } => {
                !document_id.is_nil() && self.format.is_some()
            }
        }
    }

    pub(crate) fn image_key(&self) -> Option<crate::storage::AssetSourceKey> {
        match self.source {
            SelectedSource::InputImage { source_id, ordinal } => {
                Some(crate::storage::AssetSourceKey {
                    kind: crate::storage::AssetSourceKind::InputImage,
                    source_id,
                    ordinal,
                })
            }
            _ => None,
        }
    }
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkspaceTextSource {
    pub(crate) workspace_id: Uuid,
    pub(crate) workspace_text_session_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedTextSource {
    pub(crate) receiving_workspace: Uuid,
    pub(crate) receiving_session: Uuid,
    pub(crate) source_workspace: Uuid,
    pub(crate) source_session: Uuid,
    pub(crate) file_read_event: Uuid,
    pub(crate) ordinal: u8,
    pub(crate) sha256: String,
    pub(crate) bytes: u64,
}

impl ManagedTextSource {
    fn valid(&self, workspace: Uuid, consumer: Uuid) -> bool {
        self.receiving_workspace == workspace
            && self.receiving_session == consumer
            && !self.receiving_workspace.is_nil()
            && !self.receiving_session.is_nil()
            && !self.source_workspace.is_nil()
            && !self.source_session.is_nil()
            && !self.file_read_event.is_nil()
            && self.source_workspace != self.receiving_workspace
            && self.source_session != self.receiving_session
            && self.ordinal < 128
            && self.bytes > 0
            && crate::document_uploads::sha256_valid(&self.sha256)
    }
}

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

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum SourcePermission {
    Session(SessionSource),
    WorkspaceText(WorkspaceTextSource),
    ManagedText(ManagedTextSource),
    Root(RootSource),
    RootDocument(RootDocumentSource),
    RootImage(RootImageSource),
    RemoteSsh(RemoteSshPermission),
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

    pub(crate) fn new(session_id: Uuid, target: ReadTarget) -> Self {
        Self::Session(SessionSource {
            session_id,
            target,
            selected: None,
            source_workspace_id: None,
        })
    }

    pub(crate) fn is_remote_ssh(&self) -> bool {
        matches!(self, Self::RemoteSsh(_))
    }

    pub(crate) fn is_root_document(&self) -> bool {
        matches!(self, Self::RootDocument(_))
    }

    pub(crate) fn is_root_image(&self) -> bool {
        matches!(self, Self::RootImage(_))
    }

    pub(crate) fn is_cross_workspace(&self) -> bool {
        matches!(self, Self::Session(s) if s.source_workspace_id.is_some())
    }

    pub(crate) fn is_workspace_text(&self) -> bool {
        matches!(self, Self::WorkspaceText(_))
    }

    pub(crate) fn session_id(&self) -> Option<Uuid> {
        match self {
            Self::Session(s) => Some(s.session_id),
            Self::WorkspaceText(s) => Some(s.workspace_text_session_id),
            Self::ManagedText(_)
            | Self::Root(_)
            | Self::RootDocument(_)
            | Self::RootImage(_)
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
            Self::RemoteSsh(source) => !consumer.is_nil() && source.ssh.valid_for(workspace),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CrossReadAuthorization {
    pub(crate) source: SessionSource,
    pub(crate) grant_id: Uuid,
    pub(crate) operation_id: Uuid,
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

#[derive(Default)]
struct State {
    image_uploads: image_uploads::Registry,
    fences: BTreeMap<Uuid, usize>,
}

pub(crate) struct HistoryAccess {
    state: Mutex<State>,
    image_upload_changed: tokio::sync::Notify,
    image_upload_sweeper: std::sync::atomic::AtomicBool,
    pub(crate) workbench_route: OnceLock<Uuid>,
}

impl Default for HistoryAccess {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            image_upload_changed: tokio::sync::Notify::new(),
            image_upload_sweeper: std::sync::atomic::AtomicBool::new(false),
            workbench_route: OnceLock::new(),
        }
    }
}

impl HistoryAccess {
    pub(crate) fn new(_notifications: tokio::sync::broadcast::Sender<wire::CoreEvent>) -> Self {
        Self::default()
    }

    pub(crate) fn clear_client(&self, creator: Uuid) {
        if let Ok(mut state) = self.state.lock() {
            state.image_uploads.clear_client(creator);
        }
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.image_uploads.clear();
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
        let access = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.tick().await;
            loop {
                tick.tick().await;
                if stopping.load(Ordering::Acquire) {
                    break;
                }
                access.update_image_uploads(|registry| registry.prune(tokio::time::Instant::now()));
            }
        });
    }

    pub(crate) fn fence(self: &Arc<Self>, session: Uuid) -> Result<LifecycleFence, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| RpcError::new(wire::CONFLICT, "session lifecycle fence unavailable"))?;
        *state.fences.entry(session).or_default() += 1;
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
    pub(crate) fn commit(&mut self) -> Result<(), RpcError> {
        let mut state =
            self.access.state.lock().map_err(|_| {
                RpcError::new(wire::CONFLICT, "session lifecycle fence unavailable")
            })?;
        state.image_uploads.clear_session(self.session);
        Ok(())
    }
}

impl Drop for LifecycleFence {
    fn drop(&mut self) {
        if let Ok(mut state) = self.access.state.lock()
            && let Some(count) = state.fences.get_mut(&self.session)
        {
            *count -= 1;
            if *count == 0 {
                state.fences.remove(&self.session);
            }
        }
    }
}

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
                drop(lease.take());
                async {}
            })
            .await;
        assert!(
            drained,
            "drain_image_uploads must observe notifications fired after unlocking state"
        );
    }
}
