//! Fixed-workspace operator sources include ordinary accepted documents with their original IDs.
use super::asset_grants::{AssetSource, AssetSourceKind};
use super::*;
use crate::document_uploads::DocumentFormat;

type Reply<T> = std::result::Result<T, RpcError>;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum DocumentKind {
    InputDocument,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentSource {
    kind: DocumentKind,
    document_id: Uuid,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub(crate) enum WorkbenchSource {
    Asset(AssetSourceKey),
    Document(DocumentSource),
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkbenchAsset {
    pub source: WorkbenchSource,
    pub reference: AssetRef,
    pub media_type: String,
}
impl From<AssetSource> for WorkbenchAsset {
    fn from(a: AssetSource) -> Self {
        Self {
            source: WorkbenchSource::Asset(a.source),
            reference: a.reference,
            media_type: a.media_type,
        }
    }
}
fn missing() -> RpcError {
    RpcError::new(NOT_FOUND, "shared asset unavailable")
}
impl Storage {
    pub(crate) fn verified_workbench_asset(
        &self,
        session: Uuid,
        source: &WorkbenchSource,
        expected: &str,
        check: &dyn Fn() -> Reply<()>,
    ) -> Reply<(WorkbenchAsset, Uuid)> {
        match source {
            WorkbenchSource::Asset(key) => {
                let (asset, evidence) =
                    self.verified_asset_source(session, key, expected, check)?;
                Ok((asset.into(), evidence))
            }
            WorkbenchSource::Document(key) => {
                let bound = self.bind_consumed_input_document(session, key.document_id, check)?;
                if bound.document.asset.sha256 != expected {
                    return Err(missing());
                }
                Ok((
                    WorkbenchAsset {
                        source: source.clone(),
                        reference: bound.document.asset,
                        media_type: bound.document.media_type,
                    },
                    bound.consumed_by,
                ))
            }
        }
    }
    pub(crate) fn current_workbench_asset(
        &self,
        session: Uuid,
        source: &WorkbenchSource,
        expected: &str,
    ) -> Reply<(WorkbenchAsset, Uuid)> {
        match source {
            WorkbenchSource::Asset(key) => {
                let asset = self.registered_asset_source(session, key, expected)?;
                let evidence=match key.kind{
                    AssetSourceKind::ToolArtifact=>key.source_id,
                    AssetSourceKind::InputImage=>self.db.query_row("SELECT consumed_by FROM inputs WHERE id=?1 AND session_id=?2 AND origin='user' AND consumed_by IS NOT NULL",params![key.source_id.to_string(),session.to_string()],|r|uuid_column(r,0)).optional().map_err(storage_error)?.ok_or_else(missing)?
                };
                Ok((asset.into(), evidence))
            }
            WorkbenchSource::Document(key) => {
                self.require_active(session)?;
                let (format,bytes,evidence):(String,u64,Uuid)=self.db.query_row("SELECT d.format,d.bytes,i.consumed_by FROM input_documents d
                    JOIN inputs i ON i.session_id=d.session_id AND i.id=d.input_id WHERE d.session_id=?1 AND d.document_id=?2 AND d.sha256=?3
                    AND i.origin='user' AND i.consumed_by IS NOT NULL",params![session.to_string(),key.document_id.to_string(),expected],|r| Ok((r.get(0)?,r.get(1)?,uuid_column(r,2)?))).optional().map_err(storage_error)?.ok_or_else(missing)?;
                let media_type = DocumentFormat::parse(&format)
                    .ok_or_else(missing)?
                    .media_type()
                    .to_string();
                Ok((
                    WorkbenchAsset {
                        source: source.clone(),
                        reference: AssetRef {
                            sha256: expected.to_string(),
                            bytes,
                        },
                        media_type,
                    },
                    evidence,
                ))
            }
        }
    }
}
