//! Durable session journals and SQLite-owned M1 business state.
//! Only metadata prepared rows authorize reconstruction of session.created.
//! No recovery path executes effects or restores authorization; Core owns settlement.
use std::collections::{HashMap, HashSet};

use crate::journal::event_impact;
pub use crate::journal::{
    AppendOutcome, ApprovalRecord, AssetRef, ControlFlag, EventDraft, InputOrigin, InputRecord,
    JournalEvent, ModelSelection, QuestionAnswerOutcome, QuestionCloseOutcome, QuestionRecord,
    RunRecord, SessionAction, SessionActionRecord, SessionControls, SessionLifecycle,
    SessionMetadata, VerificationRecord, VerificationResolution,
};
pub use jobs::{
    BackgroundJob, BackgroundJobOutput, BackgroundJobOutputPage, MAX_ACTIVE_JOBS,
    MAX_JOBS_PER_SESSION, MAX_OUTPUT_CHUNKS_PER_PAGE,
};
#[cfg(test)]
pub(crate) use questions::normalize_question_answer;
pub(crate) use questions::validate_question_request;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, ensure};
use chrono::{SecondsFormat, Utc};
use fs2::FileExt;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::wire::{CONFLICT, NOT_FOUND, RpcError, STORAGE_ERROR};

// Journal format is independent of SQLite migrations; v1/v2 events stay unchanged.
pub const SCHEMA_VERSION: u32 = 2;
pub const DATABASE_SCHEMA_VERSION: u32 = 39;
/// v36 durable member delivery queue. A row exists only for an already persisted
/// leader/operator message addressed to a worker; binding to a run and injection
/// into a request are separate facts.
pub(crate) const TEAM_MEMBER_DELIVERIES_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS team_member_deliveries (
    message_id TEXT PRIMARY KEY NOT NULL REFERENCES team_messages(id),
    run_id TEXT REFERENCES team_member_runs(id),
    injected_at TEXT,
    CHECK (injected_at IS NULL OR run_id IS NOT NULL)
);
CREATE INDEX IF NOT EXISTS team_member_deliveries_run
    ON team_member_deliveries(run_id, injected_at);
CREATE INDEX IF NOT EXISTS team_member_deliveries_pending
    ON team_member_deliveries(message_id) WHERE run_id IS NULL;
CREATE TABLE IF NOT EXISTS team_leader_message_wakes (
    message_id TEXT PRIMARY KEY NOT NULL REFERENCES team_messages(id),
    stop_revision INTEGER NOT NULL CHECK (stop_revision > 0)
);
";
mod blackboard;
mod fork;

#[derive(Clone, Debug, Default)]
pub struct VersionedControls {
    pub revision: u64,
    pub controls: SessionControls,
}
const MAX_ASSET_BYTES: usize = 16 * 1024 * 1024;
const MAX_INPUT_BYTES: usize = 128 * 1024;
pub(crate) const MAX_LINE_BYTES: usize = 1_048_576;
const MAX_EVENTS: usize = 1000;
const DATABASE_NAME: &str = "storage.sqlite3";
mod assets;
mod mapped_file;
pub(crate) use business::AttachmentPersistError;
#[cfg(target_os = "linux")]
mod asset_gc;
mod workspace_identity;
#[cfg(target_os = "linux")]
mod workspace_offline;
#[cfg(target_os = "linux")]
mod workspace_relocation;
#[cfg(target_os = "linux")]
mod workspace_selection;

/// Explicit offline selection; creating an identity never reuses archived history.
#[derive(Clone, Copy)]
pub enum WorkspaceIdentityAction<'a> {
    New(&'a Path),
    Select(Uuid),
}
pub fn manage_workspace_identities(
    data_dir: &Path,
    action: Option<WorkspaceIdentityAction<'_>>,
    expected_plan: Option<&str>,
) -> Result<Value> {
    #[cfg(target_os = "linux")]
    return workspace_selection::run(data_dir, action, expected_plan);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (data_dir, action, expected_plan);
        anyhow::bail!("offline workspace identity selection is currently supported on Linux only")
    }
}

/// Offline inventory or an explicit UUID-preserving path binding change.
pub fn relocate_workspace(
    data_dir: &Path,
    target: Option<(Uuid, &Path)>,
    expected_plan: Option<&str>,
) -> Result<Value> {
    #[cfg(target_os = "linux")]
    return workspace_relocation::run(data_dir, target, expected_plan);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (data_dir, target, expected_plan);
        anyhow::bail!("offline workspace relocation is currently supported on Linux only")
    }
}

/// Lightweight offline orphan asset garbage collector; never available on a running Store.
pub fn maintain_assets(data_dir: &Path, apply: bool) -> Result<Value> {
    #[cfg(target_os = "linux")]
    return asset_gc::run(data_dir, apply);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (data_dir, apply);
        anyhow::bail!("offline asset maintenance is currently supported on Linux only")
    }
}
mod budget;
mod business;
pub(crate) use business::InputConsumption;
mod jobs;
mod journal;
pub(crate) use journal::RecoveryVersion;
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TranscriptCursor {
    After(u64),
    Earlier(Option<u64>),
}

mod lifecycle;
pub(crate) mod workspace_note;
mod workspaces;
pub(crate) use workspaces::WorkspaceActionArgs;
mod open;
mod plan;
mod questions;
mod recall;
mod session_search;
pub(crate) use session_search::ListSessionPage;
#[cfg(any(target_os = "linux", windows))]
pub(crate) use session_search::read_workbench_session_page;
mod session_artifacts;
pub(crate) use session_artifacts::{TranscriptTools, transcript_artifacts};
mod history_index;
mod session_history;
pub(crate) use session_history::{ReadSessionEvent, SearchSession, SearchWorkspace};
mod team;
pub(crate) mod team_observation;

fn default_interactive() -> bool {
    true
}
fn is_interactive(value: &bool) -> bool {
    *value
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub title: String,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    /// Creation-time interaction contract. Old records omit this and remain interactive.
    #[serde(
        default = "default_interactive",
        skip_serializing_if = "is_interactive"
    )]
    pub interactive: bool,
}

/// Releases our open-file-description lock even if a concurrent fork/dup still
/// holds another descriptor. Storage declares its SQLite connection first, so
/// connection teardown completes before this guard unlocks.
struct InstanceLock(File);
impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

/// Startup-only, per-workspace limits for decoded history and its temporary mapping.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageSettings {
    /// Accounted heap budget. Zero disables both cache tiers.
    pub journal_cache_max_bytes: usize,
    /// Logical capacity of a single, lazily created file mapping.
    pub journal_map_max_bytes: u64,
}

impl Default for StorageSettings {
    fn default() -> Self {
        Self {
            journal_cache_max_bytes: 64 * 1024 * 1024,
            journal_map_max_bytes: 4 * 1024 * 1024 * 1024,
        }
    }
}

/// Owns an exclusive instance lock until drop. No async or internal executor.
pub struct Storage {
    // Drop the connection before releasing the instance lock.
    db: Connection,
    _lock: InstanceLock,
    data_dir: PathBuf,
    workspace_id: Uuid,
    workspace_gate: Arc<crate::workspace_gate::WorkspaceGate>,
    #[cfg(any(target_os = "linux", windows))]
    workspace_root: Option<workspaces::RootBinding>,
    poisoned: Arc<AtomicBool>,
    asset_pages: Arc<assets::AssetPages>,
    // Constant-size durable boundary per session: how many events this Store
    // committed, the acknowledged head and a rolling digest over every one of
    // them. Never persisted on purpose (see journal::CommittedBoundary).
    boundaries: HashMap<Uuid, journal::CommittedBoundary>,
    // Bounded recent bodies for identity lookups; never an authority.
    recent: std::cell::RefCell<journal::RecentEvents>,
    // Entry-count and accounted-byte bounded journals that passed a
    // full physical verification. Entries are keyed by the file generation and
    // the durable receipt, and are only extended by this Store's own appends.
    journal_cache: Vec<journal::CachedJournal>,
    published_assets: std::collections::VecDeque<(String, journal::TranscriptFileVersion)>,
    live_index: Option<journal::LiveIndex>,
    pub(crate) live_checkpoint: Option<crate::projection::LiveCheckpoint>,
    journal_cache_max_bytes: usize,
    journal_map_max_bytes: u64,
    // Route ordinary appends through streaming after the decoded prefix exceeded the cache.
    oversized_journal: Option<(Uuid, u64)>,
    verified_large_append: Option<journal::VerifiedLargeAppend>,
    checked_frames: std::cell::RefCell<CheckedFrames>,
    #[cfg(test)]
    journal_full_scans: u64,
    #[cfg(test)]
    journal_cache_measured_events: u64,
    transcript_boundaries: std::collections::VecDeque<journal::CheckedTranscriptBoundary>,
    transcript_pages: std::collections::VecDeque<journal::CheckedTranscriptPage>,
    event_window: Option<journal::CheckedEventWindow>,
    // Derived visible text only; never persisted or used to admit a read.
    history_index: history_index::HistoryIndex,
}

