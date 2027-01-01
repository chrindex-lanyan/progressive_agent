//! Live requests and UI pages share the verified journal prefix. Large lists of
//! context IDs stay on disk except for the references needed to bind notices.
//! Recovery, audit and replay continue to read the original journal.
use super::*;

struct Deferred {
    index: usize,
    count: Option<usize>,
}

#[derive(Default)]
struct History {
    rows: Vec<JournalEvent>,
    offsets: Vec<u64>,
    deferred: Vec<Deferred>,
    retained: HashSet<Uuid>,
    recall_runs: HashSet<Uuid>,
    exact: bool,
    heap: usize,
}

pub(in crate::storage) struct LiveIndex {
    pub(super) session: Uuid,
    pub(super) version: RecoveryVersion,
    history: History,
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
            + h.rows.capacity() * std::mem::size_of::<JournalEvent>()
            + h.offsets.capacity() * 8
            + h.deferred.capacity() * std::mem::size_of::<Deferred>()
            + (h.retained.capacity() + h.recall_runs.capacity()) * 32
    }

    pub(super) fn rows(&self) -> &[JournalEvent] {
        &self.history.rows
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

impl History {
    fn push(&mut self, offset: Option<u64>, mut event: JournalEvent) {
        if !self.exact {
            self.exact = event.payload.get("root_image_projection").is_some()
                || event.payload.get("shared_image_projection").is_some();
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
            if matches!(
                event.kind.as_str(),
                crate::context::CLOCK_NOTICE_EVENT | "progress.reminder"
            ) || crate::projection::is_unknown_result(&event)
            {
                self.retained.insert(event.event_id);
            }
            let count = event.payload["context_event_ids"].as_array().map(Vec::len);
            if !self.exact && trim_observation(&mut event, &self.retained) {
                self.deferred.push(Deferred {
                    index: self.rows.len(),
                    count,
                });
            }
        }
        if let Some(offset) = offset {
            self.offsets.push(offset);
            self.heap += event_heap_bytes(&event).expect("resident journal record fits in memory");
        }
        self.rows.push(event);
    }

    fn restore(&self, file: &mut File, index: usize, record: &mut JournalEvent) -> Result<()> {
        file.seek(SeekFrom::Start(self.offsets[index]))?;
        let mut bytes = Vec::new();
        BufReader::new(file.take(MAX_LINE_BYTES as u64)).read_until(b'\n', &mut bytes)?;
        ensure!(bytes.last() == Some(&b'\n'), "main history framing changed");
        let original: JournalEvent = serde_json::from_slice(&bytes)?;
        validate_event(&original, &mut Vec::new())?;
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
    ) -> std::result::Result<(Vec<JournalEvent>, bool), RpcError> {
        if self.exact {
            for row in &self.deferred {
                restore(row.index, &mut history[row.index]).map_err(storage_error)?;
            }
        } else if checkpoint_enabled || !self.recall_runs.is_empty() {
            // Only the latest checkpoint, earlier donors, and snapshots in a
            // recall run need their original lists.
            let mut latest = checkpoint_enabled;
            let mut ancestors = HashSet::new();
            for index in (0..history.len()).rev() {
                if !latest && ancestors.is_empty() && self.recall_runs.is_empty() {
                    break;
                }
                let event = &history[index];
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
                if self
                    .deferred
                    .binary_search_by_key(&index, |d| d.index)
                    .is_ok()
                {
                    restore(index, &mut history[index]).map_err(storage_error)?;
                }
                if let Some(parent) = history[index]
                    .payload
                    .get(crate::projection::CHECKPOINT_FIELD)
                    .and_then(Value::as_str)
                    .and_then(|id| Uuid::parse_str(id).ok())
                {
                    ancestors.insert(parent);
                }
            }
        }
        Ok((history, !self.exact && self.recall_runs.is_empty()))
    }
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
        ids.retain(|value| {
            value
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .is_some_and(|id| retained.contains(&id))
        });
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
            || first.seq.parse::<usize>().ok() != Some(idx.rows().len() + 1)
        {
            return;
        }
        let Ok(Some(version)) = self.live_version(session) else {
            return;
        };
        let mut offset = prior.bytes();
        for (event, line) in events.iter().zip(bytes.split_inclusive(|b| *b == b'\n')) {
            idx.history.push(Some(offset), event.clone());
            offset += line.len() as u64;
        }
        if offset == version.point.file.bytes()
            && idx.rows().len() == self.boundaries[&session].count as usize
            && self.boundaries[&session].title(idx.rows()) == Some(version.title.as_str())
            && idx.version.point.creation_digest == version.point.creation_digest
        {
            idx.version = version;
            self.install_live_index(idx);
        }
    }

    pub(super) fn install_live_index(&mut self, idx: LiveIndex) {
        let Some(remaining) = self.journal_cache_max_bytes.checked_sub(idx.charge()) else {
            return;
        };
        while self
            .journal_cache
            .iter()
            .map(|c| c.accounted_bytes)
            .sum::<usize>()
            > remaining
        {
            self.journal_cache.remove(0);
        }
        self.live_index = Some(idx);
    }

    pub(super) fn live_index_for(
        &self,
        session: Uuid,
    ) -> std::result::Result<Option<&LiveIndex>, RpcError> {
        let Some(idx) = self.live_index.as_ref().filter(|i| i.session == session) else {
            return Ok(None);
        };
        Ok((self.live_version(session)?.as_ref() == Some(&idx.version)).then_some(idx))
    }

    // Borrow the compact prefix by ownership so a cold projection can use it
    // even when it will not fit in the cache. Never scan twice for one read.
    pub(super) fn take_live_index(
        &mut self,
        session: Uuid,
    ) -> std::result::Result<Option<LiveIndex>, RpcError> {
        if self.journal_cache_max_bytes == 0 || self.cached_journal_index(session).is_some() {
            return Ok(None);
        }
        let Some(version) = self.live_version(session)? else {
            return Ok(None);
        };
        if self
            .live_index
            .as_ref()
            .is_some_and(|i| i.session == session && i.version == version)
        {
            return Ok(self.live_index.take());
        }
        if version.point.file.bytes() <= self.journal_cache_max_bytes as u64
            && self.oversized_journal.is_none_or(|(id, _)| id != session)
        {
            return Ok(None);
        }
        // Even a projection with no payloads needs one slot per event.
        if self.boundaries[&session].count
            > (self.journal_cache_max_bytes / size_of::<JournalEvent>()) as u64
        {
            return Ok(None);
        }
        self.live_index = None;
        let mut index = LiveIndex {
            session,
            version,
            history: History::default(),
        };
        self.visit_observed_file(session, |offset, _, event| {
            index.history.push(Some(offset), event);
            Ok(())
        })?;
        if self.live_version(session)?.as_ref() != Some(&index.version) {
            return Err(observation_changed());
        }
        Ok(Some(index))
    }

    pub(crate) fn main_request_history(
        &mut self,
        session: Uuid,
        checkpoint_enabled: bool,
    ) -> std::result::Result<(Vec<JournalEvent>, bool), RpcError> {
        if let Some(mut idx) = self.take_live_index(session)? {
            let path = self.journal_path(session);
            let mut file = open_journal_for_read(&path).map_err(storage_error)?;
            let retain = idx.charge() <= self.journal_cache_max_bytes;
            let rows = if retain {
                idx.history.rows.clone()
            } else {
                std::mem::take(&mut idx.history.rows)
            };
            let result = idx.history.project(
                |i, row| idx.history.restore(&mut file, i, row),
                rows,
                checkpoint_enabled,
            )?;
            self.confirm_observation(
                &path,
                session,
                &idx.version.point.file,
                &idx.version.point.head,
            )?;
            if retain {
                self.install_live_index(idx);
            }
            return Ok(result);
        }
        let mut h = History::default();
        if let Some(cached) = self.live_cached_journal(session)? {
            for event in &cached.events {
                h.push(None, event.clone());
            }
            let rows = std::mem::take(&mut h.rows);
            return h.project(
                |i, row| {
                    *row = cached.events[i].clone();
                    Ok(())
                },
                rows,
                checkpoint_enabled,
            );
        }
        let mut file = self.visit_observed_file(session, |offset, _, event| {
            h.push(Some(offset), event);
            Ok(())
        })?;
        let rows = std::mem::take(&mut h.rows);
        h.project(
            |i, row| h.restore(&mut file, i, row),
            rows,
            checkpoint_enabled,
        )
    }
}
