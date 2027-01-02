//! Storage journal responsibilities.
use super::*;
use std::collections::VecDeque;

#[path = "main_request_history.rs"]
mod main_request_history;
pub(super) use main_request_history::LiveIndex;
#[path = "journal_pages.rs"]
mod pages;
#[path = "journal_recovery.rs"]
mod recovery;
#[path = "journal_usage.rs"]
mod usage;
pub(super) use pages::{CheckedEventWindow, CheckedTranscriptPage};

const INDEXED_EVENT: &str =
    "SELECT EXISTS(SELECT 1 FROM event_index WHERE session_id=?1 AND seq=?2 AND event_id=?3)";

const OBSERVATION_BYTES: usize = 512 * 1024;
// Bind an append proof to the file identity, length and change timestamp.
// Observation caches have a separate, stricter stability requirement.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct TranscriptFileVersion {
    #[cfg(target_os = "linux")]
    identity: (u64, u64, u64, i64, i64, i64, i64, u32, u32, u32, u64),
    #[cfg(windows)]
    identity: (u32, u64, u64, i64, i64),
}

impl TranscriptFileVersion {
    fn bytes(&self) -> u64 {
        #[cfg(any(target_os = "linux", windows))]
        return self.identity.2;
        #[cfg(not(any(target_os = "linux", windows)))]
        0
    }
    #[cfg(target_os = "linux")]
    pub(super) fn reusable(&self) -> bool {
        use std::time::{Duration, SystemTime, UNIX_EPOCH};
        let (_, _, _, seconds, nanos, ..) = self.identity;
        let Some(changed_at) = u64::try_from(seconds)
            .ok()
            .zip(u32::try_from(nanos).ok())
            .and_then(|(s, n)| UNIX_EPOCH.checked_add(Duration::new(s, n)))
        else {
            return false;
        };
        // Update times can be quantized by Linux filesystems. Don't reuse a
        // just-written receipt while another write could share its change time.
        SystemTime::now()
            .duration_since(changed_at)
            .is_ok_and(|age| age >= Duration::from_secs(1))
    }

    #[cfg(windows)]
    pub(super) fn reusable(&self) -> bool {
        // windows_version requires both a stable file ID and ChangeTime.
        true
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    pub(super) fn reusable(&self) -> bool {
        false
    }
}

// Bounded per-session cache of journals that passed a full physical
// verification. An entry is reused only while the file generation, the durable
// journal receipt, the persisted creation event and the committed tail are all
// unchanged, so external writes, truncation, replacement or a receipt change
// force the full verification path again. Without a file generation
// the cache is never populated or consulted.
const MAX_CACHED_JOURNALS: usize = 4;

// Last large prefix this connection physically verified and extended. It holds
// neither event bodies nor an event-id list.
pub(super) struct VerifiedLargeAppend {
    session: Uuid,
    file: TranscriptFileVersion,
    data_version: i64,
    changes: u64,
    // The only guarded append in the main loop checks the current skill selection.
    latest_skill: Option<Uuid>,
}

pub(super) struct CachedJournal {
    session: Uuid,
    version: TranscriptFileVersion,
    head: Option<(u64, String, String)>,
    events: Vec<JournalEvent>,
    // A read may validate the journal without verifying the SQLite event index.
    append_verified: bool,
    // Reserved even while synchronous append owns the event Vec. This avoids
    // undercounting an in-flight prefix and makes idempotent refill exact.
    event_heap_bytes: usize,
    accounted_bytes: usize,
}

/// Stable accounting, not allocator/RSS introspection. Event/array Vec slots
/// and String capacities are charged; object keys and key/value slots are
/// charged, but private map-node/allocator overhead is intentionally excluded.
fn value_heap_bytes(value: &Value) -> Option<usize> {
    match value {
        Value::String(text) => Some(text.capacity()),
        Value::Array(values) => values.iter().try_fold(
            values
                .capacity()
                .checked_mul(std::mem::size_of::<Value>())?,
            |bytes, value| bytes.checked_add(value_heap_bytes(value)?),
        ),
        Value::Object(values) => values.iter().try_fold(
            values
                .len()
                .checked_mul(std::mem::size_of::<(String, Value)>())?,
            |bytes, (key, value)| {
                bytes
                    .checked_add(key.capacity())?
                    .checked_add(value_heap_bytes(value)?)
            },
        ),
        Value::Null | Value::Bool(_) | Value::Number(_) => Some(0),
    }
}

fn event_heap_bytes(event: &JournalEvent) -> Option<usize> {
    event
        .seq
        .capacity()
        .checked_add(event.kind.capacity())?
        .checked_add(event.created_at.capacity())?
        .checked_add(event.checksum.as_ref().map_or(0, String::capacity))?
        .checked_add(value_heap_bytes(&event.payload)?)
}

fn journal_cache_charge(
    event_capacity: usize,
    event_heap_bytes: usize,
    head: &Option<(u64, String, String)>,
) -> Option<usize> {
    let bytes = std::mem::size_of::<CachedJournal>()
        .checked_add(event_capacity.checked_mul(std::mem::size_of::<JournalEvent>())?)?
        .checked_add(event_heap_bytes)?;
    match head {
        Some((_, id, digest)) => bytes
            .checked_add(id.capacity())?
            .checked_add(digest.capacity()),
        None => Some(bytes),
    }
}

fn transcript_file_version(path: &Path) -> Result<Option<TranscriptFileVersion>> {
    #[cfg(any(target_os = "linux", windows))]
    return transcript_metadata_version(path, &fs::symlink_metadata(path)?);
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = path;
        Ok(None)
    }
}

pub(super) fn transcript_metadata_version(
    path: &Path,
    m: &fs::Metadata,
) -> Result<Option<TranscriptFileVersion>> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            m.is_file() && m.nlink() == 1,
            "invalid transcript journal file"
        );
        check_mode(m, path, 0o600)?;
        Ok(Some(TranscriptFileVersion {
            identity: (
                m.dev(),
                m.ino(),
                m.len(),
                m.ctime(),
                m.ctime_nsec(),
                m.mtime(),
                m.mtime_nsec(),
                m.mode(),
                m.uid(),
                m.gid(),
                m.nlink(),
            ),
        }))
    }
    #[cfg(windows)]
    {
        ensure!(
            m.is_file() && !crate::platform::is_reparse_point(m),
            "invalid transcript journal file"
        );
        windows_version(&File::open(path)?)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (path, m);
        Ok(None)
    }
}

// LastWriteTime alone can be restored. ChangeTime also changes on metadata
// updates. Fall back to physical verification when the volume lacks either
// a stable file identifier or a change timestamp.
#[cfg(windows)]
fn windows_version(file: &File) -> Result<Option<TranscriptFileVersion>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: file owns the handle and both output buffers have the exact
    // size and type required by their respective Win32 calls.
    let ok = unsafe {
        GetFileInformationByHandle(file.as_raw_handle(), &mut info) != 0
            && GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                std::ptr::from_mut(&mut basic).cast(),
                std::mem::size_of_val(&basic) as u32,
            ) != 0
    };
    let id = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if !ok || id == 0 || basic.ChangeTime <= 0 {
        return Ok(None);
    }
    ensure!(info.nNumberOfLinks == 1, "invalid transcript link count");
    let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    Ok(Some(TranscriptFileVersion {
        identity: (
            info.dwVolumeSerialNumber,
            id,
            size,
            basic.ChangeTime,
            basic.LastWriteTime,
        ),
    }))
}

#[derive(Clone, PartialEq, Eq)]
struct JournalPointVersion {
    file: TranscriptFileVersion,
    head: Option<(u64, String, String)>,
    creation_digest: String,
}

/// Identity of an already verified recovery projection in this process.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RecoveryVersion {
    point: JournalPointVersion,
    title: String,
    chain: String,
}

pub(super) struct CheckedTranscriptBoundary {
    session: Uuid,
    version: JournalPointVersion,
    event_id: Uuid,
    offset: u64,
    bytes: u64,
    selected: Option<Arc<JournalEvent>>,
}

// The durable boundary is the process-local proof that a journal prefix is
// exactly what this Store committed. It is deliberately never persisted: an
// out-of-band writer who rewrites the journal *and* recomputes every record
// checksum must still disagree with memory, so storing the digest in SQLite
// would only move the trust anchor into the same blast radius as the journal.
const CHAIN_SEED: &str = "progressive_agent.committed.v1";

#[cfg(test)]
pub(super) type BoundarySnapshot = (u64, Option<(u64, String, String)>, String);

// Cold identity lookups (grant receipts, input documents, progress checks) can
// be answered from a tiny recent-events window instead of re-reading a whole
// journal. Both bounds are enforced; a miss falls back to the journal, so this
// cache can never be an authority.
const MAX_RECENT_EVENTS: usize = 64;
const MAX_RECENT_BYTES: usize = 4 * 1024 * 1024;
const MAX_RECENT_EVENT_BYTES: usize = 256 * 1024;

#[derive(Default)]
pub(super) struct RecentEvents {
    entries: VecDeque<RecentEvent>,
    bytes: usize,
}

struct RecentEvent {
    event: JournalEvent,
    bytes: usize,
    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    checked: Option<Box<(JournalPointVersion, u64)>>,
}

impl RecentEvents {
    fn entry(&self, event_id: Uuid) -> Option<&RecentEvent> {
        self.entries
            .iter()
            .rev()
            .find(|entry| entry.event.event_id == event_id)
    }

    pub(super) fn get(&self, event_id: Uuid) -> Option<&JournalEvent> {
        self.entry(event_id).map(|entry| &entry.event)
    }

    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn checked(
        &self,
        event_id: Uuid,
        version: &JournalPointVersion,
    ) -> Option<(&JournalEvent, u64)> {
        let entry = self.entry(event_id)?;
        let (verified, offset) = entry.checked.as_deref()?;
        (verified == version).then_some((&entry.event, *offset))
    }

    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn mark_checked(&mut self, event_id: Uuid, version: JournalPointVersion, offset: u64) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.event.event_id == event_id)
        {
            entry.checked = Some(Box::new((version, offset)));
        }
    }

    fn remember(&mut self, event: &JournalEvent, bytes: usize) {
        if bytes > MAX_RECENT_EVENT_BYTES {
            return;
        }
        self.entries.retain(|entry| {
            if entry.event.event_id != event.event_id {
                return true;
            }
            self.bytes -= entry.bytes;
            false
        });
        self.entries.push_back(RecentEvent {
            event: event.clone(),
            bytes,
            #[cfg(test)]
            checked: None,
        });
        self.bytes += bytes;
        while self.entries.len() > MAX_RECENT_EVENTS || self.bytes > MAX_RECENT_BYTES {
            let Some(dropped) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= dropped.bytes;
        }
    }
}

