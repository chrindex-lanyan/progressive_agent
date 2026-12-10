//! Lightweight ephemeral session export (JSON / Markdown).
//!
//! Exports are read-only snapshots built on demand from committed session metadata,
//! plan, blackboard, and journal events, cached briefly in memory with strict byte
//! and entry bounds, and streamed to the caller via `session.asset` with `export_id`.
use std::collections::HashMap;
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use base64::Engine as _;
use chrono::{SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::journal::AssetRef;
use crate::storage::{JournalEvent, Storage};
use crate::wire::{CONFLICT, NOT_FOUND, NOT_READY, RpcError, STORAGE_ERROR};

const MIB: u64 = 1024 * 1024;
pub const MAX_EXPORT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    #[default]
    Json,
    Markdown,
}

impl ExportFormat {
    fn extension(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Markdown => "md",
        }
    }

    fn media_type(self) -> &'static str {
        match self {
            Self::Json => "application/json",
            Self::Markdown => "text/markdown; charset=utf-8",
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExportSettings {
    pub ttl_seconds: u64,
    pub max_concurrent: usize,
    pub max_cached_exports: usize,
    pub max_cache_bytes: u64,
    pub max_build_seconds: u64,
}

impl Default for ExportSettings {
    fn default() -> Self {
        Self {
            ttl_seconds: 3600,
            max_concurrent: 2,
            max_cached_exports: 32,
            max_cache_bytes: 64 * MIB,
            max_build_seconds: 60,
        }
    }
}

impl ExportSettings {
    /// Pure validation: no filesystem, clock, runtime, or network access.
    pub fn validate(&self) -> Result<(), RpcError> {
        if !(1..=604_800).contains(&self.ttl_seconds)
            || !(1..=8).contains(&self.max_concurrent)
            || !(1..=256).contains(&self.max_cached_exports)
            || !(16 * MIB..=512 * MIB).contains(&self.max_cache_bytes)
            || !(1..=600).contains(&self.max_build_seconds)
        {
            return Err(RpcError::invalid_params("invalid temporary export limits"));
        }
        Ok(())
    }
}

struct CachedExport {
    session_id: Uuid,
    reference: AssetRef,
    bytes: Arc<Vec<u8>>,
    created_at: Instant,
    expires_at: Instant,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<Uuid, CachedExport>,
    total_bytes: u64,
}

impl Cache {
    fn purge_expired(&mut self, now: Instant) {
        let mut removed = 0u64;
        self.entries.retain(|_, entry| {
            if entry.expires_at <= now {
                removed = removed.saturating_add(entry.reference.bytes);
                false
            } else {
                true
            }
        });
        self.total_bytes = self.total_bytes.saturating_sub(removed);
    }

    fn insert(
        &mut self,
        id: Uuid,
        entry: CachedExport,
        max_entries: usize,
        max_bytes: u64,
        now: Instant,
    ) {
        self.purge_expired(now);
        let needed = entry.reference.bytes;
        while self.entries.len() >= max_entries
            || self.total_bytes.saturating_add(needed) > max_bytes
        {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.created_at)
                .map(|(k, _)| *k)
            else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.reference.bytes);
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(needed);
        self.entries.insert(id, entry);
    }
}

pub struct ExportService {
    storage: Arc<Mutex<Storage>>,
    settings: ExportSettings,
    cache: Mutex<Cache>,
    stopped: AtomicBool,
}

