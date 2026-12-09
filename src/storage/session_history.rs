//! Bounded, read-only user history. Event references do not grant execution.
use super::*;
use crate::journal::InputOrigin;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

const TEXT_VERSION: &str = "visible_text_v1";
const SCAN_BYTES: usize = 1024 * 1024;
const READ_BYTES: usize = 32 * 1024 * 1024;
const MAX_SCAN_EVENTS: usize = 1000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchSession {
    pub(crate) session_id: Uuid,
    pub(crate) query: String,
    pub(crate) case_mode: Option<String>,
    pub(crate) limit: Option<usize>,
    pub(crate) snippet_bytes: Option<usize>,
    pub(crate) cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadSessionEvent {
    pub(crate) session_id: Uuid,
    pub(crate) event_id: Uuid,
    pub(crate) offset: Option<usize>,
    pub(crate) max_bytes: Option<usize>,
    pub(crate) expected_text_sha256: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchCursor {
    version: u32,
    session_id: Uuid,
    workspace_id: Uuid,
    query: String,
    case_mode: String,
    cutoff: String,
    head_id: Uuid,
    head_digest: String,
    next_seq: String,
    offset: usize,
}

fn invalid() -> RpcError {
    RpcError::invalid_params("invalid session history query, cursor or byte range")
}
fn limited(reason: &str) -> RpcError {
    RpcError::new(CONFLICT, reason)
}
fn sequence(value: &str) -> std::result::Result<u64, RpcError> {
    value
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0 && n.to_string() == value)
        .ok_or_else(invalid)
}
fn before(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}
fn after(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at += 1;
    }
    at
}
fn role(event: &JournalEvent) -> Option<&'static str> {
    match event.kind.as_str() {
        "user.message" => Some("user"),
        "model.response"
            if event.payload["purpose"] == "main" || event.payload.get("purpose").is_none() =>
        {
            Some("assistant")
        }
        "tool.result" => Some("tool"),
        _ => None,
    }
}

pub(super) struct Reader<'a> {
    store: &'a Storage,
    control: &'a dyn Fn() -> std::result::Result<(), RpcError>,
    deadline: Instant,
    source_scope: Option<(Uuid, Uuid)>,
    workspace_text_only: bool,
    bytes: Cell<usize>,
    cache: RefCell<HashMap<String, Vec<u8>>>,
}
impl<'a> Reader<'a> {
    pub(super) fn new(
        store: &'a Storage,
        control: &'a dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> Self {
        Self {
            store,
            control,
            deadline: Instant::now() + Duration::from_secs(2),
            source_scope: None,
            workspace_text_only: false,
            bytes: Cell::new(0),
            cache: RefCell::new(HashMap::new()),
        }
    }
    // The caller must admit this exact source before constructing the reader.
    // A scope is a bound, never a permission or a change to Store identity.
    pub(super) fn for_source(
        store: &'a Storage,
        workspace: Uuid,
        session: Uuid,
        control: &'a dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> Self {
        let mut reader = Self::new(store, control);
        reader.source_scope = Some((workspace, session));
        reader
    }
    pub(super) fn workspace_id(&self) -> Uuid {
        self.source_scope
            .map_or(self.store.workspace_id, |(workspace, _)| workspace)
    }
    pub(super) fn check(&self) -> std::result::Result<(), RpcError> {
        (self.control)()?;
        if Instant::now() >= self.deadline {
            Err(limited("session_history_deadline"))
        } else {
            Ok(())
        }
    }
    pub(super) fn history(
        &self,
        session: Uuid,
    ) -> std::result::Result<Vec<JournalEvent>, RpcError> {
        if self
            .source_scope
            .is_some_and(|(_, expected)| expected != session)
        {
            return Err(RpcError::new(NOT_FOUND, "session history is not available"));
        }
        let workspace = self.workspace_id();
        self.store.session_in_workspace(session, workspace)?;
        if self
            .store
            .session_metadata_in_workspace(session, workspace)?
            .lifecycle
            == SessionLifecycle::Deleted
        {
            return Err(RpcError::new(NOT_FOUND, "session history is not available"));
        }
        let guard = || self.check().map_err(|error| anyhow::anyhow!(error.message));
        let result = self.store.verified_journal_controlled(session, &guard);
        self.check()?; // A deadline is not durable corruption.
        result.map_err(storage_error)
    }
    fn cursor_version(&self) -> u32 {
        if self.workspace_text_only { 2 } else { 1 }
    }

