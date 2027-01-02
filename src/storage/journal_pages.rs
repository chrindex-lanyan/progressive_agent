//! Keep only the requested event window while verifying a cold journal. On a
//! stable generation the previous page's byte cursors serve retries and
//! sequential reads without retaining event bodies or indexing every record.
use super::*;

impl TranscriptCursor {
    fn range(self, count: usize, limit: usize) -> std::ops::Range<usize> {
        match self {
            Self::After(after) => {
                let start = after.min(count as u64) as usize;
                start..count.min(start.saturating_add(limit))
            }
            Self::Earlier(before) => {
                let end = before.map_or(count, |n| n.saturating_sub(1).min(count as u64) as usize);
                end.saturating_sub(limit)..end
            }
        }
    }
}

/// The projector needs context outside the requested window, but ordinarily
/// that context is in the same hot suffix. Keep absolute journal coordinates.
pub(crate) struct TranscriptRows<'a> {
    pub(crate) rows: &'a [JournalEvent],
    pub(crate) window: &'a [JournalEvent],
    pub(crate) offset: usize,
    pub(crate) earlier_turns: &'a [(u64, Uuid)],
}

impl<'a> TranscriptRows<'a> {
    fn full(rows: &'a [JournalEvent], cursor: TranscriptCursor, limit: usize) -> Self {
        Self {
            rows,
            window: &rows[cursor.range(rows.len(), limit)],
            offset: 0,
            earlier_turns: &[],
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.offset + self.rows.len()
    }
}

/// Only positions of direct user turns and identifiers that can link a new
/// page to older evidence. Decisions about visibility stay in the projector.
#[derive(Default)]
pub(super) struct TranscriptPrefix {
    turns: Vec<(u64, Uuid)>,
    links: HashSet<Uuid>,
    unscoped_notice: bool,
}

impl TranscriptPrefix {
    pub(super) fn charge(&self) -> usize {
        self.turns.capacity() * size_of::<(u64, Uuid)>() + self.links.capacity() * 32
    }

    pub(super) fn observe(&mut self, index: usize, event: &JournalEvent) {
        let key = match event.kind.as_str() {
            "user.message" if crate::projection::is_direct_turn(event) => {
                self.turns.push((index as u64 + 1, event.event_id));
                return;
            }
            "request.snapshot" => Some(event.event_id),
            "tool.intent" | "tool.started" | "tool.result" => session_artifacts::event_call(event),
            _ if crate::projection::is_gated_periodic_notice(event) => {
                let step = event.payload["step_id"]
                    .as_str()
                    .and_then(|id| Uuid::parse_str(id).ok());
                self.unscoped_notice |=
                    step.is_none() || crate::projection::is_legacy_periodic_notice(event);
                step
            }
            _ => None,
        };
        self.links.extend(key);
    }

    pub(super) fn view<'a>(
        &'a self,
        rows: &'a [JournalEvent],
        offset: usize,
        range: std::ops::Range<usize>,
    ) -> Option<TranscriptRows<'a>> {
        let window = &rows[range];
        let linked = |value: &Value| {
            value
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .is_some_and(|id| self.links.contains(&id))
        };
        // A cold witness must participate in the original ordered checks.
        // Older periodic notices can bind across steps; modern ones cannot.
        if offset != 0
            && window.iter().any(|event| match event.kind.as_str() {
                "tool.result" => linked(&event.payload["call_id"]),
                "model.response" => {
                    linked(&event.payload["snapshot_event_id"])
                        || self.unscoped_notice
                        || linked(&event.payload["step_id"])
                }
                "reminder.injected" | "injection.delivered" => true,
                _ => false,
            })
        {
            return None;
        }
        Some(TranscriptRows {
            rows,
            window,
            offset,
            earlier_turns: &self.turns,
        })
    }
}

pub(in crate::storage) struct CheckedTranscriptPage {
    session: Uuid,
    cursor: TranscriptCursor,
    limit: usize,
    operator: bool,
    version: RecoveryVersion,
    bytes: Box<[u8]>,
    assets: Vec<AssetRef>,
}