#[derive(Debug)]
struct Operation {
    id: Uuid,
    workspace_id: Uuid,
    digest: String,
    session_id: Uuid,
    event_id: Uuid,
    state: String,
    event: JournalEvent,
}

impl Storage {
    /// Process-local fail-closed guard shared by every consumer of this Store.
    /// Callers may publish failure, but must never clear it or reconstruct it from metadata.
    /// A new guard is created only by open(), which must finish recovery before returning.
    pub fn poison_flag(&self) -> Arc<AtomicBool> {
        self.poisoned.clone()
    }

    pub(crate) fn workspace_gate(&self) -> Arc<crate::workspace_gate::WorkspaceGate> {
        self.workspace_gate.clone()
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    /// The opened database is migrated before use, but readiness still reads
    /// the authoritative header rather than assuming a newer compile-time
    /// constant when an older/partial file is attached by a test or tool.
    /// A header read failure is never evidence for the newest capability.
    pub fn schema_version(&self) -> u32 {
        self.try_schema_version().unwrap_or(0)
    }

    fn try_schema_version(&self) -> rusqlite::Result<u32> {
        self.db
            .pragma_query_value(None, "user_version", |row| row.get(0))
    }

    /// Test-only real SQLite error: deny reads of the schema header while
    /// leaving ordinary workspace queries available.
    #[cfg(test)]
    pub(crate) fn deny_schema_version_pragma(&self) {
        use std::ffi::{CStr, c_char, c_int, c_void};
        unsafe extern "C" fn authorizer(
            _context: *mut c_void,
            action: c_int,
            arg1: *const c_char,
            _arg2: *const c_char,
            _arg3: *const c_char,
            _arg4: *const c_char,
        ) -> c_int {
            if action == rusqlite::ffi::SQLITE_PRAGMA
                && !arg1.is_null()
                && unsafe { CStr::from_ptr(arg1) }.to_bytes() == b"user_version"
            {
                return rusqlite::ffi::SQLITE_DENY;
            }
            rusqlite::ffi::SQLITE_OK
        }
        // The hooks feature is intentionally not enabled by production; this
        // raw SQLite authorizer is test-only and drives the real PRAGMA error.
        unsafe {
            rusqlite::ffi::sqlite3_set_authorizer(
                self.db.handle(),
                Some(authorizer),
                std::ptr::null_mut(),
            );
        }
    }

    pub(crate) fn transaction_immediate(&mut self) -> rusqlite::Result<Transaction<'_>> {
        self.db
            .transaction_with_behavior(TransactionBehavior::Immediate)
    }

    pub fn list_sessions(&self) -> std::result::Result<Vec<SessionInfo>, RpcError> {
        self.check_healthy()?;
        self.list_sessions_lifecycle(Some(SessionLifecycle::Active))
    }

    pub fn get_session(&self, id: Uuid) -> std::result::Result<SessionInfo, RpcError> {
        self.session_in_workspace(id, self.workspace_id)
    }

    // Explicit internal scope; public session APIs keep the opened workspace.
    pub(super) fn session_in_workspace(
        &self,
        id: Uuid,
        workspace: Uuid,
    ) -> std::result::Result<SessionInfo, RpcError> {
        self.check_healthy()?;
        self.find_session(id)
            .map_err(storage_error)?
            .filter(|session| !workspace.is_nil() && session.workspace_id == workspace)
            .ok_or_else(|| RpcError::new(NOT_FOUND, "session not found"))
    }

