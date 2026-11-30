//! Bounded, read-only KB export format and ZIP construction.
//!
//! The snapshot is collected under one Storage read transaction by
//! Storage::kb_export_snapshot; this module only turns that owned snapshot into
//! deterministic JSONL entries and a bounded ZIP. It never mutates KB.
use std::collections::BTreeMap;

use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::bundle;
use crate::kb::KbScope;
use crate::wire::{self, RpcError};

pub(crate) const FORMAT: &str = "kb-export-v1";
pub(crate) const MAX_EXPANDED_BYTES: usize = 128 * 1024 * 1024;
const MAX_ENTRY_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_RECORDS: usize = 100_000;

#[derive(Clone, Debug)]
pub(crate) struct KbExportSnapshot {
    pub(crate) scope: KbScope,
    pub(crate) scope_id: Uuid,
    pub(crate) schema_version: u32,
    pub(crate) categories: Vec<Value>,
    pub(crate) tags: Vec<Value>,
    pub(crate) items: Vec<Value>,
    pub(crate) evidence: Vec<Value>,
    pub(crate) relations: Vec<Value>,
    pub(crate) revisions: Vec<Value>,
    pub(crate) proposals: Vec<Value>,
}

#[derive(Clone, Debug)]
pub(crate) struct KbExportArtifact {
    pub(crate) bytes: Vec<u8>,
    pub(crate) counts: Value,
    pub(crate) reference: crate::journal::AssetRef,
}

fn check(cancel: &CancellationToken) -> Result<(), RpcError> {
    if cancel.is_cancelled() {
        return Err(
            RpcError::new(wire::CONFLICT, "knowledge base export cancelled")
                .with_data(json!({"code":"export_cancelled"})),
        );
    }
    Ok(())
}

fn too_large() -> RpcError {
    RpcError::new(wire::CAPACITY_FULL, "knowledge base export exceeds limits")
        .with_data(json!({"code":"kb_export_too_large"}))
}

fn append_line(
    files: &mut BTreeMap<String, Vec<u8>>,
    name: &str,
    value: &Value,
    total: &mut usize,
    cancel: &CancellationToken,
) -> Result<(), RpcError> {
    check(cancel)?;
    let file = files.entry(name.to_owned()).or_default();
    let mut line = serde_json::to_vec(value).map_err(|_| crate::kb::internal())?;
    line.push(b'\n');
    if file.len().saturating_add(line.len()) > MAX_ENTRY_BYTES {
        return Err(too_large());
    }
    *total = total.saturating_add(line.len());
    if *total > MAX_EXPANDED_BYTES {
        return Err(too_large());
    }
    file.extend_from_slice(&line);
    Ok(())
}

fn entry_metadata(files: &BTreeMap<String, Vec<u8>>) -> Value {
    let mut entries = serde_json::Map::new();
    for (name, bytes) in files {
        entries.insert(
            name.clone(),
            json!({
                "bytes": bytes.len(),
                "sha256": format!("{:x}", Sha256::digest(bytes)),
            }),
        );
    }
    Value::Object(entries)
}

pub(crate) fn build(
    snapshot: KbExportSnapshot,
    cancel: &CancellationToken,
) -> Result<KbExportArtifact, RpcError> {
    check(cancel)?;
    if snapshot.categories.len()
        + snapshot.tags.len()
        + snapshot.items.len()
        + snapshot.evidence.len()
        + snapshot.relations.len()
        + snapshot.revisions.len()
        + snapshot.proposals.len()
        > MAX_RECORDS
    {
        return Err(too_large());
    }
    let names = [
        "categories.jsonl",
        "tags.jsonl",
        "items.jsonl",
        "evidence.jsonl",
        "relations.jsonl",
        "revisions.jsonl",
        "proposals.jsonl",
    ];
    let mut files = BTreeMap::new();
    for name in names {
        files.insert(name.to_owned(), Vec::new());
    }
    let mut total = 0_usize;
    for value in &snapshot.categories {
        append_line(&mut files, "categories.jsonl", value, &mut total, cancel)?;
    }
    for value in &snapshot.tags {
        append_line(&mut files, "tags.jsonl", value, &mut total, cancel)?;
    }
    for value in &snapshot.items {
        append_line(&mut files, "items.jsonl", value, &mut total, cancel)?;
    }
    for value in &snapshot.evidence {
        append_line(&mut files, "evidence.jsonl", value, &mut total, cancel)?;
    }
    for value in &snapshot.relations {
        append_line(&mut files, "relations.jsonl", value, &mut total, cancel)?;
    }
    for value in &snapshot.revisions {
        append_line(&mut files, "revisions.jsonl", value, &mut total, cancel)?;
    }
    for value in &snapshot.proposals {
        append_line(&mut files, "proposals.jsonl", value, &mut total, cancel)?;
    }
    check(cancel)?;
    let counts = json!({
        "categories": snapshot.categories.len(),
        "tags": snapshot.tags.len(),
        "items": snapshot.items.len(),
        "evidence": snapshot.evidence.len(),
        "relations": snapshot.relations.len(),
        "revisions": snapshot.revisions.len(),
        "proposals": snapshot.proposals.len(),
    });
    let manifest = json!({
        "format": FORMAT,
        "schema_version": snapshot.schema_version,
        "scope": snapshot.scope.as_str(),
        "scope_id": snapshot.scope_id,
        "exported_at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "counts": counts,
        "files": entry_metadata(&files),
        "temporary": true,
        "not_full_backup": true,
        "sensitive": true,
    });
    files.insert(
        "manifest.json".into(),
        serde_json::to_vec(&manifest).map_err(|_| crate::kb::internal())?,
    );
    let bytes = bundle::write_bundle_zip(&files, cancel)?;
    if bytes.len() > bundle::MAX_BUNDLE_BYTES {
        return Err(too_large());
    }
    let reference = crate::journal::AssetRef {
        sha256: format!("{:x}", Sha256::digest(&bytes)),
        bytes: bytes.len() as u64,
    };
    Ok(KbExportArtifact {
        bytes,
        counts,
        reference,
    })
}