#[derive(Clone, Copy, Default)]
struct Position {
    after: u64,
    offset: u64,
}

pub(in crate::storage) struct CheckedEventWindow {
    session: Uuid,
    version: JournalPointVersion,
    title: String,
    start: Position,
    next: Position,
    tail_limit: Option<usize>,
}

struct Window {
    after: Option<u64>,
    limit: usize,
    capped: bool,
    rows: VecDeque<(Position, usize, JournalEvent)>,
    bytes: usize,
    next: Position,
    full: bool,
}

impl Window {
    fn new(after: Option<u64>, limit: usize, capped: bool) -> Self {
        Self {
            after,
            limit,
            capped,
            rows: VecDeque::new(),
            bytes: 0,
            next: Position::default(),
            full: false,
        }
    }

    fn finish(self, count: u64) -> (Vec<JournalEvent>, String, bool) {
        let cursor = self.after.map_or(count, |a| a + self.rows.len() as u64);
        let rows = self.rows.into_iter().map(|(_, _, event)| event).collect();
        (
            rows,
            cursor.to_string(),
            self.after.is_some() && cursor < count,
        )
    }

    fn include(&mut self, start: Position, end: Position, event: JournalEvent) -> Result<()> {
        let bytes = if self.capped {
            serde_json::to_vec(&event)?.len()
        } else {
            0
        };
        if self.after.is_some() && !self.rows.is_empty() && self.bytes + bytes > OBSERVATION_BYTES {
            self.full = true;
            return Ok(());
        }
        // A tail keeps the newest contiguous rows. A single oversize record
        // may stand alone for either cursor, as in the public paging contract.
        while !self.rows.is_empty() && self.bytes + bytes > OBSERVATION_BYTES {
            if let Some((_, removed, _)) = self.rows.pop_front() {
                self.bytes -= removed;
            }
        }
        self.rows.push_back((start, bytes, event));
        self.bytes += bytes;
        self.next = end;
        self.full = self.after.is_some() && self.rows.len() == self.limit;
        Ok(())
    }

    fn read_from(
        &mut self,
        mut file: File,
        proof: &CheckedEventWindow,
        wanted: u64,
        count: u64,
    ) -> Result<()> {
        // On a repeat tail request, older rows that did not fit last time
        // cannot fit a smaller tail either.
        let mut pos = if self.after.is_none() && proof.tail_limit.is_some_and(|n| self.limit <= n) {
            proof.start
        } else {
            [proof.next, proof.start]
                .into_iter()
                .filter(|pos| pos.after <= wanted)
                .max_by_key(|pos| pos.after)
                .unwrap_or_default()
        };
        file.seek(SeekFrom::Start(pos.offset))?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        while pos.after < count && !self.full {
            line.clear();
            let bytes = reader
                .by_ref()
                .take((MAX_LINE_BYTES + 1) as u64)
                .read_until(b'\n', &mut line)?;
            ensure!(
                bytes <= MAX_LINE_BYTES && line.last() == Some(&b'\n'),
                "invalid journal page framing"
            );
            let next = Position {
                after: pos.after + 1,
                offset: pos.offset + bytes as u64,
            };
            if pos.after >= wanted {
                self.include(pos, next, serde_json::from_slice(&line)?)?;
            }
            pos = next;
        }
        Ok(())
    }
}