    /// Preserve the first creation's optional model choice across default changes.
    pub fn creation_selection_for_operation(
        &self,
        operation_id: Uuid,
    ) -> std::result::Result<Option<Option<ModelSelection>>, RpcError> {
        self.check_healthy()?;
        self.check_retired_operation(operation_id)?;
        let Some(operation) = self.find_operation(operation_id).map_err(storage_error)? else {
            return Ok(None);
        };
        if operation.workspace_id != self.workspace_id {
            return Err(RpcError::new(
                CONFLICT,
                "creation operation belongs to another workspace",
            ));
        }
        let selection = operation
            .event
            .payload
            .get("selection")
            .filter(|value| !value.is_null())
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|_| RpcError::new(STORAGE_ERROR, "invalid frozen creation selection"))?;
        Ok(Some(selection))
    }

    pub fn create_session(
        &mut self,
        operation_id: Uuid,
        title: &str,
    ) -> std::result::Result<SessionInfo, RpcError> {
        self.create_session_with_selection(operation_id, title, None)
    }

    pub fn create_session_with_selection(
        &mut self,
        operation_id: Uuid,
        title: &str,
        selection: Option<ModelSelection>,
    ) -> std::result::Result<SessionInfo, RpcError> {
        self.create_session_with_options(operation_id, title, selection, true)
    }

    pub fn create_session_with_options(
        &mut self,
        operation_id: Uuid,
        title: &str,
        selection: Option<ModelSelection>,
        interactive: bool,
    ) -> std::result::Result<SessionInfo, RpcError> {
        self.create_session_with_title_input(operation_id, Some(title), selection, interactive)
    }

    pub fn create_session_with_title_input(
        &mut self,
        operation_id: Uuid,
        title: Option<&str>,
        selection: Option<ModelSelection>,
        interactive: bool,
    ) -> std::result::Result<SessionInfo, RpcError> {
        self.create_session_with_defaults(operation_id, title, selection, interactive, false, false)
    }

    pub(crate) fn create_session_with_defaults(
        &mut self,
        operation_id: Uuid,
        title: Option<&str>,
        selection: Option<ModelSelection>,
        interactive: bool,
        team_enabled: bool,
        blackboard_enabled: bool,
    ) -> std::result::Result<SessionInfo, RpcError> {
        if self.is_poisoned() {
            return Err(operation_error(
                operation_id,
                "unknown",
                "storage requires restart and recovery",
            ));
        }
        let automatic_title = title.is_none() && interactive;
        let title = normalized_title(title.unwrap_or_default())?;
        if let Some(selection) = &selection {
            validate_selection(selection)?;
        }
        let digest = creation_digest(self.workspace_id, &title, selection.as_ref())
            .map_err(|error| operation_error(operation_id, "not_committed", error))?;
        let previous = self
            .find_operation(operation_id)
            .map_err(|error| operation_error(operation_id, "unknown", error))?;
        if let Some(operation) = previous {
            let stored_interactive = operation.event.payload["session"]["interactive"]
                .as_bool()
                .unwrap_or(true);
            if stored_interactive != interactive {
                return Err(RpcError::new(
                    CONFLICT,
                    "operation_id was used with a different interaction mode",
                ));
            }
            if operation.event.payload.get("fork").is_some()
                || operation.digest != digest
                || operation.workspace_id != self.workspace_id
                // Older operations did not distinguish omitted and explicit
                // default-valued titles; retry them without opting them in.
                || operation.event.payload["automatic_title"].as_bool()
                    .is_some_and(|stored| stored != automatic_title)
            {
                return Err(RpcError::new(
                    CONFLICT,
                    "operation_id was used with different semantic parameters",
                )
                .with_data(json!({"operation_id": operation_id})));
            }
            return match self.finish_operation(&operation) {
                Ok(session) => Ok(session),
                Err(error) => {
                    self.poisoned.store(true, Ordering::Release);
                    Err(operation_error(
                        operation_id,
                        "prepared_or_committed",
                        error,
                    ))
                }
            };
        }
        self.check_noncreation_operation(operation_id)?;
        self.require_workspace_active()?;
        let (session, operation) = self.new_session_operation(
            operation_id,
            title,
            selection,
            interactive,
            automatic_title,
            digest,
        )?;
        // Even a failed COMMIT can have an uncertain durable outcome.
        if let Err(error) = self.prepare(&session, &operation, team_enabled, blackboard_enabled) {
            self.poisoned.store(true, Ordering::Release);
            return Err(operation_error(operation_id, "unknown", error));
        }
        match self.finish_operation(&operation) {
            Ok(session) => Ok(session),
            Err(error) => {
                self.poisoned.store(true, Ordering::Release);
                Err(operation_error(
                    operation_id,
                    "prepared_or_committed",
                    error,
                ))
            }
        }
    }

    fn new_session_operation(
        &mut self,
        operation_id: Uuid,
        title: String,
        selection: Option<ModelSelection>,
        interactive: bool,
        automatic_title: bool,
        digest: String,
    ) -> std::result::Result<(SessionInfo, Operation), RpcError> {
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
        let session = SessionInfo {
            id: Uuid::new_v4(),
            workspace_id: self.workspace_id,
            title,
            status: "idle".into(),
            created_at: now.clone(),
            updated_at: now.clone(),
            interactive,
        };
        let mut event = JournalEvent {
            schema_version: SCHEMA_VERSION,
            event_id: Uuid::new_v4(),
            session_id: session.id,
            seq: "1".into(),
            kind: "session.created".into(),
            created_at: now,
            // Frozen at creation so even an old, never-used session stays on V1.
            // This additive journal marker does not alter creation idempotency.
            payload: json!({"operation_id": operation_id, "session": session,
                "tool_description_version": 2}),
            checksum: None,
        };
        if let Some(selection) = &selection {
            event.payload["selection"] = serde_json::to_value(selection).map_err(storage_error)?;
        }
        // A fork also starts a new session. A creation retry, in contrast,
        // reuses the original operation without reading the mutable note.
        let note = self.read_workspace_note()?;
        if !note.trim().is_empty() {
            event.payload["workspace_note_asset"] = json!(self.put_asset(note.as_bytes())?);
        }
        if automatic_title {
            event.payload["automatic_title"] = json!(true);
        } else if interactive && session.title == "Untitled" {
            event.payload["automatic_title"] = json!(false);
        }
        event.checksum = Some(
            event_digest(&event)
                .map_err(|error| operation_error(operation_id, "not_committed", error))?,
        );
        let operation = Operation {
            id: operation_id,
            workspace_id: self.workspace_id,
            digest,
            session_id: session.id,
            event_id: event.event_id,
            state: "prepared".into(),
            event,
        };
        Ok((session, operation))
    }

    fn business_result<T>(
        &mut self,
        result: std::result::Result<T, RpcError>,
    ) -> std::result::Result<T, RpcError> {
        if result
            .as_ref()
            .is_err_and(|error| error.code == STORAGE_ERROR)
        {
            self.poisoned.store(true, Ordering::Release);
        }
        result
    }

    fn check_healthy(&self) -> std::result::Result<(), RpcError> {
        if self.is_poisoned() {
            Err(
                RpcError::new(STORAGE_ERROR, "storage requires restart and recovery")
                    .with_data(json!({"certainty": "unknown"})),
            )
        } else {
            Ok(())
        }
    }

    fn journal_path(&self, id: Uuid) -> PathBuf {
        self.data_dir
            .join("sessions")
            .join(id.to_string())
            .join("events.jsonl")
    }

    fn list_workspace_sessions(&self) -> Result<Vec<SessionInfo>> {
        let mut statement = self.db.prepare(
            "SELECT id, workspace_id, title, status, created_at, updated_at, interactive
             FROM sessions WHERE workspace_id=?1 ORDER BY created_at, id",
        )?;
        let rows = statement.query_map([self.workspace_id.to_string()], session_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn find_session(&self, id: Uuid) -> Result<Option<SessionInfo>> {
        Ok(self.db.query_row(
            "SELECT id, workspace_id, title, status, created_at, updated_at, interactive FROM sessions WHERE id=?1",
            [id.to_string()], session_row,
        ).optional()?)
    }

    fn find_operation(&self, id: Uuid) -> Result<Option<Operation>> {
        Ok(self
            .db
            .query_row(
                "SELECT operation_id, workspace_id, digest, session_id, event_id, state, event_json
             FROM operations WHERE operation_id=?1",
                [id.to_string()],
                operation_row,
            )
            .optional()?)
    }

    fn operation_for_session(&self, id: Uuid) -> Result<Option<Operation>> {
        Ok(self
            .db
            .query_row(
                "SELECT operation_id, workspace_id, digest, session_id, event_id, state, event_json
             FROM operations WHERE session_id=?1",
                [id.to_string()],
                operation_row,
            )
            .optional()?)
    }

    fn prepare(
        &self,
        session: &SessionInfo,
        operation: &Operation,
        team_enabled: bool,
        blackboard_enabled: bool,
    ) -> Result<()> {
        self.prepare_transaction(session, operation, team_enabled, blackboard_enabled)?
            .commit()?;
        Ok(())
    }

    fn prepare_transaction(
        &self,
        session: &SessionInfo,
        operation: &Operation,
        team_enabled: bool,
        blackboard_enabled: bool,
    ) -> Result<Transaction<'_>> {
        let event_json = serde_json::to_string(&operation.event)?;
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO sessions(id, workspace_id, title, status, created_at, updated_at, interactive)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                session.id.to_string(),
                session.workspace_id.to_string(),
                session.title,
                session.status,
                session.created_at,
                session.updated_at,
                session.interactive
            ],
        )?;
        // Initial modes commit with the creation operation. Recovery and
        // idempotent retries never reapply them to the mutable session switches.
        if team_enabled {
            tx.execute(
                "INSERT INTO session_team_modes(session_id,enabled) VALUES (?1,1)",
                [session.id.to_string()],
            )?;
        }
        if blackboard_enabled {
            tx.execute(
                "INSERT INTO session_blackboard_modes(session_id,enabled) VALUES (?1,1)",
                [session.id.to_string()],
            )?;
        }
        let selection = creation_selection(&operation.event)?;
        tx.execute(
            "INSERT INTO session_metadata(session_id,selection_json) VALUES (?1,?2)",
            params![
                session.id.to_string(),
                selection.as_ref().map(serde_json::to_string).transpose()?
            ],
        )?;
        tx.execute(
            "INSERT INTO operations(operation_id, workspace_id, digest, session_id, event_id, state, event_json)
             VALUES (?1, ?2, ?3, ?4, ?5, 'prepared', ?6)",
            params![operation.id.to_string(), operation.workspace_id.to_string(), operation.digest,
                operation.session_id.to_string(), operation.event_id.to_string(), event_json],
        )?;
        Ok(tx)
    }

    fn finish_operation(&mut self, operation: &Operation) -> Result<SessionInfo> {
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let boundary = self.finish_operation_journal(operation, &tx, &self.boundaries, None)?;
        tx.commit()?;
        self.boundaries.insert(operation.session_id, boundary);
        Ok(serde_json::from_value(
            operation.event.payload["session"].clone(),
        )?)
    }

    fn reconcile(&mut self) -> Result<()> {
        self.history_index.clear();
        ensure!(!self.db.query_row("SELECT EXISTS(SELECT 1 FROM sessions s JOIN session_retirements r ON r.session_id=s.id)",[],|r|r.get::<_,bool>(0))?, "retired session reappeared in live state");
        self.db.execute_batch(
            "CREATE TABLE IF NOT EXISTS event_index (
                event_id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                seq TEXT NOT NULL, UNIQUE(session_id,seq));",
        )?;
        // Preparing these conflict targets verifies the uniqueness constraints
        // used by the streaming check without modifying any existing index row.
        self.db
            .prepare(
                "INSERT INTO event_index(event_id,session_id,seq) VALUES (?1,?2,?3)
            ON CONFLICT(event_id) DO NOTHING ON CONFLICT(session_id,seq) DO NOTHING",
            )
            .context("event index requires unique event and session/sequence keys")?;
        // Only the derived index may have disposable orphans. All authoritative
        // FK violations still prevent opening, even if cache rows are also bad.
        let orphaned_index = {
            let mut check = self.db.prepare("PRAGMA foreign_key_check")?;
            let mut violations = check.query([])?;
            let mut orphaned_index = false;
            while let Some(row) = violations.next()? {
                ensure!(
                    row.get::<_, String>(0)? == "event_index",
                    "database foreign key violation"
                );
                orphaned_index = true;
            }
            orphaned_index
        };
        if orphaned_index {
            self.db.execute(
                "DELETE FROM event_index WHERE NOT EXISTS (
                     SELECT 1 FROM sessions WHERE sessions.id=event_index.session_id
                 )",
                [],
            )?;
        }
        let sessions = {
            let mut statement = self.db.prepare(
                "SELECT id, workspace_id, title, status, created_at, updated_at, interactive FROM sessions ORDER BY id"
            )?;
            let rows = statement.query_map([], session_row)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let operation_count: i64 =
            self.db
                .query_row("SELECT count(*) FROM operations", [], |r| r.get(0))?;
        ensure!(
            usize::try_from(operation_count)? == sessions.len(),
            "session/operation cardinality mismatch"
        );
        // The global primary key proves uniqueness of matching physical records
        // while ownership of already-checked sessions stays fixed on this connection.
        let tx = Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let mut verified = HashMap::new();
        let mut audits = self.startup_audit_events()?;
        for session in sessions {
            let operation = self
                .operation_for_session(session.id)?
                .context("session has no creation operation")?;
            let boundary =
                self.finish_operation_journal(&operation, &tx, &verified, Some(&mut audits))?;
            verified.insert(session.id, boundary);
        }
        tx.commit()?;
        self.boundaries = verified;
        self.reconcile_business_audits(audits)?;
        self.recover_background_jobs()?;
        Ok(())
    }
}

