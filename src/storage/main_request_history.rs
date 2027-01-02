//! Live requests and UI pages share the verified journal prefix. Large lists of
//! context IDs and old skill catalogs stay on disk until an exact read.
//! Recovery, audit and replay continue to read the original journal.
use super::*;
use crate::projection::required_for_main;
use crate::storage::mapped_file::MappedFile;
use std::ops::Range;

struct ColdRow {
    index: usize,
    packed: Range<usize>,
}

/// Disposable compact views, scoped to this one verified index. Only the
/// journal holds exact rows. A failed write seals the existing prefix.
#[derive(Default)]
struct MappedHistory {
    capacity: u64,
    file: Option<MappedFile>,
}

impl MappedHistory {
    // An empty range means the original journal must be read instead.
    fn store(&mut self, event: &JournalEvent) -> Range<usize> {
        if self.capacity == 0 {
            return 0..0;
        }
        if self.file.is_none() {
            self.file = MappedFile::new(self.capacity)
                .inspect_err(|error| log::debug!("journal mapping unavailable: {}", error.kind()))
                .ok();
        }
        let Some(file) = self.file.as_mut() else {
            self.capacity = 0;
            return 0..0;
        };
        let Ok(packed) = rmp_serde::to_vec(event) else {
            return 0..0;
        };
        let start = file.bytes().len();
        if file.append(&packed).is_err() {
            // No remap or eviction cascade when the file fills up.
            self.capacity = 0;
            return 0..0;
        }
        start..file.bytes().len()
    }

    fn read(&self, entry: &ColdRow) -> Option<JournalEvent> {
        if entry.packed.is_empty() {
            return None;
        }
        let packed = self.file.as_ref()?.bytes().get(entry.packed.clone())?;
        rmp_serde::from_slice(packed).ok()
    }
}

struct Deferred {
    index: usize,
    count: Option<usize>,
}

#[derive(Default)]
struct History {
    rows: VecDeque<JournalEvent>,
    offsets: Vec<u64>,
    deferred: Vec<Deferred>,
    retained: HashSet<Uuid>,
    recall_runs: HashSet<Uuid>,
    exact: bool,
    heap: usize,
    last_main: Option<usize>,
    // Rows are a contiguous suffix. Offsets and deferred positions are absolute.
    cold_end: usize,
    cold_main: Vec<ColdRow>,
    transcript: super::pages::TranscriptPrefix,
    mapped: MappedHistory,
    skill_calls: HashSet<Uuid>,
}

pub(in crate::storage) struct LiveIndex {
    pub(super) session: Uuid,
    pub(super) version: RecoveryVersion,
    history: History,
    // Step consumers need only these facts from the evicted prefix. None
    // indicates that even the facts did not fit, leaving just the offsets.
    step_events: Option<Vec<JournalEvent>>,
}

fn with_payload(source: &JournalEvent, payload: Value) -> JournalEvent {
    JournalEvent {
        schema_version: source.schema_version,
        session_id: source.session_id,
        event_id: source.event_id,
        seq: source.seq.clone(),
        kind: source.kind.clone(),
        created_at: source.created_at.clone(),
        payload,
        checksum: source.checksum.clone(),
    }
}

fn step_fact(event: &JournalEvent, skill_calls: &mut HashSet<Uuid>) -> Option<JournalEvent> {
    let call = || {
        event.payload["call_id"]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
    };
    match event.kind.as_str() {
        // Only the stable ID is needed to resume injection before a snapshot.
        "user.message" => return Some(with_payload(event, Value::Null)),
        "skill.selection"
        | crate::team::MODE_EVENT
        | "budget.opened"
        | "budget.admitted"
        | "budget.settled" => return Some(event.clone()),
        "tool.intent" if event.payload["plan"]["name"] == "skill.read" => {
            skill_calls.extend(call());
            return Some(event.clone());
        }
        "tool.result"
            if event.payload["status"] == "completed"
                && call().is_some_and(|id| skill_calls.contains(&id)) =>
        {
            return Some(event.clone());
        }
        _ => {}
    }
    let scopes = event.payload.get("instruction_scopes")?;
    if scopes.as_array().is_some_and(Vec::is_empty) {
        return None;
    }
    Some(with_payload(
        event,
        serde_json::json!({"instruction_scopes":scopes}),
    ))
}

