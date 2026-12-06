//! Render an operator-selected document already authorized and read by the caller.
mod converter;
mod renderer;

use std::{path::Path, time::Instant};

use converter::{Converter, OfficeFormat};
use pa_plugin_protocol::{NOT_FOUND, NOT_READY, RpcError};
use renderer::Renderer;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub(crate) const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
const FORMATS: [(&str, &str, OfficeFormat); 3] = [
    (
        "docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        OfficeFormat::Docx,
    ),
    (
        "xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        OfficeFormat::Xlsx,
    ),
    (
        "pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        OfficeFormat::Pptx,
    ),
];

pub(crate) struct Engine {
    office: Option<Converter>,
}

impl Engine {
    /// Inspect the configured Office deployment once. The workspace and its data
    /// directory, when available, are supplied by the trusted host.
    pub(crate) async fn from_environment(workspace: Option<(&Path, &Path)>) -> Self {
        let workspace = workspace.map(|(root, data)| (root.to_owned(), data.to_owned()));
        let office = tokio::task::spawn_blocking(move || {
            Converter::from_environment(
                workspace
                    .as_ref()
                    .map(|(root, data)| (root.as_path(), data.as_path())),
            )
        })
        .await
        .unwrap_or(None);
        Self { office }
    }

    pub(crate) async fn formats(&self) -> Vec<&'static str> {
        if !Renderer::available_async().await {
            return Vec::new();
        }
        let mut formats = vec!["pdf"];
        if self.office.is_some() {
            formats.extend(FORMATS.iter().map(|&(label, _, _)| label));
        }
        formats
    }

    pub(crate) async fn render(
        &self,
        source: Vec<u8>,
        source_sha256: String,
        media_type: &str,
        page: u32,
        cancel: CancellationToken,
        deadline: Instant,
    ) -> Result<Value, RpcError> {
        if source.is_empty() || source.len() > MAX_SOURCE_BYTES {
            return Err(RpcError::invalid_params(
                "document preview source size exceeds limits",
            ));
        }
        if !(1..=1000).contains(&page) {
            return Err(RpcError::invalid_params("invalid document preview page"));
        }
        let (pdf, digest) = if media_type == "application/pdf" {
            (source, source_sha256.clone())
        } else {
            let (_, _, format) = FORMATS
                .iter()
                .find(|(_, mime, _)| media_type == *mime)
                .ok_or_else(source_unavailable)?;
            let converter = self.office.as_ref().ok_or_else(|| {
                RpcError::new(NOT_READY, "Office preview is unavailable")
                    .with_data(json!({"code": "office_preview_converter_unavailable"}))
            })?;
            let converted = converter
                .convert(
                    *format,
                    source,
                    source_sha256.clone(),
                    cancel.clone(),
                    deadline,
                )
                .await?;
            if converted.source_sha256 != source_sha256 {
                return Err(source_unavailable());
            }
            (converted.pdf_bytes, converted.pdf_sha256)
        };
        let image = Renderer::render(pdf, digest, page, cancel.clone(), deadline).await?;
        if cancel.is_cancelled() {
            return Err(RpcError::new(NOT_READY, "PDF preview was cancelled")
                .with_data(json!({"code":"pdf_preview_cancelled"})));
        }
        if Instant::now() >= deadline {
            return Err(RpcError::new(NOT_READY, "PDF preview timed out")
                .with_data(json!({"code":"pdf_preview_timeout"})));
        }
        Ok(json!({
            "source_sha256": source_sha256, "page": image.page, "pages": image.pages, "mime": "image/png",
            "width": image.width, "height": image.height, "bytes": image.bytes, "sha256": image.sha256,
            "data_base64": image.data_base64,
        }))
    }
}

fn source_unavailable() -> RpcError {
    RpcError::new(NOT_FOUND, "PDF preview source is unavailable")
        .with_data(json!({"code": "pdf_preview_source_unavailable"}))
}
