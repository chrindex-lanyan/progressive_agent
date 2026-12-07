use super::*;
use crate::document_uploads::DocumentFormat;
use crate::storage::{AssetSourceKey, AssetSourceKind, ReadSessionArtifact, Storage};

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
    pub(super) fn valid_source(&self) -> bool {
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

    pub(super) fn matches_artifact(&self, args: &ReadSessionArtifact) -> bool {
        matches!(self.source, SelectedSource::ToolArtifact {source_id, ordinal} | SelectedSource::InputImage {source_id, ordinal}
            if source_id == args.event_id && usize::from(ordinal) == args.artifact_index
                && self.expected_sha256 == args.expected_sha256)
    }

    pub(crate) fn image_key(&self) -> Option<AssetSourceKey> {
        match self.source {
            SelectedSource::InputImage { source_id, ordinal } => Some(AssetSourceKey {
                kind: AssetSourceKind::InputImage,
                source_id,
                ordinal,
            }),
            _ => None,
        }
    }

    pub(crate) fn verify(
        &mut self,
        store: &Storage,
        session: Uuid,
        check: &dyn Fn() -> Result<(), RpcError>,
    ) -> Result<(), RpcError> {
        match self.source {
            SelectedSource::ToolArtifact { source_id, ordinal } => {
                let key = AssetSourceKey {
                    kind: AssetSourceKind::ToolArtifact,
                    source_id,
                    ordinal,
                };
                let (asset, _) =
                    store.verified_asset_source(session, &key, &self.expected_sha256, check)?;
                if self.format.is_some() || asset.media_type != "text/plain; charset=utf-8" {
                    return Err(RpcError::invalid_params(
                        "selected model artifact must contain UTF-8 tool text",
                    ));
                }
            }
            SelectedSource::InputImage { source_id, ordinal } => {
                let key = AssetSourceKey {
                    kind: AssetSourceKind::InputImage,
                    source_id,
                    ordinal,
                };
                let (asset, _) =
                    store.verified_asset_source(session, &key, &self.expected_sha256, check)?;
                if self.format.is_some()
                    || !matches!(asset.media_type.as_str(), "image/png" | "image/jpeg")
                {
                    return Err(RpcError::invalid_params("unsupported original model image"));
                }
            }
            SelectedSource::InputDocument { document_id } => {
                let source = store
                    .bind_consumed_input_document(session, document_id, check)?
                    .document;
                if source.asset.sha256 != self.expected_sha256
                    || self.format.is_some_and(|f| f != source.format)
                {
                    return Err(crate::document_uploads::unavailable());
                }
                self.format = Some(source.format);
            }
        }
        Ok(())
    }
}

impl HistoryAccess {
    pub(crate) fn has_selected_documents(&self, consumer: Uuid) -> bool {
        self.state.lock().is_ok_and(|state| {
            state.grants.iter().any(|g| {
                g.consumer_session_id == consumer
                    && g.selected.as_ref().is_some_and(|item| {
                        matches!(item.source, SelectedSource::InputDocument { .. })
                    })
            })
        })
    }

    /// Discovery records the original source as a durable read dependency before
    /// document.inspect can use it. All later provider requests recheck that receipt.
    pub(crate) fn discovered_document(
        &self,
        consumer: Uuid,
        document: Uuid,
    ) -> Result<Option<(Uuid, String)>, RpcError> {
        let state = self
            .state
            .lock()
            .map_err(|_| denied("grant_registry_unavailable"))?;
        let scope = state.dependencies.get(&consumer).into_iter().flatten().find_map(|permission| {
            let SourcePermission::Session(s) = permission else { return None };
            let item = s.selected.as_ref()?;
            matches!(item.source, SelectedSource::InputDocument {document_id} if document_id == document)
                .then(|| (s.session_id, item.expected_sha256.clone()))
        });
        if scope.is_some() {
            let workspace = state
                .loaded
                .get(&consumer)
                .ok_or_else(|| denied("session_history_provenance_unloaded"))?;
            self.check_consumer_state(&state, *workspace, consumer)?;
        }
        Ok(scope)
    }
}