// These rows alone authorize reconstruction of management audits, never effects.
struct BusinessAudit {
    operation_id: Uuid,
    workspace_id: Uuid,
    session_id: Uuid,
    kind: String,
    call_id: Option<Uuid>,
    event_id: Uuid,
    result_json: String,
    draft_json: String,
    state: String,
}

fn decode_business<T: serde::de::DeserializeOwned>(text: &str) -> std::result::Result<T, RpcError> {
    serde_json::from_str(text).map_err(|_| storage_error("invalid persisted business record"))
}

fn validate_selection(selection: &ModelSelection) -> std::result::Result<(), RpcError> {
    for id in [&selection.provider_id, &selection.model_id] {
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        {
            return Err(RpcError::invalid_params(
                "model/provider IDs must be 1..128 ASCII alphanumeric, underscore, dot or dash",
            ));
        }
    }
    Ok(())
}

/// Validate the additive title policy marker without changing unmarked history.
pub(crate) fn tool_description_version(payload: &Value) -> Result<Option<u64>> {
    match payload.get("tool_description_version") {
        None => Ok(None),
        Some(value) => match value.as_u64() {
            Some(version @ 0..=2) => Ok(Some(version)),
            _ => anyhow::bail!("unsupported tool description version"),
        },
    }
}

fn creation_selection(event: &JournalEvent) -> Result<Option<ModelSelection>> {
    match event.payload.get("selection") {
        None => Ok(None),
        Some(value) => {
            let selection: ModelSelection = serde_json::from_value(value.clone())
                .map_err(|_| anyhow::anyhow!("invalid frozen creation selection"))?;
            validate_selection(&selection)?;
            Ok(Some(selection))
        }
    }
}

fn creation_digest(
    workspace: Uuid,
    title: &str,
    selection: Option<&ModelSelection>,
) -> Result<String> {
    match selection {
        None => semantic_digest(workspace, title),
        Some(selection) => {
            value_digest(&json!({"method":"session.create", "workspace_id":workspace,
            "title":title, "selection":selection}))
        }
    }
}

fn lifecycle_name(lifecycle: SessionLifecycle) -> &'static str {
    match lifecycle {
        SessionLifecycle::Active => "active",
        SessionLifecycle::Archived => "archived",
        SessionLifecycle::Deleted => "deleted",
    }
}

fn permission_mode_name(mode: crate::permission::PermissionMode) -> &'static str {
    use crate::permission::PermissionMode;
    match mode {
        PermissionMode::ReadOnly => "read-only",
        PermissionMode::WorkspaceWrite => "workspace-write",
        PermissionMode::DangerFullAccess => "danger-full-access",
    }
}

fn action_kind(action: &SessionAction) -> &'static str {
    match action {
        SessionAction::Archive => "session.archived",
        SessionAction::Delete => "session.deleted",
        SessionAction::Restore => "session.restored",
        SessionAction::SelectModel { .. }
        | SessionAction::SetPrompt { .. }
        | SessionAction::SetThinkingLevel { .. } => "session.settings.changed",
        SessionAction::SetPermissionMode { .. } => "session.permission.changed",
    }
}

pub(crate) fn check_thinking_revision(
    metadata: &SessionMetadata,
    expected: Option<u64>,
) -> std::result::Result<(), RpcError> {
    if expected != Some(metadata.revision) {
        return Err(RpcError::new(
            CONFLICT,
            "session settings changed; reload the current model and thinking level",
        )
        .with_data(
            json!({"code":"session_settings_revision_conflict","revision":metadata.revision}),
        ));
    }
    Ok(())
}

fn check_permission_revision(
    metadata: &SessionMetadata,
    expected: u64,
) -> std::result::Result<(), RpcError> {
    if expected != metadata.revision {
        return Err(RpcError::new(
            CONFLICT,
            "session settings changed; reload the current session permission",
        )
        .with_data(
            json!({"code":"session_permission_revision_conflict","revision":metadata.revision}),
        ));
    }
    Ok(())
}

fn validate_action(action: &SessionAction) -> std::result::Result<(), RpcError> {
    match action {
        SessionAction::SelectModel { selection } => validate_selection(selection),
        SessionAction::SetPermissionMode {
            mode: crate::permission::PermissionMode::DangerFullAccess,
            confirm_dangerous: false,
            ..
        } => Err(
            RpcError::invalid_params("danger-full-access requires explicit confirmation")
                .with_data(json!({"code":"dangerous_permission_confirmation_required"})),
        ),
        SessionAction::SetThinkingLevel {
            level: Some(level), ..
        } if !crate::providers::catalog::valid_id(level) => {
            Err(RpcError::invalid_params("invalid thinking level"))
        }
        SessionAction::SetPrompt {
            prompt: Some(prompt),
            ..
        } if prompt.len() > MAX_INPUT_BYTES => {
            Err(RpcError::invalid_params("system prompt exceeds 128 KiB"))
        }
        SessionAction::SetPrompt {
            prompt: None,
            mode: crate::prompts::PromptMode::Append,
        } => Err(RpcError::invalid_params(
            "append mode requires session prompt text",
        )),
        _ => Ok(()),
    }
}

fn action_draft(record: &SessionActionRecord) -> EventDraft {
    let action_type = match &record.action {
        SessionAction::Archive => "archive",
        SessionAction::Delete => "delete",
        SessionAction::Restore => "restore",
        SessionAction::SelectModel { .. } => "select_model",
        SessionAction::SetPrompt { .. } => "set_prompt",
        SessionAction::SetThinkingLevel { .. } => "set_thinking_level",
        SessionAction::SetPermissionMode { .. } => "set_permission_mode",
    };
    // Values live once in metadata; duplicating a maximum-size escaped prompt
    // in both action and metadata could exceed the journal line limit.
    EventDraft {
        event_id: record.event_id,
        session_id: record.session_id,
        kind: action_kind(&record.action).into(),
        created_at: record.created_at.clone(),
        payload: json!({"operation_id":record.operation_id,"action":{"type":action_type},"metadata":record.metadata}),
    }
}