    fn text_visible(&self, event: &JournalEvent, rehydrated_calls: &BTreeSet<&str>) -> bool {
        if role(event).is_none() {
            return false;
        }
        if self.source_scope.is_none() {
            return true;
        }
        match event.kind.as_str() {
            // An injected input can have the user role for replay without being
            // the receiving session's own submission. Let normal projection
            // validate any untyped or malformed input rather than guessing.
            "user.message" => event
                .payload
                .get("origin")
                .and_then(|origin| InputOrigin::deserialize(origin).ok())
                .is_none_or(|origin| origin.is_direct()),
            "tool.result" => !event.payload["call_id"]
                .as_str()
                .is_some_and(|id| rehydrated_calls.contains(id)),
            _ => true,
        }
    }
    fn rehydrated_calls<'event>(
        &self,
        history: &'event [JournalEvent],
    ) -> std::result::Result<BTreeSet<&'event str>, RpcError> {
        let mut calls = BTreeSet::new();
        if self.source_scope.is_none() || self.workspace_text_only {
            return Ok(calls); // Only the broader scoped projection needs this filter.
        }
        for event in history {
            self.check()?;
            let payload = &event.payload;
            let automatic_read = match event.kind.as_str() {
                // Admitted source audits were checked before constructing this reader.
                "audit.note" => {
                    payload["action"] == crate::history_access::AUDIT_ACTION
                        && payload["method"]
                            .as_str()
                            .is_some_and(|name| name.starts_with("history."))
                }
                // Local recall can return a prior history tool result under a new call ID.
                // It requires a matching intent before it can produce evidence.
                "tool.intent" => payload["plan"]["name"]
                    .as_str()
                    .is_some_and(|name| crate::recall::NAMES.contains(&name)),
                _ => false,
            };
            if automatic_read {
                let id = payload["call_id"]
                    .as_str()
                    .ok_or_else(|| limited("missing history read call identity"))?;
                calls.insert(id);
            }
        }
        Ok(calls)
    }
    pub(super) fn asset(&self, reference: &AssetRef) -> std::result::Result<Vec<u8>, RpcError> {
        self.check()?;
        if let Some(bytes) = self.cache.borrow().get(&reference.sha256) {
            if bytes.len() as u64 != reference.bytes {
                return Err(storage_error("asset length mismatch"));
            }
            return Ok(bytes.clone());
        }
        if reference.bytes > READ_BYTES.saturating_sub(self.bytes.get()) as u64 {
            return Err(limited("session_history_asset_bytes"));
        }
        let guard = || self.check().map_err(|error| anyhow::anyhow!(error.message));
        let result =
            self.store
                .read_asset_in_workspace_controlled(reference, self.workspace_id(), &guard);
        self.check()?;
        let bytes = result.map_err(storage_error)?;
        self.bytes.set(self.bytes.get() + bytes.len());
        self.cache
            .borrow_mut()
            .insert(reference.sha256.clone(), bytes.clone());
        Ok(bytes)
    }
    pub(super) fn text(&self, event: &JournalEvent) -> std::result::Result<String, RpcError> {
        visible_text(event, &|reference| self.asset(reference))
    }

    fn readable_text(
        &self,
        event: &JournalEvent,
        rehydrated: &BTreeSet<&str>,
    ) -> std::result::Result<Option<Arc<history_index::VisibleText>>, RpcError> {
        if self.workspace_text_only {
            let Some(text) = self.workspace_text(event)? else {
                return Ok(None);
            };
            Ok(Some(Arc::new(history_index::VisibleText::build(
                text,
                Vec::new(),
                &|| self.check(),
            )?)))
        } else if self.text_visible(event, rehydrated) {
            self.indexed_text(event).map(Some)
        } else {
            Ok(None)
        }
    }

    fn workspace_text(
        &self,
        event: &JournalEvent,
    ) -> std::result::Result<Option<String>, RpcError> {
        self.check()?;
        if event.kind != "user.message" {
            return Ok(None);
        }
        let payload = &event.payload;
        let origin = payload
            .get("origin")
            .and_then(|origin| InputOrigin::deserialize(origin).ok());
        // The runner uses the input ID as the event ID. Direct submissions and
        // operator verification allocate a separate input ID; scheduled inputs
        // use the same ID for both, even if copied without automation_runs.
        let operation = payload["operation_id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok());
        if payload["rendering_version"] != 1
            || !origin.is_some_and(|origin| origin.is_direct())
            || event.event_id.is_nil()
            || payload["input_id"] != json!(event.event_id)
            || !operation.is_some_and(|id| !id.is_nil() && id != event.event_id)
            || payload.get("message").is_some() == payload.get("message_asset").is_some()
        {
            return Ok(None);
        }
        let direct_human: bool = self
            .store
            .db
            .query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM automation_runs WHERE session_id=?1 AND input_id=?2)",
                rusqlite::params![event.session_id.to_string(), event.event_id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        if !direct_human {
            return Ok(None);
        }
        // Journal-only copies cannot establish positive submission provenance.
        // A newly appended event may still be awaiting its consumption mark.
        let submitted: Option<String> = self.store.db.query_row(
            "SELECT content FROM inputs WHERE session_id=?1 AND id=?2 AND operation_id=?3 AND origin=?4 AND created_at=?5",
            rusqlite::params![
                event.session_id.to_string(),
                event.event_id.to_string(),
                payload["operation_id"].as_str(),
                payload["origin"].as_str(),
                payload["created_at"].as_str(),
            ],
            |row| row.get(0),
        ).optional().map_err(storage_error)?;
        let Some(submitted) = submitted else {
            return Ok(None);
        };
        // Verify the frozen rendering and original UTF-8 against the submitted input.
        let (message, original) = crate::projection::message_and_original_from_reader(
            &|reference| self.asset(reference),
            event,
        )?;
        if message["role"] != "user" {
            return Err(limited("invalid visible history role"));
        }
        let text = original.ok_or_else(|| limited("missing original user text"))?;
        if text != submitted {
            return Ok(None);
        }
        self.check()?;
        Ok(Some(text))
    }

    fn indexed_text(
        &self,
        event: &JournalEvent,
    ) -> std::result::Result<Arc<history_index::VisibleText>, RpcError> {
        // Only called on events returned by history(), after scope/lifecycle
        // admission and verification of the entire canonical journal.
        self.check()?;
        let key = history_index::Key {
            workspace: self.workspace_id(),
            session: event.session_id,
            event: event.event_id,
            digest: event
                .checksum
                .clone()
                .ok_or_else(|| limited("missing visible event checksum"))?,
        };
        if let Some(text) = self.store.history_index.get(&key) {
            // Re-read and verify every canonical asset, including rendered and
            // original input representations. A warm index never hides loss or
            // corruption, and consumes the same per-read asset byte budget.
            for reference in text.assets.iter() {
                if let Err(error) = self.asset(reference) {
                    self.store
                        .history_index
                        .remove_session(key.workspace, key.session);
                    return Err(error);
                }
            }
            self.check()?;
            return Ok(text);
        }
        let assets = RefCell::new(Vec::new());
        let text = visible_text(event, &|reference| {
            let bytes = self.asset(reference)?;
            let mut assets = assets.borrow_mut();
            if !assets.contains(reference) {
                assets.push(reference.clone());
            }
            Ok(bytes)
        })?;
        let text = Arc::new(history_index::VisibleText::build(
            text,
            assets.into_inner(),
            &|| self.check(),
        )?);
        self.store.history_index.insert(key, text.clone());
        Ok(text)
    }
}

