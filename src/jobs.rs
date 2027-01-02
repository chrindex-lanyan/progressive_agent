//! Session-owned, noninteractive background jobs.
//! Approval is consumed by the active Runtime before this service is called.
//! No PID is persisted, replayed, signalled after restart, or used as authority.
use crate::storage::{
    BackgroundJob, BackgroundJobOutputPage, MAX_ACTIVE_JOBS, MAX_JOBS_PER_SESSION,
    MAX_OUTPUT_CHUNKS_PER_PAGE, Storage,
};
use crate::tools::{
    OutputFn, PreparedTool, ProcessTracker, StartFn, ToolError, ToolHost, ToolOutcome,
};
use crate::wire::{CONFLICT, NOT_READY, RpcError, STORAGE_ERROR, notification};
use crate::workspace_backend::{RemoteToolPlan, WorkspaceBackend};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::sync::{Notify, broadcast};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const MAX_JOB_WAIT_MS: u64 = 30_000;
pub(crate) const FOREGROUND_WAIT: Duration = Duration::from_secs(10);
const CANCEL_WAIT: Duration = Duration::from_secs(30);

pub(crate) const JOB_ACCEPTED_HINT: &str = "Continue other work or end this turn. Pending completion wakes this session when allowed. Use job_read with job_id=job.id only if needed. Do not rerun.";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionArgs {
    session_id: Uuid,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JobArgs {
    session_id: Uuid,
    job_id: Uuid,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OutputArgs {
    session_id: Uuid,
    job_id: Uuid,
    #[serde(default)]
    after_seq: Option<u64>,
    #[serde(default)]
    limit: Option<usize>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitArgs {
    session_id: Uuid,
    job_id: Uuid,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

fn params<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, RpcError> {
    serde_json::from_value(value)
        .map_err(|_| RpcError::invalid_params("invalid background job parameters"))
}
pub(crate) fn terminal(job: &BackgroundJob) -> bool {
    matches!(
        job.status.as_str(),
        "completed" | "failed" | "cancelled" | "interrupted"
    )
}

/// A later script can fail to start. Do not present its predecessor's
/// successful exit as the outcome of an unsuccessful batch.
pub(crate) fn reports_last_exit(status: &str, last_succeeded: bool) -> bool {
    status == "completed" || !last_succeeded
}

fn active(job: &BackgroundJob) -> bool {
    matches!(job.status.as_str(), "starting" | "running" | "cancelling")
}

fn unavailable(message: &'static str) -> RpcError {
    RpcError::new(NOT_READY, message)
}

enum JobPlan {
    Local(Box<PreparedTool>),
    Remote(Box<RemoteToolPlan>, Arc<dyn WorkspaceBackend>),
}

struct ActiveJob {
    session: Uuid,
    background: bool,
    cancel: CancellationToken,
}

pub struct JobService {
    workspace_gate: Arc<crate::workspace_gate::WorkspaceGate>,
    store: Arc<Mutex<Storage>>,
    tools: Arc<ToolHost>,
    events: broadcast::Sender<Value>,
    revoked: Arc<AtomicBool>,
    failed: AtomicBool,
    on_storage_failure: Arc<dyn Fn() + Send + Sync>,
    stop: CancellationToken,
    lifecycle: tokio::sync::Mutex<()>,
    active: Mutex<HashMap<Uuid, ActiveJob>>,
    stopped_sessions: Mutex<HashMap<Uuid, bool>>,
    workers: Mutex<Vec<(Uuid, JoinHandle<()>)>>,
    changed: Notify,
    runtime: OnceLock<Weak<crate::runtime::RuntimeService>>,
    // Core-local observer references only; never persisted or recovered by PID.
    observations: Mutex<VecDeque<(Uuid, Arc<ProcessTracker>)>>,
}

impl JobService {
    pub fn new(
        store: Arc<Mutex<Storage>>,
        tools: Arc<ToolHost>,
        events: broadcast::Sender<Value>,
        on_storage_failure: Arc<dyn Fn() + Send + Sync>,
    ) -> Arc<Self> {
        let revoked = match store.lock() {
            Ok(store) => store.poison_flag(),
            Err(error) => {
                let flag = error.into_inner().poison_flag();
                flag.store(true, Ordering::Release);
                flag
            }
        };
        let workspace_gate = store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .workspace_gate();
        Arc::new(Self {
            workspace_gate,
            store,
            tools,
            events,
            revoked,
            failed: AtomicBool::new(false),
            on_storage_failure,
            stop: CancellationToken::new(),
            lifecycle: tokio::sync::Mutex::new(()),
            active: Mutex::new(HashMap::new()),
            stopped_sessions: Mutex::new(HashMap::new()),
            workers: Mutex::new(Vec::new()),
            changed: Notify::new(),
            runtime: OnceLock::new(),
            observations: Mutex::new(VecDeque::new()),
        })
    }

    pub(crate) fn install_runtime(&self, runtime: Weak<crate::runtime::RuntimeService>) {
        let _ = self.runtime.set(runtime);
    }

    fn storage_failed(&self) {
        self.revoked.store(true, Ordering::Release);
        self.stop.cancel();
        for active in self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            active.cancel.cancel();
        }
        if !self.failed.swap(true, Ordering::AcqRel) {
            (self.on_storage_failure)();
        }
        self.changed.notify_waiters();
    }

    async fn db<T, F>(&self, work: F) -> Result<T, RpcError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Storage) -> Result<T, RpcError> + Send + 'static,
    {
        if self.revoked.load(Ordering::Acquire) {
            return Err(RpcError::new(
                STORAGE_ERROR,
                "background job storage requires recovery",
            ));
        }
        let store = self.store.clone();
        let result = tokio::task::spawn_blocking(move || {
            let mut store = store.lock().map_err(|_| {
                RpcError::new(STORAGE_ERROR, "background job storage mutex poisoned")
            })?;
            if store.is_poisoned() {
                return Err(RpcError::new(
                    STORAGE_ERROR,
                    "background job storage requires recovery",
                ));
            }
            work(&mut store)
        })
        .await
        .map_err(|_| RpcError::new(STORAGE_ERROR, "background job storage worker failed"))
        .and_then(|value| value);
        if result
            .as_ref()
            .err()
            .is_some_and(|error| error.code == STORAGE_ERROR)
            || self.revoked.load(Ordering::Acquire)
        {
            self.storage_failed();
        }
        result
    }

    fn emit(&self, method: &str, job: &BackgroundJob) {
        match serde_json::to_value(job) {
            Ok(value) => {
                let _ = self.events.send(notification(method, value));
            }
            Err(_) => self.storage_failed(),
        }
    }

    /// Runtime calls this only after tool.started and the ordinary approval chain.
    /// The one-shot permit is consumed before durable registration and dispatch.
    pub(crate) async fn start(
        self: &Arc<Self>,
        session: Uuid,
        prepared: PreparedTool,
        admission: StartFn,
    ) -> Result<BackgroundJob, RpcError> {
        self.start_managed(session, JobPlan::Local(Box::new(prepared)), admission)
            .await
    }

    pub(crate) async fn start_remote(
        self: &Arc<Self>,
        session: Uuid,
        prepared: RemoteToolPlan,
        admission: StartFn,
        backend: Arc<dyn WorkspaceBackend>,
    ) -> Result<BackgroundJob, RpcError> {
        self.start_managed(
            session,
            JobPlan::Remote(Box::new(prepared), backend),
            admission,
        )
        .await
    }

    async fn start_managed(
        self: &Arc<Self>,
        session: Uuid,
        plan: JobPlan,
        admission: StartFn,
    ) -> Result<BackgroundJob, RpcError> {
        let workspace_lease = self.workspace_gate.execute()?;
        let (id, name, arguments, risk, reasons, summary, hash) = match &plan {
            JobPlan::Local(p) => (
                p.call_id,
                &p.name,
                &p.arguments,
                &p.risk,
                &p.risk_reasons,
                &p.summary,
                &p.digest,
            ),
            JobPlan::Remote(p, _) => (
                p.call_id,
                &p.name,
                &p.arguments,
                &p.risk,
                &p.risk_reasons,
                &p.summary,
                &p.digest,
            ),
        };
        if name != "job.start" || id.is_nil() {
            return Err(RpcError::invalid_params(
                "invalid background job prepared plan",
            ));
        }
        // drain takes the same async gate before its first empty check. A start
        // already doing durable admission must register its worker before drain.
        let _lifecycle = self.lifecycle.lock().await;
        if self.stop.is_cancelled()
            || self
                .stopped_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&session)
        {
            return Err(unavailable("session is stopped or Core is shutting down"));
        }
        admission().map_err(|error| RpcError::new(CONFLICT, error.code))?;
        let mut request = json!({
            "call_id":id,"name":name,"arguments":arguments,"risk":risk,
            "risk_reasons":reasons,"summary":summary,"plan_hash":hash,
        });
        if matches!(plan, JobPlan::Remote(..)) {
            request["source"] = json!("ssh");
        }
        let (job, existing) = self
            .db(move |store| store.create_background_job(id, session, request))
            .await?;
        if existing {
            return Ok(job);
        }
        let cancel = self.stop.child_token();
        // begin_session_stop uses the same lock order. The fence recheck and
        // active registration are atomic with respect to its fence+scan.
        let stopped_sessions = self
            .stopped_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        {
            let mut active_jobs = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if self.stop.is_cancelled() || stopped_sessions.contains_key(&session) {
                cancel.cancel();
            }
            active_jobs.insert(
                id,
                ActiveJob {
                    session,
                    background: true,
                    cancel: cancel.clone(),
                },
            );
        }
        self.changed.notify_waiters();
        self.emit("job.started", &job);
        let service = self.clone();
        let worker = tokio::spawn(async move {
            let _workspace = workspace_lease;
            service.execute(id, session, plan, cancel).await;
        });
        let mut workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        workers.retain(|(id, worker)| !worker.is_finished() || active.contains_key(id));
        drop(active);
        workers.push((id, worker));
        drop(workers);
        self.changed.notify_waiters();
        Ok(job)
    }

    /// Run once under foreground admission, then transfer the same execution to
    /// durable job supervision after the soft wait. No second permit or spawn.
    pub(crate) async fn foreground(
        self: &Arc<Self>,
        session: Uuid,
        prepared: PreparedTool,
        admission: StartFn,
        owner_cancel: CancellationToken,
        not_after: std::time::Instant,
        wait: Duration,
    ) -> Result<ToolOutcome, RpcError> {
        let workspace = self.workspace_gate.execute()?;
        if prepared.name != "command.execute" || prepared.call_id.is_nil() {
            return Err(RpcError::invalid_params("invalid foreground command plan"));
        }
        let lifecycle = self.lifecycle.lock().await;
        let id = prepared.call_id;
        let cancel = self.stop.child_token();
        {
            // Boundary legality remains with the Runtime's one-shot admission:
            // only the current Owner/step may spawn. Immediate fences both phases.
            let stopped = self
                .stopped_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if self.stop.is_cancelled()
                || stopped.get(&session) == Some(&true)
                || active.contains_key(&id)
            {
                return Err(unavailable(
                    "command is already active, session stopped immediately or Core shutting down",
                ));
            }
            active.insert(
                id,
                ActiveJob {
                    session,
                    background: false,
                    cancel: cancel.clone(),
                },
            );
        }
        if owner_cancel.is_cancelled() {
            cancel.cancel();
        }
        let caller_cancel = CancellationToken::new();
        let caller_guard = caller_cancel.clone().drop_guard();
        let (reply, result) = tokio::sync::oneshot::channel();
        let service = self.clone();
        let worker = tokio::spawn(async move {
            let _workspace = workspace;
            let mut reply = Some(reply);
            let result: Result<Option<ToolOutcome>, RpcError> = async {
                let request = json!({
                    "call_id":id,"name":prepared.name,"arguments":prepared.arguments,
                    "risk":prepared.risk,"risk_reasons":prepared.risk_reasons,
                    "summary":prepared.summary,"plan_hash":prepared.digest,
                });
                let observer = Arc::new(ProcessTracker::new());
                // ToolHost only sends accepted bytes, bounded by max_output_bytes.
                // Keep this receiver for the entire execution: promotion drains
                // the original prefix before subsequently arriving chunks.
                let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<(bool, Vec<u8>)>();
                let output: OutputFn = Box::new(move |stdout, bytes| {
                    sender.send((stdout, bytes.to_vec()))
                        .map_err(|_| ToolError::new("output_persistence_failed", false))
                });
                let mut execute = Box::pin(service.tools.execute_observed(
                    prepared, cancel.clone(), admission, Some(not_after),
                    service.revoked.clone(), (output, observer.clone()),
                ));
                let early = tokio::select! {
                    biased;
                    outcome = &mut execute => Some(outcome),
                    _ = owner_cancel.cancelled() => {
                        cancel.cancel(); Some(execute.as_mut().await)
                    }
                    _ = caller_cancel.cancelled() => {
                        cancel.cancel(); Some(execute.as_mut().await)
                    }
                    _ = tokio::time::sleep(wait) => None,
                };
                if let Some(outcome) = early {
                    return Ok(Some(outcome));
                }
                // Do not promote cancelled or already-expired foreground work.
                if owner_cancel.is_cancelled() || cancel.is_cancelled()
                    || std::time::Instant::now() >= not_after
                {
                    cancel.cancel();
                    return Ok(Some(execute.await));
                }
                let withdrawn = CancellationToken::new();
                let promotion = service.db({
                    let service = service.clone();
                    let (withdrawn, owner, caller, cancel) = (
                        withdrawn.clone(), owner_cancel.clone(), caller_cancel.clone(), cancel.clone(),
                    );
                    move |store| {
                        // Recheck after acquiring Storage, not while queued for it.
                        if withdrawn.is_cancelled() || owner.is_cancelled() || caller.is_cancelled()
                            || cancel.is_cancelled() || std::time::Instant::now() >= not_after
                            || service.runtime.get().and_then(Weak::upgrade)
                                .is_some_and(|runtime| runtime.foreground_promotion_blocked(session))
                            || service.stopped_sessions.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&session)
                        {
                            return Ok(None);
                        }
                        let (job, existing) = store.create_background_job(id, session, request)?;
                        if existing { return Ok(Some((job, true))); }
                        // A stop racing the write either sees the background entry
                        // or wins this recheck. Quota rejection never changes phase.
                        let stopped = service.stopped_sessions.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(entry) = service.active.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&id) {
                            entry.background = true;
                            if stopped.contains_key(&session) { entry.cancel.cancel(); }
                        }
                        drop(stopped);
                        store.mark_background_running(id).map(|job| Some((job, false)))
                    }
                });
                tokio::pin!(promotion);
                // Storage may be blocked. The only process future must still
                // enforce its hard deadline, collect output, and reap on cancel.
                let mut completed = None;
                let created = loop {
                    tokio::select! {
                        biased;
                        _ = owner_cancel.cancelled(), if !cancel.is_cancelled() => cancel.cancel(),
                        _ = caller_cancel.cancelled(), if !cancel.is_cancelled() => cancel.cancel(),
                        outcome = &mut execute, if completed.is_none() => {
                            withdrawn.cancel();
                            completed = Some(outcome);
                        }
                        created = &mut promotion => break created,
                    }
                };
                let job = match created {
                    Ok(Some((job, false))) => job,
                    rejected => {
                        if matches!(rejected, Ok(Some(_)))
                            || matches!(&rejected, Err(error) if error.code == STORAGE_ERROR)
                        {
                            cancel.cancel();
                        }
                        let mut outcome = match completed {
                            Some(outcome) => outcome,
                            None => tokio::select! {
                                biased;
                                _ = owner_cancel.cancelled() => { cancel.cancel(); execute.as_mut().await }
                                _ = caller_cancel.cancelled() => { cancel.cancel(); execute.as_mut().await }
                                outcome = &mut execute => outcome,
                            },
                        };
                        match rejected {
                            Ok(None) => {},
                            Ok(Some(_)) => {
                                outcome.result["background_promotion"] = json!({
                                    "accepted":false,"reason":"job identity already exists; execution cancelled, not retried"
                                });
                            }
                            Err(error) if error.code == STORAGE_ERROR => return Err(error),
                            Err(error) => {
                                outcome.result["background_promotion"] = json!({
                                    "accepted":false,"reason":error.message,"foreground_wait_ms":wait.as_millis() as u64,
                                    "continued_in_foreground":true
                                });
                            }
                        }
                        return Ok(Some(outcome));
                    }
                };
                {
                    let mut observations = service.observations.lock().unwrap_or_else(|e| e.into_inner());
                    if observations.len() >= 128 { observations.pop_front(); }
                    observations.push_back((id, observer));
                }
                let writer = service.output_writer(id, receiver, cancel.clone());
                service.emit("job.started", &job);
                // Finalize any durable row even if acknowledgement was revoked.
                if owner_cancel.is_cancelled() || caller_cancel.is_cancelled() { cancel.cancel(); }
                if completed.is_none() && !cancel.is_cancelled()
                    && std::time::Instant::now() < not_after
                {
                    let accepted = ToolOutcome {
                        status:"completed".into(),effect:"confirmed".into(),
                        result:json!({"code":"job_accepted","job":job,
                            "promoted_from_foreground":true,"foreground_wait_ms":wait.as_millis() as u64,
                            "business_success":null,
                            "hint":JOB_ACCEPTED_HINT}),
                        artifacts:Vec::new(),
                    };
                    if let Some(reply) = reply.take()
                        && reply.send(Ok(accepted)).is_err()
                    { cancel.cancel(); }
                }
                let outcome = match completed {
                    Some(outcome) => outcome,
                    None => tokio::select! {
                        biased;
                        _ = caller_cancel.cancelled() => { cancel.cancel(); execute.as_mut().await }
                        outcome = &mut execute => outcome,
                    },
                };
                drop(execute);
                service.finish_execution(id, session, outcome, writer, cancel.clone(), reply.is_some()).await
            }.await;
            if let Some(reply) = reply {
                let _ = reply.send(result.and_then(|outcome| {
                    outcome.ok_or_else(|| unavailable("foreground result unavailable"))
                }));
            }
            service
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            service.changed.notify_waiters();
        });
        {
            let mut workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            // Preserve failed workers for drain to record their unknown state.
            let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            workers.retain(|(id, worker)| !worker.is_finished() || active.contains_key(id));
            workers.push((id, worker));
        }
        drop(lifecycle);
        self.changed.notify_waiters();
        let outcome = result.await;
        // Dropping before receipt instead cancels the supervised execution.
        let _ = caller_guard.disarm();
        outcome.unwrap_or_else(|_| {
            Ok(ToolOutcome {
                status: "unknown".into(),
                effect: "unknown".into(),
                result: json!({"code":"foreground_worker_lost","business_success":false}),
                artifacts: Vec::new(),
            })
        })
    }

    async fn execute(
        self: Arc<Self>,
        id: Uuid,
        session: Uuid,
        plan: JobPlan,
        cancel: CancellationToken,
    ) {
        let running = match self
            .db(move |store| store.mark_background_running(id))
            .await
        {
            Ok(job) => job,
            Err(error) => {
                log::error!(
                    "background job could not enter running state: {}",
                    error.code
                );
                self.active
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                self.changed.notify_waiters();
                return;
            }
        };
        if running.status != "running"
            || self.stop.is_cancelled()
            || self
                .stopped_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&session)
        {
            cancel.cancel();
        }
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<(bool, Vec<u8>)>();
        let writer = self.output_writer(id, receiver, cancel.clone());
        let output: OutputFn = Box::new(move |stdout, bytes| {
            sender
                .send((stdout, bytes.to_vec()))
                .map_err(|_| ToolError::new("output_persistence_failed", false))
        });
        let outcome = match plan {
            JobPlan::Local(prepared) => {
                let observer = Arc::new(ProcessTracker::new());
                {
                    let mut observations =
                        self.observations.lock().unwrap_or_else(|e| e.into_inner());
                    if observations.len() >= 128 {
                        observations.pop_front();
                    }
                    observations.push_back((id, observer.clone()));
                }
                self.tools
                    .execute_background_observed(
                        *prepared,
                        cancel.clone(),
                        Box::new(|| Ok(())),
                        self.revoked.clone(),
                        output,
                        observer,
                    )
                    .await
            }
            JobPlan::Remote(prepared, backend) => {
                match backend.execute_remote_job(*prepared, cancel.clone(), output) {
                    Some(execution) => execution.await,
                    None => ToolOutcome {
                        status: "failed".into(),
                        effect: "none".into(),
                        result: json!({"code":"remote_job_unavailable","business_success":false,"scripts":[],"output_complete":true}),
                        artifacts: Vec::new(),
                    },
                }
            }
        };
        let _ = self
            .finish_execution(id, session, outcome, writer, cancel, false)
            .await;
    }

    fn output_writer(
        self: &Arc<Self>,
        id: Uuid,
        mut receiver: tokio::sync::mpsc::UnboundedReceiver<(bool, Vec<u8>)>,
        cancel: CancellationToken,
    ) -> JoinHandle<Result<(), RpcError>> {
        let service = self.clone();
        tokio::spawn(async move {
            let mut offsets = [0_u64, 0_u64];
            while let Some((stdout, bytes)) = receiver.recv().await {
                let index = usize::from(!stdout);
                let offset = offsets[index];
                let stream = if stdout { "stdout" } else { "stderr" };
                let length = bytes.len() as u64;
                if let Err(error) = service
                    .db(move |store| store.append_background_output(id, stream, offset, &bytes))
                    .await
                {
                    cancel.cancel();
                    return Err(error);
                }
                offsets[index] = offsets[index].checked_add(length).ok_or_else(|| {
                    cancel.cancel();
                    RpcError::new(STORAGE_ERROR, "background output offset overflow")
                })?;
            }
            Ok(())
        })
    }

    async fn finish_execution(
        &self,
        id: Uuid,
        session: Uuid,
        mut outcome: ToolOutcome,
        writer: JoinHandle<Result<(), RpcError>>,
        cancel: CancellationToken,
        foreground_reply: bool,
    ) -> Result<Option<ToolOutcome>, RpcError> {
        // A lost start acknowledgement cannot establish whether a remote
        // child exists. Never infer reaping from an empty script list then.
        let spawned = if outcome.result.get("spawned") == Some(&Value::Null) {
            None
        } else {
            Some(
                outcome.status == "unknown"
                    || outcome.result["scripts"]
                        .as_array()
                        .is_some_and(|scripts| !scripts.is_empty()),
            )
        };
        outcome.result["spawned"] = json!(spawned);
        let writer_result = match writer.await {
            Ok(result) => result,
            Err(_) => {
                cancel.cancel();
                Err(RpcError::new(
                    STORAGE_ERROR,
                    "background output writer failed",
                ))
            }
        };
        if let Err(error) = writer_result {
            if error.code == STORAGE_ERROR {
                self.storage_failed();
            }
            outcome = ToolOutcome {
                status: "unknown".into(),
                effect: "unknown".into(),
                result: json!({"code":"output_persistence_failed","business_success":false,
                    "output_complete":false,"spawned":spawned,"scripts":outcome.result["scripts"].clone()}),
                artifacts: Vec::new(),
            };
        }
        // An interrupted writer can leave partial changes even after every
        // child has been reaped. Use the process receipts for this fact.
        let reaped = outcome.result["scripts"].as_array().is_some_and(|scripts| {
            (spawned == Some(false) || !scripts.is_empty())
                && scripts.iter().all(|script| script["reaped"] == true)
        });
        outcome.result["reaped"] = json!(reaped);
        match self.persist_artifacts(&mut outcome, foreground_reply).await {
            Ok(()) => {}
            Err(_) => {
                self.storage_failed();
                outcome = ToolOutcome {
                    status: "unknown".into(),
                    effect: "unknown".into(),
                    result: json!({"code":"artifact_persistence_failed","business_success":false,
                        "output_complete":false,"spawned":spawned,"reaped":reaped}),
                    artifacts: Vec::new(),
                };
            }
        }
        // A job can fail to launch after job.start has already been accepted.
        crate::tools::add_command_permission_hint(&mut outcome.result);
        let truncated = outcome.result["output_complete"] != true;
        let status = match outcome.status.as_str() {
            "completed" => "completed",
            "cancelled" => "cancelled",
            _ => "failed",
        };
        let session_stopped = self
            .stopped_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&session);
        let reason = if status == "cancelled" && self.stop.is_cancelled() {
            Some("core_shutdown".to_owned())
        } else if status == "cancelled" && session_stopped {
            Some("session_stopped".to_owned())
        } else if status == "cancelled" {
            None
        } else if status == "completed" && outcome.result["business_success"] == false {
            // Completion describes supervision. Preserve the command failure
            // in the small wake notice even when no job.read is requested.
            let last = outcome.result["scripts"]
                .as_array()
                .and_then(|rows| rows.last());
            Some(
                if last.is_some_and(|row| row["signal"].is_number()) {
                    "terminated_by_signal"
                } else if outcome.result["exit_code"]
                    .as_i64()
                    .or_else(|| last.and_then(|row| row["exit_code"].as_i64()))
                    .is_some_and(|code| code != 0)
                {
                    "nonzero_exit"
                } else {
                    "command_failed"
                }
                .to_owned(),
            )
        } else {
            outcome.result["code"].as_str().map(str::to_owned)
        };
        let result = outcome.result.clone();
        let effect = outcome.effect.clone();
        let shutdown = self.stop.clone();
        let committed = match self
            .db(move |store| {
                store.finish_background_job_inner(
                    id,
                    status,
                    &effect,
                    reason.as_deref(),
                    result,
                    truncated,
                    // The original tool result carries foreground completion.
                    !foreground_reply && !shutdown.is_cancelled(),
                )
            })
            .await
        {
            Ok(job) => {
                self.emit("job.finished", &job);
                // Only background completion needs a wake after the terminal
                // row and notice are committed. Shutdown never requests a wake.
                if !foreground_reply
                    && !self.stop.is_cancelled()
                    && let Some(runtime) = self.runtime.get().and_then(Weak::upgrade)
                    && let Err(error) = runtime.notify_job_input(job.session_id).await
                {
                    // The notice remains durable; never turn wake failure into
                    // command retry or a fabricated successful injection.
                    log::warn!("background job notification wake failed: {}", error.message);
                }
                Ok(())
            }
            Err(error) => {
                log::error!("background job terminal record failed: {}", error.code);
                Err(error)
            }
        };
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        self.changed.notify_waiters();
        committed?;
        Ok(foreground_reply.then_some(outcome))
    }

    async fn persist_artifacts(
        &self,
        outcome: &mut ToolOutcome,
        retain: bool,
    ) -> Result<(), RpcError> {
        let mut persisted = Vec::new();
        for artifact in std::mem::take(&mut outcome.artifacts) {
            if format!("{:x}", Sha256::digest(&artifact.bytes)) != artifact.sha256 {
                return Err(RpcError::new(
                    STORAGE_ERROR,
                    "background artifact digest mismatch",
                ));
            }
            // An unacknowledged durable handoff still needs the normal
            // Runtime tool-result registration as well as the job's assets.
            let retained = retain.then(|| artifact.bytes.clone());
            let bytes = artifact.bytes;
            let expected = artifact.sha256.clone();
            let reference = self.db(move |store| store.put_asset(&bytes)).await?;
            if reference.sha256 != expected {
                return Err(RpcError::new(
                    STORAGE_ERROR,
                    "persisted background artifact digest mismatch",
                ));
            }
            persisted.push(json!({"asset":reference,"media_type":artifact.media_type}));
            if let Some(bytes) = retained {
                outcome
                    .artifacts
                    .push(crate::tools::Artifact { bytes, ..artifact });
            }
        }
        outcome.result["artifacts"] = Value::Array(persisted);
        Ok(())
    }

    pub(crate) async fn read(
        &self,
        session: Uuid,
        id: Uuid,
        after_seq: u64,
        limit: usize,
        timeout: Duration,
        inspect_process: bool,
    ) -> Result<Value, RpcError> {
        if limit == 0 || limit > MAX_OUTPUT_CHUNKS_PER_PAGE {
            return Err(RpcError::invalid_params(
                "background output limit must be 1..32",
            ));
        }
        if !timeout.is_zero() {
            self.wait(session, id, timeout).await?;
        }
        // A job can finish between waiting and reading. Observe status and
        // bytes under the same storage lock so this receipt can acknowledge it.
        let (job, page, bytes) = self
            .db(move |store| {
                // Keep the original page for audit. Adjust only the text input
                // while the status, page and any boundary reads still agree.
                let mut bytes = Vec::new();
                let (job, page) =
                    store.background_job_snapshot(session, id, after_seq, limit, |b| {
                        bytes.push(b)
                    })?;
                for stream in ["stdout", "stderr"] {
                    let mut chunks = page
                        .chunks
                        .iter()
                        .zip(&mut bytes)
                        .filter(|(c, _)| c.stream == stream)
                        .peekable();
                    if let Some((chunk, data)) = chunks.peek_mut()
                        && chunk.offset > 0
                        && data.first().is_some_and(|b| b & 0xc0 == 0x80)
                    {
                        data.splice(..0, store.background_utf8_prefix(id, stream, after_seq)?);
                    }
                    let mut utf16 = None;
                    while let Some((chunk, data)) = chunks.next() {
                        if data.starts_with(&[0xff, 0xfe]) || data.starts_with(&[0xfe, 0xff]) {
                            utf16 = Some([data[0], data[1]]);
                        } else if let Some(bom) = utf16 {
                            data.splice(..0, bom);
                        } else if let Some(end) = data.iter().rposition(|b| b & 0xc0 != 0x80)
                            && std::str::from_utf8(&data[end..])
                                .is_err_and(|e| e.error_len().is_none())
                        {
                            // Only the unfinished suffix moves, even if earlier
                            // bytes in this chunk could not be decoded.
                            if let Some((_, next)) = chunks.peek_mut() {
                                if next.first().is_some_and(|b| b & 0xc0 == 0x80) {
                                    next.splice(..0, data.drain(end..));
                                }
                            } else if !terminal(&job)
                                || page.has_more
                                    && store.background_utf8_continues(id, stream, chunk.seq)?
                            {
                                data.truncate(end);
                            }
                        }
                    }
                }
                Ok((job, page, bytes))
            })
            .await?;
        let timed_out = !timeout.is_zero() && !terminal(&job);
        let mut page = serde_json::to_value(page).map_err(|_| {
            self.storage_failed();
            RpcError::new(STORAGE_ERROR, "background output encoding failed")
        })?;
        for (chunk, bytes) in page["chunks"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .zip(bytes)
        {
            chunk["text"] = Value::String(
                crate::platform::decode_command_output(&bytes)
                    .0
                    .into_owned(),
            );
        }
        let mut result = json!({"job":job,"timed_out":timed_out,"output":page});
        if inspect_process {
            // wait/status checked session ownership before consulting Core-local
            // references. Historical status is deliberately left unchanged.
            let observer = self
                .observations
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|(job, _)| *job == id)
                .map(|(_, observer)| observer.clone());
            result["process_inspection"] = observer.map_or_else(
                || {
                    json!({
                        "observed_at":chrono::Utc::now().to_rfc3339(),
                        "scope":"same_core_owned_processes","state":"unverifiable",
                        "reason":"trusted_reference_unavailable_or_released",
                        "group_state":"unverifiable","processes":[],
                    })
                },
                |observer| observer.inspect(),
            );
        }
        Ok(result)
    }

    pub async fn handle(self: &Arc<Self>, method: &str, value: Value) -> Result<Value, RpcError> {
        match method {
            "job.list" => {
                let args: SessionArgs = params(value)?;
                let session = args.session_id;
                let jobs = self
                    .db(move |store| store.list_background_jobs(session))
                    .await?;
                Ok(json!({"jobs":jobs,"limits":{"max_active":MAX_ACTIVE_JOBS,
                    "max_history_per_session":MAX_JOBS_PER_SESSION,
                    "max_output_chunks_per_page":MAX_OUTPUT_CHUNKS_PER_PAGE,
                    "max_wait_ms":MAX_JOB_WAIT_MS}}))
            }
            "job.status" => {
                let args: JobArgs = params(value)?;
                Ok(json!({"job":self.status(args.session_id,args.job_id).await?}))
            }
            "job.output" => {
                let args: OutputArgs = params(value)?;
                let session = args.session_id;
                let id = args.job_id;
                let after = args.after_seq.unwrap_or(0);
                let limit = args.limit.unwrap_or(8);
                if limit == 0 || limit > MAX_OUTPUT_CHUNKS_PER_PAGE {
                    return Err(RpcError::invalid_params(
                        "background output limit must be 1..32",
                    ));
                }
                let page: BackgroundJobOutputPage = self
                    .db(move |store| store.background_job_output(session, id, after, limit))
                    .await?;
                Ok(serde_json::to_value(page).map_err(|_| {
                    RpcError::new(STORAGE_ERROR, "background output encoding failed")
                })?)
            }
            "job.wait" => {
                let args: WaitArgs = params(value)?;
                let timeout = args.timeout_ms.unwrap_or(MAX_JOB_WAIT_MS);
                if timeout > MAX_JOB_WAIT_MS {
                    return Err(RpcError::invalid_params("background wait exceeds 30000 ms"));
                }
                self.wait(args.session_id, args.job_id, Duration::from_millis(timeout))
                    .await
            }
            "job.cancel" => {
                let args: JobArgs = params(value)?;
                self.cancel(args.session_id, args.job_id).await
            }
            _ => Err(RpcError::new(-32601, "unknown background job method")),
        }
    }

    async fn status(&self, session: Uuid, id: Uuid) -> Result<BackgroundJob, RpcError> {
        self.db(move |store| store.background_job(session, id))
            .await
    }

    async fn wait(&self, session: Uuid, id: Uuid, duration: Duration) -> Result<Value, RpcError> {
        let deadline = tokio::time::Instant::now() + duration;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let job = self.status(session, id).await?;
            if terminal(&job) || duration.is_zero() {
                return Ok(json!({"job":job,"timed_out":false}));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(json!({"job":job,"timed_out":true}));
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                let job = self.status(session, id).await?;
                return Ok(json!({"job":job,"timed_out":!terminal(&job)}));
            }
        }
    }

    async fn cancel(&self, session: Uuid, id: Uuid) -> Result<Value, RpcError> {
        let job = self.status(session, id).await?;
        if active(&job) {
            self.db(move |store| store.request_background_cancel(id, "user_cancelled"))
                .await?;
            if let Some(active) = self
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&id)
            {
                active.cancel.cancel();
            }
            self.changed.notify_waiters();
        }
        let mut result = self.wait(session, id, CANCEL_WAIT).await?;
        if terminal(&job) {
            result["cancel_requested"] = json!(false);
            result["reason"] = json!("terminal_job_cannot_cancel_residual_processes");
        }
        Ok(result)
    }

    /// Synchronous stop fence: no later start can escape this session marker.
    pub(crate) fn begin_session_stop(&self, session: Uuid, immediate: bool) {
        // Hold the fence lock through the active scan. start holds it through
        // registration, so no unchecked token can be inserted between them.
        let mut stopped_sessions = self
            .stopped_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let immediate = *stopped_sessions
            .entry(session)
            .and_modify(|stopped| *stopped |= immediate)
            .or_insert(immediate);
        for active in self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|active| active.session == session && (immediate || active.background))
        {
            active.cancel.cancel();
        }
        self.changed.notify_waiters();
    }

    pub(crate) fn resume_session(&self, session: Uuid) {
        if !self.stop.is_cancelled() {
            self.stopped_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&session);
        }
    }

    pub(crate) async fn cancel_session(
        &self,
        session: Uuid,
        immediate: bool,
    ) -> Result<bool, RpcError> {
        let deadline = tokio::time::Instant::now() + CANCEL_WAIT;
        let mut requested = HashSet::new();
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let jobs = self
                .db(move |store| store.list_background_jobs(session))
                .await?;
            let mut pending = self
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .any(|active| active.session == session && (immediate || active.background));
            for job in jobs.into_iter().filter(active) {
                pending = true;
                if requested.insert(job.id) {
                    self.db(move |store| {
                        store.request_background_cancel(job.id, "session_stopped")
                    })
                    .await?;
                }
                if let Some(active) = self
                    .active
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&job.id)
                {
                    active.cancel.cancel();
                }
            }
            if !pending || tokio::time::Instant::now() >= deadline {
                return Ok(!pending);
            }
            let _ = tokio::time::timeout_at(deadline, notified).await;
        }
    }

    pub(crate) fn shutdown(&self) {
        self.stop.cancel();
        for active in self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            active.cancel.cancel();
        }
        self.changed.notify_waiters();
    }

    /// Own every worker handle. A timeout retains pending handles for a later
    /// drain; dropping ToolHost still kill-on-drops an owned process group.
    pub(crate) async fn drain(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        self.shutdown();
        let _lifecycle = match tokio::time::timeout_at(deadline, self.lifecycle.lock()).await {
            Ok(guard) => guard,
            Err(_) => return false,
        };
        loop {
            let handles =
                std::mem::take(&mut *self.workers.lock().unwrap_or_else(|e| e.into_inner()));
            if handles.is_empty() {
                if self
                    .active
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty()
                {
                    return true;
                }
                if tokio::time::Instant::now() >= deadline {
                    return false;
                }
                let _ = tokio::time::timeout_at(
                    (tokio::time::Instant::now() + Duration::from_millis(10)).min(deadline),
                    self.changed.notified(),
                )
                .await;
                continue;
            }
            let mut pending = Vec::new();
            let mut iterator = handles.into_iter();
            while let Some((id, mut handle)) = iterator.next() {
                match tokio::time::timeout_at(deadline, &mut handle).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => {
                        let session = self
                            .active
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&id)
                            .map(|active| active.session);
                        // A panic can occur between the durable commit and its
                        // in-memory acknowledgement. Consult storage, not a
                        // transient promotion flag, before finalizing the job.
                        let _ = self.db(move |store| {
                            if let Some(session) = session {
                                match store.background_job(session, id) {
                                    Err(error) if error.code == crate::wire::NOT_FOUND => return Ok(()),
                                    Err(error) => return Err(error),
                                    Ok(_) => {},
                                }
                            }
                            store.finish_background_job_inner(
                                id,"interrupted","unknown",Some("worker_lost"),
                                json!({"code":"worker_lost","business_success":false,"spawned":null,"reaped":false}),true, false,
                            ).map(|_| ())
                        }).await;
                        self.active
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&id);
                        self.changed.notify_waiters();
                    }
                    Err(_) => {
                        pending.push((id, handle));
                        pending.extend(iterator);
                        self.workers
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .extend(pending);
                        return false;
                    }
                }
            }
        }
    }
}