fn verification_draft(record: &VerificationRecord) -> EventDraft {
    EventDraft {
        event_id: record.event_id,
        session_id: record.session_id,
        kind: "tool.late_evidence".into(),
        created_at: record.created_at.clone(),
        payload: json!({"origin":"operator_verification","verification":record,
            "call_id":record.call_id,"primary_event_id":record.primary_event_id,
            "primary_result_event_id":record.primary_event_id}),
    }
}

fn verification_content(record: &VerificationRecord) -> String {
    let resolution = match record.resolution {
        VerificationResolution::ConfirmedNotExecuted => "confirmed_not_executed",
        VerificationResolution::ConfirmedCompleted => "confirmed_completed",
        VerificationResolution::AcknowledgedUnknown => {
            return format!(
                "Harness-recorded operator acknowledgement (not an original user message).\nCall: {}\nPrimary event: {}\nResolution: acknowledged_unknown\nThe original outcome and effects remain unknown. Do not replay this call or assume it succeeded or had no effects. Continue with independent work; if this result matters, first verify the external state without replay or ask the user.\nOperator acknowledgement:\n{}",
                record.call_id, record.primary_event_id, record.evidence
            );
        }
    };
    format!(
        "Harness-recorded operator verification (not an original user message).\nCall: {}\nPrimary event: {}\nResolution: {}\nOperator evidence (verbatim):\n{}",
        record.call_id, record.primary_event_id, resolution, record.evidence
    )
}

/// Canonicalize object key ordering recursively, independent of serde_json map features.
fn canonical_value(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut entries: Vec<_> = object.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key.clone(), canonical_value(value)))
                    .collect(),
            )
        }
        Value::Array(values) => Value::Array(values.iter().map(canonical_value).collect()),
        _ => value.clone(),
    }
}

fn value_digest(value: &Value) -> Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&canonical_value(value))?)
    ))
}

/// Borrow payload values while applying the existing recursive key order.
struct CanonicalEventValue<'a>(&'a Value);

impl Serialize for CanonicalEventValue<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};

        match self.0 {
            Value::Object(object) => {
                let mut map = serializer.serialize_map(Some(object.len()))?;
                if object.keys().is_sorted() {
                    for (key, value) in object {
                        map.serialize_entry(key, &Self(value))?;
                    }
                } else {
                    // serde_json's preserve_order feature may be enabled by a
                    // dependency. Sort borrowed entries, not the payload tree.
                    let mut entries: Vec<_> = object.iter().collect();
                    entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
                    for (key, value) in entries {
                        map.serialize_entry(key, &Self(value))?;
                    }
                }
                map.end()
            }
            Value::Array(values) => {
                let mut seq = serializer.serialize_seq(Some(values.len()))?;
                for value in values {
                    seq.serialize_element(&Self(value))?;
                }
                seq.end()
            }
            value => value.serialize(serializer),
        }
    }
}

fn encode_unsigned_event(event: &JournalEvent, buffer: &mut Vec<u8>) -> Result<()> {
    // Field order is lexicographic, as in canonical_value. No checksum field
    // for either schema version; use the same serde_json formatter for leaves.
    #[derive(Serialize)]
    struct UnsignedEvent<'a> {
        created_at: &'a str,
        event_id: &'a Uuid,
        payload: CanonicalEventValue<'a>,
        schema_version: u32,
        seq: &'a str,
        session_id: &'a Uuid,
        #[serde(rename = "type")]
        kind: &'a str,
    }

    buffer.clear();
    serde_json::to_writer(
        buffer,
        &UnsignedEvent {
            created_at: &event.created_at,
            event_id: &event.event_id,
            payload: CanonicalEventValue(&event.payload),
            schema_version: event.schema_version,
            seq: &event.seq,
            session_id: &event.session_id,
            kind: &event.kind,
        },
    )?;
    Ok(())
}

fn event_digest_into(event: &JournalEvent, buffer: &mut Vec<u8>) -> Result<String> {
    encode_unsigned_event(event, buffer)?;
    Ok(format!("{:x}", Sha256::digest(buffer.as_slice())))
}

fn event_digest(event: &JournalEvent) -> Result<String> {
    event_digest_into(event, &mut Vec::new())
}

fn validate_event(event: &JournalEvent, digest_buffer: &mut Vec<u8>) -> Result<()> {
    ensure!(
        !event.event_id.is_nil() && !event.session_id.is_nil(),
        "nil event identity"
    );
    chrono::DateTime::parse_from_rfc3339(&event.created_at)?;
    ensure!(event.payload.is_object(), "event payload must be an object");
    match event.schema_version {
        1 => ensure!(
            event.kind == "session.created" && event.seq == "1" && event.checksum.is_none(),
            "unsupported v1 event"
        ),
        2 => {
            ensure!(
                event_impact(&event.kind).is_some()
                    || (event.kind == "session.created" && event.seq == "1"),
                "unknown event impact"
            );
            ensure!(
                event.checksum.as_deref()
                    == Some(event_digest_into(event, digest_buffer)?.as_str()),
                "event checksum mismatch"
            );
        }
        _ => anyhow::bail!("unsupported event schema"),
    }
    Ok(())
}

fn normalized_title(title: &str) -> std::result::Result<String, RpcError> {
    if title.chars().count() > 512 {
        return Err(RpcError::invalid_params(
            "title must contain at most 512 characters",
        ));
    }
    let title = title.trim();
    Ok(if title.is_empty() {
        "Untitled".into()
    } else {
        title.into()
    })
}

fn semantic_digest(workspace_id: Uuid, title: &str) -> Result<String> {
    // Struct field order fixes the serialization independently of JSON map features.
    #[derive(Serialize)]
    struct Semantics<'a> {
        method: &'static str,
        workspace_id: Uuid,
        title: &'a str,
    }
    let bytes = serde_json::to_vec(&Semantics {
        method: "session.create",
        workspace_id,
        title,
    })?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

pub(crate) const TITLE_EVENT: &str = "session.title.updated";
pub(crate) const TITLE_MAX_CHARS: usize = 80;

fn automatic_title_enabled(creation: &JournalEvent) -> bool {
    creation.payload["automatic_title"] == true
}

pub(crate) fn validate_title_provenance(
    creation: &JournalEvent,
    frozen: &SessionInfo,
) -> Result<()> {
    if let Some(marker) = creation.payload.get("automatic_title") {
        ensure!(
            creation.schema_version == 2
                && marker.is_boolean()
                && frozen.interactive
                && frozen.title == "Untitled",
            "invalid automatic title provenance"
        );
    }
    Ok(())
}

pub(crate) fn normalize_automatic_title(raw: &str) -> Option<String> {
    normalize_historical_automatic_title(raw).filter(|title| title != "Untitled")
}

// Existing journal events predate the reserved-placeholder rule.
fn normalize_historical_automatic_title(raw: &str) -> Option<String> {
    if raw.len() > TITLE_MAX_CHARS * 4
        || raw.chars().count() > TITLE_MAX_CHARS
        || raw.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return None;
    }
    let title = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    (!title.is_empty()
        && title
            .chars()
            .any(|c| !matches!(c, '\u{200b}'..='\u{200f}' | '\u{feff}')))
    .then_some(title)
}

fn normalize_operator_title(raw: &str) -> std::result::Result<String, RpcError> {
    if raw.trim().is_empty()
        || raw.chars().any(|c| {
            c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return Err(RpcError::invalid_params(
            "title must be a non-empty single line",
        ));
    }
    normalized_title(raw)
}

fn title_update<'a>(
    payload: &'a Value,
    current: &str,
    automatic_pending: bool,
) -> std::result::Result<&'a str, RpcError> {
    let title = historical_title_update(payload, current, automatic_pending)?;
    if payload.get("previous_title").is_none() && title == "Untitled" {
        return Err(RpcError::invalid_params(
            "automatic title cannot be Untitled",
        ));
    }
    Ok(title)
}