impl LiveIndex {
    pub(super) fn charge(&self) -> usize {
        let h = &self.history;
        h.heap
            + std::mem::size_of::<Self>()
            + self.version.title.capacity()
            + self.version.chain.capacity()
            + self.version.point.creation_digest.capacity()
            + self
                .version
                .point
                .head
                .as_ref()
                .map_or(0, |(_, id, hash)| id.capacity() + hash.capacity())
            + (h.rows.capacity() + self.step_events.as_ref().map_or(0, Vec::capacity))
                * std::mem::size_of::<JournalEvent>()
            + h.offsets.capacity() * 8
            + h.cold_main.capacity() * size_of::<ColdRow>()
            + h.transcript.charge()
            + h.deferred.capacity() * std::mem::size_of::<Deferred>()
            + (h.retained.capacity() + h.recall_runs.capacity() + h.skill_calls.capacity()) * 32
    }

    pub(super) fn partial(&self) -> bool {
        self.history.cold_end != 0
    }

    fn trim_to(&mut self, limit: usize, release: impl FnMut(JournalEvent)) {
        if !self.trim_rows_to(limit, release) {
            // The step ledger itself exceeds the entire budget. Never expose
            // a partial one, even while streaming a very long journal.
            self.step_events = None;
            self.history.skill_calls = HashSet::new();
            self.history.heap = 0;
        }
    }

    fn trim_rows_to(&mut self, limit: usize, mut release: impl FnMut(JournalEvent)) -> bool {
        if self.charge() <= limit {
            return true;
        }
        let h = &mut self.history;
        if h.rows.capacity() > h.rows.len() + h.rows.len() / 2 {
            h.rows.shrink_to(h.rows.len() + h.rows.len() / 8);
        }
        while self.charge() > limit {
            let h = &mut self.history;
            let Some(row) = h.rows.pop_front() else {
                return false;
            };
            if !h.exact && required_for_main(&row) {
                h.cold_main.push(ColdRow {
                    index: h.cold_end,
                    packed: h.mapped.store(&row),
                });
            }
            h.transcript.observe(h.cold_end, &row);
            h.cold_end += 1;
            h.heap -= event_heap_bytes(&row).unwrap_or_default();
            if let Some(facts) = &mut self.step_events
                && let Some(fact) = step_fact(&row, &mut h.skill_calls)
            {
                h.heap += event_heap_bytes(&fact).unwrap_or_default();
                facts.push(fact);
            }
            release(row);
            if h.rows.len() < h.rows.capacity() / 2 {
                h.rows.shrink_to(h.rows.len() + h.rows.len() / 8);
            }
        }
        true
    }

    // A complete deque has only ever been pushed at the back.
    pub(super) fn rows(&self) -> &[JournalEvent] {
        if self.partial() {
            return &[];
        }
        self.history.rows.as_slices().0
    }

    pub(super) fn step_rows(&self) -> Option<impl Iterator<Item = &JournalEvent>> {
        self.step_events
            .as_ref()
            .map(|facts| facts.iter().chain(self.history.rows.iter()))
    }

    pub(super) fn hot_rows(&self) -> impl Iterator<Item = (usize, &JournalEvent)> {
        (self.history.cold_end..).zip(self.history.rows.iter())
    }