impl ExportService {
    pub fn new(
        storage: Arc<Mutex<Storage>>,
        _data_dir: &Path,
        settings: ExportSettings,
        _events: broadcast::Sender<Value>,
        _failed: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Arc<Self>, RpcError> {
        settings.validate()?;
        Ok(Arc::new(Self {
            storage,
            settings,
            cache: Mutex::new(Cache::default()),
            stopped: AtomicBool::new(false),
        }))
    }

    pub fn start(&self) {}

    pub async fn drain(&self, _timeout: Duration) -> bool {
        self.shutdown();
        true
    }

    pub fn shutdown(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Ok(mut cache) = self.cache.lock() {
            cache.entries.clear();
            cache.total_bytes = 0;
        }
    }

    pub async fn export(
        self: &Arc<Self>,
        session_id: Uuid,
        _operation_id: Uuid,
        format: ExportFormat,
    ) -> Result<Value, RpcError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(RpcError::new(NOT_READY, "export service is shutting down"));
        }
        let storage = self.storage.clone();
        let bytes = tokio::task::spawn_blocking(move || build_export(&storage, session_id, format))
            .await
            .map_err(|_| RpcError::new(STORAGE_ERROR, "export worker failed"))??;
        if bytes.len() > MAX_EXPORT_BYTES {
            return Err(RpcError::new(
                CONFLICT,
                "session export exceeds 16 MiB size limit",
            ));
        }
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        let reference = AssetRef {
            sha256,
            bytes: bytes.len() as u64,
        };
        let export_id = Uuid::new_v4();
        let now = Instant::now();
        let ttl = Duration::from_secs(self.settings.ttl_seconds);
        let expires_at_utc = (Utc::now()
            + chrono::Duration::seconds(self.settings.ttl_seconds as i64))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
        {
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| RpcError::new(STORAGE_ERROR, "export cache lock poisoned"))?;
            cache.insert(
                export_id,
                CachedExport {
                    session_id,
                    reference: reference.clone(),
                    bytes: Arc::new(bytes),
                    created_at: now,
                    expires_at: now + ttl,
                },
                self.settings.max_cached_exports,
                self.settings.max_cache_bytes,
                now,
            );
        }
        let filename = format!("session-{session_id}.{}", format.extension());
        Ok(json!({
            "export_id": export_id,
            "session_id": session_id,
            "format": match format { ExportFormat::Json => "json", ExportFormat::Markdown => "markdown" },
            "media_type": format.media_type(),
            "filename": filename,
            "archive": reference,
            "expires_at": expires_at_utc,
        }))
    }

    pub async fn read(
        &self,
        session_id: Uuid,
        export_id: Uuid,
        reference: AssetRef,
        offset: u64,
        limit: usize,
    ) -> Result<Value, RpcError> {
        let bytes = {
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| RpcError::new(STORAGE_ERROR, "export cache lock poisoned"))?;
            cache.purge_expired(Instant::now());
            let entry = cache.entries.get(&export_id).ok_or_else(|| {
                RpcError::new(NOT_FOUND, "temporary export expired or unavailable")
            })?;
            if entry.session_id != session_id || entry.reference != reference {
                return Err(RpcError::new(NOT_FOUND, "temporary export does not match"));
            }
            entry.bytes.clone()
        };
        let total = bytes.len() as u64;
        if offset > total {
            return Err(RpcError::invalid_params("asset offset exceeds length"));
        }
        let start = offset as usize;
        let end = start.saturating_add(limit).min(bytes.len());
        let page = &bytes[start..end];
        let next = end as u64;
        Ok(json!({
            "data_base64": base64::engine::general_purpose::STANDARD.encode(page),
            "next_offset": next,
            "eof": next == total,
            "bytes": total,
        }))
    }
}

fn build_export(
    storage: &Arc<Mutex<Storage>>,
    session_id: Uuid,
    format: ExportFormat,
) -> Result<Vec<u8>, RpcError> {
    let store = storage
        .lock()
        .map_err(|_| RpcError::new(STORAGE_ERROR, "storage lock poisoned"))?;
    let session = store.get_session(session_id)?;
    let metadata = store.session_metadata(session_id)?;
    let events = store
        .verified_journal(session_id)
        .map_err(|_| RpcError::new(STORAGE_ERROR, "failed to read session journal for export"))?;
    let plan = store.plan(session_id).ok();
    let blackboard = store.blackboard(session_id).ok();
    match format {
        ExportFormat::Json => {
            let payload = json!({
                "format": "pa-session-export/1",
                "exported_at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
                "session": {
                    "id": session.id,
                    "workspace_id": session.workspace_id,
                    "title": session.title,
                    "created_at": session.created_at,
                    "lifecycle": metadata.lifecycle,
                },
                "session_metadata": metadata,
                "plan": plan,
                "blackboard": blackboard,
                "events": events,
            });
            serde_json::to_vec_pretty(&payload)
                .map_err(|_| RpcError::new(STORAGE_ERROR, "failed to serialize session export"))
        }
        ExportFormat::Markdown => {
            Ok(render_markdown(&session.title, session.id, &events).into_bytes())
        }
    }
}

fn render_markdown(title: &str, session_id: Uuid, events: &[JournalEvent]) -> String {
    let mut out = format!("# {title}\n\n- Session ID: `{session_id}`\n\n---\n\n");
    for event in events {
        match event.kind.as_str() {
            "user.message" => {
                if let Some(text) = event.payload["content"]
                    .as_str()
                    .or_else(|| event.payload["message"]["content"].as_str())
                {
                    out.push_str(&format!("## User (#{})\n\n{text}\n\n", event.seq));
                }
            }
            "model.response" if event.payload["purpose"] == "main" => {
                if let Some(text) = event.payload["message"]["content"].as_str()
                    && !text.is_empty()
                {
                    out.push_str(&format!("## Assistant (#{})\n\n{text}\n\n", event.seq));
                }
            }
            "tool.result" => {
                let name = event.payload["tool"].as_str().unwrap_or("tool");
                out.push_str(&format!("### Tool `{name}` (#{})\n\n", event.seq));
                if let Some(content) = event.payload["message"]["content"].as_str() {
                    let snippet: String = content.chars().take(2000).collect();
                    out.push_str("```text\n");
                    out.push_str(&snippet);
                    out.push_str("\n```\n\n");
                }
            }
            _ => {}
        }
    }
    out
}