#[cfg(all(test, any(target_os = "linux", windows)))]
#[tokio::test]
async fn job_read_waits_for_a_terminal_state_even_with_available_logs() -> Result<(), RpcError> {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let mut store = Storage::open(&root.path().join("data"), &workspace).unwrap();
    let session = store.create_session(Uuid::new_v4(), "read wait")?.id;
    let id = Uuid::new_v4();
    store.create_background_job(id, session, json!({"name":"job.start"}))?;
    store.mark_background_running(id)?;
    let cursor = store.append_background_output(id, "stdout", 0, b"first")?;
    let service = JobService::new(
        Arc::new(Mutex::new(store)),
        Arc::new(ToolHost::new(&workspace, Default::default()).unwrap()),
        broadcast::channel(16).0,
        Arc::new(|| {}),
    );
    let read = |after, wait| service.read(session, id, after, 8, wait, false);
    let immediate = read(0, Duration::ZERO).await?;
    assert_eq!(immediate["timed_out"], false);
    assert_eq!(immediate["job"]["status"], "running");
    assert_eq!(immediate["output"]["next_seq"], cursor);

    let wait = Duration::from_millis(25);
    let start = tokio::time::Instant::now();
    let page = read(0, wait).await?;
    assert!(start.elapsed() >= wait);
    assert_eq!(page["timed_out"], true);
    assert_eq!(page["job"]["status"], "running");
    assert_eq!(page["output"]["chunks"][0]["text"], "first");

    let finish = async {
        tokio::time::sleep(wait).await;
        service
            .db(move |store| {
                store.append_background_output(id, "stdout", 5, b"second")?;
                store.finish_background_job(
                    id,
                    "completed",
                    "confirmed",
                    Some("nonzero_exit"),
                    json!({"business_success":false,"scripts":[{"exit_code":7}]}),
                    false,
                )
            })
            .await?;
        service.changed.notify_waiters();
        Ok::<_, RpcError>(())
    };
    let (page, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(read(cursor, Duration::from_secs(30)), finish)
    })
    .await
    .unwrap()?;
    assert_eq!(page["timed_out"], false);
    assert_eq!(page["job"]["reason"], "nonzero_exit");
    assert_eq!(page["output"]["chunks"].as_array().unwrap().len(), 1);
    assert_eq!(page["output"]["chunks"][0]["text"], "second");
    Ok(())
}

