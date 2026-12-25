//! Lightweight ephemeral session export (JSON / Markdown).
//!
//! Exports are read-only snapshots built on demand from committed session metadata,
//! plan, blackboard, and journal events, cached briefly in memory with strict byte,
//! concurrency, timeout, and entry bounds, and streamed via `session.asset` with `export_id`.
use std::collections::HashMap;
use std::io;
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
use tokio::sync::{Semaphore, broadcast};
use uuid::Uuid;

use crate::journal::AssetRef;
use crate::storage::{JournalEvent, Storage};
use crate::wire::{BUSY, CONFLICT, NOT_FOUND, NOT_READY, RpcError, STORAGE_ERROR};

const MIB: u64 = 1024 * 1024;
pub const MAX_EXPORT_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOOL_SNIPPET_CHARS: usize = 2000;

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

struct BoundedWriter {
    buf: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl BoundedWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            limit,
            exceeded: false,
        }
    }

    fn push_str(&mut self, s: &str) -> Result<(), RpcError> {
        if self.buf.len().saturating_add(s.len()) > self.limit {
            self.exceeded = true;
            return Err(RpcError::new(
                CONFLICT,
                "session export exceeds the 16 MiB limit",
            ));
        }
        self.buf.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

impl io::Write for BoundedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.buf.len().saturating_add(data.len()) > self.limit {
            self.exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "export size limit exceeded",
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct ExportService {
    storage: Arc<Mutex<Storage>>,
    settings: ExportSettings,
    cache: Mutex<Cache>,
    semaphore: Arc<Semaphore>,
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
        let permits = settings.max_concurrent;
        Ok(Arc::new(Self {
            storage,
            settings,
            cache: Mutex::new(Cache::default()),
            semaphore: Arc::new(Semaphore::new(permits)),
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
        let permit = self
            .semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| RpcError::new(BUSY, "too many concurrent session exports"))?;

        let storage = self.storage.clone();
        let build_timeout = Duration::from_secs(self.settings.max_build_seconds);
        let deadline = Instant::now() + build_timeout;
        let bytes = tokio::time::timeout(
            build_timeout,
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                build_export_until(&storage, session_id, format, deadline)
            }),
        )
        .await
        .map_err(|_| RpcError::new(STORAGE_ERROR, "session export timed out"))?
        .map_err(|_| RpcError::new(STORAGE_ERROR, "export worker failed"))??;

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
            if self.stopped.load(Ordering::Acquire) {
                return Err(RpcError::new(NOT_READY, "export service is shutting down"));
            }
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
            "format": match format {
                ExportFormat::Json => "json",
                ExportFormat::Markdown => "markdown",
            },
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

enum MarkdownEntry {
    User {
        seq: String,
        text: String,
    },
    AutoContinue {
        seq: String,
        text: String,
    },
    Assistant {
        seq: String,
        text: String,
    },
    Tool {
        seq: String,
        name: String,
        content: Option<String>,
    },
}

fn extract_content_text(value: &Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        return (!s.is_empty()).then(|| s.to_owned());
    }
    if let Some(parts) = value.as_array() {
        let mut out = String::new();
        for part in parts {
            let text = part.get("text").and_then(Value::as_str).or_else(|| {
                (part.get("type").and_then(Value::as_str) == Some("text"))
                    .then(|| part.get("content").and_then(Value::as_str))
                    .flatten()
            });
            if let Some(t) = text
                && !t.is_empty()
            {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
        }
        return (!out.is_empty()).then_some(out);
    }
    None
}

struct AssetBudget {
    remaining: usize,
    omitted: bool,
}

fn read_asset_bounded(
    store: &Arc<Mutex<Storage>>,
    reference: &Value,
    budget: &mut AssetBudget,
) -> Option<Vec<u8>> {
    let parsed: AssetRef = serde_json::from_value(reference.clone()).ok()?;
    let need = usize::try_from(parsed.bytes).ok()?;
    if need > budget.remaining {
        budget.omitted = true;
        return None;
    }
    let raw = store.lock().ok()?.read_asset(&parsed).ok()?;
    budget.remaining = budget.remaining.saturating_sub(raw.len());
    Some(raw)
}

fn extract_message_text(
    store: &Arc<Mutex<Storage>>,
    payload: &Value,
    budget_remaining: &mut AssetBudget,
) -> Option<String> {
    if let Some(text) = payload
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(extract_content_text)
    {
        return Some(text);
    }
    if let Some(asset) = payload.get("message_asset")
        && let Some(raw) = read_asset_bounded(store, asset, budget_remaining)
        && let Ok(msg) = serde_json::from_slice::<Value>(&raw)
        && let Some(text) = msg.get("content").and_then(extract_content_text)
    {
        return Some(text);
    }
    None
}

fn extract_user_text(
    store: &Arc<Mutex<Storage>>,
    payload: &Value,
    budget_remaining: &mut AssetBudget,
) -> Option<String> {
    if let Some(text) = payload
        .get("original_content")
        .and_then(extract_content_text)
        .or_else(|| payload.get("content").and_then(extract_content_text))
    {
        return Some(text);
    }
    if let Some(asset) = payload.get("original_content_asset")
        && let Some(raw) = read_asset_bounded(store, asset, budget_remaining)
        && let Ok(text) = String::from_utf8(raw)
        && !text.is_empty()
    {
        return Some(text);
    }
    extract_message_text(store, payload, budget_remaining)
}

fn markdown_entry(
    store: &Arc<Mutex<Storage>>,
    event: &JournalEvent,
    tool_names: &mut HashMap<String, String>,
    budget: &mut AssetBudget,
) -> Option<MarkdownEntry> {
    match event.kind.as_str() {
        "user.message" => {
            if let Some(text) = extract_user_text(store, &event.payload, budget) {
                return Some(MarkdownEntry::User {
                    seq: event.seq.clone(),
                    text,
                });
            }
        }
        "goal.round" => {
            if let Some(text) = extract_message_text(store, &event.payload, budget) {
                return Some(MarkdownEntry::AutoContinue {
                    seq: event.seq.clone(),
                    text,
                });
            }
        }
        "model.response" if event.payload["purpose"] == "main" => {
            if let Some(text) = extract_message_text(store, &event.payload, budget) {
                return Some(MarkdownEntry::Assistant {
                    seq: event.seq.clone(),
                    text,
                });
            }
        }
        "tool.intent" => {
            if let (Some(call), Some(name)) = (
                event.payload["call_id"].as_str(),
                event.payload["plan"]["name"].as_str(),
            ) {
                tool_names.insert(call.to_owned(), name.to_owned());
            }
        }
        "tool.result" => {
            let intent_name = event.payload["call_id"]
                .as_str()
                .and_then(|call| tool_names.remove(call));
            let name = event.payload["tool"]
                .as_str()
                .or(intent_name.as_deref())
                .unwrap_or("tool")
                .to_owned();
            let content = extract_message_text(store, &event.payload, budget);
            return Some(MarkdownEntry::Tool {
                seq: event.seq.clone(),
                name,
                content,
            });
        }
        _ => {}
    }
    None
}

fn fence_for(snippet: &str) -> String {
    let mut max_run = 0usize;
    let mut cur = 0usize;
    for b in snippet.bytes() {
        if b == b'`' {
            cur += 1;
            max_run = max_run.max(cur);
        } else {
            cur = 0;
        }
    }
    "`".repeat(max_run.max(2) + 1)
}

#[cfg(test)]
fn build_export(
    storage: &Arc<Mutex<Storage>>,
    session_id: Uuid,
    format: ExportFormat,
) -> Result<Vec<u8>, RpcError> {
    build_export_until(
        storage,
        session_id,
        format,
        Instant::now() + Duration::from_secs(30),
    )
}

fn build_export_until(
    storage: &Arc<Mutex<Storage>>,
    session_id: Uuid,
    format: ExportFormat,
    deadline: Instant,
) -> Result<Vec<u8>, RpcError> {
    let check_time = || {
        if Instant::now() >= deadline {
            return Err(RpcError::new(STORAGE_ERROR, "session export timed out"));
        }
        Ok(())
    };
    check_time()?;
    let mut writer = BoundedWriter::new(MAX_EXPORT_BYTES);
    let (session, board, header, journal) = {
        let store = storage
            .lock()
            .map_err(|_| RpcError::new(STORAGE_ERROR, "storage lock poisoned"))?;
        check_time()?;
        let session = store.get_session(session_id)?;
        let metadata = store.session_metadata(session_id)?;
        let board = store.blackboard(session_id)?;
        let header = match format {
            ExportFormat::Json => Some(json!({
                "format":"pa-session-export/1",
                "exported_at":Utc::now().to_rfc3339_opts(SecondsFormat::Millis,true),
                "session":{"id":session.id,"workspace_id":session.workspace_id,"title":session.title,"created_at":session.created_at,"lifecycle":metadata.lifecycle},
                "session_metadata":metadata,"plan":store.plan(session_id)?,"blackboard":board,
            })),
            ExportFormat::Markdown => None,
        };
        let journal = store.export_journal(&session).map_err(|_| {
            RpcError::new(STORAGE_ERROR, "failed to open session journal for export")
        })?;
        (session, board, header, journal)
    };
    // The pinned journal is checked as it streams. No output is published
    // unless the complete captured chain and durable head both match.
    if let Some(header) = header {
        writer.push_str(
            header
                .to_string()
                .strip_suffix('}')
                .ok_or_else(|| RpcError::new(STORAGE_ERROR, "invalid export header"))?,
        )?;
        writer.push_str(",\"events\":[")?;
    } else {
        render_markdown_header(
            &mut writer,
            &session.title,
            session_id,
            (board.enabled && !board.content.trim().is_empty()).then_some(board.content.as_str()),
        )?;
    }
    let mut names = HashMap::new();
    let mut budget = AssetBudget {
        remaining: MAX_EXPORT_BYTES,
        omitted: false,
    };
    journal.visit(|event| {
        check_time()?;
        match format {
            ExportFormat::Json => {
                if event.seq != "1" {
                    writer.push_str(",")?;
                }
                serde_json::to_writer(&mut writer, &event).map_err(|_| {
                    if writer.exceeded {
                        RpcError::new(CONFLICT, "session export exceeds the 16 MiB limit")
                    } else {
                        RpcError::new(STORAGE_ERROR, "failed to serialize session export")
                    }
                })?;
            }
            ExportFormat::Markdown => {
                if let Some(entry) = markdown_entry(storage, &event, &mut names, &mut budget) {
                    render_markdown_entry(&mut writer, &entry)?;
                }
            }
        }
        Ok(())
    })?;
    if matches!(format, ExportFormat::Json) {
        writer.push_str("]}")?;
    } else if budget.omitted {
        writer.push_str("\n> Some message content was omitted because the 16 MiB asset reading limit was reached.\n")?;
    }
    Ok(writer.buf)
}

fn render_markdown_header(
    out: &mut BoundedWriter,
    title: &str,
    session_id: Uuid,
    blackboard: Option<&str>,
) -> Result<(), RpcError> {
    out.push_str(&format!(
        "# {title}\n\n- Session ID: `{session_id}`\n\n---\n\n"
    ))?;
    if let Some(board) = blackboard {
        out.push_str(&format!(
            "## Blackboard (`{}`)\n\n{board}\n\n---\n\n",
            crate::blackboard::VIRTUAL_PATH
        ))?;
    }
    Ok(())
}

fn render_markdown_entry(out: &mut BoundedWriter, entry: &MarkdownEntry) -> Result<(), RpcError> {
    match entry {
        MarkdownEntry::User { seq, text } => {
            out.push_str(&format!("## User (#{seq})\n\n{text}\n\n"))?;
        }
        MarkdownEntry::AutoContinue { seq, text } => {
            out.push_str(&format!("## Auto-continue (#{seq})\n\n{text}\n\n"))?;
        }
        MarkdownEntry::Assistant { seq, text } => {
            out.push_str(&format!("## Assistant (#{seq})\n\n{text}\n\n"))?;
        }
        MarkdownEntry::Tool { seq, name, content } => {
            out.push_str(&format!("### Tool `{name}` (#{seq})\n\n"))?;
            if let Some(text) = content {
                let mut chars = text.chars();
                let snippet: String = chars.by_ref().take(MAX_TOOL_SNIPPET_CHARS).collect();
                let truncated = chars.next().is_some();
                let fence = fence_for(&snippet);
                out.push_str(&fence)?;
                out.push_str("text\n")?;
                out.push_str(&snippet)?;
                if truncated {
                    out.push_str("\n… (truncated)")?;
                }
                out.push_str("\n")?;
                out.push_str(&fence)?;
                out.push_str("\n\n")?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::EventDraft;
    use crate::storage::AppendOutcome;

    /// Run in its own test process to make peak RSS meaningful. Timing is
    /// diagnostic only. The concurrency and size checks are deterministic.
    #[test]
    #[ignore = "long session export smoke; run with --ignored --nocapture"]
    fn long_session_export_with_concurrent_append() {
        const ENTRIES: usize = 240;
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut store = Storage::open(&dir.path().join("data"), &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "long session")
            .unwrap();
        let append = |store: &mut Storage, text: &str| {
            assert!(matches!(
                store.append(EventDraft {
                    event_id: Uuid::new_v4(),
                    session_id: session.id,
                    kind: "user.message".into(),
                    created_at: Utc::now().to_rfc3339(),
                    payload: json!({"content":text}),
                }),
                AppendOutcome::Committed(_)
            ));
        };
        let block = "x".repeat(64 * 1024);
        for _ in 0..ENTRIES {
            append(&mut store, &block);
        }
        let storage = Arc::new(Mutex::new(store));
        let start = Instant::now();
        let journal = storage.lock().unwrap().export_journal(&session).unwrap();
        let mut seen = 0;
        let marker = "appended while scanning";
        journal
            .visit(|event| {
                if seen == 0 {
                    std::thread::scope(|scope| {
                        scope
                            .spawn(|| {
                                let write = Instant::now();
                                append(&mut storage.try_lock().unwrap(), marker);
                                eprintln!("concurrent append {:?}", write.elapsed());
                            })
                            .join()
                            .unwrap();
                    });
                }
                assert_ne!(event.payload["content"], marker);
                seen += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(seen, ENTRIES + 1);
        eprintln!("pinned scan {seen} events in {:?}", start.elapsed());
        for format in [ExportFormat::Json, ExportFormat::Markdown] {
            let start = Instant::now();
            let bytes = build_export(&storage, session.id, format).unwrap();
            eprintln!("{format:?} {} bytes in {:?}", bytes.len(), start.elapsed());
            assert!((ENTRIES * block.len()..=MAX_EXPORT_BYTES).contains(&bytes.len()));
            assert!(std::str::from_utf8(&bytes).unwrap().contains(marker));
        }
        for _ in 0..2 {
            append(&mut storage.lock().unwrap(), &"y".repeat(600 * 1024));
        }
        for format in [ExportFormat::Json, ExportFormat::Markdown] {
            let error = build_export(&storage, session.id, format).unwrap_err();
            assert_eq!(error.code, CONFLICT);
            assert!(error.message.contains("16 MiB"));
        }
        #[cfg(target_os = "linux")]
        if let Ok(status) = std::fs::read_to_string("/proc/self/status")
            && let Some(peak) = status.lines().find(|s| s.starts_with("VmHWM:"))
        {
            eprintln!("{peak}");
        }
    }

    #[test]
    fn export_is_pinned_to_the_committed_prefix_while_appends_continue() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let storage = Arc::new(Mutex::new(
            Storage::open(&dir.path().join("data"), &workspace).unwrap(),
        ));
        let (session, journal) = {
            let mut store = storage.lock().unwrap();
            let session = store.create_session(Uuid::new_v4(), "snapshot").unwrap();
            let journal = store.export_journal(&session).unwrap();
            (session, journal)
        };
        let mut count = 0;
        journal
            .visit(|_| {
                count += 1;
                let mut store = storage.try_lock().unwrap();
                assert!(matches!(
                    store.append(EventDraft {
                        event_id: Uuid::new_v4(),
                        session_id: session.id,
                        kind: "user.message".into(),
                        created_at: Utc::now().to_rfc3339(),
                        payload: json!({"content":"later"}),
                    }),
                    AppendOutcome::Committed(_)
                ));
                Ok(())
            })
            .unwrap();
        assert_eq!(count, 1);
        let data = build_export(&storage, session.id, ExportFormat::Json).unwrap();
        let json: Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(json["format"], "pa-session-export/1");
        assert_eq!(json["events"].as_array().unwrap().len(), 2);
        assert_eq!(json["events"][1]["payload"]["content"], "later");
        assert!(
            build_export_until(&storage, session.id, ExportFormat::Markdown, Instant::now())
                .is_err()
        );
    }

    #[test]
    fn markdown_export_resolves_message_asset_and_widens_code_fences() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&ws).unwrap();

        let storage = Arc::new(Mutex::new(Storage::open(&data, &ws).unwrap()));
        let session_id = {
            let mut store = storage.lock().unwrap();
            let session = store
                .create_session(Uuid::new_v4(), "Thinking Export")
                .unwrap();
            let user_asset = store.put_asset(b"Prompt with image attachment").unwrap();
            assert!(matches!(
                store.append(EventDraft {
                    event_id: Uuid::new_v4(),
                    session_id: session.id,
                    kind: "user.message".into(),
                    created_at: Utc::now().to_rfc3339(),
                    payload: json!({"original_content_asset": {"sha256": user_asset.sha256, "bytes": user_asset.bytes}}),
                }),
                AppendOutcome::Committed(_)
            ));
            let assistant_msg = json!({
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "private chain"},
                    {"type": "text", "text": "Anthropic thinking final answer"}
                ]
            });
            let assistant_asset = store
                .put_asset(assistant_msg.to_string().as_bytes())
                .unwrap();
            assert!(matches!(
                store.append(EventDraft {
                    event_id: Uuid::new_v4(),
                    session_id: session.id,
                    kind: "model.response".into(),
                    created_at: Utc::now().to_rfc3339(),
                    payload: json!({"purpose": "main", "message_asset": {"sha256": assistant_asset.sha256, "bytes": assistant_asset.bytes}}),
                }),
                AppendOutcome::Committed(_)
            ));
            let tool_msg = json!({"role": "tool", "content": "output with ```fence``` inside"});
            let tool_asset = store.put_asset(tool_msg.to_string().as_bytes()).unwrap();
            assert!(matches!(
                store.append(EventDraft {
                    event_id: Uuid::new_v4(),
                    session_id: session.id,
                    kind: "tool.result".into(),
                    created_at: Utc::now().to_rfc3339(),
                    payload: json!({"tool": "file.read", "message_asset": {"sha256": tool_asset.sha256, "bytes": tool_asset.bytes}}),
                }),
                AppendOutcome::Committed(_)
            ));
            session.id
        };

        let bytes = build_export(&storage, session_id, ExportFormat::Markdown).unwrap();
        let md = String::from_utf8(bytes).unwrap();
        assert!(md.contains("Prompt with image attachment"));
        assert!(md.contains("Anthropic thinking final answer"));
        assert!(md.contains("### Tool `file.read`"));
        assert!(md.contains("````text\noutput with ```fence``` inside\n````"));
    }

    #[test]
    fn markdown_export_matches_out_of_order_tool_results_to_their_intents() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir(&ws).unwrap();
        let mut store = Storage::open(&dir.path().join("data"), &ws).unwrap();
        let session = store.create_session(Uuid::new_v4(), "tools").unwrap().id;
        let read = Uuid::new_v4();
        let command = Uuid::new_v4();
        let message = json!({"role":"tool","content":"file body"});
        let asset = store.put_asset(message.to_string().as_bytes()).unwrap();
        for (kind, payload) in [
            (
                "tool.intent",
                json!({"call_id":read,"plan":{"name":"file.read"}}),
            ),
            (
                "tool.intent",
                json!({"call_id":command,"plan":{"name":"command.execute"}}),
            ),
            (
                "tool.result",
                json!({"call_id":command,"message":{"role":"tool","content":"done"}}),
            ),
            ("tool.result", json!({"call_id":read,"message_asset":asset})),
            (
                "tool.result",
                json!({"call_id":Uuid::new_v4(),"message":message}),
            ),
        ] {
            assert!(matches!(
                store.append(EventDraft {
                    event_id: Uuid::new_v4(),
                    session_id: session,
                    kind: kind.into(),
                    created_at: Utc::now().to_rfc3339(),
                    payload,
                }),
                AppendOutcome::Committed(_)
            ));
        }
        let bytes = build_export(
            &Arc::new(Mutex::new(store)),
            session,
            ExportFormat::Markdown,
        )
        .unwrap();
        let md = String::from_utf8(bytes).unwrap();
        let titles: Vec<_> = md
            .lines()
            .filter(|line| line.starts_with("### Tool"))
            .collect();
        assert_eq!(titles.len(), 3);
        assert!(titles[0].starts_with("### Tool `command.execute`"));
        assert!(titles[1].starts_with("### Tool `file.read`"));
        assert!(titles[2].starts_with("### Tool `tool`"));
    }

    #[test]
    fn bounded_writer_rejects_oversized_payload_without_unbounded_allocation() {
        let mut writer = BoundedWriter::new(32);
        let err = serde_json::to_writer(&mut writer, &json!({"a": "x".repeat(100)}));
        assert!(err.is_err());
        assert!(writer.exceeded);
        assert!(writer.buf.len() <= 32);
    }
}
