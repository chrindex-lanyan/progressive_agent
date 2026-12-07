//! Operator document-upload protocol and immutable input attachment types.
use crate::{
    journal::AssetRef,
    wire::{self, RpcError},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

pub(crate) const CAPABILITY: &str = "session.input.document_uploads";
pub(crate) const SOURCE: &str = "session.document.source";
pub(crate) const PAGE: &str = "session.input.documents.page";
pub(crate) const BEGIN: &str = "session.document_upload.begin";
pub(crate) const CHUNK: &str = "session.document_upload.chunk";
pub(crate) const FINISH: &str = "session.document_upload.finish";
pub(crate) const STATUS: &str = "session.document_upload.status";
pub(crate) const CANCEL: &str = "session.document_upload.cancel";
pub(crate) const LIST: &str = "session.document_upload.list";
pub(crate) const MAX_DOCUMENTS: usize = 2;
pub(crate) const MAX_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_TOTAL_BYTES: usize = MAX_DOCUMENTS * MAX_BYTES;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DocumentFormat {
    Docx,
    Xlsx,
    Pptx,
    Pdf,
}

impl DocumentFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Docx => "docx",
            Self::Xlsx => "xlsx",
            Self::Pptx => "pptx",
            Self::Pdf => "pdf",
        }
    }

    pub fn media_type(self) -> &'static str {
        match self {
            Self::Docx => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            Self::Xlsx => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            Self::Pptx => {
                "application/vnd.openxmlformats-officedocument.presentationml.presentation"
            }
            Self::Pdf => "application/pdf",
        }
    }

    /// Recognize the declared file container without decoding the document's contents.
    pub(crate) fn matches_container(self, bytes: &[u8]) -> bool {
        let main = match self {
            Self::Pdf => return bytes.starts_with(b"%PDF-"),
            Self::Docx => "word/document.xml",
            Self::Xlsx => "xl/workbook.xml",
            Self::Pptx => "ppt/presentation.xml",
        };
        let Ok(archive) = zip::ZipArchive::new(std::io::Cursor::new(bytes)) else {
            return false;
        };
        archive.index_for_name("[Content_Types].xml").is_some()
            && archive.index_for_name(main).is_some()
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "docx" => Some(Self::Docx),
            "xlsx" => Some(Self::Xlsx),
            "pptx" => Some(Self::Pptx),
            "pdf" => Some(Self::Pdf),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DocumentUploadSource {
    pub upload_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputDocument {
    pub document_id: Uuid,
    pub upload_id: Uuid,
    pub format: DocumentFormat,
    pub media_type: String,
    #[serde(deserialize_with = "closed_asset")]
    pub asset: AssetRef,
}

fn closed_asset<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<AssetRef, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Asset {
        sha256: String,
        bytes: u64,
    }
    let Asset { sha256, bytes } = Asset::deserialize(decoder)?;
    Ok(AssetRef { sha256, bytes })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct BoundDocument {
    pub workspace_id: Uuid,
    pub session_id: Uuid,
    pub input_id: Uuid,
    pub consumed_by: Uuid,
    pub document: InputDocument,
}

#[derive(Clone)]
pub(crate) struct LoadedDocument {
    pub upload_id: Uuid,
    pub format: DocumentFormat,
    pub bytes: Arc<Vec<u8>>,
    pub sha256: String,
}

impl LoadedDocument {
    pub(crate) fn metadata(&self) -> InputDocument {
        let mut document_id = Uuid::new_v4();
        while document_id == self.upload_id {
            document_id = Uuid::new_v4();
        }
        InputDocument {
            document_id,
            upload_id: self.upload_id,
            format: self.format,
            media_type: self.format.media_type().into(),
            asset: AssetRef {
                sha256: self.sha256.clone(),
                bytes: self.bytes.len() as u64,
            },
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BeginArgs {
    pub session_id: Uuid,
    pub upload_id: Uuid,
    pub format: DocumentFormat,
    pub bytes: usize,
    pub sha256: String,
}

pub(crate) fn sha256_valid(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn validate_sources(sources: &[DocumentUploadSource]) -> Result<(), &'static str> {
    if sources.len() > MAX_DOCUMENTS
        || sources
            .iter()
            .enumerate()
            .any(|(index, source)| source.upload_id.is_nil() || sources[..index].contains(source))
    {
        return Err("invalid or repeated document upload source");
    }
    Ok(())
}

pub(crate) fn validate_documents(documents: &[InputDocument]) -> Result<(), &'static str> {
    if documents.len() > MAX_DOCUMENTS
        || documents.iter().enumerate().any(|(index, document)| {
            document.document_id.is_nil()
                || document.upload_id.is_nil()
                || document.document_id == document.upload_id
                || document.media_type != document.format.media_type()
                || !sha256_valid(&document.asset.sha256)
                || !(1..=MAX_BYTES as u64).contains(&document.asset.bytes)
                || documents[..index].iter().any(|previous| {
                    previous.document_id == document.document_id
                        || previous.upload_id == document.upload_id
                })
        })
    {
        return Err("invalid or repeated input document");
    }
    Ok(())
}

pub(crate) fn limits(max_bytes: usize) -> Value {
    json!({
        "version":1,"formats":["docx","xlsx","pptx","pdf"],"max_documents":MAX_DOCUMENTS,
        "max_document_bytes":max_bytes,"max_total_bytes":MAX_TOTAL_BYTES,
        "chunk_bytes":48 * 1024,"ttl_seconds":600,
    })
}

pub(crate) fn unavailable() -> RpcError {
    RpcError::new(wire::NOT_FOUND, "document upload is unavailable")
        .with_data(json!({"code":"document_upload_unavailable"}))
}

pub(crate) fn submit_rejected(error: RpcError) -> RpcError {
    RpcError::new(error.code, error.message)
        .with_data(json!({"code":"document_upload_submit_rejected"}))
}

pub(crate) fn contract_rejected(reason: &str, message: &str) -> RpcError {
    RpcError::invalid_params(message).with_data(json!({
        "code":"document_upload_submit_rejected","reason":reason,
    }))
}