fn visible_text(
    event: &JournalEvent,
    read: &dyn Fn(&AssetRef) -> std::result::Result<Vec<u8>, RpcError>,
) -> std::result::Result<String, RpcError> {
    let expected =
        role(event).ok_or_else(|| RpcError::new(NOT_FOUND, "visible event not found"))?;
    let message = crate::projection::message_from_reader(read, event)?;
    if message["role"] != expected {
        return Err(limited("invalid visible history role"));
    }
    if event.kind == "user.message" && event.payload["rendering_version"] == 1 {
        if let Some(text) = event.payload["original_content"].as_str() {
            return Ok(text.into());
        }
        let reference: AssetRef =
            serde_json::from_value(event.payload["original_content_asset"].clone())
                .map_err(|_| limited("invalid original content reference"))?;
        return String::from_utf8(read(&reference)?)
            .map_err(|_| limited("invalid visible history encoding"));
    }
    match &message["content"] {
        Value::String(text) => Ok(text.clone()),
        Value::Null => Ok(String::new()),
        _ => Err(limited("unsupported visible history content")),
    }
}

fn reference(event: &JournalEvent, text: &history_index::VisibleText) -> Value {
    json!({"session_id":event.session_id,"event_id":event.event_id,"seq":event.seq,
        "created_at":event.created_at,"type":event.kind,"role":role(event),
        "text_version":TEXT_VERSION,"text_sha256":text.sha256,
        "text_bytes":text.text.len(),"historical_evidence":true,"instruction_authority":"none"})
}