    pub(super) fn transcript_rows(
        &mut self,
        range: Range<usize>,
    ) -> Option<super::pages::TranscriptRows<'_>> {
        let h = &mut self.history;
        let start = range.start.checked_sub(h.cold_end)?;
        let rows = h.rows.make_contiguous();
        h.transcript
            .view(rows, h.cold_end, start..range.end - h.cold_end)
    }

    // The generation and committed head are checked around this read, just as
    // for raw cursor pages. Batch adjacent cold rows and skip decoding gaps.
    pub(super) fn visit_cold(
        &self,
        file: &mut File,
        mut visit: impl FnMut(usize, JournalEvent),
    ) -> Result<()> {
        self.visit_indices(file, 0..self.history.cold_end, |i, row| {
            visit(i, row);
            Ok(())
        })
    }

    #[cfg(test)]
    pub(super) fn cold_main_count(&self) -> usize {
        if self.history.exact {
            self.history.cold_end
        } else {
            self.history.cold_main.len()
        }
    }

    #[cfg(test)]
    pub(super) fn mapped_stats(&self) -> (usize, usize) {
        (
            self.history
                .cold_main
                .iter()
                .filter(|row| !row.packed.is_empty())
                .count(),
            self.history
                .mapped
                .file
                .as_ref()
                .map_or(0, |file| file.bytes().len()),
        )
    }

    fn visit_indices(
        &self,
        file: &mut File,
        indices: impl Iterator<Item = usize>,
        mut visit: impl FnMut(usize, JournalEvent) -> Result<()>,
    ) -> Result<()> {
        if !self.partial() {
            return Ok(());
        }
        let h = &self.history;
        let cold_bytes = h
            .offsets
            .get(h.cold_end)
            .copied()
            .unwrap_or_else(|| self.version.point.file.bytes());
        // Allocate a read buffer only for a miss. Skipping a packed row
        // leaves the journal cursor untouched, including across large gaps.
        let file = &*file;
        let mut reader = None;
        let mut bytes = Vec::new();
        let mut position = 0;
        let mut journal_row = |i: usize| -> Result<JournalEvent> {
            let reader = reader.get_or_insert_with(|| {
                BufReader::with_capacity(cold_bytes.min(256 * 1024) as usize, file)
            });
            let skip = h.offsets[i] - position;
            if skip != 0 {
                reader.seek_relative(skip as i64)?;
            }
            let end = h.offsets.get(i + 1).copied().unwrap_or(cold_bytes);
            bytes.resize((end - h.offsets[i]) as usize, 0);
            reader.read_exact(&mut bytes)?;
            position = end;
            let mut row: JournalEvent = serde_json::from_slice(&bytes)?;
            if !h.exact {
                trim_observation(&mut row, &h.retained);
            }
            Ok(row)
        };
        // Both readers visit every cold main row in order. The UI also
        // visits intervening records. Exact histories have no packed rows.
        let mut main = h.cold_main.iter().peekable();
        for i in indices {
            let cached = main
                .next_if(|entry| entry.index == i)
                .and_then(|entry| h.mapped.read(entry));
            let mut row = match cached {
                Some(row) => row,
                None => journal_row(i)?,
            };
            if !h.exact {
                h.retire_if_old(i, &mut row);
            }
            visit(i, row)?;
        }
        Ok(())
    }

    fn main_rows(
        &self,
        file: &mut File,
        mut rows: Vec<JournalEvent>,
        check: impl Fn() -> Result<()>,
    ) -> Result<Vec<JournalEvent>> {
        let h = &self.history;
        let hot = h.rows.iter().filter(|row| required_for_main(row));
        if rows.is_empty() {
            rows.reserve_exact(h.cold_main.len() + hot.clone().count());
            self.visit_indices(
                file,
                h.cold_main.iter().map(|entry| entry.index),
                |_, row| {
                    check()?;
                    rows.push(row);
                    Ok(())
                },
            )?;
        } else {
            // During the first scan a snapshot may have left the deque
            // before its successor arrived. Both lists are in eviction order.
            for (entry, row) in h.cold_main.iter().zip(&mut rows) {
                h.retire_if_old(entry.index, row);
            }
        }
        for row in hot {
            check()?;
            rows.push(row.clone());
        }
        Ok(rows)
    }

    pub(super) fn hydrated_rows(
        &mut self,
        file: &mut File,
        limit: usize,
    ) -> Result<Vec<JournalEvent>> {
        let mut rows = Vec::with_capacity(self.len());
        self.visit_cold(file, |_, row| rows.push(row))?;
        // On the first full read, move evicted rows straight into the result.
        // Only the retained suffix needs both a live and a cached copy.
        self.trim_to(limit, |row| rows.push(row));
        rows.extend(self.history.rows.iter().cloned());
        Ok(rows)
    }

    pub(super) fn len(&self) -> usize {
        self.history.offsets.len()
    }

    pub(super) fn offset(&self, index: usize) -> u64 {
        self.history.offsets[index]
    }

    pub(super) fn original_count(&self, index: usize) -> Option<usize> {
        let deferred = &self.history.deferred;
        deferred
            .binary_search_by_key(&index, |d| d.index)
            .ok()
            .and_then(|i| deferred[i].count)
    }
}

fn retire_catalog(row: &mut JournalEvent) {
    if let Some(payload) = row.payload.as_object_mut() {
        payload.remove("skills");
        if let Some(fields) = payload
            .get_mut("project_instructions")
            .and_then(Value::as_object_mut)
        {
            fields.retain(|key, _| key == "system_offset");
        }
    }
}

