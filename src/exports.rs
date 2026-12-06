//! Ephemeral M1 session exports. These capabilities are not replay assets, backups,
//! import authority, or recoverable business state. Core constructs this once,
//! after Storage::open holds the instance lock, on a blocking thread.
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use base64::Engine;
use cap_std::fs::{Dir, DirBuilder, Metadata, OpenOptions};
#[cfg(unix)]
use cap_std::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use chrono::{SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, Semaphore, broadcast, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::bundle::{self, BuiltExport, ExportOptions};
use crate::journal::{AppendOutcome, AssetRef, EventDraft};
use crate::kb::KbScope;
use crate::kb_export::{self, KbExportArtifact};
use crate::storage::{ASSET_BLOCK_BYTES, JournalEvent, Storage, read_verified_page};
use crate::wire::{BUSY, CONFLICT, NOT_FOUND, NOT_READY, RpcError, STORAGE_ERROR};

const MIB: u64 = 1024 * 1024;
const RESERVATION: u64 = bundle::MAX_BUNDLE_BYTES as u64;
const CHUNK: usize = 65_536;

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

fn unavailable() -> RpcError {
    RpcError::new(
        NOT_FOUND,
        "temporary export expired or unavailable; use a new operation_id",
    )
    .with_data(json!({"code":"export_unavailable","temporary":true}))
}
fn conflict() -> RpcError {
    RpcError::new(
        CONFLICT,
        "operation_id binds another session, options, or event",
    )
}
fn storage_error() -> RpcError {
    RpcError::new(STORAGE_ERROR, "temporary export storage unavailable")
}
fn busy() -> RpcError {
    RpcError::new(
        BUSY,
        "temporary export capacity is full; retry with backoff",
    )
}
fn cancelled(timed_out: bool) -> RpcError {
    RpcError::new(
        CONFLICT,
        if timed_out {
            "export build timed out"
        } else {
            "export cancelled"
        },
    )
    .with_data(json!({"code":if timed_out { "export_timeout" } else { "export_cancelled" }}))
}
fn utc_now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// TTL uses only this monotonic clock. UTC expires_at is display information.
#[derive(Default)]
struct Clock {
    #[cfg(test)]
    advance_ms: std::sync::atomic::AtomicU64,
}
impl Clock {
    fn now(&self) -> Instant {
        let now = Instant::now();
        #[cfg(test)]
        let now = self.test_now(now);
        now
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
}
fn identity(m: &Metadata) -> Result<Identity, RpcError> {
    #[cfg(unix)]
    {
        Ok(Identity {
            device: m.dev(),
            inode: m.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        Err(storage_error())
    }
}
fn private_directory(m: &Metadata) -> Result<(), RpcError> {
    #[cfg(unix)]
    if m.is_dir() && m.mode() & 0o777 == 0o700 {
        return Ok(());
    }
    let _ = m;
    Err(storage_error())
}
fn private_regular(m: &Metadata) -> Result<(), RpcError> {
    #[cfg(unix)]
    if m.is_file() && m.nlink() == 1 && m.mode() & 0o777 == 0o600 && m.len() <= RESERVATION {
        return Ok(());
    }
    let _ = m;
    Err(storage_error())
}
fn sync_dir(dir: &Dir) -> Result<(), RpcError> {
    // cap-std directory handles may be O_PATH. Never fsync a cloned O_PATH fd.
    dir.open(".")
        .and_then(|file| file.sync_all())
        .map_err(|_| storage_error())
}
fn controlled_name(name: &str) -> bool {
    let Some(stem) = name
        .strip_suffix(".zip")
        .or_else(|| name.strip_suffix(".part"))
    else {
        return false;
    };
    Uuid::parse_str(stem).is_ok_and(|id| !id.is_nil() && id.to_string() == stem)
}
fn zip_name(id: Uuid) -> String {
    format!("{id}.zip")
}

// This proof belongs only to the in-memory, successfully published artifact.
#[derive(Clone)]
struct CachedFile {
    identity: Identity,
    times: [i64; 4],
    blocks: Arc<[[u8; 32]]>,
}

fn content_times(m: &Metadata) -> Result<[i64; 4], RpcError> {
    #[cfg(unix)]
    {
        Ok([m.ctime(), m.ctime_nsec(), m.mtime(), m.mtime_nsec()])
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        Err(storage_error())
    }
}

impl CachedFile {
    fn check(&self, metadata: &Metadata, len: u64) -> Result<(), RpcError> {
        private_regular(metadata)?;
        if identity(metadata)? != self.identity
            || metadata.len() != len
            || content_times(metadata)? != self.times
        {
            return Err(storage_error());
        }
        Ok(())
    }
}

/// Every operation after initialization is relative to retained capabilities.
/// fs_gate serializes our own deletion/publication/read races, never Store/jobs.
struct CacheFs {
    root: Dir,
    dir: Dir,
    directory_id: Identity,
    fs_gate: Mutex<()>,
}
impl CacheFs {
    fn new(data_dir: &Path) -> Result<Self, RpcError> {
        let root = Dir::open_ambient_dir(data_dir, cap_std::ambient_authority())
            .map_err(|_| storage_error())?;
        private_directory(&root.dir_metadata().map_err(|_| storage_error())?)?;
        match root.symlink_metadata("exports") {
            Ok(metadata) => private_directory(&metadata)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut builder = DirBuilder::new();
                #[cfg(unix)]
                builder.mode(0o700);
                root.create_dir_with("exports", &builder)
                    .map_err(|_| storage_error())?;
                sync_dir(&root)?;
            }
            Err(_) => return Err(storage_error()),
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        let file = root
            .open_with("exports", &options)
            .map_err(|_| storage_error())?;
        private_directory(&file.metadata().map_err(|_| storage_error())?)?;
        let dir = Dir::from_std_file(file.into_std());
        let directory_id = identity(&dir.dir_metadata().map_err(|_| storage_error())?)?;
        let cache = Self {
            root,
            dir,
            directory_id,
            fs_gate: Mutex::new(()),
        };
        cache.check_directory()?;
        // Validate the ENTIRE bounded listing before deleting anything. Unknown
        // user files and suspicious entries are preserved, never recursively removed.
        let mut stale = Vec::new();
        for entry in cache.dir.entries().map_err(|_| storage_error())? {
            let entry = entry.map_err(|_| storage_error())?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| storage_error())?;
            if stale.len() >= 1024 || !controlled_name(&name) {
                return Err(storage_error());
            }
            let metadata = cache
                .dir
                .symlink_metadata(&name)
                .map_err(|_| storage_error())?;
            private_regular(&metadata)?;
            stale.push((name, identity(&metadata)?));
        }
        for (name, id) in stale {
            cache.remove_name(&name, id)?;
        }
        sync_dir(&cache.dir)?;
        Ok(cache)
    }
    fn check_directory(&self) -> Result<(), RpcError> {
        let entry = self
            .root
            .symlink_metadata("exports")
            .map_err(|_| storage_error())?;
        private_directory(&entry)?;
        if identity(&entry)? != self.directory_id {
            return Err(storage_error());
        }
        private_directory(&self.dir.dir_metadata().map_err(|_| storage_error())?)
    }
    fn remove_name(&self, name: &str, expected: Identity) -> Result<(), RpcError> {
        self.check_directory()?;
        let metadata = match self.dir.symlink_metadata(name) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(storage_error()),
        };
        private_regular(&metadata)?;
        if identity(&metadata)? != expected {
            return Err(storage_error());
        }
        self.dir.remove_file(name).map_err(|_| storage_error())?;
        sync_dir(&self.dir)
    }
    fn remove(&self, id: Uuid, expected: Identity) -> Result<(), RpcError> {
        let _guard = self.fs_gate.lock().map_err(|_| storage_error())?;
        self.remove_name(&zip_name(id), expected)
    }
    fn write(&self, job: &Job, bytes: &[u8]) -> Result<CachedFile, RpcError> {
        let _guard = self.fs_gate.lock().map_err(|_| storage_error())?;
        self.check_directory()?;
        job.check_cancel()?;
        if bytes.len() > bundle::MAX_BUNDLE_BYTES {
            return Err(storage_error());
        }
        let name = zip_name(job.operation);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        // No rename-over-existing race: a UUID zip is private and unreadable via
        // this service until sync + audit commit. A failed create owns NOTHING.
        let mut file = self
            .dir
            .open_with(&name, &options)
            .map_err(|_| storage_error())?;
        let metadata = file.metadata().map_err(|_| storage_error())?;
        let id = identity(&metadata)?;
        let result = (|| {
            private_regular(&metadata)?;
            let mut blocks = Vec::with_capacity(bytes.len().div_ceil(ASSET_BLOCK_BYTES));
            for chunk in bytes.chunks(ASSET_BLOCK_BYTES) {
                job.check_cancel()?;
                file.write_all(chunk).map_err(|_| storage_error())?;
                blocks.push(Sha256::digest(chunk).into());
            }
            file.sync_all().map_err(|_| storage_error())?;
            sync_dir(&self.dir)?;
            self.check_directory()?;
            let after = file.metadata().map_err(|_| storage_error())?;
            private_regular(&after)?;
            if identity(&after)? != id || after.len() != bytes.len() as u64 {
                return Err(storage_error());
            }
            job.check_cancel()?;
            Ok(CachedFile {
                identity: id,
                times: content_times(&after)?,
                blocks: blocks.into(),
            })
        })();
        drop(file);
        if result.is_err() {
            self.remove_name(&name, id)?;
        }
        result
    }
    fn read(
        &self,
        operation: Uuid,
        ready: &Ready,
        offset: u64,
        limit: usize,
    ) -> Result<Value, RpcError> {
        let _guard = self.fs_gate.lock().map_err(|_| storage_error())?;
        self.check_directory()?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        let mut file = self
            .dir
            .open_with(zip_name(operation), &options)
            .map_err(|_| storage_error())?;
        let len = ready.reference.bytes;
        ready
            .file
            .check(&file.metadata().map_err(|_| storage_error())?, len)?;
        if offset > len {
            return Err(RpcError::invalid_params("asset offset is outside content"));
        }
        let end = offset.saturating_add(limit as u64).min(len);
        let range = offset as usize..end as usize;
        let mut page = Vec::with_capacity(range.len());
        // The proof was built from the archive bytes before publication.
        // Authenticate only the blocks that can contribute to this page.
        read_verified_page(
            &mut file,
            len as usize,
            &range,
            &ready.file.blocks,
            &mut page,
            &|| Ok(()),
        )
        .map_err(|_| storage_error())?;
        ready
            .file
            .check(&file.metadata().map_err(|_| storage_error())?, len)?;
        self.check_directory()?;
        Ok(
            json!({"data_base64":base64::engine::general_purpose::STANDARD.encode(page),
            "next_offset":end,"eof":end==len,"bytes":len}),
        )
    }
}

#[derive(Clone)]
struct Ready {
    value: Value,
    reference: AssetRef,
    file: CachedFile,
    expires: Instant,
}
enum State {
    Building,
    Finalizing,
    Terminal {
        result: Result<Ready, RpcError>,
        forget_after: Instant,
    },
    Expiring,
}
#[derive(Clone, Debug)]
struct KbJob {
    scope: KbScope,
    subject: String,
}
struct Job {
    operation: Uuid,
    /// Non-nil only for session exports; KB exports use kb instead.
    session: Uuid,
    kb: Option<KbJob>,
    options: ExportOptions,
    cancel: CancellationToken,
    timed_out: AtomicBool,
    budget: Instant,
    state: Mutex<State>,
    done: Notify,
}
impl Job {
    fn check_cancel(&self) -> Result<(), RpcError> {
        if Instant::now() >= self.budget {
            self.timed_out.store(true, Ordering::SeqCst);
            self.cancel.cancel();
        }
        if self.cancel.is_cancelled() {
            Err(cancelled(self.timed_out.load(Ordering::SeqCst)))
        } else {
            Ok(())
        }
    }
    fn matches(&self, session: Uuid, options: ExportOptions) -> bool {
        self.kb.is_none() && self.session == session && self.options.redaction == options.redaction
    }
    fn matches_kb(&self, scope: KbScope, subject: &str) -> bool {
        self.kb
            .as_ref()
            .is_some_and(|kb| kb.scope == scope && kb.subject == subject)
    }
}
struct Entry {
    job: Arc<Job>,
    charge: u64,
}
#[derive(Default)]
struct Registry {
    entries: HashMap<Uuid, Entry>,
    charged: u64,
}
#[derive(Default)]
struct Tasks {
    stopping: bool,
    handles: Vec<JoinHandle<()>>,
}

// Returning a drain future to its caller must not transfer task ownership. If
// that future is dropped mid-await, put its still-owned handle back for retry.
struct TaskLease<'a> {
    tasks: &'a Mutex<Tasks>,
    handle: Option<JoinHandle<()>>,
}
impl Drop for TaskLease<'_> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .handles
                .push(handle);
        }
    }
}