impl Storage {
    #[cfg(target_os = "linux")]
    pub(crate) fn shared_context_page(
        &mut self,
        session: Uuid,
        through: &str,
        cursor: &crate::history_access::shared_context::Cursor,
        originals_only: bool,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Value, RpcError> {
        let end = sequence(through)?;
        let mut position = sequence(&cursor.seq)?;
        if position == 0 || position > end {
            return Err(invalid());
        }
        let (rows, _, _) = self.event_page(session, position - 1, 64, true)?;
        let reader = Reader::for_source(self, self.workspace_id, session, check);
        let mut offset = cursor.offset;
        let mut left = 4096;
        let mut entries = Vec::new();
        let start = position;
        for event in &rows {
            reader.check()?;
            if position > end {
                break;
            }
            if event.seq != position.to_string() {
                return Err(limited("shared context snapshot changed"));
            }
            let eligible = match role(event) {
                Some("user") => reader.workspace_text(event)?.map(|text| (text, "user")),
                Some("assistant") if !originals_only => Some((reader.text(event)?, "assistant")),
                // Tool outcomes can hold private source data. Only their public completion state
                // is part of a conversation share. No artifact or tool argument is dereferenced.
                Some("tool") if !originals_only => event.payload["status"]
                    .as_str()
                    .filter(|state| {
                        matches!(
                            *state,
                            "completed" | "failed" | "cancelled" | "denied" | "skipped"
                        )
                    })
                    .map(|state| (state.to_owned(), "tool")),
                _ => None,
            };
            if let Some((text, role)) = eligible.filter(|(text, _)| !text.is_empty()) {
                if offset >= text.len() || !text.is_char_boundary(offset) {
                    return Err(invalid());
                }
                let to = before(&text, offset.saturating_add(left).min(text.len()));
                if to == offset {
                    break;
                }
                entries.push(
                    json!({"seq":event.seq,"event_id":event.event_id,"role":role,
                  "text":&text[offset..to],"offset":offset,"end":to,"bytes":text.len()}),
                );
                left -= to - offset;
                if to < text.len() {
                    offset = to;
                    break;
                }
            } else if offset != 0 {
                return Err(invalid());
            }
            position += 1;
            offset = 0;
            if left == 0 || entries.len() == 8 {
                break;
            }
        }
        if position == start && offset == cursor.offset {
            return Err(limited("shared context cursor did not advance"));
        }
        Ok(
            json!({"entries":entries,"next_cursor":(position<=end).then(||json!({"seq":position.to_string(),"offset":offset})),
          "historical_evidence":true,"instruction_authority":"none"}),
        )
    }

    pub(crate) fn session_search(
        &self,
        args: SearchSession,
    ) -> std::result::Result<Value, RpcError> {
        self.session_search_controlled(args, &|| Ok(()))
    }

    pub(crate) fn session_search_controlled(
        &self,
        args: SearchSession,
        control: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Value, RpcError> {
        let reader = Reader::new(self, control);
        self.session_search_with_reader(args, &reader, MAX_SCAN_EVENTS, SCAN_BYTES)
    }

    pub(super) fn session_search_in_workspace(
        &self,
        args: SearchSession,
        workspace: Uuid,
        control: &dyn Fn() -> std::result::Result<(), RpcError>,
        workspace_text_only: bool,
    ) -> std::result::Result<Value, RpcError> {
        let mut reader = Reader::for_source(self, workspace, args.session_id, control);
        reader.workspace_text_only = workspace_text_only;
        self.session_search_with_reader(args, &reader, MAX_SCAN_EVENTS, SCAN_BYTES)
    }

    fn session_search_with_reader(
        &self,
        args: SearchSession,
        reader: &Reader<'_>,
        max_scan_events: usize,
        scan_bytes: usize,
    ) -> std::result::Result<Value, RpcError> {
        let limit = args.limit.unwrap_or(20);
        let snippet = args.snippet_bytes.unwrap_or(512);
        let case_mode = args.case_mode.unwrap_or_else(|| "ascii_insensitive".into());
        if args.query.trim().is_empty()
            || args.query.len() > 256
            || !(1..=50).contains(&limit)
            || !(64..=1024).contains(&snippet)
            || !matches!(case_mode.as_str(), "sensitive" | "ascii_insensitive")
        {
            return Err(invalid());
        }
        let history = reader.history(args.session_id)?;
        let rehydrated = reader.rehydrated_calls(&history)?;
        let head = history.last().ok_or_else(invalid)?;
        let mut cursor = if let Some(encoded) = args.cursor {
            if encoded.len() > 4096 {
                return Err(invalid());
            }
            let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?;
            let cursor: SearchCursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            if cursor.version != reader.cursor_version()
                || cursor.session_id != args.session_id
                || cursor.workspace_id != reader.workspace_id()
                || cursor.query != args.query
                || cursor.case_mode != case_mode
            {
                return Err(invalid());
            }
            cursor
        } else {
            SearchCursor {
                version: reader.cursor_version(),
                session_id: args.session_id,
                workspace_id: reader.workspace_id(),
                query: args.query.clone(),
                case_mode: case_mode.clone(),
                cutoff: head.seq.clone(),
                head_id: head.event_id,
                head_digest: event_digest(head).map_err(storage_error)?,
                next_seq: "1".into(),
                offset: 0,
            }
        };
        let cutoff = sequence(&cursor.cutoff)?;
        let start = sequence(&cursor.next_seq)?;
        let frozen_head = history
            .iter()
            .find(|e| e.seq == cursor.cutoff)
            .ok_or_else(invalid)?;
        if start > cutoff
            || frozen_head.event_id != cursor.head_id
            || event_digest(frozen_head).map_err(storage_error)? != cursor.head_digest
        {
            return Err(invalid());
        }
        let initial = (start, cursor.offset);
        let needle = if case_mode == "ascii_insensitive" {
            args.query.to_ascii_lowercase()
        } else {
            args.query
        };
        let (mut hits, mut scanned, mut scanned_bytes, mut reason) =
            (Vec::new(), 0usize, 0usize, None);
        'events: for event in history
            .iter()
            .filter(|event| sequence(&event.seq).is_ok_and(|seq| seq >= start && seq <= cutoff))
        {
            let seq = sequence(&event.seq)?;
            if scanned >= max_scan_events {
                reason = Some("scan_events");
                break;
            }
            if reader.check().is_err() {
                reason = Some("deadline");
                break;
            }
            scanned += 1;
            let indexed = match reader.readable_text(event, &rehydrated) {
                Ok(Some(text)) => text,
                Ok(None) => {
                    if cursor.offset != 0 {
                        return Err(invalid());
                    }
                    cursor.next_seq = (seq + 1).to_string();
                    continue;
                }
                Err(error)
                    if matches!(
                        error.message.as_str(),
                        "session_history_deadline" | "session_history_asset_bytes"
                    ) =>
                {
                    if (seq, cursor.offset) == initial {
                        return Err(error);
                    }
                    reason = Some(if error.message == "session_history_deadline" {
                        "deadline"
                    } else {
                        "asset_bytes"
                    });
                    break;
                }
                Err(error) => return Err(error),
            };
            let text = &*indexed.text;
            let begin = cursor.offset;
            if begin > text.len() || !text.is_char_boundary(begin) {
                return Err(invalid());
            }
            let end = after(
                text,
                begin.saturating_add(scan_bytes.saturating_sub(scanned_bytes)),
            );
            if begin < text.len() && end == begin {
                reason = Some("scan_bytes");
                break;
            }
            let haystack = if case_mode == "ascii_insensitive" {
                &*indexed.folded
            } else {
                text
            };
            let lookahead = after(text, end.saturating_add(needle.len()));
            let identity = reference(event, &indexed);
            let candidate = indexed.may_contain(&needle);
            let mut offset = begin;
            while offset < end && candidate {
                if reader.check().is_err() {
                    cursor.offset = offset;
                    scanned_bytes += offset - begin;
                    reason = Some("deadline");
                    break 'events;
                }
                let Some(found) = haystack[offset..lookahead].find(&needle) else {
                    break;
                };
                let found = offset + found;
                if found >= end {
                    break;
                }
                let match_end = found + needle.len();
                let width = snippet.max(needle.len());
                let mut excerpt_start = before(text, found.saturating_sub(width / 3));
                let mut excerpt_end = before(text, excerpt_start.saturating_add(width));
                if excerpt_end < match_end {
                    excerpt_end = match_end;
                    excerpt_start = after(text, match_end.saturating_sub(width));
                }
                let mut hit = identity.clone();
                hit["match_start"] = json!(found);
                hit["match_end"] = json!(match_end);
                hit["excerpt_start"] = json!(excerpt_start);
                hit["excerpt_end"] = json!(excerpt_end);
                hit["text"] = json!(&text[excerpt_start..excerpt_end]);
                hit["truncated"] = json!(excerpt_start > 0 || excerpt_end < text.len());
                hits.push(hit);
                offset = match_end;
                if hits.len() == limit {
                    cursor.next_seq =
                        (if offset == text.len() { seq + 1 } else { seq }).to_string();
                    cursor.offset = if offset == text.len() { 0 } else { offset };
                    scanned_bytes += offset - begin;
                    reason = Some("results");
                    break 'events;
                }
            }
            let consumed = end.max(offset);
            scanned_bytes += consumed - begin;
            cursor.next_seq = (if consumed == text.len() { seq + 1 } else { seq }).to_string();
            cursor.offset = if consumed == text.len() { 0 } else { consumed };
            if consumed < text.len() {
                reason = Some("scan_bytes");
                break;
            }
        }
        (reader.control)()?; // A cancelled read must not publish a partial page.
        let has_more = sequence(&cursor.next_seq)? <= cutoff;
        if has_more && (sequence(&cursor.next_seq)?, cursor.offset) == initial && hits.is_empty() {
            return Err(limited("session history scan made no progress"));
        }
        let next = if has_more {
            Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).map_err(storage_error)?))
        } else {
            None
        };
        let value = json!({"session_id":args.session_id,"text_version":TEXT_VERSION,"source_cutoff":cursor.cutoff,
            "matches":hits,"has_more":has_more,"next_cursor":next,"limit_reason":if has_more {reason} else {None},
            "scanned_events":scanned,"scanned_bytes":scanned_bytes,"historical_evidence":true,"instruction_authority":"none"});
        if serde_json::to_vec(&value).map_err(storage_error)?.len() > 128 * 1024 {
            return Err(limited("session history result exceeds byte budget"));
        }
        Ok(value)
    }

    pub(crate) fn session_event_get(
        &self,
        args: ReadSessionEvent,
    ) -> std::result::Result<Value, RpcError> {
        self.session_event_get_controlled(args, &|| Ok(()))
    }

    pub(crate) fn session_event_get_controlled(
        &self,
        args: ReadSessionEvent,
        control: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Value, RpcError> {
        let reader = Reader::new(self, control);
        self.session_event_get_with_reader(args, &reader)
    }

    pub(super) fn session_event_get_in_workspace(
        &self,
        args: ReadSessionEvent,
        workspace: Uuid,
        control: &dyn Fn() -> std::result::Result<(), RpcError>,
        workspace_text_only: bool,
    ) -> std::result::Result<Value, RpcError> {
        let mut reader = Reader::for_source(self, workspace, args.session_id, control);
        reader.workspace_text_only = workspace_text_only;
        self.session_event_get_with_reader(args, &reader)
    }

    fn session_event_get_with_reader(
        &self,
        args: ReadSessionEvent,
        reader: &Reader<'_>,
    ) -> std::result::Result<Value, RpcError> {
        let max = args.max_bytes.unwrap_or(2048);
        if !(1..=4096).contains(&max)
            || args.expected_text_sha256.as_ref().is_some_and(|value| {
                value.len() != 64
                    || !value
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
        {
            return Err(invalid());
        }
        let history = reader.history(args.session_id)?;
        let rehydrated = reader.rehydrated_calls(&history)?;
        let event = history
            .iter()
            .find(|event| event.event_id == args.event_id)
            .ok_or_else(|| RpcError::new(NOT_FOUND, "visible event not found"))?;
        let indexed = reader
            .readable_text(event, &rehydrated)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "visible event not found"))?;
        let text = &*indexed.text;
        let mut value = reference(event, &indexed);
        if args
            .expected_text_sha256
            .as_ref()
            .is_some_and(|expected| value["text_sha256"].as_str() != Some(expected.as_str()))
        {
            return Err(limited("visible history fingerprint differs"));
        }
        let start = args.offset.unwrap_or(0);
        if start > text.len() || !text.is_char_boundary(start) {
            return Err(invalid());
        }
        let end = before(text, start.saturating_add(max));
        if end == start && start < text.len() {
            return Err(RpcError::invalid_params(
                "max_bytes cannot fit the next UTF-8 character",
            ));
        }
        value["text"] = json!(&text[start..end]);
        value["start_offset"] = json!(start);
        value["next_offset"] = json!(end);
        value["end_of_event"] = json!(end == text.len());
        value["truncated"] = json!(start > 0 || end < text.len());
        reader.check()?;
        Ok(value)
    }
}

#[path = "session_history_workspace.rs"]
mod workspace;
pub(crate) use workspace::SearchWorkspace;

#[cfg(test)]
#[path = "../../tests/unit/storage/history_index_reader.rs"]
mod index_tests;