impl History {
    fn retire_if_old(&self, index: usize, row: &mut JournalEvent) {
        if row.kind == "request.snapshot"
            && row.payload["purpose"] == "main"
            && self.last_main != Some(index)
        {
            retire_catalog(row);
        }
    }

    // The state panel uses only the newest main snapshot. Protected prefixes
    // also inspect older system offsets and tool mappings, so keep those.
    fn retire_main(&mut self) {
        let Some(previous) = self.last_main.replace(self.offsets.len()) else {
            return;
        };
        let Some(index) = previous.checked_sub(self.cold_end) else {
            return;
        };
        let row = &mut self.rows[index];
        let before = event_heap_bytes(row);
        retire_catalog(row);
        if let (Some(before), Some(after)) = (before, event_heap_bytes(row)) {
            self.heap -= before - after;
        }
    }

    // Copy only fields the live view retains. The cache keeps the complete
    // originals for replay, checkpoint ancestry, recall and image projections.
    fn push_cached(&mut self, index: usize, source: &JournalEvent, retired: bool) {
        if has_image_projection(source)
            || !(crate::projection::is_main_projection(source) || source.kind == "context.summary")
        {
            self.push(None, source.clone());
            return;
        }
        let Some(fields) = source.payload.as_object() else {
            self.push(None, source.clone());
            return;
        };
        let mut changed = false;
        let mut payload = serde_json::Map::new();
        for (key, value) in fields {
            let value = match (source.kind.as_str(), key.as_str()) {
                ("context.summary", "covered_event_ids") | ("request.snapshot", "skills")
                    if source.kind == "context.summary" || retired =>
                {
                    changed = true;
                    continue;
                }
                ("request.snapshot", "project_instructions") if retired && value.is_object() => {
                    changed = true;
                    let mut fields = serde_json::Map::new();
                    if let Some(offset) = value.get("system_offset") {
                        fields.insert("system_offset".into(), offset.clone());
                    }
                    Value::Object(fields)
                }
                (_, "context_event_ids")
                    if source.kind != "context.summary" && value.is_array() =>
                {
                    let ids = value.as_array().into_iter().flatten();
                    let kept: Vec<_> = if self.retained.is_empty() {
                        Vec::new()
                    } else {
                        ids.filter(|v| retained_id(v, &self.retained))
                            .cloned()
                            .collect()
                    };
                    changed |= value.as_array().is_some_and(|ids| kept.len() != ids.len());
                    Value::Array(kept)
                }
                _ => value.clone(),
            };
            payload.insert(key.clone(), value);
        }
        let event = with_payload(source, Value::Object(payload));
        self.rows.push_back(event);
        if changed {
            self.deferred.push(Deferred { index, count: None });
        }
    }

    fn push(&mut self, offset: Option<u64>, mut event: JournalEvent) {
        if !self.exact {
            self.exact = has_image_projection(&event);
            if event.kind == "tool.intent"
                && event.payload["plan"]["name"]
                    .as_str()
                    .is_some_and(|name| crate::recall::NAMES.contains(&name))
            {
                if let Some(run) = event.payload["run_id"]
                    .as_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
                {
                    self.recall_runs.insert(run);
                } else {
                    self.exact = true;
                }
            }
            if self.exact {
                self.mapped = MappedHistory::default();
                self.cold_main = Vec::new();
            }
            if matches!(
                event.kind.as_str(),
                crate::context::CLOCK_NOTICE_EVENT | "progress.reminder"
            ) || crate::projection::is_unknown_result(&event)
            {
                self.retained.insert(event.event_id);
            }
            let snapshot = !self.exact
                && offset.is_some()
                && event.kind == "request.snapshot"
                && event.payload["purpose"] == "main";
            if snapshot {
                self.retire_main();
            }
            let count = event.payload["context_event_ids"].as_array().map(Vec::len);
            // Record the original in order, even if a later snapshot is what
            // eventually causes us to release the catalog.
            if !self.exact
                && (trim_observation(&mut event, &self.retained)
                    || snapshot
                        && (event.payload.get("skills").is_some()
                            || event.payload.get("project_instructions").is_some()))
            {
                self.deferred.push(Deferred {
                    index: self.cold_end + self.rows.len(),
                    count,
                });
            }
        }
        if let Some(offset) = offset {
            self.offsets.push(offset);
            self.heap += event_heap_bytes(&event).unwrap_or_default();
        }
        self.rows.push_back(event);
    }