/// Constant-size durable boundary for one session.
#[derive(Clone, Debug)]
pub(super) struct CommittedBoundary {
    count: u64,
    // Same shape as the durable receipt so both can be compared directly.
    head: Option<(u64, String, String)>,
    chain: String,
    // Position of the latest verified title, or the creation event at zero.
    title_offset: u64,
}

/// The digest `validate_event` already proved for this record. Schema-2 events
/// carry it as their checksum; only a v1 creation event has none.
pub(super) fn committed_digest(event: &JournalEvent) -> Result<String> {
    match event.checksum.as_deref() {
        Some(checksum) => Ok(checksum.to_string()),
        None => event_digest(event),
    }
}

fn chain_step(previous: &str, event: &JournalEvent) -> Result<String> {
    let digest = committed_digest(event)?;
    let mut hasher = Sha256::new();
    hasher.update(previous.as_bytes());
    hasher.update(event.seq.as_bytes());
    hasher.update(event.event_id.as_bytes());
    hasher.update(digest.as_bytes());
    Ok(format!("{:x}", hasher.finalize()))
}

/// Fold a verified journal into its durable boundary.
pub(super) fn boundary_for(events: &[JournalEvent]) -> Result<CommittedBoundary> {
    let mut chain = CHAIN_SEED.to_string();
    let mut title_offset = 0;
    for (offset, event) in events.iter().enumerate() {
        chain = chain_step(&chain, event)?;
        if event.kind == TITLE_EVENT {
            title_offset = offset as u64;
        }
    }
    let head = events
        .last()
        .map(|last| {
            Ok::<_, anyhow::Error>((
                last.seq.parse::<u64>()?,
                last.event_id.to_string(),
                committed_digest(last)?,
            ))
        })
        .transpose()?;
    Ok(CommittedBoundary {
        count: events.len() as u64,
        head,
        chain,
        title_offset,
    })
}

impl CommittedBoundary {
    fn push(&mut self, event: &JournalEvent) -> Result<()> {
        self.chain = chain_step(&self.chain, event)?;
        self.count = self
            .count
            .checked_add(1)
            .context("committed boundary overflow")?;
        self.head = Some((
            event.seq.parse::<u64>()?,
            event.event_id.to_string(),
            committed_digest(event)?,
        ));
        if event.kind == TITLE_EVENT {
            self.title_offset = self.count - 1;
        }
        Ok(())
    }

    fn title<'a>(&self, events: &'a [JournalEvent]) -> Option<&'a str> {
        let event = events.get(usize::try_from(self.title_offset).ok()?)?;
        if self.title_offset == 0 {
            event.payload["session"]["title"].as_str()
        } else {
            event.payload["title"].as_str()
        }
    }
}

fn observation_changed() -> RpcError {
    RpcError::new(CONFLICT, "observation journal changed; retry read")
}

fn open_journal_for_read(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    Ok(options.open(path)?)
}

#[cfg(test)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn verify_receipt_at(path: &Path, offset: u64, expected: &JournalEvent) -> Result<()> {
    let mut file = open_journal_for_read(path)?;
    check_private_file_metadata(path, &file.metadata()?)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut line = Vec::new();
    BufReader::new(file)
        .take((MAX_LINE_BYTES + 1) as u64)
        .read_until(b'\n', &mut line)?;
    ensure!(
        line.len() <= MAX_LINE_BYTES && line.last() == Some(&b'\n'),
        "download receipt framing changed"
    );
    let actual: JournalEvent = serde_json::from_slice(&line)?;
    ensure!(
        serde_json::to_value(actual)? == serde_json::to_value(expected)?,
        "download receipt content changed"
    );
    Ok(())
}

pub(crate) struct TranscriptJournalVersion(PathBuf, Option<TranscriptFileVersion>);

/// Capture the open descriptor and committed prefix under the store lock.
/// Concurrent appends can then proceed without entering this export.
pub(crate) struct ExportJournal {
    file: std::io::Take<File>,
    path: PathBuf,
    creation: JournalEvent,
    committed: CommittedBoundary,
}

impl Storage {
    pub(crate) fn export_journal(&self, session: &SessionInfo) -> Result<ExportJournal> {
        let creation = self.observed_creation(session)?.event;
        let committed = self
            .boundaries
            .get(&session.id)
            .context("unverified journal")?
            .clone();
        let head = self.journal_head(session.id)?;
        ensure!(
            head.is_none() || head == committed.head,
            "journal receipt mismatch"
        );
        let path = self.journal_path(session.id);
        let file = open_journal_for_read(&path)?;
        let metadata = file.metadata()?;
        check_private_file_metadata(&path, &metadata)?;
        Ok(ExportJournal {
            file: file.take(metadata.len()),
            path,
            creation,
            committed,
        })
    }
}

impl ExportJournal {
    pub(crate) fn visit(
        self,
        mut emit: impl FnMut(JournalEvent) -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<(), RpcError> {
        let mut chain = CHAIN_SEED.to_owned();
        let mut result = Ok(());
        let scan = scan_journal_file(
            self.file,
            &self.path,
            self.creation.session_id,
            false,
            JournalBoundary {
                checked_frames: None,
                expected: &self.creation,
                protected_seq: self.committed.count,
                protected_head: self.committed.head,
            },
            &|| Ok(()),
            |_, _, event| {
                chain = chain_step(&chain, &event)?;
                result = emit(event);
                ensure!(result.is_ok(), "export cancelled");
                Ok(())
            },
        );
        result?;
        let (count, _) = scan.map_err(storage_error)?;
        if count != self.committed.count || chain != self.committed.chain {
            return Err(observation_changed());
        }
        Ok(())
    }
}

impl TranscriptJournalVersion {
    pub(crate) fn verify(&self) -> std::result::Result<(), RpcError> {
        if self.1.is_some() && transcript_file_version(&self.0).map_err(storage_error)? != self.1 {
            return Err(RpcError::new(
                CONFLICT,
                "transcript journal changed; retry preview",
            ));
        }
        Ok(())
    }
}

impl Storage {
    pub fn events(
        &self,
        session_id: Uuid,
        after: u64,
        limit: usize,
    ) -> std::result::Result<Vec<JournalEvent>, RpcError> {
        self.check_healthy()?;
        if limit > MAX_EVENTS {
            return Err(RpcError::invalid_params("events limit must be <= 1000"));
        }
        self.get_session(session_id)?;
        let result = (|| -> Result<Vec<JournalEvent>> {
            let operation = self
                .operation_for_session(session_id)?
                .context("session has no creation operation")?;
            let session = self
                .find_session(session_id)?
                .context("session disappeared")?;
            validate_operation(&operation, &session)?;
            let journal = scan_journal(
                &self.journal_path(session_id),
                session_id,
                false,
                &operation.event,
                self.protected_seq(session_id, &operation)?,
                self.journal_head(session_id)?,
            )?;
            verify_events(&journal, &operation)?;
            self.verify_head(session_id, &journal)?;
            self.verify_boundary(session_id, &journal)?;
            ensure!(
                !journal.is_empty() && operation.state == "completed",
                "session journal has not completed recovery"
            );
            Ok(journal
                .into_iter()
                .filter(|event| event.seq.parse::<u64>().is_ok_and(|seq| seq > after))
                .take(limit)
                .collect())
        })();
        result.map_err(storage_error)
    }

    /// Complete verified journal of one session, owned so a caller can borrow
    /// it while projecting. This is the replacement for retaining every body in
    /// memory: the durable boundary proves the prefix, the journal supplies it.
    pub(crate) fn observed_journal(
        &self,
        session_id: Uuid,
    ) -> std::result::Result<Vec<JournalEvent>, RpcError> {
        self.check_healthy()?;
        self.get_session(session_id)?;
        self.verified_journal(session_id).map_err(storage_error)
    }