impl Storage {
    /// Large journals do not fit the decoded journal cache. Keep the two most
    /// recent rendered pages, verifying their external assets again on every hit.
    pub(crate) fn with_transcript_page(
        &mut self,
        session: Uuid,
        cursor: TranscriptCursor,
        limit: usize,
        operator: bool,
        project: impl FnOnce(
            TranscriptRows<'_>,
            &dyn Fn(&AssetRef) -> std::result::Result<Vec<u8>, RpcError>,
        ) -> std::result::Result<Value, RpcError>,
    ) -> std::result::Result<Value, RpcError> {
        let index = self.take_live_index(session, None)?;
        let version = match &index {
            Some(idx) => (idx.partial() || idx.charge() > self.journal_cache_max_bytes)
                .then(|| idx.version.clone()),
            None if self.journal_cache_max_bytes > 0
                && self.cached_journal_index(session).is_none() =>
            {
                self.live_version(session)?.filter(|v| {
                    v.point.file.reusable()
                        || self
                            .live_index
                            .as_ref()
                            .is_some_and(|i| i.session == session && i.version == *v)
                })
            }
            None => None,
        };
        if let Some(version) = &version
            && let Some(page) = self.transcript_pages.iter().find(|page| {
                page.session == session
                    && page.cursor == cursor
                    && page.limit == limit
                    && page.operator == operator
                    && &page.version == version
            })
        {
            let reader = self.workspace_assets();
            for reference in &page.assets {
                reader.verify(reference)?;
            }
            if self.live_version(session)?.as_ref() != Some(version) {
                return Err(observation_changed());
            }
            let result = serde_json::from_slice(&page.bytes).map_err(storage_error);
            if let Some(idx) = index {
                self.install_live_index(idx);
            }
            return result;
        }

        let assets = std::cell::RefCell::new(Vec::new());
        let render = |store: &Storage, journal: TranscriptRows<'_>| {
            project(journal, &|reference| {
                let bytes = store.read_asset(reference)?;
                if version.is_some() {
                    assets.borrow_mut().push(reference.clone());
                }
                Ok(bytes)
            })
        };
        let page = if let Some(mut index) = index {
            let page = if let Some(rows) = index.transcript_rows(cursor.range(index.len(), limit)) {
                render(self, rows)?
            } else {
                let mut file =
                    open_journal_for_read(&self.journal_path(session)).map_err(storage_error)?;
                let rows = index
                    .hydrated_rows(&mut file, self.journal_cache_max_bytes)
                    .map_err(storage_error)?;
                render(self, TranscriptRows::full(&rows, cursor, limit))?
            };
            self.confirm_observation(
                &self.journal_path(session),
                session,
                &index.version.point.file,
                &index.version.point.head,
            )?;
            self.install_live_index(index);
            page
        } else {
            self.with_live_observation(session, |store, rows| {
                render(store, TranscriptRows::full(rows, cursor, limit))
            })?
        };
        if let Some(version) = version
            && self.cached_journal_index(session).is_none()
            && self.live_version(session)?.as_ref() == Some(&version)
        {
            let bytes = serde_json::to_vec(&page).map_err(storage_error)?;
            if bytes.len() <= OBSERVATION_BYTES.min(self.journal_cache_max_bytes / 2) {
                if self.transcript_pages.len() == 2 {
                    self.transcript_pages.pop_front();
                }
                self.transcript_pages.push_back(CheckedTranscriptPage {
                    session,
                    cursor,
                    limit,
                    operator,
                    version,
                    bytes: bytes.into_boxed_slice(),
                    assets: assets.into_inner(),
                });
            }
        }
        Ok(page)
    }

    /// Only the verified boundary can suggest an empty suffix. Confirm it
    /// against the live journal, preserving the full-cache path for small sessions.
    pub(crate) fn verified_transcript_end(
        &mut self,
        session: Uuid,
        after: u64,
    ) -> std::result::Result<bool, RpcError> {
        if self
            .boundaries
            .get(&session)
            .is_none_or(|boundary| after < boundary.count)
        {
            return Ok(false);
        }
        if let Some(index) = self.verified_offsets(session)? {
            return Ok(after >= index.len() as u64);
        }
        if self.cached_journal_index(session).is_some() {
            return self
                .with_live_observation(session, |_, journal| Ok(after >= journal.len() as u64));
        }
        let (rows, _, _) = self.read_event_window(session, Some(after), 1, true)?;
        Ok(rows.is_empty())
    }

    pub(super) fn read_event_window(
        &mut self,
        session_id: Uuid,
        after: Option<u64>,
        limit: usize,
        capped: bool,
    ) -> std::result::Result<(Vec<JournalEvent>, String, bool), RpcError> {
        if !(1..=MAX_EVENTS).contains(&limit) {
            return Err(RpcError::invalid_params(
                "events observation limit must be 1..1000",
            ));
        }
        if let Some(cached) = self.live_cached_journal(session_id)? {
            // A complete, verified journal already has the original (untrimmed)
            // records. Use the same byte cap and contiguous tail as the reader.
            let count = cached.events.len() as u64;
            let wanted = after
                .unwrap_or_else(|| count.saturating_sub(limit as u64))
                .min(count);
            let mut window = Window::new(after, limit, capped);
            for event in &cached.events[wanted as usize..] {
                window
                    .include(Position::default(), Position::default(), event.clone())
                    .map_err(storage_error)?;
                if window.full {
                    break;
                }
            }
            return Ok(window.finish(count));
        }
        let session = self.get_session(session_id)?;
        let path = self.journal_path(session_id);
        let operation = self.observed_creation(&session).map_err(storage_error)?;
        let head = self.journal_head(session_id).map_err(storage_error)?;
        let version = match transcript_file_version(&path).map_err(storage_error)? {
            Some(file)
                if self.journal_cache_max_bytes > 0
                    && (file.reusable()
                        || self.live_index.as_ref().is_some_and(|i| {
                            i.session == session_id && i.version.point.file == file
                        })) =>
            {
                Some(JournalPointVersion {
                    file,
                    head: head.clone(),
                    creation_digest: committed_digest(&operation.event).map_err(storage_error)?,
                })
            }
            _ => None,
        };
        let committed = self
            .boundaries
            .get(&session_id)
            .context("session has no verified durable boundary")
            .map_err(storage_error)?;
        let count = committed.count;
        let wanted = after
            .unwrap_or_else(|| count.saturating_sub(limit as u64))
            .min(count);
        let mut window = Window::new(after, limit, capped);
        // Raw event pages return original records, including any ID lists
        // omitted from the live projection. Seek directly to the first row.
        let indexed = self
            .live_index
            .as_ref()
            .filter(|i| {
                i.session == session_id
                    && i.len() as u64 == count
                    && i.version.chain == committed.chain
            })
            .map(|index| CheckedEventWindow {
                session: session_id,
                version: index.version.point.clone(),
                title: index.version.title.clone(),
                start: Position {
                    after: wanted,
                    offset: if wanted == count {
                        index.version.point.file.bytes()
                    } else {
                        index.offset(wanted as usize)
                    },
                },
                next: Position::default(),
                tail_limit: None,
            });
        let available = indexed.or_else(|| self.event_window.take());
        let hit = available.as_ref().filter(|proof| {
            proof.session == session_id
                && proof.title == session.title
                && Some(&proof.version) == version.as_ref()
                && head.is_some()
                && head == committed.head
        });
        let read = if let Some(proof) = hit {
            if wanted < count {
                let file = open_journal_for_read(&path).map_err(storage_error)?;
                let meta = file.metadata().map_err(storage_error)?;
                if transcript_metadata_version(&path, &meta)
                    .map_err(storage_error)?
                    .as_ref()
                    != Some(&proof.version.file)
                {
                    return Err(observation_changed());
                }
                window.read_from(file, proof, wanted, count)
            } else {
                Ok(())
            }
        } else {
            self.visit_committed_records(
                &session,
                &operation,
                &head,
                committed,
                |before, offset, end, event| {
                    if before >= wanted && !window.full {
                        window.include(
                            Position {
                                after: before,
                                offset,
                            },
                            Position {
                                after: before + 1,
                                offset: end,
                            },
                            event,
                        )?;
                    }
                    Ok(())
                },
            )
            .map(drop)
        };
        if let Some(proof) = &version {
            self.confirm_observation(&path, session_id, &proof.file, &head)?;
        }
        read.map_err(storage_error)?;
        self.event_window = if hit.is_some() && window.rows.is_empty() {
            // An idle poll beyond the head supplies no new seek positions.
            available
        } else {
            version.map(|version| CheckedEventWindow {
                session: session_id,
                version,
                title: session.title,
                start: window.rows.front().map(|row| row.0).unwrap_or_default(),
                next: window.next,
                tail_limit: after.is_none().then_some(limit),
            })
        };
        Ok(window.finish(count))
    }

    /// Visits verified records in order. Callers build a local projection and
    /// publish it only after the entire journal and committed boundary agree.
    pub(crate) fn visit_observed_journal(
        &self,
        session_id: Uuid,
        mut visitor: impl FnMut(&JournalEvent) -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<(), RpcError> {
        self.visit_observed_file(session_id, |_, _, event| visitor(&event))
            .map(drop)
    }

    pub(super) fn visit_observed_file(
        &self,
        session_id: Uuid,
        mut visitor: impl FnMut(u64, u64, JournalEvent) -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<File, RpcError> {
        let session = self.get_session(session_id)?;
        let operation = self.observed_creation(&session).map_err(storage_error)?;
        let head = self.journal_head(session_id).map_err(storage_error)?;
        let committed = self
            .boundaries
            .get(&session_id)
            .context("session has no verified durable boundary")
            .map_err(storage_error)?;
        let mut projection = Ok(());
        let file = self
            .visit_committed_records(
                &session,
                &operation,
                &head,
                committed,
                |_, offset, end, event| {
                    if projection.is_ok() {
                        projection = visitor(offset, end, event);
                    }
                    Ok(())
                },
            )
            .map_err(storage_error)?;
        projection?;
        Ok(file)
    }

    fn visit_committed_records(
        &self,
        session: &SessionInfo,
        operation: &Operation,
        head: &Option<(u64, String, String)>,
        committed: &CommittedBoundary,
        mut visit: impl FnMut(u64, u64, u64, JournalEvent) -> Result<()>,
    ) -> Result<File> {
        let session_id = session.id;
        let count = committed.count;
        let mut chain = CHAIN_SEED.to_owned();
        let mut title = operation.event.payload["session"]["title"]
            .as_str()
            .context("missing session title")?
            .to_owned();
        let mut automatic = automatic_title_enabled(&operation.event);
        let title_through = head.as_ref().map_or(0, |h| h.0);
        let mut seen = 0;
        let (scanned, file) = visit_journal(
            &self.journal_path(session_id),
            session_id,
            false,
            JournalBoundary {
                checked_frames: Some((&self.checked_frames, self.journal_cache_max_bytes)),
                expected: &operation.event,
                protected_seq: self.protected_seq(session_id, operation)?,
                protected_head: head.clone(),
            },
            &|| Ok(()),
            |offset, end, event| {
                seen += 1;
                chain = chain_step(&chain, &event)?;
                if seen <= title_through && event.kind == TITLE_EVENT {
                    title = historical_title_update(&event.payload, &title, automatic)
                        .map_err(|e| {
                            anyhow::anyhow!("invalid session title history: {}", e.message)
                        })?
                        .to_owned();
                    automatic = false;
                }
                if seen == count {
                    ensure!(
                        committed.head
                            == Some((seen, event.event_id.to_string(), committed_digest(&event)?)),
                        "journal differs from verified durable head"
                    );
                }
                visit(seen - 1, offset, end, event)
            },
        )?;
        // The committed chain covers every sequence and ID from the
        // uniqueness-checked recovery/append path, including rows
        // outside the requested window. No per-read ID set is needed.
        ensure!(
            scanned == count && chain == committed.chain,
            "journal differs from verified durable boundary; restart required"
        );
        ensure!(
            head.is_none()
                || (title == session.title
                    && self
                        .find_session(session_id)?
                        .is_some_and(|s| s.title == title)),
            "session title projection differs from journal receipt"
        );
        file.context("missing committed session journal")
    }
}