    fn read_original(file: &mut File, offset: u64) -> Result<JournalEvent> {
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        BufReader::new(file.take(MAX_LINE_BYTES as u64)).read_until(b'\n', &mut bytes)?;
        ensure!(bytes.last() == Some(&b'\n'), "main history framing changed");
        let original: JournalEvent = serde_json::from_slice(&bytes)?;
        validate_event(&original, &mut Vec::new())?;
        Ok(original)
    }

    fn restore(&self, file: &mut File, index: usize, record: &mut JournalEvent) -> Result<()> {
        let original = Self::read_original(file, self.offsets[index])?;
        ensure!(
            original.event_id == record.event_id && original.checksum == record.checksum,
            "main history record changed after verification"
        );
        *record = original;
        Ok(())
    }

    fn project(
        &self,
        mut restore: impl FnMut(usize, &mut JournalEvent) -> Result<()>,
        mut history: Vec<JournalEvent>,
        checkpoint_enabled: bool,
        journal_len: usize,
    ) -> std::result::Result<(Vec<JournalEvent>, bool, usize), RpcError> {
        if self.exact {
            for row in &self.deferred {
                restore(row.index, &mut history[row.index]).map_err(storage_error)?;
            }
        } else if checkpoint_enabled || !self.recall_runs.is_empty() {
            // Only the latest checkpoint, earlier donors, and snapshots in a
            // recall run need their original lists.
            let mut latest = checkpoint_enabled;
            let mut ancestors = HashSet::new();
            for event in history.iter_mut().rev() {
                if !latest && ancestors.is_empty() && self.recall_runs.is_empty() {
                    break;
                }
                let main = crate::projection::is_main_projection(event);
                let current = main && std::mem::take(&mut latest);
                let recalled = main
                    && event.kind == "request.snapshot"
                    && !self.recall_runs.is_empty()
                    && event.payload["run_id"]
                        .as_str()
                        .and_then(|run| Uuid::parse_str(run).ok())
                        .is_some_and(|run| self.recall_runs.contains(&run));
                if !ancestors.remove(&event.event_id) && !current && !recalled {
                    continue;
                }
                // Deferred positions refer to the original, verified journal.
                let index = event.seq.parse::<usize>().map_err(storage_error)? - 1;
                if self
                    .deferred
                    .binary_search_by_key(&index, |d| d.index)
                    .is_ok()
                {
                    restore(index, event).map_err(storage_error)?;
                }
                if let Some(parent) = event
                    .payload
                    .get(crate::projection::CHECKPOINT_FIELD)
                    .and_then(Value::as_str)
                    .and_then(|id| Uuid::parse_str(id).ok())
                {
                    ancestors.insert(parent);
                }
            }
        }
        Ok((
            history,
            !self.exact && self.recall_runs.is_empty(),
            journal_len,
        ))
    }
}

fn has_image_projection(event: &JournalEvent) -> bool {
    event.payload.get("root_image_projection").is_some()
        || event.payload.get("shared_image_projection").is_some()
}

fn retained_id(value: &Value, retained: &HashSet<Uuid>) -> bool {
    value
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .is_some_and(|id| retained.contains(&id))
}

// Retain the IDs needed to prove notice delivery and observation of unknown
// tool results. L2 donors will get their exact list back below.
fn trim_observation(event: &mut JournalEvent, retained: &HashSet<Uuid>) -> bool {
    if event.kind == "context.summary" {
        // The exported audit has the full list. Live L2 consumes the candidate and plan.
        return event
            .payload
            .as_object_mut()
            .is_some_and(|p| p.remove("covered_event_ids").is_some());
    }
    if !crate::projection::is_main_projection(event) {
        return false;
    }
    let Some(ids) = event
        .payload
        .get_mut("context_event_ids")
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let count = ids.len();
    if count == 0 {
        return false;
    }
    if retained.is_empty() {
        *ids = Vec::new();
    } else {
        ids.retain(|value| retained_id(value, retained));
        ids.shrink_to_fit();
    }
    ids.len() != count
}