// The original {title} wire shape always means automatic. An operator
// event carries the exact preceding title so its compare-and-set is replayable.
fn historical_title_update<'a>(
    payload: &'a Value,
    current: &str,
    automatic_pending: bool,
) -> std::result::Result<&'a str, RpcError> {
    let invalid = || RpcError::invalid_params("invalid session title event");
    let title = payload["title"].as_str().ok_or_else(invalid)?;
    let fields = payload.as_object().ok_or_else(invalid)?;
    if let Some(previous) = fields.get("previous_title") {
        if fields.len() != 2 || normalize_operator_title(title)? != title {
            return Err(invalid());
        }
        let previous = previous.as_str().ok_or_else(invalid)?;
        if previous != current {
            return Err(RpcError::new(
                CONFLICT,
                "session title changed; reload before renaming",
            ));
        }
    } else {
        if !automatic_pending {
            return Err(RpcError::new(CONFLICT, "session title is already set"));
        }
        if fields.len() != 1
            || normalize_historical_automatic_title(title).as_deref() != Some(title)
        {
            return Err(invalid());
        }
    }
    Ok(title)
}

/// Fold title metadata independently of provider replay.
pub(crate) fn projected_session_title(history: &[JournalEvent]) -> Result<&str> {
    let creation = history.first().context("missing title creation metadata")?;
    let mut title = creation.payload["session"]["title"]
        .as_str()
        .context("missing session title")?;
    let mut automatic_pending = automatic_title_enabled(creation);
    for event in history.iter().filter(|event| event.kind == TITLE_EVENT) {
        title = historical_title_update(&event.payload, title, automatic_pending)
            .map_err(|error| anyhow::anyhow!("invalid session title history: {}", error.message))?;
        automatic_pending = false;
    }
    Ok(title)
}

impl Storage {
    /// Only original human inputs consumed by an answered main request in this
    /// run qualify. A snapshot alone may have been preempted before dispatch.
    pub(crate) fn local_title_for_run(
        &self,
        session: Uuid,
        run: Uuid,
        title_from_body: fn(&str) -> Option<String>,
    ) -> std::result::Result<Option<String>, RpcError> {
        if !self.automatic_title_pending(session)? {
            return Ok(None);
        }
        let journal = self.verified_journal(session).map_err(storage_error)?;
        let run = json!(run);
        let answered: HashSet<_> = journal
            .iter()
            .filter(|event| {
                event.kind == "model.response"
                    && event.payload["run_id"] == run
                    && event.payload["purpose"] == "main"
            })
            .filter_map(|event| event.payload["snapshot_event_id"].as_str())
            .collect();
        let mut lookup = self
            .db
            .prepare(
                "SELECT i.content FROM inputs i WHERE i.id=?1 AND i.session_id=?2
               AND i.consumed_by=?3 AND i.origin='user'
               AND NOT EXISTS (SELECT 1 FROM automation_runs a
                               WHERE a.session_id=i.session_id AND a.input_id=i.id)",
            )
            .map_err(storage_error)?;
        let session = session.to_string();
        for snapshot in journal.iter().filter(|event| {
            event.kind == "request.snapshot"
                && event.payload["run_id"] == run
                && event.payload["purpose"] == "main"
        }) {
            let snapshot_id = snapshot.event_id.to_string();
            if !answered.contains(snapshot_id.as_str()) {
                continue;
            }
            for input in snapshot.payload["input_ids"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let Some(id) = input.as_str() else { continue };
                // Automation uses the legacy User origin, but its run/input
                // association is persisted atomically with its queued input.
                let title = lookup
                    .query_row(params![id, session, snapshot_id], |row| {
                        let body: String = row.get(0)?;
                        Ok(title_from_body(&body))
                    })
                    .optional()
                    .map_err(storage_error)?
                    .flatten();
                if title.is_some() {
                    return Ok(title);
                }
            }
        }
        Ok(None)
    }

    /// Bounded direct-user prompt + latest main assistant reply for out-of-context
    /// automatic title inference. Returns `None` if automatic titling is no longer
    /// pending or no direct human input was consumed in this run.
    pub(crate) fn title_context_for_run(
        &self,
        session: Uuid,
        run: Uuid,
    ) -> std::result::Result<Option<(String, Option<String>)>, RpcError> {
        if !self.automatic_title_pending(session)? {
            return Ok(None);
        }
        let journal = self.verified_journal(session).map_err(storage_error)?;
        let run_val = json!(run);
        let mut answered = HashSet::new();
        let mut latest_reply: Option<String> = None;
        for event in journal.iter().filter(|event| {
            event.kind == "model.response"
                && event.payload["run_id"] == run_val
                && event.payload["purpose"] == "main"
        }) {
            if let Some(snap) = event.payload["snapshot_event_id"].as_str() {
                answered.insert(snap.to_owned());
            }
            if let Some(content) = event.payload["message"]["content"]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
            {
                latest_reply = Some(content.chars().take(400).collect());
            }
        }
        if answered.is_empty() {
            return Ok(None);
        }
        let mut lookup = self
            .db
            .prepare(
                "SELECT i.content FROM inputs i WHERE i.id=?1 AND i.session_id=?2
               AND i.consumed_by=?3 AND i.origin='user'
               AND NOT EXISTS (SELECT 1 FROM automation_runs a
                               WHERE a.session_id=i.session_id AND a.input_id=i.id)",
            )
            .map_err(storage_error)?;
        let session_str = session.to_string();
        for snapshot in journal.iter().filter(|event| {
            event.kind == "request.snapshot"
                && event.payload["run_id"] == run_val
                && event.payload["purpose"] == "main"
        }) {
            let snapshot_id = snapshot.event_id.to_string();
            if !answered.contains(&snapshot_id) {
                continue;
            }
            for input in snapshot.payload["input_ids"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let Some(id) = input.as_str() else { continue };
                let body: Option<String> = lookup
                    .query_row(params![id, session_str, snapshot_id], |row| row.get(0))
                    .optional()
                    .map_err(storage_error)?;
                if let Some(body) = body.filter(|text| !text.trim().is_empty()) {
                    let clipped: String = body.chars().take(600).collect();
                    return Ok(Some((clipped, latest_reply)));
                }
            }
        }
        Ok(None)
    }
}

fn validate_operation(operation: &Operation, session: &SessionInfo) -> Result<()> {
    ensure!(
        operation.state == "prepared" || operation.state == "completed",
        "invalid operation state"
    );
    ensure!(
        operation.session_id == session.id && operation.workspace_id == session.workspace_id,
        "operation/session identity mismatch"
    );
    ensure!(
        normalized_title(&session.title)? == session.title,
        "session title is not normalized"
    );
    chrono::DateTime::parse_from_rfc3339(&session.updated_at)?;
    chrono::DateTime::parse_from_rfc3339(&session.created_at)?;
    let event = &operation.event;
    validate_event(event, &mut Vec::new())?;
    let frozen: SessionInfo = serde_json::from_value(event.payload["session"].clone())?;
    validate_title_provenance(event, &frozen)?;
    ensure!(
        creation_digest(
            session.workspace_id,
            &frozen.title,
            creation_selection(&operation.event)?.as_ref()
        )? == operation.digest,
        "operation semantic digest mismatch"
    );
    ensure!(
        frozen.id == session.id
            && frozen.workspace_id == session.workspace_id
            // A completed operation's mutable title is checked against its
            // journal receipt before indexing, not against frozen creation.
            && (operation.state == "completed" || frozen.title == session.title)
            && frozen.created_at == session.created_at,
        "creation metadata differs from frozen session"
    );
    let session = &frozen;
    ensure!(
        session.status == "idle" && session.created_at == session.updated_at,
        "invalid frozen creation metadata"
    );
    ensure!(
        matches!(event.schema_version, 1 | 2)
            && event.session_id == session.id
            && event.event_id == operation.event_id
            && event.seq == "1"
            && event.kind == "session.created"
            && event.created_at == session.created_at,
        "prepared event identity or metadata mismatch"
    );
    let mut expected = json!({"operation_id": operation.id, "session": session});
    if let Some(selection) = creation_selection(event)? {
        expected["selection"] = serde_json::to_value(selection)?;
    }
    if let Some(marker) = event.payload.get("automatic_title") {
        expected["automatic_title"] = marker.clone();
    }
    if let Some(version) = tool_description_version(&event.payload)? {
        expected["tool_description_version"] = json!(version);
    }
    if let Some(value) = event.payload.get("workspace_note_asset") {
        let asset: AssetRef = serde_json::from_value(value.clone())?;
        ensure!(
            Storage::validate_asset_reference(&asset).is_ok()
                && asset.bytes <= crate::workspace_note::MAX_BYTES as u64,
            "invalid workspace note snapshot"
        );
        expected["workspace_note_asset"] = json!(asset);
    }
    if let Some(fork) = event.payload.get("fork") {
        expected["fork"] = fork.clone();
    }
    ensure!(event.payload == expected, "prepared event payload mismatch");
    Ok(())
}