pub struct ExportService {
    store: Arc<Mutex<Storage>>,
    global_kb: std::sync::OnceLock<Arc<Mutex<Storage>>>,
    settings: ExportSettings,
    fs: Arc<CacheFs>,
    jobs: Mutex<Registry>,
    tasks: Mutex<Tasks>,
    drain_lock: tokio::sync::Mutex<()>,
    workers: Arc<Semaphore>,
    readers: Arc<Semaphore>,
    started: AtomicBool,
    stop: CancellationToken,
    failed: Arc<AtomicBool>,
    clock: Arc<Clock>,
    events: broadcast::Sender<Value>,
    on_storage_failure: Arc<dyn Fn() + Send + Sync>,
    #[cfg(test)]
    hooks: Arc<TestHooks>,
}
impl ExportService {
    pub fn new(
        store: Arc<Mutex<Storage>>,
        data_dir: &Path,
        settings: ExportSettings,
        events: broadcast::Sender<Value>,
        on_storage_failure: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Arc<Self>, RpcError> {
        settings.validate()?;
        let fs = match CacheFs::new(data_dir) {
            Ok(fs) => Arc::new(fs),
            Err(error) => {
                on_storage_failure();
                return Err(error);
            }
        };
        Ok(Arc::new(Self {
            workers: Arc::new(Semaphore::new(settings.max_concurrent)),
            readers: Arc::new(Semaphore::new(settings.max_concurrent)),
            store,
            global_kb: Default::default(),
            settings,
            fs,
            jobs: Mutex::new(Registry::default()),
            tasks: Mutex::new(Tasks::default()),
            drain_lock: tokio::sync::Mutex::new(()),
            started: AtomicBool::new(false),
            stop: CancellationToken::new(),
            failed: Arc::new(AtomicBool::new(false)),
            clock: Arc::new(Clock::default()),
            events,
            on_storage_failure,
            #[cfg(test)]
            hooks: Arc::new(TestHooks::default()),
        }))
    }
    /// Start exactly one janitor. No task/network is started by new().
    pub fn start(self: &Arc<Self>) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if tasks.stopping || self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let service = self.clone();
        tasks.handles.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = service.stop.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                let owner = service.clone();
                let result = tokio::task::spawn_blocking(move || owner.cleanup_expired()).await;
                if !matches!(result, Ok(Ok(()))) {
                    service.storage_failed();
                    break;
                }
            }
        }));
    }
    fn storage_failed(&self) {
        // Notify once; repeated failures cannot reenter a failing callback forever.
        if !self.failed.swap(true, Ordering::SeqCst) {
            // Every caller has already released Storage. Never call Core under its lock.
            (self.on_storage_failure)();
        }
    }
    fn check_available(&self) -> Result<(), RpcError> {
        if self.failed.load(Ordering::SeqCst) {
            return Err(storage_error());
        }
        if self.stop.is_cancelled() {
            return Err(RpcError::new(NOT_READY, "export service is shutting down"));
        }
        Ok(())
    }
    /// Bounded helper tasks are owned even when an HTTP read/status future is dropped.
    fn spawn_io<T, F>(&self, work: F) -> Result<oneshot::Receiver<Result<T, RpcError>>, RpcError>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, RpcError> + Send + 'static,
    {
        let permit = self
            .readers
            .clone()
            .try_acquire_owned()
            .map_err(|_| busy())?;
        let mut tasks = self.tasks.lock().map_err(|_| storage_error())?;
        self.check_available()?;
        if tasks.stopping {
            return Err(unavailable());
        }
        tasks.handles.retain(|handle| !handle.is_finished());
        let (send, receive) = oneshot::channel();
        let failed = self.failed.clone();
        let callback = self.on_storage_failure.clone();
        tasks.handles.push(tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                work()
            })
            .await
            .unwrap_or_else(|_| Err(storage_error()));
            if result
                .as_ref()
                .is_err_and(|error| error.code == STORAGE_ERROR)
                && !failed.swap(true, Ordering::SeqCst)
            {
                callback();
            }
            let _ = send.send(result);
        }));
        Ok(receive)
    }
    pub async fn export(
        self: &Arc<Self>,
        session: Uuid,
        operation: Uuid,
        options: ExportOptions,
    ) -> Result<Value, RpcError> {
        if session.is_nil() || operation.is_nil() {
            return Err(RpcError::invalid_params(
                "non-nil session and operation UUIDs required",
            ));
        }
        // Admission and spawning have no await: dropping the request cannot strand Building.
        let job = {
            let mut tasks = self.tasks.lock().map_err(|_| storage_error())?;
            self.check_available()?;
            if tasks.stopping {
                return Err(unavailable());
            }
            let mut registry = self.jobs.lock().map_err(|_| storage_error())?;
            if let Some(entry) = registry.entries.get(&operation) {
                if !entry.job.matches(session, options) {
                    return Err(conflict());
                }
                entry.job.clone()
            } else {
                let permit = self
                    .workers
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| busy())?;
                if registry.entries.len() >= self.settings.max_cached_exports
                    || registry.charged.saturating_add(RESERVATION) > self.settings.max_cache_bytes
                {
                    return Err(busy());
                }
                let job = Arc::new(Job {
                    operation,
                    session,
                    kb: None,
                    options,
                    cancel: CancellationToken::new(),
                    timed_out: AtomicBool::new(false),
                    budget: Instant::now() + Duration::from_secs(self.settings.max_build_seconds),
                    state: Mutex::new(State::Building),
                    done: Notify::new(),
                });
                registry.charged += RESERVATION;
                registry.entries.insert(
                    operation,
                    Entry {
                        job: job.clone(),
                        charge: RESERVATION,
                    },
                );
                tasks.handles.retain(|handle| !handle.is_finished());
                let service = self.clone();
                let worker_job = job.clone();
                tasks.handles.push(tokio::spawn(async move {
                    let _permit = permit;
                    let owner = service.clone();
                    let owned_job = worker_job.clone();
                    let mut blocking = tokio::task::spawn_blocking(move || owner.execute(&owned_job));
                    let result = tokio::select! {
                        result = &mut blocking => result,
                        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(worker_job.budget)) => {
                            // Timeout requests cooperation; never detach an uninterruptible kernel IO.
                            service.request_timeout(&worker_job);
                            blocking.await
                        }
                    };
                    let result = match result {
                        Ok(result) => result,
                        Err(_) => { service.storage_failed(); Err(storage_error()) }
                    };
                    if result.as_ref().is_err_and(|error| error.code == STORAGE_ERROR) {
                        service.storage_failed();
                    }
                    service.complete(&worker_job, result);
                }));
                job
            }
        };
        loop {
            // Register before inspecting state, preventing notify_waiters lost wakeups.
            let notified = job.done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = job.state.lock().map_err(|_| storage_error())?;
                match &*state {
                    State::Terminal {
                        result: Ok(ready), ..
                    } => {
                        if self.clock.now() >= ready.expires {
                            return Err(unavailable());
                        }
                        self.check_available()?;
                        return Ok(ready.value.clone());
                    }
                    State::Terminal {
                        result: Err(error), ..
                    } => return Err(error.clone()),
                    State::Expiring => return Err(unavailable()),
                    _ => {}
                }
            }
            notified.await;
        }
    }
    fn kb_basic(operation: Uuid, scope: KbScope) -> Value {
        json!({"export_id":operation,"operation_id":operation,"scope":scope.as_str(),
            "temporary":true,"not_full_backup":true,"sensitive":true})
    }
    fn kb_building(operation: Uuid, scope: KbScope) -> Value {
        let mut value = Self::kb_basic(operation, scope);
        value["state"] = json!("building");
        value
    }
    fn kb_ready_value(operation: Uuid, scope: KbScope, ready: &Ready) -> Value {
        let mut value = Self::kb_basic(operation, scope);
        value["state"] = json!("ready");
        value["archive"] = ready.value["archive"].clone();
        value["filename"] = ready.value["filename"].clone();
        value["expires_at"] = ready.value["expires_at"].clone();
        value["format"] = ready.value["format"].clone();
        value["counts"] = ready.value["counts"].clone();
        value
    }
    /// Sync admission for KB export. The caller runs on a blocking request
    /// thread and must receive immediately; ZIP construction stays on the
    /// shared bounded Tokio worker pool.
    pub fn export_kb(
        self: &Arc<Self>,
        operation: Uuid,
        scope: KbScope,
        subject: &str,
    ) -> Result<Value, RpcError> {
        if operation.is_nil() {
            return Err(RpcError::invalid_params("non-nil operation UUID required"));
        }
        let subject = subject.trim().to_owned();
        let (job, fresh) = {
            let mut tasks = self.tasks.lock().map_err(|_| storage_error())?;
            self.check_available()?;
            if tasks.stopping {
                return Err(unavailable());
            }
            let mut registry = self.jobs.lock().map_err(|_| storage_error())?;
            if let Some(entry) = registry.entries.get(&operation) {
                if !entry.job.matches_kb(scope, &subject) {
                    return Err(conflict());
                }
                (entry.job.clone(), false)
            } else {
                let permit = self
                    .workers
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| busy())?;
                if registry.entries.len() >= self.settings.max_cached_exports
                    || registry.charged.saturating_add(RESERVATION) > self.settings.max_cache_bytes
                {
                    return Err(busy());
                }
                let job = Arc::new(Job {
                    operation,
                    session: Uuid::nil(),
                    kb: Some(KbJob {
                        scope,
                        subject: subject.clone(),
                    }),
                    options: ExportOptions::default(),
                    cancel: CancellationToken::new(),
                    timed_out: AtomicBool::new(false),
                    budget: Instant::now() + Duration::from_secs(self.settings.max_build_seconds),
                    state: Mutex::new(State::Building),
                    done: Notify::new(),
                });
                registry.charged += RESERVATION;
                registry.entries.insert(
                    operation,
                    Entry {
                        job: job.clone(),
                        charge: RESERVATION,
                    },
                );
                tasks.handles.retain(|handle| !handle.is_finished());
                let service = self.clone();
                let worker_job = job.clone();
                tasks.handles.push(tokio::spawn(async move {
                    let _permit = permit;
                    let owner = service.clone();
                    let owned_job = worker_job.clone();
                    let mut blocking =
                        tokio::task::spawn_blocking(move || owner.execute_kb(&owned_job));
                    let result = tokio::select! {
                        result = &mut blocking => result,
                        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(worker_job.budget)) => {
                            service.request_timeout(&worker_job);
                            blocking.await
                        }
                    };
                    let result = match result {
                        Ok(result) => result,
                        // KB build failures are task failures, not evidence that
                        // the shared Store is unhealthy. Keep status reachable.
                        Err(_) => Err(storage_error()),
                    };
                    service.complete(&worker_job, result);
                }));
                (job, true)
            }
        };
        if fresh {
            return Ok(Self::kb_building(operation, scope));
        }
        let state = job.state.lock().map_err(|_| storage_error())?;
        match &*state {
            State::Building | State::Finalizing => Ok(Self::kb_building(operation, scope)),
            State::Terminal {
                result: Ok(ready), ..
            } if self.clock.now() < ready.expires => {
                Ok(Self::kb_ready_value(operation, scope, ready))
            }
            State::Terminal {
                result: Err(error), ..
            } => Err(error.clone()),
            State::Terminal { .. } | State::Expiring => Err(unavailable()),
        }
    }
    pub(crate) fn set_global_kb(&self, store: Arc<Mutex<Storage>>) -> Result<(), RpcError> {
        self.global_kb.set(store).map_err(|_| {
            RpcError::new(
                crate::wire::CONFLICT,
                "global export source already configured",
            )
        })
    }
    fn kb_store(&self, scope: KbScope) -> &Arc<Mutex<Storage>> {
        if scope == KbScope::Global {
            self.global_kb.get().unwrap_or(&self.store)
        } else {
            &self.store
        }
    }
    fn execute_kb(&self, job: &Job) -> Result<Ready, RpcError> {
        let kb = job.kb.clone().ok_or_else(storage_error)?;
        let built = (|| {
            #[cfg(test)]
            self.hooks.checkpoint("before_kb_build");
            job.check_cancel()?;
            let snapshot = {
                let mut store = self
                    .kb_store(kb.scope)
                    .lock()
                    .map_err(|_| storage_error())?;
                store.kb_export_snapshot(kb.scope)?
            };
            job.check_cancel()?;
            kb_export::build(snapshot, &job.cancel)
        })();
        let result = built.and_then(|built| self.publish_kb(job, built));
        if result.is_err() {
            let should_audit = {
                let mut state = job.state.lock().map_err(|_| storage_error())?;
                if matches!(*state, State::Building) {
                    *state = State::Finalizing;
                    true
                } else {
                    false
                }
            };
            if should_audit {
                let (outcome, code) = if job.timed_out.load(Ordering::SeqCst) {
                    ("timed_out", "kb_export_timeout")
                } else if job.cancel.is_cancelled() {
                    ("cancelled", "kb_export_cancelled")
                } else {
                    ("failed", "kb_export_failed")
                };
                self.audit_kb(job, &kb, outcome, Some(code), None, None)?;
            }
        }
        match result {
            Err(_) if job.cancel.is_cancelled() => {
                Err(cancelled(job.timed_out.load(Ordering::SeqCst)))
            }
            other => other,
        }
    }
    fn publish_kb(&self, job: &Job, built: KbExportArtifact) -> Result<Ready, RpcError> {
        let kb = job.kb.clone().ok_or_else(storage_error)?;
        job.check_cancel()?;
        let reference = built.reference.clone();
        let file = self.fs.write(job, &built.bytes)?;
        let id = file.identity;
        let counts = built.counts.clone();
        let result = (|| {
            let expires = self.clock.now() + Duration::from_secs(self.settings.ttl_seconds);
            let expires_at = (Utc::now()
                + chrono::Duration::seconds(self.settings.ttl_seconds as i64))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
            let value = json!({
                "archive":reference,
                "filename":format!("kb-{}-{}.zip",kb.scope.as_str(),job.operation),
                "export_id":job.operation,
                "operation_id":job.operation,
                "expires_at":expires_at,
                "temporary":true,
                "scope":kb.scope.as_str(),
                "format":kb_export::FORMAT,
                "counts":counts,
                "not_full_backup":true,
                "sensitive":true,
            });
            {
                let mut state = job.state.lock().map_err(|_| storage_error())?;
                job.check_cancel()?;
                *state = State::Finalizing;
            }
            self.audit_kb(job, &kb, "ready", None, Some(&reference), Some(&counts))?;
            Ok(Ready {
                value,
                reference,
                file,
                expires,
            })
        })();
        if result.is_err() {
            self.fs.remove(job.operation, id)?;
        }
        result
    }
    fn audit_kb(
        &self,
        job: &Job,
        kb: &KbJob,
        outcome: &str,
        code: Option<&str>,
        reference: Option<&AssetRef>,
        counts: Option<&Value>,
    ) -> Result<(), RpcError> {
        let mut result = json!({
            "export_id":job.operation,
            "operation_id":job.operation,
            "format":kb_export::FORMAT,
            "scope":kb.scope.as_str(),
            "outcome":outcome,
            "temporary":true,
            "not_full_backup":true,
            "sensitive":true,
        });
        if let Some(code) = code {
            result["code"] = json!(code);
        }
        if let Some(reference) = reference {
            result["archive"] = serde_json::to_value(reference).map_err(|_| storage_error())?;
        }
        if let Some(counts) = counts {
            result["counts"] = counts.clone();
        }
        let mut store = self
            .kb_store(kb.scope)
            .lock()
            .map_err(|_| storage_error())?;
        store
            .kb_export_audit(kb.scope, job.operation, &kb.subject, &result)
            .map_err(|_| storage_error())
    }
    pub fn kb_options(&self, scope: KbScope) -> Result<Value, RpcError> {
        self.check_available()?;
        Ok(json!({
            "scope":scope.as_str(),
            "temporary":true,
            "not_full_backup":true,
            "sensitive":true,
            "max_archive_bytes":bundle::MAX_BUNDLE_BYTES as u64,
            "max_expanded_bytes":kb_export::MAX_EXPANDED_BYTES as u64,
            "settings":{
                "ttl_seconds":self.settings.ttl_seconds,
                "max_concurrent":self.settings.max_concurrent,
                "max_cached_exports":self.settings.max_cached_exports,
                "max_cache_bytes":self.settings.max_cache_bytes,
                "max_build_seconds":self.settings.max_build_seconds,
            },
            "notice":"Knowledge base export contains raw sensitive content; it is temporary, not a full backup, and is never uploaded automatically",
        }))
    }
    pub fn kb_status(
        &self,
        scope: KbScope,
        subject: &str,
        export_id: Uuid,
    ) -> Result<Value, RpcError> {
        self.check_available()?;
        let subject = subject.trim();
        let (state, operation, ready) = {
            let registry = self.jobs.lock().map_err(|_| storage_error())?;
            let Some(entry) = registry.entries.get(&export_id) else {
                let mut value = Self::kb_basic(export_id, scope);
                value["state"] = json!("expired");
                return Ok(value);
            };
            if !entry.job.matches_kb(scope, subject) {
                return Err(conflict());
            }
            let state = entry.job.state.lock().map_err(|_| storage_error())?;
            let ready = match &*state {
                State::Terminal {
                    result: Ok(ready), ..
                } if self.clock.now() < ready.expires => Some(ready.clone()),
                _ => None,
            };
            // Keep the classification under the same state lock as the clone.
            let status = match &*state {
                State::Building => {
                    if entry.job.cancel.is_cancelled() {
                        "cancellation_requested"
                    } else {
                        "building"
                    }
                }
                State::Finalizing => "finishing",
                State::Terminal { result: Ok(_), .. } if ready.is_some() => "ready",
                State::Terminal { result: Ok(_), .. } => "expired",
                State::Terminal { forget_after, .. } if self.clock.now() < *forget_after => {
                    if entry.job.timed_out.load(Ordering::SeqCst) {
                        "timed_out"
                    } else if entry.job.cancel.is_cancelled() {
                        "cancelled"
                    } else {
                        "failed"
                    }
                }
                _ => "expired",
            };
            (status, entry.job.operation, ready)
        };
        if let Some(ready) = ready
            && state == "ready"
        {
            let mut value = Self::kb_ready_value(operation, scope, &ready);
            value["state"] = json!(state);
            return Ok(value);
        }
        let mut value = Self::kb_basic(operation, scope);
        value["state"] = json!(state);
        Ok(value)
    }
    pub fn kb_cancel(
        &self,
        scope: KbScope,
        subject: &str,
        export_id: Uuid,
    ) -> Result<Value, RpcError> {
        self.check_available()?;
        let subject = subject.trim();
        let registry = self.jobs.lock().map_err(|_| storage_error())?;
        let entry = registry.entries.get(&export_id).ok_or_else(unavailable)?;
        if !entry.job.matches_kb(scope, subject) {
            return Err(conflict());
        }
        let state = entry.job.state.lock().map_err(|_| storage_error())?;
        let (effective, status) = match &*state {
            State::Building => {
                entry.job.cancel.cancel();
                (true, "cancellation_requested")
            }
            State::Finalizing => (false, "finishing"),
            State::Terminal {
                result: Ok(ready), ..
            } if self.clock.now() < ready.expires => (false, "ready"),
            State::Terminal { result: Ok(_), .. } => (false, "expired"),
            State::Terminal { forget_after, .. } if self.clock.now() < *forget_after => {
                if entry.job.timed_out.load(Ordering::SeqCst) {
                    (false, "timed_out")
                } else if entry.job.cancel.is_cancelled() {
                    (false, "cancelled")
                } else {
                    (false, "failed")
                }
            }
            _ => (false, "expired"),
        };
        Ok(json!({
            "export_id":export_id,
            "operation_id":entry.job.operation,
            "scope":scope.as_str(),
            "effective":effective,
            "state":status,
            "cancellation_requested":entry.job.cancel.is_cancelled(),
            "temporary":true,
        }))
    }
    pub fn kb_read(
        &self,
        scope: KbScope,
        subject: &str,
        export_id: Uuid,
        reference: AssetRef,
        offset: u64,
        limit: usize,
    ) -> Result<Value, RpcError> {
        if !(1..=CHUNK).contains(&limit) {
            return Err(RpcError::invalid_params(
                "asset page limit must be 1..65536",
            ));
        }
        crate::storage::Storage::validate_asset_reference(&reference)?;
        self.check_available()?;
        let subject = subject.trim();
        let (job, ready) = {
            let registry = self.jobs.lock().map_err(|_| storage_error())?;
            let entry = registry.entries.get(&export_id).ok_or_else(unavailable)?;
            if !entry.job.matches_kb(scope, subject) {
                return Err(conflict());
            }
            let state = entry.job.state.lock().map_err(|_| storage_error())?;
            let ready = match &*state {
                State::Terminal {
                    result: Ok(ready), ..
                } if self.clock.now() < ready.expires => ready.clone(),
                _ => return Err(unavailable()),
            };
            (entry.job.clone(), ready)
        };
        if reference.sha256 != ready.reference.sha256 || reference.bytes != ready.reference.bytes {
            return Err(conflict());
        }
        // Sync KbService.handle path: bound concurrent archive reads with the
        // same reader permits as session assets, without block_on/spawn_io.
        let _permit = self
            .readers
            .clone()
            .try_acquire_owned()
            .map_err(|_| busy())?;
        if self.clock.now() >= ready.expires || self.stop.is_cancelled() {
            return Err(unavailable());
        }
        let value = self.fs.read(export_id, &ready, offset, limit);
        // A slow read must not outlive TTL/shutdown or a terminal state change.
        if self.clock.now() >= ready.expires || self.stop.is_cancelled() {
            return Err(unavailable());
        }
        let value = value?;
        let state = job.state.lock().map_err(|_| storage_error())?;
        match &*state {
            State::Terminal {
                result: Ok(current),
                ..
            } if current.reference == ready.reference
                && current.file.identity == ready.file.identity => {}
            _ => return Err(unavailable()),
        }
        Ok(value)
    }

    fn request_timeout(&self, job: &Job) {
        let state = job.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*state, State::Building) {
            job.timed_out.store(true, Ordering::SeqCst);
            job.cancel.cancel();
        }
    }
    fn execute(&self, job: &Job) -> Result<Ready, RpcError> {
        #[cfg(test)]
        self.hooks.checkpoint("before_build");
        #[cfg(test)]
        let scans_before = crate::storage::journal_scan_count_for_test();
        let snapshot = {
            let store = self.store.lock().map_err(|_| storage_error())?;
            // Verify the journal once for both the tombstone and the snapshot.
            // A persisted identity is never permission to download again.
            let journal = match bundle::read_export_journal(
                &store,
                job.session,
                Some(job.operation),
                &job.cancel,
            ) {
                Ok(journal) => journal,
                Err(error) => {
                    drop(store);
                    if error.code == STORAGE_ERROR {
                        self.storage_failed();
                    }
                    return Err(error);
                }
            };
            if let Some(event) = &journal.previous {
                return Err(previous_identity(event, job.session, Some(job.options))?);
            }
            #[cfg(test)]
            self.hooks.record_build();
            job.check_cancel()
                .and_then(|_| {
                    bundle::snapshot_export(&store, job.session, journal, job.options, &job.cancel)
                })
                .map(|snapshot| (snapshot, store.workspace_assets()))
        };
        #[cfg(test)]
        {
            self.hooks.snapshot_scans.store(
                crate::storage::journal_scan_count_for_test() - scans_before,
                Ordering::SeqCst,
            );
            self.hooks.checkpoint("building");
        }
        let built = snapshot.and_then(|(snapshot, assets)| {
            // The reader carries only the workspace address space. References
            // come from the captured snapshot; the builder still checks bytes.
            snapshot.build(job.options, &job.cancel, &|reference| {
                #[cfg(test)]
                self.hooks.checkpoint("asset_read");
                assets.read(reference)
            })
        });
        #[cfg(test)]
        self.hooks.checkpoint("after_build");
        let result = built.and_then(|built| self.publish(job, built));
        if let Err(error) = &result {
            if error.code == STORAGE_ERROR {
                self.storage_failed();
            }
            // publish() itself commits the success draft. Its audit failure must
            // NEVER be followed by a different draft using the same event_id.
            let should_audit = {
                let mut state = job.state.lock().map_err(|_| storage_error())?;
                if matches!(*state, State::Building) {
                    *state = State::Finalizing;
                    true
                } else {
                    false
                }
            };
            if should_audit {
                let outcome = if job.timed_out.load(Ordering::SeqCst) {
                    "timed_out"
                } else if job.cancel.is_cancelled() {
                    "cancelled"
                } else {
                    "failed"
                };
                self.append_terminal(EventDraft {
                    event_id: job.operation,
                    session_id: job.session,
                    kind: "audit.note".into(),
                    created_at: utc_now(),
                    payload: json!({"type":"export_operation","operation_id":job.operation,
                        "scope":"session","redaction":job.options.redaction,"temporary":true,
                        "not_full_backup":true,"outcome":outcome}),
                })?;
            }
        }
        // Bundle cancellation has a deliberately static message. Preserve timeout
        // classification without ever echoing the failing history/body.
        match result {
            Err(_) if job.cancel.is_cancelled() => {
                Err(cancelled(job.timed_out.load(Ordering::SeqCst)))
            }
            other => other,
        }
    }
    fn publish(&self, job: &Job, built: BuiltExport) -> Result<Ready, RpcError> {
        job.check_cancel()?;
        let reference = AssetRef {
            sha256: format!("{:x}", Sha256::digest(&built.bytes)),
            bytes: built.bytes.len() as u64,
        };
        let file = self.fs.write(job, &built.bytes)?;
        let id = file.identity;
        // Drop archive bytes before the durable audit; only bounded metadata remains.
        let BuiltExport {
            bytes,
            replay,
            cutoff_seq,
            event_count,
            redacted,
            ..
        } = built;
        drop(bytes);
        let result = (|| {
            #[cfg(test)]
            self.hooks.checkpoint("before_commit");
            let expires = self.clock.now() + Duration::from_secs(self.settings.ttl_seconds);
            let expires_at = (Utc::now()
                + chrono::Duration::seconds(self.settings.ttl_seconds as i64))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
            let value = json!({"archive":reference,"filename":format!("{}{}.zip",job.session,if redacted {"-redacted"} else {""}),
                "replay":replay,"export_id":job.operation,"expires_at":expires_at,"temporary":true,
                "redacted":redacted,"scope":"session","cutoff_seq":cutoff_seq,"event_count":event_count,"not_full_backup":true});
            {
                let mut state = job.state.lock().map_err(|_| storage_error())?;
                job.check_cancel()?;
                // Cancellation linearizes HERE, before the fixed durable draft.
                *state = State::Finalizing;
            }
            #[cfg(test)]
            self.hooks.checkpoint("finalizing");
            self.append_terminal(EventDraft { event_id: job.operation, session_id: job.session,
                kind: "session.exported".into(), created_at: utc_now(),
                payload: json!({"type":"export_operation","operation_id":job.operation,"outcome":"ready",
                    "scope":"session","cutoff_seq":cutoff_seq,"event_count":event_count,
                    "redaction":job.options.redaction,"redacted":redacted,"temporary":true,
                    "expires_at":expires_at,"archive":reference,"not_full_backup":true}) })?;
            Ok(Ready {
                value,
                reference,
                file,
                expires,
            })
        })();
        if result.is_err() {
            self.fs.remove(job.operation, id)?;
        }
        result
    }
    fn append_terminal(&self, draft: EventDraft) -> Result<(), RpcError> {
        #[cfg(test)]
        let event_id = draft.event_id;
        let outcome = {
            let mut store = self.store.lock().map_err(|_| storage_error())?;
            store.append(draft)
        };
        #[cfg(test)]
        let outcome = self.hooks.append_outcome(event_id, outcome);
        match outcome {
            AppendOutcome::Committed(_) => Ok(()),
            AppendOutcome::RejectedBeforeWrite(error) => {
                if error.code == STORAGE_ERROR {
                    self.storage_failed();
                }
                Err(error)
            }
            AppendOutcome::Indeterminate { .. } => {
                self.storage_failed();
                Err(storage_error().with_data(json!({"certainty":"unknown"})))
            }
        }
    }
    fn complete(&self, job: &Job, result: Result<Ready, RpcError>) {
        let charge = result.as_ref().map_or(0, |ready| ready.reference.bytes);
        let forget_after = result.as_ref().map_or_else(
            |_| self.clock.now() + Duration::from_secs(self.settings.ttl_seconds),
            |ready| ready.expires,
        );
        let state_name = match &result {
            Ok(_) => "ready",
            Err(_) if job.timed_out.load(Ordering::SeqCst) => "timed_out",
            Err(_) if job.cancel.is_cancelled() => "cancelled",
            Err(_) => "failed",
        };
        {
            let mut registry = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = registry.entries.get_mut(&job.operation) {
                let old = entry.charge;
                entry.charge = charge;
                registry.charged = registry.charged - old + charge;
            }
            *job.state.lock().unwrap_or_else(|e| e.into_inner()) = State::Terminal {
                result,
                forget_after,
            };
        }
        job.done.notify_waiters();
        // Notification is descriptive only; no archive bytes or replay body.
        // KB export state is polled synchronously and has no session event stream.
        if job.kb.is_none() {
            let _ = self.events.send(json!({"jsonrpc":"2.0","method":"session.export.status",
                "params":{"session_id":job.session,"operation_id":job.operation,"export_id":job.operation,
                    "state":state_name,"temporary":true,"not_full_backup":true}}));
        }
    }
    pub fn cancel(&self, session: Uuid, operation: Uuid) -> Result<Value, RpcError> {
        let registry = self.jobs.lock().map_err(|_| storage_error())?;
        let entry = registry.entries.get(&operation).ok_or_else(unavailable)?;
        if entry.job.kb.is_some() || entry.job.session != session {
            return Err(conflict());
        }
        let state = entry.job.state.lock().map_err(|_| storage_error())?;
        let (effective, status) = match &*state {
            State::Building => {
                entry.job.cancel.cancel();
                (true, "cancellation_requested")
            }
            State::Finalizing => (false, "finishing"),
            State::Terminal {
                result: Ok(ready), ..
            } if self.clock.now() < ready.expires => (false, "ready"),
            State::Terminal { result: Err(_), .. } => (false, "finished"),
            _ => (false, "expired"),
        };
        Ok(
            json!({"export_id":operation,"operation_id":operation,"effective":effective,"state":status,
            "temporary":true,"cancellation_requested":effective}),
        )
    }
    pub async fn status(&self, session: Uuid, operation: Uuid) -> Result<Value, RpcError> {
        self.check_available()?;
        {
            let registry = self.jobs.lock().map_err(|_| storage_error())?;
            if let Some(entry) = registry.entries.get(&operation) {
                if entry.job.kb.is_some() || entry.job.session != session {
                    return Err(conflict());
                }
                let state = entry.job.state.lock().map_err(|_| storage_error())?;
                let mut value = json!({"export_id":operation,"operation_id":operation,"temporary":true,"not_full_backup":true});
                let status = match &*state {
                    State::Building => {
                        if entry.job.cancel.is_cancelled() {
                            "cancellation_requested"
                        } else {
                            "building"
                        }
                    }
                    State::Finalizing => "finishing",
                    State::Terminal {
                        result: Ok(ready), ..
                    } if self.clock.now() < ready.expires => {
                        // Deliberately exclude replay, archive bytes and failure text.
                        for key in [
                            "archive",
                            "expires_at",
                            "redacted",
                            "scope",
                            "cutoff_seq",
                            "event_count",
                            "filename",
                        ] {
                            value[key] = ready.value[key].clone();
                        }
                        "ready"
                    }
                    State::Terminal {
                        result: Err(_),
                        forget_after,
                    } if self.clock.now() < *forget_after => {
                        if entry.job.timed_out.load(Ordering::SeqCst) {
                            "timed_out"
                        } else if entry.job.cancel.is_cancelled() {
                            "cancelled"
                        } else {
                            "failed"
                        }
                    }
                    _ => "expired",
                };
                value["state"] = json!(status);
                return Ok(value);
            }
        }
        let store = self.store.clone();
        self.spawn_io(move || {
            let previous = {
                store
                    .lock()
                    .map_err(|_| storage_error())?
                    .event_status(session, operation)?
            };
            if let Some(event) = previous {
                let _ = previous_identity(&event, session, None)?;
                Ok(
                    json!({"export_id":operation,"operation_id":operation,"state":"expired",
                    "temporary":true,"available":false,"not_full_backup":true}),
                )
            } else {
                Err(unavailable())
            }
        })?
        .await
        .map_err(|_| storage_error())?
    }
    pub async fn read(
        &self,
        session: Uuid,
        export_id: Uuid,
        reference: AssetRef,
        offset: u64,
        limit: usize,
    ) -> Result<Value, RpcError> {
        if !(1..=CHUNK).contains(&limit) {
            return Err(RpcError::invalid_params(
                "asset page limit must be 1..65536",
            ));
        }
        self.check_available()?;
        let job = {
            let registry = self.jobs.lock().map_err(|_| storage_error())?;
            let entry = registry.entries.get(&export_id).ok_or_else(unavailable)?;
            if entry.job.kb.is_some()
                || entry.job.session != session
                || entry.job.operation != export_id
            {
                return Err(conflict());
            }
            entry.job.clone()
        };
        let ready = {
            let state = job.state.lock().map_err(|_| storage_error())?;
            match &*state {
                State::Terminal {
                    result: Ok(ready), ..
                } if self.clock.now() < ready.expires => ready.clone(),
                _ => return Err(unavailable()),
            }
        };
        if ready.reference.sha256 != reference.sha256 || ready.reference.bytes != reference.bytes {
            return Err(conflict());
        }
        let fs = self.fs.clone();
        let clock = self.clock.clone();
        let stop = self.stop.clone();
        #[cfg(test)]
        let hooks = self.hooks.clone();
        self.spawn_io(move || {
            if clock.now() >= ready.expires || stop.is_cancelled() {
                return Err(unavailable());
            }
            #[cfg(test)]
            hooks.checkpoint("before_asset_read");
            // Normal expiry may delete the file after the precheck. Recheck
            // lifecycle before classifying any filesystem failure as corruption.
            let value = fs.read(export_id, &ready, offset, limit);
            // A slow read or janitor delay cannot extend a capability lifetime.
            if clock.now() >= ready.expires || stop.is_cancelled() {
                return Err(unavailable());
            }
            let state = job.state.lock().map_err(|_| storage_error())?;
            if !matches!(&*state, State::Terminal { result: Ok(_), .. }) {
                return Err(unavailable());
            }
            value
        })?
        .await
        .map_err(|_| storage_error())?
    }
    pub fn options(&self) -> Value {
        json!({"redaction_modes":["full","metadata_only"],"scope":"session","temporary":true,
            "not_full_backup":true,"max_archive_bytes":RESERVATION,"max_expanded_bytes":128*MIB,
            "settings":{"ttl_seconds":self.settings.ttl_seconds,"max_concurrent":self.settings.max_concurrent,
                "max_cached_exports":self.settings.max_cached_exports,"max_cache_bytes":self.settings.max_cache_bytes,
                "max_build_seconds":self.settings.max_build_seconds},
            "notice":"Temporary session evidence only. Expires by TTL or restart; create a new operation to re-export. Not a full backup, import, or execution authority. Metadata-only may still contain sensitive metadata."})
    }
    fn cleanup_expired(&self) -> Result<(), RpcError> {
        let expired = {
            let registry = self.jobs.lock().map_err(|_| storage_error())?;
            let now = self.clock.now();
            let mut expired = Vec::new();
            for (operation, entry) in &registry.entries {
                let mut state = entry.job.state.lock().map_err(|_| storage_error())?;
                if let State::Terminal {
                    result,
                    forget_after,
                } = &*state
                    && now >= *forget_after
                {
                    expired.push((
                        *operation,
                        entry.job.clone(),
                        result.as_ref().ok().map(|ready| ready.file.identity),
                    ));
                    *state = State::Expiring;
                }
            }
            expired
        };
        for (operation, job, identity) in expired {
            // Retain accounting until deletion is durable. Failure is fail-closed.
            if let Some(identity) = identity {
                self.fs.remove(operation, identity)?;
            }
            let mut registry = self.jobs.lock().map_err(|_| storage_error())?;
            if let Some(entry) = registry.entries.remove(&operation) {
                registry.charged -= entry.charge;
            }
            drop(registry);
            job.done.notify_waiters();
        }
        Ok(())
    }
    pub fn shutdown(&self) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.stopping = true;
        self.stop.cancel();
        let registry = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        for entry in registry.entries.values() {
            let state = entry.job.state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*state, State::Building) {
                entry.job.cancel.cancel();
            }
        }
    }
    /// Cancel then collect our tasks. false means kernel IO has not cooperated
    /// within the budget; handles are retained for a later drain, never aborted.
    pub async fn drain(&self, budget: Duration) -> bool {
        self.shutdown();
        let deadline = tokio::time::Instant::now() + budget;
        let Ok(_drain) = tokio::time::timeout_at(deadline, self.drain_lock.lock()).await else {
            return false;
        };
        loop {
            let handle = self
                .tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .handles
                .pop();
            let Some(handle) = handle else {
                return true;
            };
            let mut lease = TaskLease {
                tasks: &self.tasks,
                handle: Some(handle),
            };
            if tokio::time::timeout_at(deadline, lease.handle.as_mut().expect("owned handle"))
                .await
                .is_err()
            {
                return false; // TaskLease returns the handle on timeout or cancellation.
            }
            lease.handle.take();
        }
    }
}

/// Durable event kind/session/id are the identity boundary. Payload fields only
/// narrow idempotency; they never create a filesystem/read/execution capability.
fn previous_identity(
    event: &JournalEvent,
    session: Uuid,
    options: Option<ExportOptions>,
) -> Result<RpcError, RpcError> {
    if event.session_id != session
        || !(event.kind == "session.exported"
            || event.kind == "audit.note" && event.payload["type"] == "export_operation")
    {
        return Err(conflict());
    }
    if let Some(options) = options
        && event.payload["redaction"] != json!(options.redaction)
    {
        return Err(conflict());
    }
    Ok(unavailable())
}

#[cfg(test)]
include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/unit/exports/support.rs"
));

#[cfg(all(test, unix))]
#[path = "../tests/unit/exports/tests.rs"]
mod tests;