impl Storage {
    pub(super) fn extend_live_index(
        &mut self,
        events: &[JournalEvent],
        prior: &TranscriptFileVersion,
        bytes: &[u8],
    ) {
        let Some(first) = events.first() else { return };
        let session = first.session_id;
        if self
            .live_index
            .as_ref()
            .is_none_or(|idx| idx.session != session)
        {
            return;
        }
        let Some(mut idx) = self.live_index.take() else {
            return;
        };
        if &idx.version.point.file != prior
            || first.seq.parse::<usize>().ok() != Some(idx.len() + 1)
        {
            return;
        }
        let Ok(Some(version)) = self.live_version(session) else {
            return;
        };
        let mut offset = prior.bytes();
        for (event, line) in events.iter().zip(bytes.split_inclusive(|b| *b == b'\n')) {
            if idx.step_events.is_none() {
                idx.history.offsets.push(offset);
            } else {
                idx.history.push(Some(offset), event.clone());
            }
            offset += line.len() as u64;
        }
        let title = if idx.rows().is_empty() {
            Some(idx.version.title.as_str())
        } else {
            self.boundaries[&session].title(idx.rows())
        };
        if offset == version.point.file.bytes()
            && idx.len() == self.boundaries[&session].count as usize
            && title == Some(version.title.as_str())
            && idx.version.point.creation_digest == version.point.creation_digest
        {
            idx.version = version;
            self.install_live_index(idx);
        }
    }

    pub(super) fn install_live_index(&mut self, mut idx: LiveIndex) {
        // Admit complete journals and the live suffix against one budget.
        // A peer can displace decoded bodies, never the active step ledger.
        let mut peers: usize = self.journal_cache.iter().map(|c| c.accounted_bytes).sum();
        let budget = self.journal_cache_max_bytes;
        idx.trim_rows_to(budget.saturating_sub(peers), drop);
        // Keep the verified byte positions when the decoded rows no longer
        // fit. An offset-only index must never stand in for an empty session.
        if idx.step_events.is_none() || idx.charge() > budget {
            idx.step_events = None;
            idx.history = History {
                offsets: idx.history.offsets,
                ..History::default()
            };
        }
        let Some(remaining) = budget.checked_sub(idx.charge()) else {
            return;
        };
        while peers > remaining {
            let evicted = self.journal_cache.remove(0);
            peers -= evicted.accounted_bytes;
            if self.journal_cache.is_empty() {
                // The newest peer cannot fit beside the non-evictable facts.
                // Let it use the streamed path when it becomes active.
                self.oversized_journal = Some((evicted.session, evicted.version.bytes()));
            }
        }
        self.live_index = Some(idx);
    }

    pub(super) fn verified_offsets(
        &self,
        session: Uuid,
    ) -> std::result::Result<Option<&LiveIndex>, RpcError> {
        let Some(idx) = self.live_index.as_ref().filter(|i| i.session == session) else {
            return Ok(None);
        };
        Ok((self.live_version(session)?.as_ref() == Some(&idx.version)).then_some(idx))
    }

    pub(in crate::storage) fn recent_index_rows(
        &self,
        session: Uuid,
    ) -> std::result::Result<Option<impl Iterator<Item = &JournalEvent>>, RpcError> {
        Ok(self
            .verified_offsets(session)?
            .map(|idx| idx.history.rows.iter().rev()))
    }

    pub(super) fn live_index_for(
        &self,
        session: Uuid,
    ) -> std::result::Result<Option<&LiveIndex>, RpcError> {
        Ok(self
            .verified_offsets(session)?
            .filter(|idx| !idx.rows().is_empty()))
    }

    pub(super) fn indexed_event_at(
        &self,
        session: Uuid,
        index: usize,
    ) -> std::result::Result<Option<JournalEvent>, RpcError> {
        let Some(idx) = self.verified_offsets(session)? else {
            return Ok(None);
        };
        self.read_indexed_event(idx, index)
    }

    fn read_indexed_event(
        &self,
        idx: &LiveIndex,
        index: usize,
    ) -> std::result::Result<Option<JournalEvent>, RpcError> {
        let Some(&offset) = idx.history.offsets.get(index) else {
            return Ok(None);
        };
        let path = self.journal_path(idx.session);
        let mut file = open_journal_for_read(&path).map_err(storage_error)?;
        let row = History::read_original(&mut file, offset).map_err(storage_error)?;
        self.confirm_observation(
            &path,
            idx.session,
            &idx.version.point.file,
            &idx.version.point.head,
        )?;
        Ok(Some(row))
    }