fn verify_events(events: &[JournalEvent], operation: &Operation) -> Result<()> {
    // Only the first creation event has metadata reconstruction authority.
    if let Some(event) = events.first() {
        ensure!(
            serde_json::to_value(event)? == serde_json::to_value(&operation.event)?,
            "journal event differs from persisted operation"
        );
    }
    Ok(())
}

fn uuid_column(row: &Row<'_>, index: usize) -> rusqlite::Result<Uuid> {
    let value: String = row.get(index)?;
    Uuid::parse_str(&value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn now_timestamp() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn terminal_run(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "stopped" | "interrupted" | "needs_review"
    )
}

fn optional_uuid_column(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<Uuid>> {
    let text: Option<String> = row.get(index)?;
    text.map(|text| {
        Uuid::parse_str(&text).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
    })
    .transpose()
}

fn input_row(row: &Row<'_>) -> rusqlite::Result<InputRecord> {
    let encoded: String = row.get(7)?;
    if encoded.len() > 32768 {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let images: Vec<crate::images::InputImage> =
        serde_json::from_str(&encoded).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    crate::images::validate_inputs(&images).map_err(|_| rusqlite::Error::InvalidQuery)?;
    if !images.is_empty() && row.get::<_, String>(6)? != "user" {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(InputRecord {
        id: uuid_column(row, 0)?,
        session_id: uuid_column(row, 1)?,
        operation_id: uuid_column(row, 2)?,
        content: row.get(3)?,
        created_at: row.get(4)?,
        consumed_by: optional_uuid_column(row, 5)?,
        images,
        origin: match row.get::<_, String>(6)?.as_str() {
            "user" => InputOrigin::User,
            "operator_verification" => InputOrigin::OperatorVerification,
            "team_message" => InputOrigin::TeamMessage,
            "team_completion" => InputOrigin::TeamCompletion,
            "team_manual_completion" => InputOrigin::TeamManualCompletion,
            "job_completion" => InputOrigin::JobCompletion,
            _ => return Err(rusqlite::Error::InvalidQuery),
        },
    })
}

fn run_row(row: &Row<'_>) -> rusqlite::Result<RunRecord> {
    Ok(RunRecord {
        id: uuid_column(row, 0)?,
        session_id: uuid_column(row, 1)?,
        status: row.get(2)?,
        reason: row.get(3)?,
        created_at: row.get(4)?,
        finished_at: row.get(5)?,
        steps: row.get(6)?,
        requests: row.get(7)?,
    })
}

fn approval_row(row: &Row<'_>) -> rusqlite::Result<ApprovalRecord> {
    let text: String = row.get(3)?;
    let request: Value = serde_json::from_str(&text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let digest: String = row.get(8)?;
    let actual = value_digest(&request).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::other(error.to_string())),
        )
    })?;
    if actual != digest {
        return Err(rusqlite::Error::FromSqlConversionFailure(
            8,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::other("approval request digest mismatch")),
        ));
    }
    Ok(ApprovalRecord {
        id: uuid_column(row, 0)?,
        session_id: uuid_column(row, 1)?,
        call_id: uuid_column(row, 2)?,
        request,
        status: row.get(4)?,
        reason: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

fn session_row(row: &Row<'_>) -> rusqlite::Result<SessionInfo> {
    Ok(SessionInfo {
        id: uuid_column(row, 0)?,
        workspace_id: uuid_column(row, 1)?,
        title: row.get(2)?,
        status: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
        interactive: row.get(6)?,
    })
}

fn operation_row(row: &Row<'_>) -> rusqlite::Result<Operation> {
    let event_json: String = row.get(6)?;
    let event = serde_json::from_str(&event_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(Operation {
        id: uuid_column(row, 0)?,
        workspace_id: uuid_column(row, 1)?,
        digest: row.get(2)?,
        session_id: uuid_column(row, 3)?,
        event_id: uuid_column(row, 4)?,
        state: row.get(5)?,
        event,
    })
}

fn storage_error(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(STORAGE_ERROR, format!("storage error: {error}"))
}

fn operation_error(id: Uuid, certainty: &str, error: impl std::fmt::Display) -> RpcError {
    storage_error(error).with_data(json!({"operation_id": id, "certainty": certainty}))
}

/// Never chmod existing user directories. Newly created ancestors are private;
/// existing ancestors outside the owned tree are left untouched.
pub(crate) fn private_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_dir() && !crate::platform::is_reparse_point(&metadata),
                "expected a real directory: {}",
                path.display()
            );
            check_mode(&metadata, path, 0o700)?;
            return Ok(());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if !parent.exists() {
        private_dir(parent)?;
    }
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => {
            #[cfg(windows)]
            crate::platform::apply_private_dacl(path, true)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return private_dir(path);
        }
        Err(error) => return Err(error.into()),
    }
    sync_dir(path)?;
    sync_dir(parent)?;
    Ok(())
}

fn check_mode(metadata: &fs::Metadata, path: &Path, expected: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode() & 0o777;
        ensure!(
            mode & !expected == 0,
            "insecure permissions {:o} on {}; require no broader than {:o} (not changed automatically)",
            mode,
            path.display(),
            expected
        );
    }
    #[cfg(windows)]
    {
        let _ = expected;
        crate::platform::verify_private_path_security(path, metadata.is_dir()).with_context(
            || {
                format!(
                    "insecure Windows ACL or owner on {} (not changed automatically)",
                    path.display()
                )
            },
        )?;
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (metadata, path, expected);
    Ok(())
}

fn check_private_file(path: &Path) -> Result<()> {
    check_private_file_metadata(path, &fs::symlink_metadata(path)?)
}

fn check_private_file_metadata(path: &Path, metadata: &fs::Metadata) -> Result<()> {
    ensure!(
        metadata.is_file() && !crate::platform::is_reparse_point(metadata),
        "expected a real file: {}",
        path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.nlink() == 1,
            "refusing multiply linked storage file: {}",
            path.display()
        );
    }
    #[cfg(windows)]
    {
        ensure!(
            crate::platform::hard_link_count(path)? == 1,
            "refusing multiply linked storage file: {}",
            path.display()
        );
    }
    check_mode(metadata, path, 0o600)
}

fn private_file(path: &Path) -> Result<File> {
    #[cfg(windows)]
    {
        match crate::platform::create_private_file(path, true) {
            Ok(file) => Ok(file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                check_private_file(path)?;
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(path)?;
                let md = file.metadata()?;
                ensure!(
                    md.is_file()
                        && !crate::platform::is_reparse_point(&md)
                        && crate::platform::file_hard_link_count(&file)? == 1,
                    "expected a single-linked regular file: {}",
                    path.display()
                );
                crate::platform::verify_private_handle_security(&file, false)?;
                Ok(file)
            }
            Err(error) => Err(error.into()),
        }
    }
    #[cfg(not(windows))]
    {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(path) {
            Ok(file) => Ok(file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                check_private_file(path)?;
                Ok(OpenOptions::new().read(true).write(true).open(path)?)
            }
            Err(error) => Err(error.into()),
        }
    }
}

fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?
            .sync_all()
            .with_context(|| format!("sync directory {}", path.display()))?;
        Ok(())
    }
    #[cfg(windows)]
    {
        crate::platform::sync_dir_windows(path)
            .with_context(|| format!("sync directory {}", path.display()))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        anyhow::bail!("directory durability is only supported on Unix or Windows");
    }
}