#[cfg(all(test, any(target_os = "linux", windows)))]
#[tokio::test]
async fn job_text_borrows_once_and_flushes_each_stream() -> Result<(), RpcError> {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let mut store = Storage::open(&root.path().join("data"), &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "stream boundaries")?
        .id;
    let id = Uuid::new_v4();
    store.create_background_job(id, session, json!({"name":"job.start"}))?;
    let prefix = [0xe4, 0xb8];
    let cursor = store.append_background_output(id, "stdout", 0, &[0xff, 0xe4, 0xb8])?;
    store.append_background_output(id, "stdout", 3, &[0xad])?;
    store.append_background_output(id, "stdout", 4, &[0xad])?;
    // A standalone CP936 character on Chinese Windows, otherwise an incomplete
    // UTF-8 sequence. Neither another stream nor a page break should hide it.
    let stderr_end = store.append_background_output(id, "stderr", 0, &prefix)?;
    let end = store.append_background_output(id, "stdout", 5, b"end")?;
    store.finish_background_job(id, "completed", "confirmed", None, json!({}), false)?;
    let service = JobService::new(
        Arc::new(Mutex::new(store)),
        Arc::new(ToolHost::new(&workspace, Default::default()).unwrap()),
        broadcast::channel(16).0,
        Arc::new(|| {}),
    );
    // Earlier binary data must not change which chunk owns the split character.
    for limit in [1, 2] {
        let page = service
            .read(session, id, 0, limit, Duration::ZERO, false)
            .await?;
        assert_eq!(
            page["output"]["chunks"][0]["text"],
            crate::platform::decode_command_output(&[0xff]).0.as_ref()
        );
    }
    for (limit, next_seq) in [(3, stderr_end), (4, end)] {
        let page = service
            .read(session, id, cursor, limit, Duration::ZERO, false)
            .await?;
        let chunks = &page["output"]["chunks"];
        assert_eq!(chunks[0]["text"], "中");
        assert_eq!(chunks[0]["offset"], 3);
        assert_eq!(chunks[0]["data_base64"], "rQ==");
        assert_eq!(
            chunks[1]["text"],
            crate::platform::decode_command_output(&[0xad]).0.as_ref()
        );
        assert_eq!(
            chunks[2]["text"],
            crate::platform::decode_command_output(&prefix).0.as_ref()
        );
        assert_eq!(page["output"]["has_more"], limit == 3);
        assert_eq!(page["output"]["next_seq"], next_seq);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tools::{ExecutorSpec, ToolSettings};
    use std::fs;
    use tempfile::TempDir;

    struct Fixture {
        _root: TempDir,
        store: Arc<Mutex<Storage>>,
        tools: Arc<ToolHost>,
        service: Arc<JobService>,
        session: Uuid,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "background evidence")
            .unwrap()
            .id;
        let store = Arc::new(Mutex::new(storage));
        let mut settings = ToolSettings::default();
        settings.executors.insert(
            "sh".into(),
            ExecutorSpec {
                program: "/bin/sh".into(),
                env_allowlist: vec!["PATH".into()],
            },
        );
        let tools = Arc::new(ToolHost::new(&workspace, settings).unwrap());
        let (events, _receiver) = broadcast::channel(16);
        let service = JobService::new(store.clone(), tools.clone(), events, Arc::new(|| {}));
        Fixture {
            _root: root,
            store,
            tools,
            service,
            session,
        }
    }

    fn foreground_plan(f: &Fixture, id: Uuid, script: &str, timeout_ms: u64) -> PreparedTool {
        f.tools
            .prepare(
                id,
                "command.execute",
                json!({
                    "scripts":[{"executor":"sh","args":["-c",script]}],"timeout_ms":timeout_ms,
                }),
            )
            .unwrap()
    }

    #[tokio::test]
    async fn job_notifications_report_a_continued_batch_failure_after_success() {
        let f = fixture();
        let id = Uuid::new_v4();
        let prepared = f
            .tools
            .prepare(
                id,
                "job.start",
                json!({"scripts":[
                    {"executor":"sh","args":["-c","exit 7"],"id":"failed","continue_on_error":true},
                    {"executor":"sh","args":["-c","exit 0"],"id":"ok"}
                ]}),
            )
            .unwrap();
        f.service
            .start(f.session, prepared, Box::new(|| Ok(())))
            .await
            .unwrap();
        let page = f
            .service
            .wait(f.session, id, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(page["job"]["reason"], "nonzero_exit", "{page}");
        let result = &page["job"]["result"];
        assert_eq!(result["scripts"][0]["id"], "failed");
        assert_eq!(result["scripts"][1]["exit_code"], 0);
        let store = f.store.lock().unwrap();
        let listed = store.list_background_jobs(f.session).unwrap();
        let (_, queued, _) = store.background_job_notice(f.session, id).unwrap();
        let notice: Value = serde_json::from_str(&queued).unwrap();
        for facts in [
            result,
            listed[0].result.as_ref().unwrap(),
            &notice["result"],
        ] {
            assert_eq!(facts["business_success"], false);
            assert_eq!(facts["exit_code"], 7);
        }
    }

    #[tokio::test]
    async fn foreground_short_command_has_no_job_or_notice() {
        let f = fixture();
        assert_eq!(FOREGROUND_WAIT, Duration::from_secs(10));
        let outcome = f
            .service
            .foreground(
                f.session,
                foreground_plan(&f, Uuid::new_v4(), "printf short", 1000),
                Box::new(|| Ok(())),
                CancellationToken::new(),
                std::time::Instant::now() + Duration::from_secs(2),
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert_eq!(outcome.status, "completed");
        assert_ne!(outcome.result["code"], "job_accepted");
        assert!(f.service.drain(Duration::from_secs(2)).await);
        let store = f.store.lock().unwrap();
        assert!(store.list_background_jobs(f.session).unwrap().is_empty());
        assert!(store.pending_inputs(f.session).unwrap().is_empty());
    }

    #[tokio::test]
    async fn foreground_promotion_runs_once_preserves_output_and_survives_owner_end() {
        let f = fixture();
        let id = Uuid::new_v4();
        let admissions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = admissions.clone();
        let owner = CancellationToken::new();
        let result = f
            .service
            .foreground(
                f.session,
                foreground_plan(
                    &f,
                    id,
                    "printf x >> once; printf prefix; printf err >&2; sleep 0.25; printf suffix",
                    2000,
                ),
                Box::new(move || {
                    count.fetch_add(1, Ordering::AcqRel);
                    Ok(())
                }),
                owner.clone(),
                std::time::Instant::now() + Duration::from_secs(3),
                Duration::from_millis(20),
            )
            .await
            .unwrap();
        assert_eq!(result.result["code"], "job_accepted");
        assert_eq!(result.result["job"]["id"], id.to_string());
        assert_eq!(result.result["promoted_from_foreground"], true);
        assert!(result.result["business_success"].is_null());
        owner.cancel(); // Natural Owner cleanup must no longer own this command.
        let terminal = f
            .service
            .read(f.session, id, 0, 32, Duration::from_secs(3), false)
            .await
            .unwrap();
        assert_eq!(terminal["job"]["status"], "completed", "{terminal}");
        let chunks = terminal["output"]["chunks"].as_array().unwrap();
        for stream in ["stdout", "stderr"] {
            let mut offset = 0;
            let mut text = String::new();
            for chunk in chunks.iter().filter(|chunk| chunk["stream"] == stream) {
                assert_eq!(chunk["offset"], offset);
                let part = chunk["text"].as_str().unwrap();
                text.push_str(part);
                offset += part.len() as u64;
            }
            assert_eq!(
                text,
                if stream == "stdout" {
                    "prefixsuffix"
                } else {
                    "err"
                }
            );
        }
        let next = terminal["output"]["next_seq"].as_u64().unwrap();
        let empty = f
            .service
            .read(f.session, id, next, 32, Duration::ZERO, false)
            .await
            .unwrap();
        assert!(empty["output"]["chunks"].as_array().unwrap().is_empty());
        assert_eq!(admissions.load(Ordering::Acquire), 1);
        assert_eq!(
            fs::read_to_string(f._root.path().join("workspace/once")).unwrap(),
            "x"
        );
        assert!(f.service.drain(Duration::from_secs(2)).await);
        assert_eq!(
            f.store
                .lock()
                .unwrap()
                .pending_inputs(f.session)
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn foreground_storage_wait_preserves_deadline_and_owner_cancel() {
        for cancel_owner in [false, true] {
            let f = fixture();
            let id = Uuid::new_v4();
            let owner = CancellationToken::new();
            let plan = foreground_plan(&f, id, "sleep 0.65; printf late > late", 3000);
            let lock = f.store.lock().unwrap();
            let hard_wait = if cancel_owner { 3000 } else { 400 };
            let command = f.service.foreground(
                f.session,
                plan,
                Box::new(|| Ok(())),
                owner.clone(),
                std::time::Instant::now() + Duration::from_millis(hard_wait),
                Duration::from_millis(100),
            );
            let release = async move {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if cancel_owner {
                    owner.cancel();
                }
                tokio::time::sleep(Duration::from_millis(700)).await;
                drop(lock);
            };
            let (outcome, ()) = tokio::join!(command, release);
            let outcome = outcome.unwrap();
            assert_eq!(
                outcome.result["code"],
                if cancel_owner { "cancelled" } else { "timeout" }
            );
            assert_eq!(outcome.effect, "unknown");
            assert_eq!(outcome.result["scripts"][0]["reaped"], true);
            assert!(!f._root.path().join("workspace/late").exists());
            assert!(f.service.drain(Duration::from_secs(2)).await);
            assert!(
                f.store
                    .lock()
                    .unwrap()
                    .list_background_jobs(f.session)
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn foreground_unacknowledged_durable_completion_preserves_assets_or_storage_error() {
        // Exceed the text preview limit so the full stream is stored as an artifact.
        let size = ToolSettings::default().preview_bytes + 1;
        let script = format!("head -c {size} /dev/zero | tr '\\000' x");
        let expected = vec![b'x'; size];
        for output_write_failed in [false, true] {
            let f = fixture();
            let id = Uuid::new_v4();
            {
                let mut store = f.store.lock().unwrap();
                store
                    .create_background_job(id, f.session, json!({}))
                    .unwrap();
                store.mark_background_running(id).unwrap();
            }
            let cancel = CancellationToken::new();
            let outcome = f
                .tools
                .execute(
                    foreground_plan(&f, id, &script, 3000),
                    cancel.clone(),
                    Box::new(|| Ok(())),
                )
                .await;
            assert_eq!(outcome.status, "completed", "{}", outcome.result);
            assert_eq!(
                outcome.result["scripts"][0]["stdout"]["preview_truncated"],
                true
            );
            assert_eq!(outcome.artifacts.len(), 1);
            assert_eq!(outcome.artifacts[0].bytes, expected);
            // Exercise reconciliation after the process wins the race with
            // acknowledgement of the already-durable handoff.
            let writer = tokio::spawn(async move {
                if output_write_failed {
                    Err(RpcError::new(STORAGE_ERROR, "fixture write error"))
                } else {
                    Ok(())
                }
            });
            let reconciled = f
                .service
                .finish_execution(id, f.session, outcome, writer, cancel, true)
                .await;
            if output_write_failed {
                assert!(matches!(reconciled, Err(error) if error.code == STORAGE_ERROR));
            } else {
                let outcome = reconciled.unwrap().unwrap();
                assert_eq!(outcome.artifacts[0].bytes, expected);
                let store = f.store.lock().unwrap();
                let job = store.background_job(f.session, id).unwrap();
                assert_eq!(job.status, "completed");
                assert_eq!(job.result.as_ref(), Some(&outcome.result));
                assert!(store.events(f.session, 0, 16).unwrap().iter().any(|event| {
                    event.kind == "job.finished" && event.payload["job_id"] == json!(id)
                }));
                assert!(
                    store.pending_inputs(f.session).unwrap().is_empty(),
                    "a foreground tool result must not also enqueue job_completion"
                );
                let asset = serde_json::from_value(outcome.result["artifacts"][0]["asset"].clone())
                    .unwrap();
                assert_eq!(
                    store.read_asset(&asset).unwrap(),
                    outcome.artifacts[0].bytes
                );
            }
        }
    }

    #[tokio::test]
    async fn foreground_storage_wait_boundary_fences_promotion_without_cancelling_command() {
        let f = fixture();
        let lock = f.store.lock().unwrap();
        let command = f.service.foreground(
            f.session,
            foreground_plan(&f, Uuid::new_v4(), "sleep 0.6; printf done > done", 2000),
            Box::new(|| Ok(())),
            CancellationToken::new(),
            std::time::Instant::now() + Duration::from_secs(2),
            Duration::from_millis(50),
        );
        let boundary = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            f.service.begin_session_stop(f.session, false);
            drop(lock);
        };
        let (outcome, ()) = tokio::join!(command, boundary);
        let outcome = outcome.unwrap();
        assert_eq!(outcome.status, "completed", "{}", outcome.result);
        assert_ne!(outcome.result["code"], "job_accepted");
        assert!(f._root.path().join("workspace/done").exists());
        assert!(
            f.store
                .lock()
                .unwrap()
                .list_background_jobs(f.session)
                .unwrap()
                .is_empty()
        );
        assert!(f.service.drain(Duration::from_secs(2)).await);
    }

    #[tokio::test]
    async fn foreground_promotion_keeps_original_hard_deadline() {
        let f = fixture();
        let id = Uuid::new_v4();
        let before = std::time::Instant::now();
        let accepted = f
            .service
            .foreground(
                f.session,
                foreground_plan(&f, id, "sleep 1; printf bad > too-late", 2000),
                Box::new(|| Ok(())),
                CancellationToken::new(),
                before + Duration::from_millis(150),
                Duration::from_millis(20),
            )
            .await
            .unwrap();
        assert_eq!(accepted.result["code"], "job_accepted");
        let result = f
            .service
            .wait(f.session, id, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(result["job"]["status"], "failed", "{result}");
        assert_eq!(result["job"]["effect"], "unknown");
        assert!(before.elapsed() < Duration::from_secs(1));
        assert!(!f._root.path().join("workspace/too-late").exists());
        assert!(f.service.drain(Duration::from_secs(2)).await);
    }

    #[tokio::test]
    async fn foreground_quota_or_history_full_continues_without_respawn() {
        for history_full in [false, true] {
            let f = fixture();
            {
                let mut store = f.store.lock().unwrap();
                for _ in 0..if history_full {
                    MAX_JOBS_PER_SESSION
                } else {
                    MAX_ACTIVE_JOBS
                } {
                    let id = Uuid::new_v4();
                    store
                        .create_background_job(id, f.session, json!({}))
                        .unwrap();
                    if history_full {
                        store
                            .finish_background_job(
                                id,
                                "completed",
                                "confirmed",
                                None,
                                json!({"business_success":true}),
                                false,
                            )
                            .unwrap();
                    }
                }
            }
            let id = Uuid::new_v4();
            let outcome = f
                .service
                .foreground(
                    f.session,
                    foreground_plan(
                        &f,
                        id,
                        "printf x >> quota-once; sleep 0.1; printf done",
                        1000,
                    ),
                    Box::new(|| Ok(())),
                    CancellationToken::new(),
                    std::time::Instant::now() + Duration::from_secs(2),
                    Duration::from_millis(10),
                )
                .await
                .unwrap();
            assert_eq!(outcome.status, "completed");
            assert_eq!(
                outcome.result["background_promotion"]["continued_in_foreground"],
                true
            );
            assert!(
                f.store
                    .lock()
                    .unwrap()
                    .background_job(f.session, id)
                    .is_err()
            );
            assert_eq!(
                fs::read_to_string(f._root.path().join("workspace/quota-once")).unwrap(),
                "x"
            );
            assert!(f.service.drain(Duration::from_secs(2)).await);
        }
    }

    #[tokio::test]
    async fn foreground_session_stop_cancels_after_handoff_and_blocks_new_start() {
        let f = fixture();
        let id = Uuid::new_v4();
        let accepted = f
            .service
            .foreground(
                f.session,
                foreground_plan(&f, id, "sleep 1; printf bad > stopped", 2000),
                Box::new(|| Ok(())),
                CancellationToken::new(),
                std::time::Instant::now() + Duration::from_secs(3),
                Duration::from_millis(10),
            )
            .await
            .unwrap();
        assert_eq!(accepted.result["code"], "job_accepted");
        f.service.begin_session_stop(f.session, true);
        assert!(f.service.cancel_session(f.session, true).await.unwrap());
        let stopped = f.service.wait(f.session, id, Duration::ZERO).await.unwrap();
        assert_eq!(stopped["job"]["status"], "cancelled");
        assert!(!f._root.path().join("workspace/stopped").exists());
        assert!(
            f.service
                .foreground(
                    f.session,
                    foreground_plan(&f, Uuid::new_v4(), "true", 1000),
                    Box::new(|| Ok(())),
                    CancellationToken::new(),
                    std::time::Instant::now() + Duration::from_secs(1),
                    Duration::ZERO,
                )
                .await
                .is_err()
        );
        assert!(f.service.drain(Duration::from_secs(2)).await);
    }

    #[tokio::test]
    async fn foreground_owner_cancel_before_handoff_does_not_create_job() {
        let f = fixture();
        let owner = CancellationToken::new();
        owner.cancel();
        let outcome = f
            .service
            .foreground(
                f.session,
                foreground_plan(&f, Uuid::new_v4(), "sleep 1; printf bad > cancelled", 2000),
                Box::new(|| Ok(())),
                owner,
                std::time::Instant::now() + Duration::from_secs(3),
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert_eq!(outcome.status, "cancelled");
        assert!(outcome.result["scripts"].as_array().unwrap().is_empty());
        assert!(f.service.drain(Duration::from_secs(2)).await);
        assert!(
            f.store
                .lock()
                .unwrap()
                .list_background_jobs(f.session)
                .unwrap()
                .is_empty()
        );
        assert!(!f._root.path().join("workspace/cancelled").exists());
    }

    #[tokio::test]
    async fn foreground_storage_revocation_cleans_up_without_fake_acceptance() {
        let f = fixture();
        let id = Uuid::new_v4();
        let flag = f.service.revoked.clone();
        let start: StartFn = Box::new(move || {
            flag.store(true, Ordering::Release);
            Ok(())
        });
        let outcome = f
            .service
            .foreground(
                f.session,
                foreground_plan(&f, id, "printf bad > revoked", 1000),
                start,
                CancellationToken::new(),
                std::time::Instant::now() + Duration::from_secs(2),
                Duration::ZERO,
            )
            .await
            .unwrap();
        assert_ne!(outcome.result["code"], "job_accepted");
        assert_ne!(outcome.status, "completed");
        assert!(!f._root.path().join("workspace/revoked").exists());
        assert!(f.service.drain(Duration::from_secs(2)).await);
    }

    #[tokio::test]
    async fn foreground_dropped_caller_cancels_and_drain_waits_for_cleanup() {
        let f = fixture();
        let (started, start_rx) = tokio::sync::oneshot::channel();
        let service = f.service.clone();
        let session = f.session;
        let prepared = foreground_plan(&f, Uuid::new_v4(), "sleep 1; printf bad > abandoned", 2000);
        let caller = tokio::spawn(async move {
            service
                .foreground(
                    session,
                    prepared,
                    Box::new(move || {
                        let _ = started.send(());
                        Ok(())
                    }),
                    CancellationToken::new(),
                    std::time::Instant::now() + Duration::from_secs(3),
                    Duration::from_secs(2),
                )
                .await
        });
        start_rx.await.unwrap();
        caller.abort();
        assert!(matches!(caller.await, Err(error) if error.is_cancelled()));
        f.service.begin_session_stop(f.session, true);
        assert!(f.service.cancel_session(f.session, true).await.unwrap());
        assert!(f.service.drain(Duration::from_secs(2)).await);
        assert!(
            f.store
                .lock()
                .unwrap()
                .list_background_jobs(f.session)
                .unwrap()
                .is_empty()
        );
        assert!(!f._root.path().join("workspace/abandoned").exists());
    }

    #[tokio::test]
    async fn job_notifications_regression_drain_lost_worker_does_not_enqueue() {
        let f = fixture();
        let id = Uuid::new_v4();
        {
            let mut store = f.store.lock().unwrap();
            store
                .create_background_job(id, f.session, json!({}))
                .unwrap();
            store.mark_background_running(id).unwrap();
        }
        let worker = tokio::spawn(std::future::pending::<()>());
        worker.abort(); // JoinError just as for a panicked worker, without spawning a command.
        f.service.workers.lock().unwrap().push((id, worker));
        assert!(f.service.drain(Duration::from_secs(5)).await);
        let store = f.store.lock().unwrap();
        let job = store.background_job(f.session, id).unwrap();
        assert_eq!(
            (job.status.as_str(), job.reason.as_deref()),
            ("interrupted", Some("worker_lost"))
        );
        assert!(store.pending_inputs(f.session).unwrap().is_empty());
    }

    #[tokio::test]
    async fn process_inspection_is_opt_in_session_scoped_and_not_historical_evidence() {
        let f = fixture();
        let id = Uuid::new_v4();
        {
            let mut store = f.store.lock().unwrap();
            store
                .create_background_job(id, f.session, json!({}))
                .unwrap();
            store
                .finish_background_job(id, "interrupted", "unknown", None, json!({}), false)
                .unwrap();
        }
        let ordinary = f
            .service
            .read(f.session, id, 0, 8, Duration::ZERO, false)
            .await
            .unwrap();
        assert!(ordinary.get("process_inspection").is_none());
        let inspected = f
            .service
            .read(f.session, id, 0, 8, Duration::ZERO, true)
            .await
            .unwrap();
        assert_eq!(inspected["job"], ordinary["job"]);
        assert_eq!(inspected["process_inspection"]["state"], "unverifiable");
        assert_eq!(
            inspected["process_inspection"]["reason"],
            "trusted_reference_unavailable_or_released"
        );
        assert_eq!(
            inspected["process_inspection"]["group_state"],
            "unverifiable"
        );
        assert!(
            f.service
                .read(Uuid::new_v4(), id, 0, 8, Duration::ZERO, true)
                .await
                .is_err()
        );
        assert_eq!(
            f.store
                .lock()
                .unwrap()
                .background_job(f.session, id)
                .unwrap()
                .effect,
            "unknown"
        );
    }

    #[tokio::test]
    async fn review_runtime_storage_failure_reaps_a_quiet_background_process() {
        let fixture = fixture();
        let (events, _) = broadcast::channel(16);
        let runtime = crate::runtime::RuntimeService::new(
            fixture.store.clone(),
            fixture.tools.clone(),
            None,
            None,
            crate::runtime::RuntimeSettings::default(),
            events,
        );
        runtime.install_jobs(fixture.service.clone());
        let prepared = fixture.tools.prepare(Uuid::new_v4(), "job.start", json!({
            "scripts":[{"executor":"sh","args":["-c","printf '%s' \"$$\" > review-child.pid; sleep 30"]}]
        })).unwrap();
        fixture
            .service
            .start(fixture.session, prepared, Box::new(|| Ok(())))
            .await
            .unwrap();
        let pid_path = fixture._root.path().join("workspace/review-child.pid");
        let pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = fs::read_to_string(&pid_path)
                    && let Ok(pid) = text.parse::<i32>()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        runtime.storage_failed();
        let exited = tokio::time::timeout(Duration::from_secs(2), async {
            while std::path::Path::new(&format!("/proc/{pid}")).exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok();
        // Reap on both success and regression failure, before making assertions.
        assert!(fixture.service.drain(Duration::from_secs(5)).await);
        assert!(
            exited,
            "quiet job remained alive after runtime storage failure"
        );
    }

    #[tokio::test]
    async fn timeout_keeps_reaping_evidence_with_unknown_effects() {
        let f = fixture();
        let id = Uuid::new_v4();
        let prepared = f
            .tools
            .prepare(
                id,
                "job.start",
                json!({
                    "timeout_ms":250,
                    "scripts":[{"executor":"sh","args":["-c","printf partial; exec /bin/sleep 10"]}]
                }),
            )
            .unwrap();
        f.service
            .start(f.session, prepared, Box::new(|| Ok(())))
            .await
            .unwrap();
        let receipt = f
            .service
            .wait(f.session, id, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(f.service.drain(Duration::from_secs(5)).await);
        assert_eq!(receipt["timed_out"], false);
        let job = f
            .store
            .lock()
            .unwrap()
            .background_job(f.session, id)
            .unwrap();
        assert_eq!(job.effect, "unknown");
        let result = job.result.unwrap();
        assert_eq!(result["code"], "timeout");
        assert_eq!(result["scripts"][0]["timed_out"], true);
        assert_eq!(result["scripts"][0]["reaped"], true);
        assert_eq!(result["reaped"], true);
    }

    #[tokio::test]
    async fn cancel_before_spawn_records_no_child_and_definite_reaping() {
        let fixture = fixture();
        let id = Uuid::new_v4();
        let prepared = fixture
            .tools
            .prepare(
                id,
                "job.start",
                json!({"scripts":[{"executor":"sh","args":["-c",
                    "printf ran > pre-spawn-marker; sleep 60"]}]}),
            )
            .unwrap();
        fixture
            .store
            .lock()
            .unwrap()
            .create_background_job(
                id,
                fixture.session,
                json!({"call_id":id,"name":"job.start"}),
            )
            .unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        fixture
            .service
            .clone()
            .execute(
                id,
                fixture.session,
                JobPlan::Local(Box::new(prepared)),
                cancel,
            )
            .await;
        let job = fixture
            .store
            .lock()
            .unwrap()
            .background_job(fixture.session, id)
            .unwrap();
        assert_eq!(job.status, "cancelled");
        let result = job.result.as_ref().unwrap();
        assert_eq!(result["spawned"], Value::Bool(false));
        assert_eq!(result["reaped"], Value::Bool(true));
        assert_eq!(result["output_complete"], Value::Bool(true));
        assert!(!job.output_truncated);
        assert!(
            !fixture
                ._root
                .path()
                .join("workspace/pre-spawn-marker")
                .exists()
        );
        assert!(fixture.service.drain(Duration::ZERO).await);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_timeout_keeps_cancelling_without_inventing_reaping() {
        let fixture = fixture();
        let id = Uuid::new_v4();
        fixture
            .store
            .lock()
            .unwrap()
            .create_background_job(
                id,
                fixture.session,
                json!({"call_id":id,"name":"job.start"}),
            )
            .unwrap();
        // No worker owns this durable active record. Paused time drives the
        // ordinary 30-second bounded wait without a real 30-second test delay.
        fixture.service.begin_session_stop(fixture.session, true);
        let drained = fixture
            .service
            .cancel_session(fixture.session, true)
            .await
            .unwrap();
        assert!(!drained);
        let job = fixture
            .store
            .lock()
            .unwrap()
            .background_job(fixture.session, id)
            .unwrap();
        assert_eq!(job.status, "cancelling");
        assert_eq!(job.reason.as_deref(), Some("session_stopped"));
        assert!(job.finished_at.is_none());
        assert!(job.result.is_none());
        assert!(!job.output_truncated);
    }

    #[tokio::test(start_paused = true)]
    async fn drain_timeout_includes_lifecycle_gate_wait() {
        let fixture = fixture();
        let _gate = fixture.service.lifecycle.lock().await;
        assert!(!fixture.service.drain(Duration::ZERO).await);
    }

    #[tokio::test]
    async fn cancelling_record_never_spawns_or_becomes_completed() {
        let fixture = fixture();
        let id = Uuid::new_v4();
        let prepared = fixture
            .tools
            .prepare(
                id,
                "job.start",
                json!({"scripts":[{"executor":"sh","args":["-c",
                    "printf ran > cancelling-record-marker; sleep 60"]}]}),
            )
            .unwrap();
        fixture
            .store
            .lock()
            .unwrap()
            .create_background_job(
                id,
                fixture.session,
                json!({"call_id":id,"name":"job.start"}),
            )
            .unwrap();
        fixture
            .store
            .lock()
            .unwrap()
            .request_background_cancel(id, "user_cancelled")
            .unwrap();
        fixture
            .service
            .execute(
                id,
                fixture.session,
                JobPlan::Local(Box::new(prepared)),
                CancellationToken::new(),
            )
            .await;
        let job = fixture
            .store
            .lock()
            .unwrap()
            .background_job(fixture.session, id)
            .unwrap();
        assert_eq!(job.status, "cancelled");
        assert_eq!(job.reason.as_deref(), Some("user_cancelled"));
        let result = job.result.as_ref().unwrap();
        assert_eq!(result["spawned"], Value::Bool(false));
        assert_eq!(result["reaped"], Value::Bool(true));
        assert!(
            !fixture
                ._root
                .path()
                .join("workspace/cancelling-record-marker")
                .exists()
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::tools::{ExecutorSpec, ToolSettings};
    use std::fs;
    use tempfile::TempDir;

    struct WinFixture {
        _root: TempDir,
        store: Arc<Mutex<Storage>>,
        tools: Arc<ToolHost>,
        service: Arc<JobService>,
        session: Uuid,
    }

    fn win_fixture() -> WinFixture {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "windows background evidence")
            .unwrap()
            .id;
        let store = Arc::new(Mutex::new(storage));
        let comspec =
            std::env::var_os("ComSpec").unwrap_or_else(|| r"C:\Windows\System32\cmd.exe".into());
        let mut settings = ToolSettings::default();
        settings.executors.insert(
            "cmd".into(),
            ExecutorSpec {
                program: comspec.into(),
                env_allowlist: vec!["PATH".into()],
            },
        );
        let tools = Arc::new(ToolHost::new(&workspace, settings).unwrap());
        let (events, _receiver) = broadcast::channel(16);
        let service = JobService::new(store.clone(), tools.clone(), events, Arc::new(|| {}));
        WinFixture {
            _root: root,
            store,
            tools,
            service,
            session,
        }
    }

    #[tokio::test]
    async fn windows_foreground_short_command_completes_without_background_job() {
        let f = win_fixture();
        let plan = f
            .tools
            .prepare(
                Uuid::new_v4(),
                "command.execute",
                json!({
                    "scripts": [{"executor": "cmd", "args": ["/C", "echo win-short"]}],
                    "timeout_ms": 5000,
                }),
            )
            .unwrap();
        let outcome = f
            .service
            .foreground(
                f.session,
                plan,
                Box::new(|| Ok(())),
                CancellationToken::new(),
                std::time::Instant::now() + Duration::from_secs(5),
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(outcome.status, "completed");
        assert_ne!(outcome.result["code"], "job_accepted");
        assert!(
            outcome.result["scripts"][0]["stdout"]["preview"]
                .as_str()
                .unwrap_or("")
                .contains("win-short")
        );
        assert!(f.service.drain(Duration::from_secs(2)).await);
        assert!(
            f.store
                .lock()
                .unwrap()
                .list_background_jobs(f.session)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn windows_cancelling_record_never_spawns_or_becomes_completed() {
        let f = win_fixture();
        let id = Uuid::new_v4();
        let prepared = f
            .tools
            .prepare(
                id,
                "job.start",
                json!({
                    "scripts": [{"executor": "cmd", "args": ["/C", "echo ran > win-cancel-marker"]}]
                }),
            )
            .unwrap();
        f.store
            .lock()
            .unwrap()
            .create_background_job(id, f.session, json!({"call_id": id, "name": "job.start"}))
            .unwrap();
        f.store
            .lock()
            .unwrap()
            .request_background_cancel(id, "user_cancelled")
            .unwrap();
        f.service
            .execute(
                id,
                f.session,
                JobPlan::Local(Box::new(prepared)),
                CancellationToken::new(),
            )
            .await;
        let job = f
            .store
            .lock()
            .unwrap()
            .background_job(f.session, id)
            .unwrap();
        assert_eq!(job.status, "cancelled");
        assert_eq!(job.reason.as_deref(), Some("user_cancelled"));
        assert!(!f._root.path().join("workspace/win-cancel-marker").exists());
    }
}