    /// Only the latest main request can offer a tool to the current step.
    /// Its run, step and tool mapping survive snapshot compaction.
    pub(crate) fn latest_main_matches(
        &mut self,
        session: Uuid,
        matches: impl Fn(&JournalEvent) -> bool,
    ) -> std::result::Result<bool, RpcError> {
        if let Some(idx) = self.verified_offsets(session)?
            && idx.step_events.is_some()
            && !idx.history.exact
        {
            let Some(i) = idx.history.last_main else {
                return Ok(false);
            };
            if let Some(pos) = i.checked_sub(idx.history.cold_end) {
                return Ok(idx.history.rows.get(pos).is_some_and(matches));
            }
            return Ok(self
                .read_indexed_event(idx, i)?
                .as_ref()
                .is_some_and(matches));
        }
        let main =
            |e: &JournalEvent| e.kind == "request.snapshot" && e.payload["purpose"] == "main";
        if let Some(cache) = self.live_cached_journal(session)? {
            return Ok(cache
                .events
                .iter()
                .rev()
                .find(|e| main(e))
                .is_some_and(matches));
        }
        // Exact legacy and offset-only histories do not track last_main.
        let mut result = false;
        self.visit_state_history(session, true, |event, _| {
            if main(event) {
                result = matches(event);
            }
        })?;
        Ok(result)
    }

    // Transfer the verified index to the reader, including any fresh suffix
    // that will be trimmed before the index is returned to the cache.
    pub(super) fn take_live_index(
        &mut self,
        session: Uuid,
        mut main: Option<&mut Vec<JournalEvent>>,
    ) -> std::result::Result<Option<LiveIndex>, RpcError> {
        if self.journal_cache_max_bytes == 0 || self.cached_journal_index(session).is_some() {
            return Ok(None);
        }
        let Some(version) = self.live_version(session)? else {
            return Ok(None);
        };
        if let Some(idx) = self
            .live_index
            .as_ref()
            .filter(|i| i.session == session && i.version == version)
        {
            if idx.step_events.is_none() {
                return Ok(None);
            }
            return Ok(self.live_index.take());
        }
        if version.point.file.bytes() <= self.journal_cache_max_bytes as u64
            && self.oversized_journal.is_none_or(|(id, _)| id != session)
        {
            return Ok(None);
        }
        // Only the offsets need to fit for warm paging.
        if self.boundaries[&session].count
            > (self.journal_cache_max_bytes / size_of::<u64>()) as u64
        {
            return Ok(None);
        }
        self.live_index = None;
        let mut index = LiveIndex {
            session,
            version,
            history: History {
                mapped: MappedHistory {
                    capacity: self.journal_map_max_bytes,
                    file: None,
                },
                ..History::default()
            },
            step_events: Some(Vec::new()),
        };
        let limit = self.journal_cache_max_bytes;
        self.visit_observed_file(session, |offset, _, event| {
            index.history.push(Some(offset), event);
            // Move evicted inputs into the first request as we scan. The UI
            // still consumes a complete history, including non-model records.
            if !index.history.exact
                && let Some(rows) = main.as_deref_mut()
            {
                index.trim_to(limit, |row| {
                    if required_for_main(&row) {
                        rows.push(row);
                    }
                });
            }
            Ok(())
        })?;
        if self.live_version(session)?.as_ref() != Some(&index.version) {
            return Err(observation_changed());
        }
        Ok(Some(index))
    }