    /// Join durable manifest identities to results in one verified snapshot. The
    /// legacy event index stores ownership, not result status or manifest links.
    /// Never limit this snapshot to a recent suffix: older unknowns still gate resume.
    pub(crate) fn review_candidates(
        &self,
        session: Uuid,
        validate_settled_inline: impl Fn(&JournalEvent) -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Vec<(JournalEvent, Vec<JournalEvent>)>, RpcError> {
        let journal = self.observed_journal(session)?;
        let by_id: HashMap<_, _> = journal.iter().map(|e| (e.event_id, e)).collect();
        // Count from primary facts, not from manifest membership: a damaged
        // manifest must not turn an unknown effect into an empty review list.
        let mut unknown_by_call = HashMap::new();
        for primary in journal.iter().filter(|event| {
            event.kind == "tool.result"
                && (event.payload["effect"] == "unknown"
                    || matches!(
                        event.payload["status"].as_str(),
                        Some("unknown" | "outcome_unknown")
                    ))
        }) {
            let call: Uuid = serde_json::from_value(primary.payload["call_id"].clone())
                .map_err(storage_error)?;
            if primary
                .payload
                .get("primary_result_event_id")
                .is_some_and(|id| id != &json!(primary.event_id))
                || unknown_by_call.insert(call, primary.event_id).is_some()
            {
                return Err(RpcError::new(
                    CONFLICT,
                    "conflicting unknown primary identity",
                ));
            }
        }
        let mut matched = HashSet::new();
        let mut candidates = Vec::new();
        for response in journal
            .iter()
            .filter(|e| e.kind == "model.response" && e.payload["purpose"] != "auto_approval")
        {
            // Only an external *manifest* needs decoding to locate its slots;
            // the potentially much larger message asset is irrelevant here.
            let external: Value;
            let manifest = if let Some(reference) = response.payload.get("call_slots_asset") {
                let reference = serde_json::from_value(reference.clone()).map_err(storage_error)?;
                external =
                    serde_json::from_slice(&self.read_asset(&reference)?).map_err(storage_error)?;
                &external
            } else if let Some(inline) = response.payload.get("call_slots") {
                inline
            } else {
                &Value::Array(Vec::new())
            };
            let mut unknown = Vec::new();
            for slot in manifest
                .as_array()
                .ok_or_else(|| RpcError::new(CONFLICT, "invalid call manifest"))?
            {
                let id = serde_json::from_value::<Uuid>(slot["primary_result_event_id"].clone())
                    .map_err(storage_error)?;
                let call: Uuid =
                    serde_json::from_value(slot["call_id"].clone()).map_err(storage_error)?;
                let unknown_id = unknown_by_call.get(&call);
                if unknown_id.is_some_and(|expected| *expected != id) {
                    return Err(RpcError::new(
                        CONFLICT,
                        "tool primary result identity mismatch",
                    ));
                }
                let Some(&primary) = by_id.get(&id) else {
                    if self
                        .indexed_event_owner(id)
                        .map_err(storage_error)?
                        .is_some_and(|owner| owner != session)
                    {
                        return Err(RpcError::new(
                            CONFLICT,
                            "event_id belongs to another session",
                        ));
                    }
                    continue;
                };
                if primary.kind != "tool.result" || primary.payload["call_id"] != slot["call_id"] {
                    return Err(RpcError::new(
                        CONFLICT,
                        "tool primary result identity mismatch",
                    ));
                }
                if unknown_id.is_some() {
                    if !matched.insert(id) {
                        return Err(RpcError::new(
                            CONFLICT,
                            "ambiguous unknown primary manifest",
                        ));
                    }
                    // Keep validating identity even for a command returned to the model.
                    if crate::journal::tool_result_requires_review(&primary.payload) {
                        unknown.push(primary.clone());
                    }
                }
            }
            if !unknown.is_empty() {
                candidates.push((response.clone(), unknown));
            } else if response.payload.get("message").is_some() {
                // Reuse the runtime replay check for an already visible message
                // without loading unrelated external message assets.
                validate_settled_inline(response)?;
            }
        }
        if matched.len() != unknown_by_call.len() {
            return Err(RpcError::new(
                CONFLICT,
                "unknown primary result lacks a matching manifest slot",
            ));
        }
        Ok(candidates)
    }

    /// Borrow a verified prefix only for the live UI projections. A warm read
    /// still proves the file generation, creation, durable receipt and committed
    /// boundary. Explicit audit and replay keep physical reads.
    pub(crate) fn with_live_observation<T>(
        &mut self,
        session_id: Uuid,
        project: impl FnOnce(&Self, &[JournalEvent]) -> std::result::Result<T, RpcError>,
    ) -> std::result::Result<T, RpcError> {
        self.check_healthy()?;
        let path = self.journal_path(session_id);
        if let Some(cached) = self.live_cached_journal(session_id)? {
            let result = project(self, &cached.events);
            self.confirm_observation(&path, session_id, &cached.version, &cached.head)?;
            return result;
        }
        let version = if self.journal_cache_max_bytes == 0 {
            None
        } else {
            transcript_file_version(&path).map_err(storage_error)?
        };
        let Some(version) = version.filter(TranscriptFileVersion::reusable) else {
            // Newly written Linux generations may still share a ctime tick.
            // Do not reuse or discard the append cache solely for that reason.
            let journal = self.verified_journal(session_id).map_err(storage_error)?;
            return project(self, &journal);
        };
        let head = self.journal_head(session_id).map_err(storage_error)?;
        self.invalidate_journal_cache(session_id);
        let journal = self.verified_journal(session_id).map_err(storage_error)?;
        let result = project(self, &journal)?;
        self.confirm_observation(&path, session_id, &version, &head)?;
        let heap = self.measure_journal_heap(&journal);
        if self.reserve_cached_journal(session_id, version, head, journal.capacity(), heap) {
            let cached = self.journal_cache.last_mut().expect("reserved cache entry");
            cached.events = journal;
        }
        Ok(result)
    }

    fn observed_creation(&self, session: &SessionInfo) -> Result<Operation> {
        let operation = self
            .operation_for_session(session.id)?
            .context("missing creation operation")?;
        validate_operation(&operation, session)?;
        ensure!(
            operation.state == "completed",
            "session creation is not committed"
        );
        Ok(operation)
    }

    fn confirm_observation(
        &self,
        path: &Path,
        session: Uuid,
        file: &TranscriptFileVersion,
        head: &Option<(u64, String, String)>,
    ) -> std::result::Result<(), RpcError> {
        if transcript_file_version(path)
            .map_err(storage_error)?
            .as_ref()
            != Some(file)
            || &self.journal_head(session).map_err(storage_error)? != head
        {
            return Err(observation_changed());
        }
        Ok(())
    }

    fn journal_point_version(
        &self,
        session: &SessionInfo,
        path: &Path,
    ) -> std::result::Result<Option<JournalPointVersion>, RpcError> {
        (|| -> Result<_> {
            let operation = self.observed_creation(session)?;
            let Some(file) = transcript_file_version(path)? else {
                return Ok(None);
            };
            Ok(Some(JournalPointVersion {
                file,
                head: self.journal_head(session.id)?,
                creation_digest: committed_digest(&operation.event)?,
            }))
        })()
        .map_err(storage_error)
    }

    pub(crate) fn recovery_version(
        &self,
        session_id: Uuid,
    ) -> std::result::Result<Option<RecoveryVersion>, RpcError> {
        Ok(self
            .live_version(session_id)?
            .filter(|version| version.point.file.reusable()))
    }

    fn live_version(
        &self,
        session_id: Uuid,
    ) -> std::result::Result<Option<RecoveryVersion>, RpcError> {
        self.check_healthy()?;
        let session = self.get_session(session_id)?;
        let Some(point) = self
            .journal_point_version(&session, &self.journal_path(session_id))?
            .filter(|point| point.head.is_some())
        else {
            return Ok(None);
        };
        let boundary = self
            .boundaries
            .get(&session_id)
            .context("session has no verified durable boundary")
            .map_err(storage_error)?;
        if boundary.head != point.head {
            return Ok(None);
        }
        Ok(Some(RecoveryVersion {
            point,
            title: session.title,
            chain: boundary.chain.clone(),
        }))
    }

    /// The window caches its final journal summary, never mutable database rows.
    pub(crate) fn state_window_version(
        &self,
        session: Uuid,
    ) -> std::result::Result<Option<(RecoveryVersion, usize)>, RpcError> {
        let limit = self.journal_cache_max_bytes.min(4 * 1024 * 1024);
        if limit == 0 {
            return Ok(None);
        }
        Ok(self
            .recovery_version(session)?
            .map(|version| (version, limit)))
    }

    /// Message bodies and tool bindings are intact. Snapshot-only metadata
    /// may be abbreviated, so use live_event for a complete frozen record.
    pub(super) fn live_rows(
        &self,
        session: Uuid,
    ) -> std::result::Result<Option<(&TranscriptFileVersion, &[JournalEvent])>, RpcError> {
        if let Some(index) = self.live_index_for(session)? {
            return Ok(Some((&index.version.point.file, index.rows())));
        }
        Ok(self
            .live_cached_journal(session)?
            .map(|cached| (&cached.version, cached.events.as_slice())))
    }

    /// An input may already have a committed user.message but no consuming
    /// snapshot after a restart. Check the batch against one verified history.
    pub(crate) fn pending_input_batch(
        &self,
        session: Uuid,
    ) -> std::result::Result<(Vec<InputRecord>, HashSet<Uuid>), RpcError> {
        let inputs = self.pending_inputs(session)?;
        let mut new_ids = HashSet::with_capacity(inputs.len());
        for input in &inputs {
            self.check_event_owner(session, input.id)?;
            new_ids.insert(input.id);
        }
        if !new_ids.is_empty() {
            self.visit_step_facts(session, |event| {
                if event.kind == "user.message" {
                    new_ids.remove(&event.event_id);
                }
                Ok(())
            })?;
        }
        Ok((inputs, new_ids))
    }

    /// Input identities, skill evidence, instruction scopes, budget and team mode.
    /// A spilled index retains these facts in their original order.
    pub(crate) fn visit_step_facts(
        &self,
        session: Uuid,
        mut visit: impl FnMut(&JournalEvent) -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<(), RpcError> {
        if let Some(idx) = self.verified_offsets(session)?
            && let Some(mut rows) = idx.step_rows()
        {
            return rows.try_for_each(visit);
        }
        if let Some(cached) = self.live_cached_journal(session)? {
            return cached.events.iter().try_for_each(visit);
        }
        self.visit_observed_journal(session, &mut visit)
    }

    // Append and live reads share the same verified records. A read never
    // promotes a journal to an incremental SQLite append proof.
    fn live_cached_journal(
        &self,
        session: Uuid,
    ) -> std::result::Result<Option<&CachedJournal>, RpcError> {
        let Some(i) = self.cached_journal_index(session) else {
            return Ok(None);
        };
        let cached = &self.journal_cache[i];
        if let Some(version) = self.live_version(session)?
            && version.point.file == cached.version
            && version.point.head == cached.head
            && self.boundaries[&session].title(&cached.events) == Some(version.title.as_str())
            && committed_digest(&cached.events[0]).map_err(storage_error)?
                == version.point.creation_digest
        {
            return Ok(Some(cached));
        }
        Ok(None)
    }

    /// Borrow a decoded journal only if a previous operation already proved it.
    /// A state read otherwise streams its facts without building a whole-log cache.
    pub(crate) fn visit_state_history(
        &mut self,
        session: Uuid,
        window: bool,
        mut visit: impl FnMut(&JournalEvent, Option<usize>),
    ) -> std::result::Result<(), RpcError> {
        if window && self.journal_cache_max_bytes > 0 {
            if let Some(index) = self
                .verified_offsets(session)?
                .filter(|idx| idx.step_rows().is_some())
            {
                if index.partial() {
                    let path = self.journal_path(session);
                    let mut file = open_journal_for_read(&path).map_err(storage_error)?;
                    index
                        .visit_cold(&mut file, |i, event| visit(&event, index.original_count(i)))
                        .map_err(storage_error)?;
                    self.confirm_observation(
                        &path,
                        session,
                        &index.version.point.file,
                        &index.version.point.head,
                    )?;
                }
                for (i, event) in index.hot_rows() {
                    visit(event, index.original_count(i));
                }
                return Ok(());
            }
            if let Some(cached) = self.live_cached_journal(session)? {
                cached.events.iter().for_each(|event| visit(event, None));
                return Ok(());
            }
        }
        self.visit_observed_journal(session, |event| {
            visit(event, None);
            Ok(())
        })
    }

    /// Snapshot one immutable event and the journal version checked for it.
    /// A warm lookup does no journal decoding or global history iteration.
    pub(crate) fn transcript_event(
        &mut self,
        session_id: Uuid,
        event_id: Uuid,
    ) -> std::result::Result<(Option<Arc<JournalEvent>>, TranscriptJournalVersion), RpcError> {
        let path = self.journal_path(session_id);
        let generation = self.journal_point_version(&self.get_session(session_id)?, &path)?;
        let hit = generation
            .as_ref()
            .and_then(|version| {
                self.transcript_boundaries.iter().position(|entry| {
                    entry.session == session_id
                        && entry.event_id == event_id
                        && entry.version == *version
                })
            })
            .and_then(|i| self.transcript_boundaries.remove(i));
        let mut selected = None;
        if let Some(entry) = hit {
            let event = match entry.selected {
                Some(event) => event,
                None => {
                    let mut file = File::open(&path).map_err(storage_error)?;
                    file.seek(SeekFrom::Start(entry.offset))
                        .map_err(storage_error)?;
                    let record = BufReader::new(file.take(entry.bytes));
                    Arc::new(serde_json::from_reader(record).map_err(storage_error)?)
                }
            };
            selected = Some((entry.offset, entry.bytes, event));
        } else {
            self.visit_observed_file(session_id, |offset, end, event| {
                if event.event_id == event_id {
                    selected = Some((offset, end - offset, Arc::new(event)));
                }
                Ok(())
            })?;
        }
        let confirmed = transcript_file_version(&path).map_err(storage_error)?;
        if confirmed.as_ref() != generation.as_ref().map(|version| &version.file) {
            return Err(RpcError::new(
                CONFLICT,
                "transcript journal changed; retry preview",
            ));
        }
        let event = selected.map(|(offset, bytes, event)| {
            if let Some(version) = generation.filter(|version| version.file.reusable()) {
                // Keep one decoded card. Other recently opened cards need only a
                // verified byte range to avoid re-reading the entire session.
                if let Some(previous) = self.transcript_boundaries.back_mut() {
                    previous.selected = None;
                }
                if self.transcript_boundaries.len() == 8 {
                    self.transcript_boundaries.pop_front();
                }
                self.transcript_boundaries
                    .push_back(CheckedTranscriptBoundary {
                        session: session_id,
                        version,
                        event_id,
                        offset,
                        bytes,
                        selected: Some(event.clone()),
                    });
            }
            event
        });
        Ok((event, TranscriptJournalVersion(path, confirmed)))
    }

    pub(crate) fn event_tail(
        &mut self,
        session: Uuid,
        limit: usize,
    ) -> std::result::Result<(Vec<JournalEvent>, String), RpcError> {
        let (events, next, _) = self.read_event_window(session, None, limit, true)?;
        Ok((events, next))
    }

    pub(crate) fn event_page(
        &mut self,
        session: Uuid,
        after: u64,
        limit: usize,
        window: bool,
    ) -> std::result::Result<(Vec<JournalEvent>, String, bool), RpcError> {
        self.read_event_window(session, Some(after), limit, window)
    }

    /// Append is synchronous and serialized by the owning Core. No effect is executed here.
    pub fn append(&mut self, draft: EventDraft) -> AppendOutcome {
        self.append_impl(draft, None, |_| Ok(()))
    }

    /// The runtime selects ordinary successful reads. A group is only an I/O
    /// optimization: each line remains independently recoverable. None means
    /// no write was attempted and the caller should settle the slots singly.
    pub(crate) fn try_append_read_results(
        &mut self,
        drafts: &[EventDraft],
    ) -> std::result::Result<Option<Vec<JournalEvent>>, RpcError> {
        self.check_healthy()?;
        let [first, _, ..] = drafts else {
            return Ok(None);
        };
        let session = first.session_id;
        if self.journal_cache_max_bytes == 0 {
            return Ok(None);
        }
        let result = (|| -> std::result::Result<_, RpcError> {
            let mut ids = HashSet::with_capacity(drafts.len());
            for draft in drafts {
                if draft.session_id != session
                    || draft.kind != "tool.result"
                    || !ids.insert(draft.event_id)
                {
                    return Ok(None);
                }
                self.validate_draft(draft)?;
            }
            let info = self.get_session(session)?;
            let Some(index) = self.cached_journal_index(session) else {
                let path = self.journal_path(session);
                let version = transcript_file_version(&path).map_err(storage_error)?;
                return self.try_streamed_append(
                    drafts,
                    &path,
                    version.as_ref(),
                    None,
                    &|_| Ok(()),
                );
            };
            let cached = &self.journal_cache[index];
            if !cached.append_verified {
                return Ok(None);
            }
            let operation = self.observed_creation(&info).map_err(storage_error)?;
            let head = self.journal_head(session).map_err(storage_error)?;
            if cached.head != head
                || !self.cached_journal_matches(session, &operation, &head, &cached.events)
                || cached.events.iter().any(|e| ids.contains(&e.event_id))
            {
                return Ok(None);
            }
            for draft in drafts {
                self.validate_new_append(draft)?;
            }
            let (events, lines) = Self::encode_append_group(drafts, cached.events.len() as u64)?;
            let prior = cached.version.clone();
            let (mut file, path) = self.open_append_file(session, Some(&prior))?;
            let mut journal = std::mem::take(&mut self.journal_cache[index].events);
            journal.extend_from_slice(&events);
            // A failed write can leave any complete prefix on disk. Only restart
            // recovery may reconcile the physical journal with the old receipt.
            sync_append(&mut file, &path, &lines)
                .and_then(|()| {
                    self.index_verified(&journal, IndexUpdate::Append(events.len()), &path, &file)
                })
                .map_err(|error| storage_error(error).with_data(json!({"certainty":"unknown"})))?;
            drop(file);
            self.publish_append(&events, Some((path, journal)), Some(&prior), &lines);
            Ok(Some(events))
        })();
        match result {
            Ok(events) => Ok(events),
            Err(error) if error.code != STORAGE_ERROR => Ok(None),
            Err(error) => {
                self.invalidate_journal_cache(session);
                self.poisoned.store(true, Ordering::Release);
                Err(error)
            }
        }
    }

    /// Check the latest event of this kind in the prefix that assigns the new
    /// sequence. An exact idempotent retry still resolves before this check.
    pub(crate) fn append_checking_latest(
        &mut self,
        draft: EventDraft,
        kind: &str,
        check: impl Fn(Option<Uuid>) -> std::result::Result<(), RpcError>,
    ) -> AppendOutcome {
        self.append_impl(draft, Some(kind), check)
    }

    fn append_impl(
        &mut self,
        draft: EventDraft,
        latest_kind: Option<&str>,
        check: impl Fn(Option<Uuid>) -> std::result::Result<(), RpcError>,
    ) -> AppendOutcome {
        if let Err(error) = self.check_healthy() {
            self.invalidate_journal_cache(draft.session_id);
            return AppendOutcome::Indeterminate {
                event_id: draft.event_id,
                error,
            };
        }
        let prepared = (|| -> std::result::Result<_, RpcError> {
            self.get_session(draft.session_id)?;
            self.validate_draft(&draft)?;
            let path = self.journal_path(draft.session_id);
            let metadata = fs::symlink_metadata(&path).map_err(storage_error)?;
            let version = transcript_metadata_version(&path, &metadata).map_err(storage_error)?;
            if draft.kind != TITLE_EVENT
                && draft.kind != crate::team::MODE_EVENT
                && self.cached_journal_index(draft.session_id).is_none()
                && (self.journal_cache_max_bytes == 0
                    || metadata.len() > self.journal_cache_max_bytes as u64
                    || self.oversized_journal.is_some_and(|(session, size)| {
                        session == draft.session_id && metadata.len() >= size
                    }))
                && let Some(mut events) = self.try_streamed_append(
                    std::slice::from_ref(&draft),
                    &path,
                    version.as_ref(),
                    latest_kind,
                    &check,
                )?
            {
                let event = events
                    .pop()
                    .ok_or_else(|| storage_error("missing committed event"))?;
                return Ok((Some(AppendOutcome::Committed(event)), None));
            }
            let (mut journal, cache_hit) = self
                .take_verified_journal_for_append(draft.session_id)
                .map_err(storage_error)?;
            // This session's full journal is already in hand, so an existing
            // identity is resolved without any global in-memory map.
            if let Some(previous) = journal
                .iter()
                .find(|event| event.event_id == draft.event_id)
            {
                if transcript_file_version(&path).map_err(storage_error)? != version {
                    return Err(RpcError::new(CONFLICT, "journal changed before append"));
                }
                check_append_replay(&draft, previous)?;
                let previous = previous.clone();
                if let Some(index) = self.cached_journal_index(draft.session_id) {
                    self.journal_cache[index].events = journal;
                }
                return Ok((Some(AppendOutcome::Committed(previous)), None));
            }
            self.validate_new_append(&draft)?;
            if draft.kind == crate::team::MODE_EVENT {
                self.require_active(draft.session_id)?;
                let (previous, _) =
                    crate::team::validate_mode_change(&draft.payload, &draft.created_at)?;
                if previous != self.team_mode_from_history(draft.session_id, &journal)? {
                    return Err(RpcError::new(CONFLICT, "session team mode changed"));
                }
            }
            if draft.kind == TITLE_EVENT {
                self.require_active(draft.session_id)?;
                let current = projected_session_title(&journal).map_err(storage_error)?;
                let automatic_pending = journal.first().is_some_and(automatic_title_enabled)
                    && !journal.iter().any(|event| event.kind == TITLE_EVENT);
                title_update(&draft.payload, current, automatic_pending)?;
            }
            check(latest_kind.and_then(|kind| {
                journal
                    .iter()
                    .rfind(|event| event.kind == kind)
                    .map(|event| event.event_id)
            }))?;
            let (event, line, file, path) =
                self.prepare_append_record(&draft, journal.len() as u64, version.as_ref())?;
            journal.push(event.clone());
            Ok((
                None,
                Some((event, journal, line, file, path, cache_hit, version)),
            ))
        })();
        let pending = match prepared {
            Ok((Some(outcome), _)) => return outcome,
            Ok((None, Some(pending))) => pending,
            Ok(_) => unreachable!("append preparation has exactly one outcome"),
            Err(error) => {
                self.invalidate_journal_cache(draft.session_id);
                if error.code == STORAGE_ERROR {
                    self.poisoned.store(true, Ordering::Release);
                    // Verification can fail on a retry whose earlier write did commit.
                    return AppendOutcome::Indeterminate {
                        event_id: draft.event_id,
                        error,
                    };
                }
                return AppendOutcome::RejectedBeforeWrite(error);
            }
        };
        let (event, journal, line, mut file, path, cache_hit, prior) = pending;
        let result = (|| -> Result<()> {
            // From this point every error is Indeterminate, including index commit.
            sync_append(&mut file, &path, &line)?;
            let update = if cache_hit {
                IndexUpdate::Append(1)
            } else {
                IndexUpdate::Replace
            };
            self.index_verified(&journal, update, &path, &file)?;
            Ok(())
        })();
        drop(file);
        match result {
            Ok(()) => {
                self.publish_append(
                    std::slice::from_ref(&event),
                    Some((path, journal)),
                    prior.as_ref(),
                    &line,
                );
                AppendOutcome::Committed(event)
            }
            Err(error) => {
                self.invalidate_journal_cache(event.session_id);
                self.poisoned.store(true, Ordering::Release);
                AppendOutcome::Indeterminate {
                    event_id: event.event_id,
                    error: storage_error(error)
                        .with_data(json!({"event_id": event.event_id, "certainty": "unknown"})),
                }
            }
        }
    }

    fn validate_draft(&self, draft: &EventDraft) -> std::result::Result<(), RpcError> {
        self.check_retired_operation(draft.event_id)?;
        if draft.event_id.is_nil()
            || event_impact(&draft.kind).is_none()
            || !draft.payload.is_object()
            || chrono::DateTime::parse_from_rfc3339(&draft.created_at).is_err()
        {
            return Err(RpcError::invalid_params(
                "invalid event identity, kind, timestamp or payload",
            ));
        }
        Ok(())
    }

    fn validate_new_append(&self, draft: &EventDraft) -> std::result::Result<(), RpcError> {
        // An identity owned by any other session can never be rebound; the
        // derived index is checked at open and updated with every append.
        if self
            .indexed_event_owner(draft.event_id)
            .map_err(storage_error)?
            .is_some()
        {
            return Err(RpcError::new(
                CONFLICT,
                "event_id already binds a different draft",
            ));
        }
        if matches!(
            draft.kind.as_str(),
            "user.message"
                | "budget.opened"
                | "budget.admitted"
                | "request.snapshot"
                | crate::projection::CHECKPOINT_KIND
                | "model.request.started"
                | "run.started"
                | "goal.changed"
                | "goal.round"
                | "tool.intent"
                | "tool.started"
                | "approval.requested"
                | "question.requested"
                | "control.resume"
        ) {
            self.require_active(draft.session_id)?;
        }
        Ok(())
    }

    fn prepare_append_record(
        &self,
        draft: &EventDraft,
        count: u64,
        expected: Option<&TranscriptFileVersion>,
    ) -> std::result::Result<(JournalEvent, Vec<u8>, File, PathBuf), RpcError> {
        let mut line = Vec::with_capacity(128);
        let event = Self::encode_append_record(draft, count, &mut line)?;
        let (file, path) = self.open_append_file(draft.session_id, expected)?;
        Ok((event, line, file, path))
    }

    fn encode_append_record(
        draft: &EventDraft,
        count: u64,
        lines: &mut Vec<u8>,
    ) -> std::result::Result<JournalEvent, RpcError> {
        let seq = count
            .checked_add(1)
            .filter(|seq| *seq <= i64::MAX as u64)
            .ok_or_else(|| storage_error("journal sequence exhausted"))?;
        let mut event = JournalEvent {
            schema_version: SCHEMA_VERSION,
            event_id: draft.event_id,
            session_id: draft.session_id,
            seq: seq.to_string(),
            kind: draft.kind.clone(),
            created_at: draft.created_at.clone(),
            payload: draft.payload.clone(),
            checksum: None,
        };
        event.checksum = Some(event_digest(&event).map_err(storage_error)?);
        let offset = lines.len();
        serde_json::to_writer(&mut *lines, &event).map_err(storage_error)?;
        lines.push(b'\n');
        if lines.len() - offset > MAX_LINE_BYTES {
            return Err(RpcError::invalid_params(
                "event exceeds 1 MiB journal line limit",
            ));
        }
        Ok(event)
    }

    fn encode_append_group(
        drafts: &[EventDraft],
        count: u64,
    ) -> std::result::Result<(Vec<JournalEvent>, Vec<u8>), RpcError> {
        let mut events = Vec::with_capacity(drafts.len());
        let mut lines = Vec::new();
        for draft in drafts {
            events.push(Self::encode_append_record(
                draft,
                count + events.len() as u64,
                &mut lines,
            )?);
        }
        Ok((events, lines))
    }

    fn open_append_file(
        &self,
        session: Uuid,
        expected: Option<&TranscriptFileVersion>,
    ) -> std::result::Result<(File, PathBuf), RpcError> {
        let path = self.journal_path(session);
        check_private_file(&path).map_err(storage_error)?;
        // Existing journals only: never create a replacement for lost history.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(storage_error)?;
        confirm_append_file(&path, &file, expected)?;
        file.seek(SeekFrom::End(0)).map_err(storage_error)?;
        Ok((file, path))
    }

    fn publish_append(
        &mut self,
        events: &[JournalEvent],
        cache: Option<(PathBuf, Vec<JournalEvent>)>,
        prior: Option<&TranscriptFileVersion>,
        bytes: &[u8],
    ) {
        for event in events {
            self.remember_recent(event);
            if self.extend_boundary(event.session_id, event).is_err() {
                // The append is durable. Refuse later reads instead of
                // publishing a boundary that no longer proves the journal.
                self.poisoned.store(true, Ordering::Release);
                return;
            }
        }
        if let Some(prior) = prior {
            self.extend_live_index(events, prior, bytes);
        }
        if let Some((path, journal)) = cache {
            self.refresh_cached_journal_after_append(&path, events, journal);
        }
    }

    /// An absent or damaged index/receipt still goes through the existing
    /// full-prefix repair. A healthy large append retains only a matching retry.
    fn try_streamed_append(
        &mut self,
        drafts: &[EventDraft],
        path: &Path,
        version: Option<&TranscriptFileVersion>,
        latest_kind: Option<&str>,
        check: &impl Fn(Option<Uuid>) -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Option<Vec<JournalEvent>>, RpcError> {
        const SKILL_SELECTION: &str = "skill.selection";
        let first = &drafts[0];
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let id = first.session_id;
        let head = self.journal_head(id).map_err(storage_error)?;
        let Some(boundary) = self
            .boundaries
            .get(&id)
            .filter(|b| b.head.is_some() && b.head == head)
        else {
            return Ok(None);
        };
        let count = boundary.count;
        let owner = id.to_string();
        let indexed_count = || {
            tx.query_row(
                "SELECT count(*) FROM event_index WHERE session_id=?1",
                [&owner],
                |r| r.get::<_, u64>(0),
            )
            .map_err(storage_error)
        };
        // The deferred transaction has established its snapshot by reading the
        // head. External writes invalidate the proof. Ordinary writes on this
        // connection (e.g. run status) do not rewrite a session's prefix.
        let changes = tx.total_changes();
        let data_version = version
            .filter(|_| self.journal_cache_max_bytes != 0)
            .and_then(|_| {
                tx.query_row("PRAGMA main.data_version", [], |row| row.get::<_, i64>(0))
                    .ok()
            });
        let proof = self.verified_large_append.as_ref().filter(|proof| {
            proof.session == id
                && Some(&proof.file) == version
                && Some(proof.data_version) == data_version
                && latest_kind.is_none_or(|kind| kind == SKILL_SELECTION)
        });
        let mut latest = None;
        let mut latest_skill = None;
        if let Some(proof) = proof
            && (proof.changes == changes || indexed_count()? == count)
            // A replay needs its physical body even when SQLite is write-locked.
            && drafts.iter().all(|draft| self.validate_new_append(draft).is_ok())
        {
            latest_skill = proof.latest_skill;
            if latest_kind.is_some() {
                latest = latest_skill;
            }
        } else {
            let mut indexed = tx.prepare_cached(INDEXED_EVENT);
            let mut matched = true;
            let mut previous = None;
            #[cfg(test)]
            {
                self.journal_full_scans += 1;
            }
            let read_file = self.visit_observed_file(id, |_, _, owned| {
                let event = &owned;
                if latest_kind == Some(event.kind.as_str()) {
                    latest = Some(event.event_id);
                }
                if event.kind == SKILL_SELECTION {
                    latest_skill = Some(event.event_id);
                }
                if drafts.iter().any(|draft| draft.event_id == event.event_id) {
                    previous = Some(event.clone());
                }
                if matched && let Ok(statement) = &mut indexed {
                    match statement
                        .query_row(params![owner, event.seq, event.event_id.to_string()], |r| {
                            r.get::<_, bool>(0)
                        }) {
                        Ok(present) => matched = present,
                        Err(error) => indexed = Err(error),
                    }
                }
                Ok(())
            })?;
            confirm_append_file(path, &read_file, version)?;
            if let Some(previous) = previous {
                if drafts.len() > 1 {
                    return Ok(None);
                }
                check_append_replay(first, &previous)?;
                return Ok(Some(vec![previous]));
            }
            drop(indexed.map_err(storage_error)?);
            if !matched || indexed_count()? != count {
                return Ok(None);
            }
            for draft in drafts {
                self.validate_new_append(draft)?;
            }
        }
        // Claim the writer after read-only replays. SQLite upgrades this exact
        // snapshot, without changing a row or firing a trigger.
        match tx.execute("UPDATE journal_heads SET seq=seq WHERE 0", []) {
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                ) =>
            {
                // Another writer or a stale WAL snapshot. The existing append
                // path rechecks the prefix and classifies its own physical write.
                return Ok(None);
            }
            Err(error) => return Err(storage_error(error)),
        }
        check(latest)?;
        let (events, lines) = Self::encode_append_group(drafts, count)?;
        let (mut file, path) = self.open_append_file(id, version)?;
        let mut proof = None;
        let result = (|| -> Result<()> {
            sync_append(&mut file, &path, &lines)?;
            {
                let mut insert = tx.prepare_cached(
                    "INSERT INTO event_index(event_id,session_id,seq) VALUES (?1,?2,?3)",
                )?;
                for event in &events {
                    insert.execute(params![event.event_id.to_string(), owner, event.seq])?;
                    if event.kind == SKILL_SELECTION {
                        latest_skill = Some(event.event_id);
                    }
                }
            }
            let last = events.last().context("missing streamed event")?;
            write_journal_projection(
                &tx,
                &owner,
                count + events.len() as u64,
                &last.event_id.to_string(),
                &committed_digest(last)?,
                None,
            )?;
            // Exactly the expected index inserts and head update may carry the
            // proof forward. Capture the actual file before SQLite commits.
            let new_changes = tx.total_changes();
            if let Some(data_version) = data_version
                && new_changes.checked_sub(changes) == Some(events.len() as u64 + 1)
                && let Ok(metadata) = file.metadata()
                && file.stream_position().ok() == Some(metadata.len())
                && let Ok(Some(file)) = transcript_metadata_version(&path, &metadata)
            {
                proof = Some(VerifiedLargeAppend {
                    session: id,
                    file,
                    data_version,
                    changes: new_changes,
                    latest_skill,
                });
            }
            commit_append(tx, &path, &file)?;
            Ok(())
        })();
        drop(file);
        self.verified_large_append = if result.is_ok() { proof } else { None };
        result.map_err(|error| {
            storage_error(error).with_data(json!({"event_id":first.event_id,"certainty":"unknown"}))
        })?;
        self.publish_append(&events, None, version, &lines);
        Ok(Some(events))
    }

    /// Cheap append-only history length used by warm hydrate. The durable
    /// journal receipt stores the contiguous last sequence per session, so this
    /// primary-key lookup never scans that session's event rows.
    pub fn event_count(&self, session: Uuid) -> std::result::Result<usize, RpcError> {
        self.check_healthy()?;
        self.get_session(session)?;
        let seq: Option<u64> = self
            .db
            .query_row(
                "SELECT seq FROM journal_heads WHERE session_id=?1",
                [session.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        usize::try_from(seq.unwrap_or(0))
            .map_err(|_| storage_error("journal sequence does not fit this host's history length"))
    }

    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn journal_full_scan_count(&self) -> u64 {
        self.journal_full_scans
    }

    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn event_count_query_plan(
        &self,
        session: Uuid,
    ) -> std::result::Result<String, RpcError> {
        self.db
            .query_row(
                "EXPLAIN QUERY PLAN SELECT seq FROM journal_heads WHERE session_id=?1",
                [session.to_string()],
                |row| row.get(3),
            )
            .map_err(storage_error)
    }

    /// Owning session of a committed event identity, from the derived index.
    pub(super) fn indexed_event_owner(&self, event_id: Uuid) -> Result<Option<Uuid>> {
        Ok(self
            .db
            .query_row(
                "SELECT session_id FROM event_index WHERE event_id=?1",
                [event_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .and_then(|text| Uuid::parse_str(&text).ok()))
    }

    /// Remember one bounded, recently committed body for identity lookups.
    fn remember_recent(&self, event: &JournalEvent) {
        let Ok(line) = serde_json::to_vec(event) else {
            return;
        };
        self.recent.borrow_mut().remember(event, line.len());
    }

    /// One committed event body by identity for cold paths. The owning
    /// session's journal is re-verified instead of retaining every body.
    pub(super) fn committed_event(&self, event_id: Uuid) -> Result<Option<JournalEvent>> {
        if let Some(event) = self.recent.borrow().get(event_id).cloned() {
            return Ok(Some(event));
        }
        let Some(owner) = self.indexed_event_owner(event_id)? else {
            return Ok(None);
        };
        let resolved = self
            .verified_journal(owner)?
            .into_iter()
            .find(|event| event.event_id == event_id);
        if let Some(event) = &resolved {
            self.remember_recent(event);
        }
        Ok(resolved)
    }

    #[cfg(test)]
    /// Same lookup restricted to one session; a foreign identity reads as absent.
    pub(super) fn committed_event_in(
        &self,
        session: Uuid,
        event_id: Uuid,
    ) -> Result<Option<JournalEvent>> {
        if let Some(event) = self.recent.borrow().get(event_id).cloned() {
            return Ok((event.session_id == session).then_some(event));
        }
        if self.indexed_event_owner(event_id)? != Some(session) {
            return Ok(None);
        }
        let resolved = self
            .verified_journal(session)?
            .into_iter()
            .find(|event| event.event_id == event_id);
        if let Some(event) = &resolved {
            self.remember_recent(event);
        }
        Ok(resolved)
    }

    /// Point lookup for download receipts. A cached body can replace the scan
    /// only if it was physically verified at this journal version, durable head
    /// and creation anchor. An eviction or generation change rechecks the log.
    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn checked_committed_event_in(
        &self,
        session: Uuid,
        event_id: Uuid,
    ) -> std::result::Result<Option<JournalEvent>, RpcError> {
        if self.indexed_event_owner(event_id).map_err(storage_error)? != Some(session) {
            return Ok(None);
        }
        let path = self.journal_path(session);
        let version = self.journal_point_version(&self.get_session(session)?, &path)?;
        if let Some((event, offset)) = version.as_ref().and_then(|version| {
            self.recent
                .borrow()
                .checked(event_id, version)
                .map(|(event, offset)| (event.clone(), offset))
        }) {
            // Timestamps can have coarse granularity. Check the exact audit
            // record, not a whole prefix and not just the cached body.
            verify_receipt_at(&path, offset, &event).map_err(storage_error)?;
            return Ok(Some(event));
        }
        let mut offset = None;
        let event = self
            .verified_journal_observed(session, &|| Ok(()), |start, event| {
                if event.event_id == event_id {
                    offset = Some(start);
                }
            })
            .map_err(storage_error)?
            .into_iter()
            .find(|event| event.event_id == event_id);
        if transcript_file_version(&path)
            .map_err(storage_error)?
            .as_ref()
            != version.as_ref().map(|version| &version.file)
        {
            return Err(storage_error("journal changed during receipt verification"));
        }
        if let Some(event) = &event {
            if self.recent.borrow().get(event_id).is_none() {
                self.remember_recent(event);
            }
            if let Some((version, offset)) = version.zip(offset) {
                self.recent
                    .borrow_mut()
                    .mark_checked(event_id, version, offset);
            }
        }
        Ok(event)
    }

    pub(super) fn check_event_owner(
        &self,
        session_id: Uuid,
        event_id: Uuid,
    ) -> std::result::Result<(), RpcError> {
        if self
            .indexed_event_owner(event_id)
            .map_err(storage_error)?
            .is_some_and(|owner| owner != session_id)
        {
            return Err(RpcError::new(
                CONFLICT,
                "event_id belongs to another session",
            ));
        }
        Ok(())
    }

    /// Use the derived sequence only to locate an already committed event.
    /// A stale or absent locator cannot decide ownership or absence.
    pub(crate) fn live_event(
        &self,
        session: Uuid,
        id: Uuid,
    ) -> std::result::Result<Option<JournalEvent>, RpcError> {
        let seq: Option<String> = self
            .db
            .query_row(
                "SELECT seq FROM event_index WHERE event_id=?1 AND session_id=?2",
                params![id.to_string(), session.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        if let Some(i) = seq
            .and_then(|n| n.parse::<usize>().ok())
            .and_then(|n| n.checked_sub(1))
        {
            let event = if let Some(cached) = self.live_cached_journal(session)? {
                cached.events.get(i).cloned()
            } else {
                self.indexed_event_at(session, i)?
            };
            if event
                .as_ref()
                .is_some_and(|e| e.event_id == id && e.session_id == session)
            {
                return Ok(event);
            }
        }
        self.event_status(session, id)
    }

    pub fn event_status(
        &self,
        session_id: Uuid,
        event_id: Uuid,
    ) -> std::result::Result<Option<JournalEvent>, RpcError> {
        self.get_session(session_id)?;
        let journal = self.verified_journal(session_id).map_err(storage_error)?;
        self.check_event_owner(session_id, event_id)?;
        Ok(journal.into_iter().find(|event| event.event_id == event_id))
    }

    fn cached_journal_index(&self, session: Uuid) -> Option<usize> {
        self.journal_cache
            .iter()
            .position(|cached| cached.session == session)
    }

    /// Drop any cached journal for one session. Every append failure calls this
    /// so a half-written or externally changed journal can never be served from
    /// memory.
    pub(super) fn invalidate_journal_cache(&mut self, session: Uuid) {
        self.journal_cache
            .retain(|cached| cached.session != session);
    }

    #[cfg(test)]
    /// Invalidate every cached journal. Used where a maintenance path also drops
    /// the in-memory committed boundary.
    pub(super) fn clear_journal_caches(&mut self) {
        self.live_checkpoint = None;
        self.live_index = None;
        self.journal_cache.clear();
        self.oversized_journal = None;
        self.verified_large_append = None;
        self.event_window = None;
    }

    fn measure_journal_heap(&mut self, events: &[JournalEvent]) -> Option<usize> {
        events.iter().try_fold(0usize, |bytes, event| {
            #[cfg(test)]
            {
                self.journal_cache_measured_events += 1;
            }
            bytes.checked_add(event_heap_bytes(event)?)
        })
    }

    /// Reserve a verified prefix without cloning it. The caller still owns
    /// the Vec and must refill on success/idempotency or invalidate on failure.
    fn reserve_cached_journal(
        &mut self,
        session: Uuid,
        version: TranscriptFileVersion,
        head: Option<(u64, String, String)>,
        event_capacity: usize,
        event_heap_bytes: Option<usize>,
    ) -> bool {
        self.invalidate_journal_cache(session);
        let Some((event_heap_bytes, accounted_bytes)) = event_heap_bytes.and_then(|heap| {
            journal_cache_charge(event_capacity, heap, &head).map(|bytes| (heap, bytes))
        }) else {
            return false;
        };
        let Some(remaining) = self.journal_cache_max_bytes.checked_sub(accounted_bytes) else {
            // The physical size alone can underestimate the decoded prefix.
            #[cfg(any(target_os = "linux", windows))]
            {
                self.oversized_journal = Some((session, version.identity.2));
            }
            return false;
        };
        // Keep the complete journals within budget before sharing the
        // remaining space with the mapped index.
        while self.journal_cache.len() >= MAX_CACHED_JOURNALS
            || self
                .journal_cache
                .iter()
                .map(|cached| cached.accounted_bytes)
                .sum::<usize>()
                > remaining
        {
            self.journal_cache.remove(0);
        }
        self.journal_cache.push(CachedJournal {
            session,
            version,
            head,
            events: Vec::new(),
            append_verified: false,
            event_heap_bytes,
            accounted_bytes,
        });
        if let Some(index) = self.live_index.take()
            && index.session != session
        {
            self.install_live_index(index);
            if self.journal_cache.is_empty() {
                // Even the index's non-evictable facts and this newest
                // entry cannot coexist. No full cache slot was reserved.
                return false;
            }
        }
        if self.oversized_journal.is_some_and(|(id, _)| id == session) {
            self.oversized_journal = None;
        }
        true
    }

    fn matching_journal_cache(
        &self,
        session: Uuid,
        operation: &Operation,
        head: &Option<(u64, String, String)>,
        version: &TranscriptFileVersion,
    ) -> Option<usize> {
        self.cached_journal_index(session).filter(|&index| {
            let entry = &self.journal_cache[index];
            entry.version == *version
                && entry.head == *head
                && self.cached_journal_matches(session, operation, head, &entry.events)
        })
    }

    /// Decide whether the bounded cache may replace a full physical
    /// verification. The file generation and the durable receipt are compared by
    /// the caller; here the persisted creation event, the receipt tail and the
    /// committed tail must still agree with the cached events. Nothing below
    /// scans the journal or every committed event.
    fn cached_journal_matches(
        &self,
        session: Uuid,
        operation: &Operation,
        head: &Option<(u64, String, String)>,
        events: &[JournalEvent],
    ) -> bool {
        let (Some(first), Some(last)) = (events.first(), events.last()) else {
            return false;
        };
        let Some((seq, event_id, digest)) = head else {
            return false;
        };
        if *seq != events.len() as u64
            || first.session_id != session
            || last.session_id != session
            || serde_json::to_value(first).ok() != serde_json::to_value(&operation.event).ok()
            || last.seq != seq.to_string()
            || last.event_id.to_string() != *event_id
            || committed_digest(last).ok().as_deref() != Some(digest.as_str())
        {
            return false;
        }
        // The cached tail must be the acknowledged head of the durable boundary;
        // the cached prefix was fully verified before and only this Store extends it.
        self.boundaries.get(&session).is_some_and(|boundary| {
            boundary.count == events.len() as u64 && boundary.head.as_ref() == head.as_ref()
        })
    }

    /// Take the verified prefix for synchronous append, reusing the bounded
    /// cache when the physical file, durable receipt and committed tail match.
    /// A hit moves the event bodies rather than cloning the whole history.
    /// Its cache entry temporarily retains only generation/receipt metadata;
    /// append must refill it on success or idempotency and invalidate on error.
    /// `true` permits indexing just the new suffix; no other caller may use
    /// this ownership-taking path.
    ///
    /// Unlike the transcript preview snapshot this hit does not require the
    /// coarse-clock `reusable()` age, otherwise consecutive appends inside one
    /// timestamp tick would never stay warm. The Store owns the single-writer
    /// instance lock and records a fresh generation after every append; the
    /// residual risk is an out-of-band same-length in-place rewrite landing in
    /// the same coarse ctime tick, which still has to match inode, length, mode,
    /// uid/gid and the durable receipt.
    fn take_verified_journal_for_append(
        &mut self,
        session_id: Uuid,
    ) -> Result<(Vec<JournalEvent>, bool)> {
        let operation = self
            .operation_for_session(session_id)?
            .context("missing creation operation")?;
        let session = self.find_session(session_id)?.context("missing session")?;
        validate_operation(&operation, &session)?;
        ensure!(
            operation.state == "completed",
            "session creation is not committed"
        );
        let path = self.journal_path(session_id);
        let head = self.journal_head(session_id)?;
        let Some(version) =
            transcript_file_version(&path)?.filter(|_| self.journal_cache_max_bytes != 0)
        else {
            // Disabled or no reusable generation: always
            // verify the physical journal and never retain decoded events.
            self.invalidate_journal_cache(session_id);
            #[cfg(test)]
            {
                self.journal_full_scans += 1;
            }
            return Ok((self.verified_journal(session_id)?, false));
        };
        if let Some(index) = self
            .matching_journal_cache(session_id, &operation, &head, &version)
            .filter(|&index| self.journal_cache[index].append_verified)
        {
            let mut cached = self.journal_cache.remove(index);
            let events = std::mem::take(&mut cached.events);
            // Refresh recency so the least recently used entry is evicted.
            self.journal_cache.push(cached);
            return Ok((events, true));
        }
        // Stale generation, receipt or committed boundary: drop the entry
        // and let the full verification decide whether the journal is sound.
        self.invalidate_journal_cache(session_id);
        #[cfg(test)]
        {
            self.journal_full_scans += 1;
        }
        let journal = self.verified_journal(session_id)?;
        // Reserve only when the file did not move underneath verification.
        // Keep the sole decoded copy with append, even on this cold path.
        let confirmed = transcript_file_version(&path)?;
        let confirmed_head = self.journal_head(session_id)?;
        if confirmed.as_ref() == Some(&version) && confirmed_head == head {
            let heap = self.measure_journal_heap(&journal);
            if self.reserve_cached_journal(session_id, version, head, journal.capacity(), heap) {
                self.journal_cache
                    .last_mut()
                    .expect("reserved cache entry")
                    .append_verified = true;
            }
        }
        Ok((journal, false))
    }

    /// Replace the cache with the journal this Store just made durable. A stat
    /// or digest failure only drops the entry: the append already committed, so
    /// its outcome must stay `Committed`.
    fn refresh_cached_journal_after_append(
        &mut self,
        path: &Path,
        appended: &[JournalEvent],
        events: Vec<JournalEvent>,
    ) {
        let Some(event) = appended.last() else { return };
        let session = event.session_id;
        let Some(index) = self.cached_journal_index(session) else {
            // A disabled, oversized, overflowed or unstable cold prefix was
            // deliberately not admitted. Do not measure it again after append.
            return;
        };
        let prefix_heap = self.journal_cache[index].event_heap_bytes;
        // Charge the allocations actually retained by the cached journal.
        let suffix_heap = self.measure_journal_heap(&events[events.len() - appended.len()..]);
        let heap = suffix_heap.and_then(|suffix| prefix_heap.checked_add(suffix));
        let refreshed = (|| -> Result<(TranscriptFileVersion, (u64, String, String))> {
            ensure!(
                events
                    .last()
                    .is_some_and(|last| last.event_id == event.event_id),
                "appended event is not the journal tail"
            );
            let version = transcript_file_version(path)?.context("journal generation vanished")?;
            let seq: u64 = event.seq.parse().context("invalid appended sequence")?;
            Ok((
                version,
                (seq, event.event_id.to_string(), event_digest(event)?),
            ))
        })();
        match refreshed {
            Ok((version, head)) => {
                if self.reserve_cached_journal(
                    session,
                    version,
                    Some(head),
                    events.capacity(),
                    heap,
                ) {
                    let cached = self.journal_cache.last_mut().expect("reserved cache entry");
                    cached.append_verified = true;
                    cached.events = events;
                }
            }
            Err(_) => self.invalidate_journal_cache(session),
        }
    }

    pub(crate) fn verified_journal(&self, session_id: Uuid) -> Result<Vec<JournalEvent>> {
        self.verified_journal_controlled(session_id, &|| Ok(()))
    }
    pub(super) fn verified_journal_controlled(
        &self,
        session_id: Uuid,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<JournalEvent>> {
        self.verified_journal_observed(session_id, check, |_, _| {})
    }

    fn verified_journal_observed(
        &self,
        session_id: Uuid,
        check: &dyn Fn() -> Result<()>,
        observe: impl FnMut(u64, &JournalEvent),
    ) -> Result<Vec<JournalEvent>> {
        check()?;
        let operation = self
            .operation_for_session(session_id)?
            .context("missing creation operation")?;
        let session = self.find_session(session_id)?.context("missing session")?;
        validate_operation(&operation, &session)?;
        ensure!(
            operation.state == "completed",
            "session creation is not committed"
        );
        let journal = scan_journal_controlled(
            &self.journal_path(session_id),
            session_id,
            false,
            JournalBoundary {
                checked_frames: Some((&self.checked_frames, self.journal_cache_max_bytes)),
                expected: &operation.event,
                protected_seq: self.protected_seq(session_id, &operation)?,
                protected_head: self.journal_head(session_id)?,
            },
            check,
            observe,
        )?;
        verify_events(&journal, &operation)?;
        self.verify_head(session_id, &journal)?;
        self.verify_boundary_controlled(session_id, &journal, check)?;
        check()?;
        Ok(journal)
    }

    pub(super) fn verify_boundary(&self, session_id: Uuid, journal: &[JournalEvent]) -> Result<()> {
        self.verify_boundary_controlled(session_id, journal, &|| Ok(()))
    }
    fn verify_boundary_controlled(
        &self,
        session_id: Uuid,
        journal: &[JournalEvent],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        self.verify_committed_chain(session_id, journal, check)
    }

    /// Chain-only authority: count, acknowledged head and the rolling digest
    /// over every committed record. A detached editor can reseal each record,
    /// but cannot reproduce this digest without the committed sequence.
    fn verify_committed_chain(
        &self,
        session_id: Uuid,
        journal: &[JournalEvent],
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let mut chain = CHAIN_SEED.to_string();
        for event in journal {
            check()?;
            ensure!(
                event.session_id == session_id,
                "journal event belongs to another session"
            );
            chain = chain_step(&chain, event)?;
        }
        let boundary = self
            .boundaries
            .get(&session_id)
            .context("session has no verified durable boundary")?;
        ensure!(
            boundary.count == journal.len() as u64 && boundary.chain == chain,
            "journal differs from verified durable boundary; restart required"
        );
        let head = journal
            .last()
            .map(|last| {
                Ok::<_, anyhow::Error>((
                    last.seq.parse::<u64>()?,
                    last.event_id.to_string(),
                    committed_digest(last)?,
                ))
            })
            .transpose()?;
        ensure!(
            boundary.head == head,
            "journal differs from verified durable boundary; restart required"
        );
        Ok(())
    }

    /// Extend one session's boundary with an event this Store just made durable.
    fn extend_boundary(&mut self, session: Uuid, event: &JournalEvent) -> Result<()> {
        self.boundaries
            .get_mut(&session)
            .context("session has no verified durable boundary")?
            .push(event)
    }

    #[cfg(test)]
    pub(super) fn recent_cache_for_test(&self) -> (usize, usize) {
        let recent = self.recent.borrow();
        (recent.entries.len(), recent.bytes)
    }

    #[cfg(test)]
    pub(super) fn committed_boundary(&self, session: Uuid) -> Option<BoundarySnapshot> {
        self.boundaries.get(&session).map(|boundary| {
            (
                boundary.count,
                boundary.head.clone(),
                boundary.chain.clone(),
            )
        })
    }

    /// Scan the journal and run only the chain authority, so a test can prove
    /// the digest alone catches a resealed rewrite.
    #[cfg(test)]
    pub(super) fn chain_check_for_test(&self, session: Uuid) -> Result<()> {
        let operation = self
            .operation_for_session(session)?
            .context("missing creation operation")?;
        let info = self.find_session(session)?.context("missing session")?;
        validate_operation(&operation, &info)?;
        let journal = scan_journal(
            &self.journal_path(session),
            session,
            false,
            &operation.event,
            self.protected_seq(session, &operation)?,
            self.journal_head(session)?,
        )?;
        verify_events(&journal, &operation)?;
        self.verify_head(session, &journal)?;
        self.verify_committed_chain(session, &journal, &|| Ok(()))
    }

    pub(super) fn protected_seq(&self, session_id: Uuid, operation: &Operation) -> Result<u64> {
        let head: Option<u64> = self
            .db
            .query_row(
                "SELECT seq FROM journal_heads WHERE session_id=?1",
                [session_id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(head
            .unwrap_or(0)
            .max(u64::from(operation.state == "completed")))
    }

    pub(super) fn journal_head(&self, session_id: Uuid) -> Result<Option<(u64, String, String)>> {
        Ok(self
            .db
            .query_row(
                "SELECT seq,event_id,digest FROM journal_heads WHERE session_id=?1",
                [session_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    }

    pub(super) fn verify_head(&self, session_id: Uuid, journal: &[JournalEvent]) -> Result<()> {
        let head: Option<(u64, String, String)> = self
            .db
            .query_row(
                "SELECT seq,event_id,digest FROM journal_heads WHERE session_id=?1",
                [session_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((seq, id, digest)) = head {
            let index = usize::try_from(seq.checked_sub(1).context("invalid journal receipt")?)?;
            let event = journal
                .get(index)
                .context("acknowledged journal suffix is missing")?;
            ensure!(
                event.event_id.to_string() == id && event_digest(event)? == digest,
                "acknowledged journal receipt differs from history"
            );
            let protected_title = projected_session_title(&journal[..=index])?;
            ensure!(
                self.find_session(session_id)?
                    .is_some_and(|session| session.title == protected_title),
                "session title projection differs from journal receipt"
            );
        }
        Ok(())
    }

    pub(crate) fn rename_session_title(
        &mut self,
        session: Uuid,
        operation: Uuid,
        expected: &str,
        title: &str,
        created_at: String,
    ) -> std::result::Result<(JournalEvent, bool), RpcError> {
        self.require_active(session)?;
        if expected.len() > 512 * 4 || expected.chars().count() > 512 {
            return Err(RpcError::invalid_params("expected title is too long"));
        }
        let title = normalize_operator_title(title)?;
        let payload = json!({"title":title, "previous_title":expected});
        // A replayed operation keeps the timestamp of the committed event so the
        // idempotent append matches instead of binding a different draft.
        let existing = self.committed_event(operation).map_err(storage_error)?;
        let replayed = existing.is_some();
        let created_at = existing.map_or(created_at, |event| event.created_at);
        match self.append(EventDraft {
            event_id: operation,
            session_id: session,
            kind: TITLE_EVENT.into(),
            created_at,
            payload,
        }) {
            AppendOutcome::Committed(event) => Ok((event, replayed)),
            AppendOutcome::RejectedBeforeWrite(error)
            | AppendOutcome::Indeterminate { error, .. } => Err(error),
        }
    }

    pub(crate) fn automatic_title_pending(
        &self,
        session: Uuid,
    ) -> std::result::Result<bool, RpcError> {
        self.get_session(session)?;
        let operation = self.operation_for_session(session).map_err(storage_error)?;
        let boundary = self
            .boundaries
            .get(&session)
            .ok_or_else(|| storage_error("session has no verified durable boundary"))?;
        Ok(
            operation.is_some_and(|operation| automatic_title_enabled(&operation.event))
                && boundary.title_offset == 0,
        )
    }

    /// Update the derived index and receipt after a verified live append.
    pub(super) fn index_verified(
        &mut self,
        journal: &[JournalEvent],
        update: IndexUpdate,
        path: &Path,
        file: &File,
    ) -> Result<()> {
        let last = journal.last().context("cannot index empty history")?;
        let title = projected_session_title(journal)?;
        let digest = event_digest(last)?;
        let seq: u64 = last.seq.parse()?;
        let session_id = last.session_id.to_string();
        let tx = self.db.transaction()?;
        let to_index = if let IndexUpdate::Append(count) = update {
            let prior: Option<u64> = tx
                .query_row(
                    "SELECT seq FROM journal_heads WHERE session_id=?1",
                    [&session_id],
                    |r| r.get(0),
                )
                .optional()?;
            // Only the suffix written under this append may advance the receipt.
            ensure!(
                prior.is_none_or(|prior| journal.len() as u64 == prior + count as u64),
                "incremental index does not match the appended suffix"
            );
            if prior.is_some() {
                &journal[journal.len() - count..]
            } else {
                journal
            }
        } else {
            tx.execute("DELETE FROM event_index WHERE session_id=?1", [&session_id])?;
            journal
        };
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO event_index(event_id,session_id,seq) VALUES (?1,?2,?3)",
            )?;
            for event in to_index {
                insert.execute(params![event.event_id.to_string(), session_id, event.seq])?;
            }
        }
        write_journal_projection(
            &tx,
            &session_id,
            seq,
            &last.event_id.to_string(),
            &digest,
            Some(title),
        )?;
        commit_append(tx, path, file)
    }
}

fn check_append_replay(
    draft: &EventDraft,
    previous: &JournalEvent,
) -> std::result::Result<(), RpcError> {
    if previous.kind == draft.kind
        && previous.created_at == draft.created_at
        && previous.payload == draft.payload
    {
        Ok(())
    } else {
        Err(RpcError::new(
            CONFLICT,
            "event_id already binds a different draft",
        ))
    }
}

fn confirm_append_file(
    path: &Path,
    file: &File,
    expected: Option<&TranscriptFileVersion>,
) -> std::result::Result<(), RpcError> {
    if visible_append_file(path, file, expected).map_err(storage_error)? {
        Ok(())
    } else {
        Err(RpcError::new(CONFLICT, "journal changed before append"))
    }
}

fn commit_append(tx: Transaction<'_>, path: &Path, file: &File) -> Result<()> {
    ensure!(
        visible_append_file(path, file, None)?,
        "journal changed after append"
    );
    tx.commit()?;
    Ok(())
}

fn visible_append_file(
    path: &Path,
    file: &File,
    expected: Option<&TranscriptFileVersion>,
) -> Result<bool> {
    let visible = transcript_file_version(path)?;
    if expected.is_some() && visible.as_ref() != expected {
        return Ok(false);
    }
    #[cfg(windows)]
    let opened = windows_version(file)?;
    #[cfg(not(windows))]
    let opened = transcript_metadata_version(path, &file.metadata()?)?;
    Ok(opened == visible)
}

fn sync_append(file: &mut File, path: &Path, line: &[u8]) -> Result<()> {
    file.write_all(line)?;
    file.flush()?;
    file.sync_all()?;
    sync_dir(path.parent().context("journal parent missing")?)?;
    Ok(())
}

fn write_journal_projection(
    tx: &Transaction<'_>,
    session: &str,
    seq: u64,
    event_id: &str,
    digest: &str,
    title: Option<&str>,
) -> Result<()> {
    tx.execute("INSERT INTO journal_heads(session_id,seq,event_id,digest) VALUES (?1,?2,?3,?4)
        ON CONFLICT(session_id) DO UPDATE SET seq=excluded.seq,event_id=excluded.event_id,digest=excluded.digest",
        params![session, seq, event_id, digest])?;
    if let Some(title) = title {
        tx.execute(
            "UPDATE sessions SET title=?1 WHERE id=?2 AND title<>?1",
            params![title, session],
        )?;
    }
    Ok(())
}

pub(super) enum IndexUpdate {
    Replace,
    Append(usize),
}

#[cfg(test)]
#[path = "../../tests/unit/storage/observation.rs"]
mod observation_tests;

#[cfg(test)]
#[path = "../../tests/unit/storage/journal_cache.rs"]
mod journal_cache_tests;

#[cfg(test)]
#[path = "../../tests/unit/storage/committed_boundary.rs"]
mod committed_boundary_tests;

#[cfg(all(test, target_os = "linux"))]
#[test]
fn checked_transcript_snapshot_reuses_event_and_revalidates_changed_journal() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&temp.path().join("data"), temp.path()).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "transcript snapshot")
        .unwrap()
        .id;
    let event = store.events(session, 0, 1).unwrap().pop().unwrap().event_id;
    let second = Uuid::new_v4();
    assert!(matches!(
        store.append(EventDraft {
            session_id: session,
            event_id: second,
            kind: "audit.note".into(),
            created_at: now_timestamp(),
            payload: json!({"text":"after selected event"}),
        }),
        AppendOutcome::Committed(_)
    ));
    // Wait out the deliberately conservative coarse-clock guard once.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let (cold, version) = store.transcript_event(session, event).unwrap();
    let (warm, _) = store.transcript_event(session, event).unwrap();
    let cold = cold.unwrap();
    assert!(Arc::ptr_eq(&cold, &warm.unwrap()));
    assert_eq!(
        store
            .transcript_event(session, second)
            .unwrap()
            .0
            .unwrap()
            .event_id,
        second
    );
    let reopened = store.transcript_event(session, event).unwrap().0.unwrap();
    assert_eq!(reopened.event_id, cold.event_id);
    assert_eq!(reopened.payload, cold.payload);
    assert!(!Arc::ptr_eq(&reopened, &cold));
    let path = store.journal_path(session);
    let replacement = path.with_file_name("replacement.jsonl");
    fs::copy(&path, &replacement).unwrap();
    fs::rename(replacement, &path).unwrap();
    assert_eq!(version.verify().unwrap_err().code, CONFLICT);
    assert_eq!(
        store
            .transcript_event(session, event)
            .unwrap()
            .0
            .unwrap()
            .event_id,
        event
    );
    let mut bytes = fs::read(&path).unwrap();
    let suffix = bytes.iter().position(|&byte| byte == b'\n').unwrap() + 1;
    bytes[suffix] = b'[';
    fs::write(path, bytes).unwrap();
    assert_eq!(
        store.transcript_event(session, event).err().unwrap().code,
        STORAGE_ERROR
    );
}