/// At most 1 MiB plus one detection byte per physical line. A newline is
/// committed framing: even the last complete line must validate.
fn scan_journal(
    path: &Path,
    session_id: Uuid,
    repair_tail: bool,
    expected: &JournalEvent,
    protected_seq: u64,
    protected_head: Option<(u64, String, String)>,
) -> Result<Vec<JournalEvent>> {
    scan_journal_controlled(
        path,
        session_id,
        repair_tail,
        JournalBoundary {
            checked_frames: None,
            expected,
            protected_seq,
            protected_head,
        },
        &|| Ok(()),
        |_, _| {},
    )
}

#[cfg(test)]
thread_local! {
    static JOURNAL_SCAN_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn journal_scan_count_for_test() -> usize {
    JOURNAL_SCAN_CALLS.with(std::cell::Cell::get)
}

fn scan_journal_controlled(
    path: &Path,
    session_id: Uuid,
    repair_tail: bool,
    boundary: JournalBoundary<'_>,
    check: &dyn Fn() -> Result<()>,
    mut observe: impl FnMut(u64, &JournalEvent),
) -> Result<Vec<JournalEvent>> {
    let mut events = Vec::new();
    let mut identities = HashSet::new();
    visit_journal(
        path,
        session_id,
        repair_tail,
        boundary,
        check,
        |offset, _, event| {
            ensure!(
                identities.insert(event.event_id),
                "duplicate journal event ID"
            );
            observe(offset, &event);
            events.push(event);
            Ok(())
        },
    )?;
    Ok(events)
}

const MIN_CHECKED_FRAME_BYTES: usize = 4096;
const MAX_CHECKED_FRAMES: usize = 8192;

// Exact physical bytes of expensive rows validated by this worker. These small
// receipts prove only the row itself, not its ownership, order or committed head.
#[derive(Default)]
struct CheckedFrames {
    session: Option<Uuid>,
    digests: HashMap<u64, [u8; 32]>,
}

impl CheckedFrames {
    fn validate(
        &mut self,
        session: Uuid,
        offset: u64,
        frame: &[u8],
        event: &JournalEvent,
        buffer: &mut Vec<u8>,
    ) -> Result<()> {
        if self.session != Some(session) {
            self.digests.clear();
            self.session = Some(session);
        }
        let previous = self.digests.get(&offset);
        if previous.is_none() && self.digests.len() >= MAX_CHECKED_FRAMES {
            return validate_event(event, buffer);
        }
        let digest = Sha256::digest(frame).into();
        if previous != Some(&digest) {
            validate_event(event, buffer)?;
            self.digests.insert(offset, digest);
        }
        Ok(())
    }
}

// The acknowledgement boundary the scanner must preserve: the persisted
// creation event, the protected sequence, and the optional receipt head.
struct JournalBoundary<'a> {
    checked_frames: Option<(&'a std::cell::RefCell<CheckedFrames>, usize)>,
    expected: &'a JournalEvent,
    protected_seq: u64,
    protected_head: Option<(u64, String, String)>,
}

// Identity uniqueness must be checked by the visitor: the recovery reader uses
// a set; observation verifies membership and the unique committed sequence.
fn visit_journal(
    path: &Path,
    session_id: Uuid,
    repair_tail: bool,
    boundary: JournalBoundary<'_>,
    check: &dyn Fn() -> Result<()>,
    visit: impl FnMut(u64, u64, JournalEvent) -> Result<()>,
) -> Result<(u64, Option<File>)> {
    #[cfg(test)]
    JOURNAL_SCAN_CALLS.with(|count| count.set(count.get() + 1));
    check()?;
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((0, None)),
        Err(error) => return Err(error.into()),
        Ok(_) => check_private_file(path)?,
    }
    let file = File::open(path)?;
    scan_journal_file(
        file.take(u64::MAX),
        path,
        session_id,
        repair_tail,
        boundary,
        check,
        visit,
    )
}

fn scan_journal_file(
    file: std::io::Take<File>,
    path: &Path,
    session_id: Uuid,
    repair_tail: bool,
    boundary: JournalBoundary<'_>,
    check: &dyn Fn() -> Result<()>,
    mut visit: impl FnMut(u64, u64, JournalEvent) -> Result<()>,
) -> Result<(u64, Option<File>)> {
    let checked_frames = match boundary.checked_frames {
        Some((frames, budget))
            if budget != 0 && file.get_ref().metadata()?.len() > budget as u64 =>
        {
            Some(frames)
        }
        _ => None,
    };
    let mut reader = BufReader::new(file);
    let mut offset = 0_u64;
    let mut expected_seq = 1_u64;
    let mut line = Vec::new();
    let mut digest_buffer = Vec::new();
    loop {
        check()?;
        line.clear();
        let count = (&mut reader)
            .take((MAX_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            break;
        }
        ensure!(
            count <= MAX_LINE_BYTES,
            "journal line exceeds 1 MiB at byte {offset}"
        );
        if line.last() != Some(&b'\n') {
            ensure!(
                repair_tail,
                "incomplete journal tail requires restart recovery"
            );
            ensure!(
                expected_seq > boundary.protected_seq,
                "acknowledged journal prefix is incomplete"
            );
            quarantine_tail(path, offset, &line)?;
            break;
        }
        let event: JournalEvent = serde_json::from_slice(&line)
            .with_context(|| format!("invalid complete journal line at byte {offset}"))?;
        // Only exact bytes already validated by this process can skip canonical re-encoding.
        // The sequence, creation, title, durable head and chain are still checked on every visit.
        if let Some(frames) = checked_frames.filter(|_| line.len() >= MIN_CHECKED_FRAME_BYTES) {
            frames
                .borrow_mut()
                .validate(session_id, offset, &line, &event, &mut digest_buffer)?;
        } else {
            validate_event(&event, &mut digest_buffer)?;
        }
        ensure!(
            event.session_id == session_id && !event.event_id.is_nil(),
            "journal identity mismatch at byte {offset}"
        );
        let seq: u64 = event.seq.parse().context("invalid journal sequence")?;
        ensure!(
            seq == expected_seq && event.seq == seq.to_string(),
            "noncontiguous or noncanonical journal sequence at byte {offset}"
        );
        ensure!(!event.kind.is_empty(), "empty journal event type");
        chrono::DateTime::parse_from_rfc3339(&event.created_at)
            .context("invalid event timestamp")?;
        // Validate every complete record before touching a later incomplete tail.
        if seq == 1 {
            ensure!(
                serde_json::to_value(&event)? == serde_json::to_value(boundary.expected)?,
                "journal event differs from persisted operation"
            );
        } else {
            ensure!(event.kind != "session.created", "duplicate creation event");
        }
        if let Some((head_seq, id, digest)) = &boundary.protected_head
            && seq == *head_seq
        {
            ensure!(
                event.event_id.to_string() == *id
                    && event_digest_into(&event, &mut digest_buffer)? == *digest,
                "acknowledged journal receipt differs from history"
            );
        }
        let end = offset
            .checked_add(count as u64)
            .context("journal offset overflow")?;
        visit(offset, end, event)?;
        offset = end;
        expected_seq = expected_seq
            .checked_add(1)
            .context("journal sequence overflow")?;
    }
    ensure!(
        expected_seq > boundary.protected_seq,
        "acknowledged journal suffix is missing"
    );
    Ok((expected_seq - 1, Some(reader.into_inner().into_inner())))
}

fn quarantine_tail(path: &Path, offset: u64, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("journal has no parent")?;
    let quarantine = parent.join(format!("events.partial-{}.bin", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // Never overwrite existing evidence even in the event of a name collision.
    let mut backup = options.open(&quarantine)?;
    backup.write_all(bytes)?;
    backup.sync_all()?;
    sync_dir(parent)?; // Evidence is durable before truncating the original.
    let file = private_file(path)?;
    file.set_len(offset)?;
    file.sync_all()?;
    sync_dir(parent)?;
    Ok(())
}

#[cfg(test)]
#[path = "../tests/support/legacy_schema.rs"]
pub(crate) mod legacy_schema;

#[cfg(test)]
#[path = "../tests/unit/storage/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/storage/team_tools.rs"]
mod team_tools_tests;