    /// A live recall uses the same evidence as main request construction.
    /// Its committed intent pins the original snapshot lists for this run.
    /// Never substitute a recent tail or an offsets-only index.
    pub(in crate::storage) fn recall_history(
        &self,
        session: Uuid,
        run: Uuid,
        check: &dyn Fn() -> Result<()>,
    ) -> std::result::Result<std::borrow::Cow<'_, [JournalEvent]>, RpcError> {
        use std::borrow::Cow;
        if let Some(cached) = self.live_cached_journal(session)? {
            return Ok(Cow::Borrowed(&cached.events));
        }
        let Some(idx) = self
            .verified_offsets(session)?
            .filter(|idx| !idx.history.exact && idx.history.recall_runs.contains(&run))
        else {
            return self
                .verified_journal_controlled(session, check)
                .map(Cow::Owned)
                .map_err(storage_error);
        };
        let path = self.journal_path(session);
        let mut file = open_journal_for_read(&path).map_err(storage_error)?;
        let rows = idx
            .main_rows(&mut file, Vec::new(), check)
            .map_err(storage_error)?;
        let (rows, _, _) = idx.history.project(
            |i, row| {
                check()?;
                idx.history.restore(&mut file, i, row)
            },
            rows,
            true,
            idx.len(),
        )?;
        self.confirm_observation(
            &path,
            session,
            &idx.version.point.file,
            &idx.version.point.head,
        )?;
        Ok(Cow::Owned(rows))
    }

    pub(crate) fn main_request_history(
        &mut self,
        session: Uuid,
        checkpoint_enabled: bool,
    ) -> std::result::Result<(Vec<JournalEvent>, bool, usize), RpcError> {
        let mut rows = Vec::new();
        if let Some(mut idx) = self.take_live_index(session, Some(&mut rows))? {
            let path = self.journal_path(session);
            let mut file = open_journal_for_read(&path).map_err(storage_error)?;
            let originals = if idx.history.exact {
                idx.history.cold_end
            } else {
                0
            };
            let rows = if idx.history.exact {
                // An image or legacy recall marker can appear after eviction.
                drop(rows);
                idx.hydrated_rows(&mut file, self.journal_cache_max_bytes)
            } else {
                idx.main_rows(&mut file, rows, || Ok(()))
            }
            .map_err(storage_error)?;
            let result = idx.history.project(
                |i, row| {
                    if i < originals {
                        Ok(())
                    } else {
                        idx.history.restore(&mut file, i, row)
                    }
                },
                rows,
                checkpoint_enabled,
                idx.len(),
            )?;
            self.confirm_observation(
                &path,
                session,
                &idx.version.point.file,
                &idx.version.point.head,
            )?;
            self.install_live_index(idx);
            return Ok(result);
        }
        let mut h = History::default();
        if let Some(cached) = self.live_cached_journal(session)? {
            let latest = cached.events.iter().rposition(|row| {
                row.kind == "request.snapshot" && row.payload["purpose"] == "main"
            });
            let total = cached.events.len();
            for (i, event) in cached.events.iter().enumerate() {
                if required_for_main(event) || has_image_projection(event) {
                    h.push_cached(i, event, latest.is_some_and(|last| i < last));
                    if h.exact {
                        drop(h);
                        return Ok((cached.events.clone(), false, total));
                    }
                }
            }
            let rows = Vec::from(std::mem::take(&mut h.rows));
            return h.project(
                |i, row| {
                    *row = cached.events[i].clone();
                    Ok(())
                },
                rows,
                checkpoint_enabled,
                total,
            );
        }
        let mut file = self.visit_observed_file(session, |offset, _, event| {
            h.push(Some(offset), event);
            Ok(())
        })?;
        let mut rows = Vec::from(std::mem::take(&mut h.rows));
        if !h.exact {
            rows.retain(required_for_main);
        }
        h.project(
            |i, row| h.restore(&mut file, i, row),
            rows,
            checkpoint_enabled,
            h.offsets.len(),
        )
    }
}

#[cfg(all(test, any(target_os = "linux", windows)))]
#[test]
fn packed_history_decodes_legacy_and_current_records() {
    let mut cache = MappedHistory {
        capacity: 4096,
        file: None,
    };
    for checksum in [None, Some("original-checksum".to_string())] {
        let original = JournalEvent {
            schema_version: if checksum.is_some() {
                SCHEMA_VERSION
            } else {
                1
            },
            event_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            seq: "7".into(),
            kind: "request.snapshot".into(),
            created_at: now_timestamp(),
            checksum,
            payload: json!({"purpose":"main","ids":[u64::MAX, -4, 1.5, true, null, "中文"]}),
        };
        let mut entry = ColdRow {
            index: 6,
            packed: cache.store(&original),
        };
        let decoded = cache.read(&entry).unwrap();
        assert_eq!(
            serde_json::to_vec(&decoded).unwrap(),
            serde_json::to_vec(&original).unwrap()
        );
        entry.packed.end -= 1;
        assert!(cache.read(&entry).is_none());
    }
}
