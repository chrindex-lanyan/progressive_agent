//! The single team dispatch and addressed-message wake coordinator.
//!
//! It wakes only from an explicit Core notify after a committed state change.
//! There is no timer, polling loop, idle scan, retry or provider turn loop.
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{ActiveRunRegistry, RuntimeService, RuntimeSettings};
use crate::providers::registry::ActiveModel;
use crate::storage::Storage;
use crate::team::{ASSIGNMENT_MODE_AUTO, AutoDispatchDecision, TeamMessage};
use crate::wire::{self, RpcError};

enum ProviderInvocation {
    Single(Result<ActiveModel, RpcError>),
    Tools(ActiveModel, Box<RuntimeSettings>),
}

pub struct TeamCoordinator {
    storage: Arc<Mutex<Storage>>,
    runtime: Option<Arc<RuntimeService>>,
    runs: Arc<ActiveRunRegistry>,
    events: tokio::sync::broadcast::Sender<serde_json::Value>,
    process_epoch: String,
    sender: mpsc::UnboundedSender<Uuid>,
    worker: AsyncMutex<Option<JoinHandle<()>>>,
    providers: Arc<AsyncMutex<JoinSet<()>>>,
    stopping: Arc<AtomicBool>,
    dispatch_ready: Arc<AtomicBool>,
    activity_ready: Arc<AtomicBool>,
    #[cfg(test)]
    pub(super) test_auto_launch_gate: AsyncMutex<()>,
    #[cfg(debug_assertions)]
    test_dispatch_error: Arc<AtomicBool>,
}

impl TeamCoordinator {
    pub async fn start(
        storage: Arc<Mutex<Storage>>,
        runtime: Option<Arc<RuntimeService>>,
        runs: Arc<ActiveRunRegistry>,
        events: tokio::sync::broadcast::Sender<serde_json::Value>,
        process_epoch: String,
    ) -> Result<Arc<Self>, RpcError> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let coordinator = Arc::new(Self {
            storage,
            runtime,
            runs,
            events,
            process_epoch,
            sender,
            worker: AsyncMutex::new(None),
            providers: Arc::new(AsyncMutex::new(JoinSet::new())),
            stopping: Arc::new(AtomicBool::new(false)),
            dispatch_ready: Arc::new(AtomicBool::new(false)),
            activity_ready: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            test_auto_launch_gate: AsyncMutex::new(()),
            #[cfg(debug_assertions)]
            test_dispatch_error: Arc::new(AtomicBool::new(false)),
        });
        let weak = Arc::downgrade(&coordinator);
        let handle = tokio::spawn(async move {
            worker(weak, receiver).await;
        });
        *coordinator.worker.lock().await = Some(handle);
        Ok(coordinator)
    }

    pub fn notify(&self, session: Uuid) {
        let _ = self.sender.send(session);
    }

    #[cfg(debug_assertions)]
    pub(crate) fn set_test_dispatch_error(&self, enabled: bool) {
        self.test_dispatch_error.store(enabled, Ordering::SeqCst);
    }

    pub fn set_readiness(&self, dispatch_ready: bool, activity_ready: bool) {
        if self.stopping.load(Ordering::SeqCst) {
            return;
        }
        self.dispatch_ready.store(dispatch_ready, Ordering::SeqCst);
        self.activity_ready.store(activity_ready, Ordering::SeqCst);
    }

    pub fn is_dispatch_ready(&self) -> bool {
        self.dispatch_ready.load(Ordering::SeqCst) && !self.stopping.load(Ordering::SeqCst)
    }

    /// Synchronous stop boundary used by Core.begin_shutdown before drain. It
    /// makes both worker and provider-task event gates false immediately; it
    /// does not wait for a provider or perform any database write.
    pub fn begin_shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.dispatch_ready.store(false, Ordering::SeqCst);
        self.activity_ready.store(false, Ordering::SeqCst);
    }

    #[cfg(test)]
    pub async fn install_pending_provider_for_test(&self) {
        self.providers
            .lock()
            .await
            .spawn(async { std::future::pending::<()>().await });
    }

    /// Finished handles are reaped at every worker iteration. A panic is
    /// observable here as a JoinError; the active dispatch/run row is left for
    /// the shutdown gate or startup orphan recovery rather than repaired mid-flight.
    async fn reap_finished_providers(&self) {
        let mut providers = self.providers.lock().await;
        while let Some(result) = providers.try_join_next() {
            if let Err(error) = result {
                log::warn!("team provider task ended abnormally: {error}");
            }
        }
    }

    /// Drain within the caller's remaining shutdown budget. On timeout the
    /// provider JoinSet is aborted; active DB rows remain for startup recovery.
    /// Return true only when every provider task completed within budget.
    pub async fn shutdown(&self, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        self.begin_shutdown();
        if let Some(handle) = self.worker.lock().await.take() {
            handle.abort();
            let _ = handle.await;
        }
        let mut providers = self.providers.lock().await;
        loop {
            if providers.is_empty() {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                providers.abort_all();
                while let Some(result) = providers.try_join_next() {
                    if let Err(error) = result {
                        log::warn!("team provider task aborted: {error}");
                    }
                }
                return false;
            }
            match tokio::time::timeout(remaining, providers.join_next()).await {
                Ok(Some(Ok(()))) => {}
                Ok(Some(Err(error))) => {
                    log::warn!("team provider task ended abnormally: {error}");
                }
                Ok(None) => return true,
                Err(_) => {
                    providers.abort_all();
                    while let Some(result) = providers.try_join_next() {
                        if let Err(error) = result {
                            log::warn!("team provider task aborted: {error}");
                        }
                    }
                    return false;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_member_delivery(
        &self,
        runtime: &Arc<RuntimeService>,
        session: Uuid,
        excluded: &mut BTreeSet<Uuid>,
    ) -> Result<bool, RpcError> {
        let default = runtime.default_selection();
        loop {
            let skip = excluded.clone();
            let catalog = runtime.registry();
            let default = default.clone();
            let storage = self.storage.clone();
            let candidate = tokio::task::spawn_blocking(move || {
                let store = storage.lock().map_err(|_| team_storage_unavailable())?;
                let Some((member, trigger)) = store.pending_member_delivery(session, &skip)? else {
                    return Ok::<_, RpcError>(None);
                };
                let selection = member
                    .model_selection
                    .clone()
                    .or(store.session_metadata(session)?.selection)
                    .or(default);
                drop(store);
                let model = selection.and_then(|selection| catalog.resolve(&selection).ok());
                Ok(Some((member, trigger, model)))
            })
            .await
            .map_err(|_| team_storage_unavailable())??;
            let Some((member, trigger, model)) = candidate else {
                return Ok(false);
            };
            let member_id = member.id;
            let Some(model) = model else {
                excluded.insert(member_id);
                log::warn!("team message left queued: no supported model for member {member_id}");
                continue;
            };
            let settings = runtime.live_settings().unattended_limits();
            settings.validate()?;
            let run_limits = serde_json::to_value(&settings)
                .map_err(|_| RpcError::new(wire::STORAGE_ERROR, "invalid member wake limits"))?;
            let run_id = Uuid::new_v4();
            let token = CancellationToken::new();
            if !self
                .runs
                .register(run_id, session, member_id, None, token.clone())
            {
                return Err(RpcError::new(wire::NOT_READY, "team runtime is stopping"));
            }
            let storage = self.storage.clone();
            let runs = self.runs.clone();
            let admit_token = token.clone();
            let run_selection = model.selection.clone();
            let admitted = tokio::task::spawn_blocking(move || {
                with_terminal_storage(&storage, &runs, |store| {
                    if admit_token.is_cancelled() {
                        return Err(RpcError::new(wire::CONFLICT, "member wake was stopped"));
                    }
                    let history = store.member_history(session, member_id)?;
                    let run = store.start_member_message_run(
                        session,
                        run_id,
                        member_id,
                        &run_selection,
                        &run_limits,
                        trigger,
                    )?;
                    Ok((run, history))
                })
            })
            .await
            .map_err(|_| team_storage_unavailable())
            .and_then(|result| result);
            let (run, history) = match admitted {
                Ok(value) => value,
                Err(error) => {
                    self.runs.unregister(run_id);
                    if error.code == wire::CONFLICT {
                        excluded.insert(member_id);
                        continue;
                    }
                    return Err(error);
                }
            };
            let messages = member_messages(&member, &history, &run.input, false);
            if self.activity_ready.load(Ordering::SeqCst) {
                let _ = self.events.send(wire::notification("team.activity", json!({
                    "session_id":session, "kind":"run", "run_id":run_id, "member_id":member_id, "status":"running",
                })));
            }
            if !self
                .spawn_provider(
                    session,
                    member_id,
                    run_id,
                    messages,
                    token,
                    self.sender.clone(),
                    ProviderInvocation::Tools(model, Box::new(settings)),
                    true,
                )
                .await
            {
                self.runs.unregister(run_id);
                return Err(RpcError::new(wire::NOT_READY, "team runtime is stopping"));
            }
            return Ok(true);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_provider(
        &self,
        session: Uuid,
        member_id: Uuid,
        run_id: Uuid,
        messages: Vec<serde_json::Value>,
        token: CancellationToken,
        sender: mpsc::UnboundedSender<Uuid>,
        invocation: ProviderInvocation,
        message_wake: bool,
    ) -> bool {
        let runtime = self.runtime.clone();
        let Some(runtime) = runtime else {
            return false;
        };
        let storage = self.storage.clone();
        let runs = self.runs.clone();
        let events = self.events.clone();
        let stopping = self.stopping.clone();
        let dispatch_ready = self.dispatch_ready.clone();
        let activity_ready = self.activity_ready.clone();
        let process_epoch = self.process_epoch.clone();
        let mut providers = self.providers.lock().await;
        providers.spawn(async move {
            if stopping.load(Ordering::SeqCst)
                || !dispatch_ready.load(Ordering::SeqCst)
                || !runs.is_accepting()
                || token.is_cancelled()
            {
                runs.unregister(run_id);
                return;
            }
            let result = match invocation {
                ProviderInvocation::Tools(model, settings) => Box::pin(runtime.member_loop(
                    runs.clone(),
                    session,
                    run_id,
                    member_id,
                    model,
                    *settings,
                    messages,
                    token.clone(),
                    Some(process_epoch),
                    message_wake,
                ))
                .await
                .map(|success| (success.resolved, success.completion, Some(success.progress)))
                .map_err(|failure| (failure.error, Some(failure.progress))),
                ProviderInvocation::Single(model) => runtime
                    .member_turn_with_model(session, run_id, &messages, token.clone(), || model)
                    .await
                    .map(|(resolved, completion)| (resolved, completion, None))
                    .map_err(|error| (error, None)),
            };
            if !runs.is_accepting() {
                runs.unregister(run_id);
                return;
            }
            let final_result = match result {
                Ok((resolved, completion, progress)) => {
                    let content = completion
                        .message
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    if content.trim().is_empty() {
                        let storage = storage.clone();
                        let runs = runs.clone();
                        let storage_for_late = storage.clone();
                        let runs_for_late = runs.clone();
                        let failed = tokio::task::spawn_blocking(move || {
                            with_terminal_storage(&storage, &runs, |store| {
                                if let Some(progress) = progress.as_ref() {
                                    store.fail_member_run_progress(
                                        session,
                                        run_id,
                                        member_id,
                                        "protocol",
                                        "member_no_text",
                                        None,
                                        progress,
                                    )
                                } else {
                                    store.fail_member_run_v2(
                                        session,
                                        run_id,
                                        member_id,
                                        "protocol",
                                        "member_no_text",
                                        None,
                                    )
                                }
                            })
                        })
                        .await
                        .ok()
                        .and_then(Result::ok);
                        if failed.as_ref().is_some_and(|value| value.late) {
                            record_auto_late_failure(
                                storage_for_late,
                                runs_for_late,
                                session,
                                run_id,
                                member_id,
                                "protocol".into(),
                                "member_no_text".into(),
                            )
                            .await;
                        }
                        let _ = resolved;
                        failed
                    } else {
                        let output = content;
                        let finish_reason = completion.finish_reason.clone();
                        let usage = completion.usage.clone();
                        let output_for_late = output.clone();
                        let finish_for_late = finish_reason.clone();
                        let storage = storage.clone();
                        let runs = runs.clone();
                        let storage_for_late = storage.clone();
                        let runs_for_late = runs.clone();
                        let finalized = tokio::task::spawn_blocking(move || {
                            with_terminal_storage(&storage, &runs, |store| {
                                if let Some(progress) = progress.as_ref() {
                                    store.complete_member_run_progress(
                                        session,
                                        run_id,
                                        member_id,
                                        &output,
                                        &finish_reason,
                                        usage.as_ref(),
                                        progress,
                                    )
                                } else {
                                    store.complete_member_run(
                                        session,
                                        run_id,
                                        member_id,
                                        &output,
                                        &finish_reason,
                                        usage.as_ref(),
                                    )
                                }
                            })
                        })
                        .await
                        .ok()
                        .and_then(Result::ok);
                        if finalized.as_ref().is_some_and(|value| value.late) {
                            record_auto_late_success(
                                storage_for_late,
                                runs_for_late,
                                session,
                                run_id,
                                member_id,
                                output_for_late,
                                finish_for_late,
                            )
                            .await;
                        }
                        finalized
                    }
                }
                Err((error, progress)) => {
                    let data = error.data.clone().unwrap_or(serde_json::Value::Null);
                    let kind = data
                        .get("kind")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("provider")
                        .to_owned();
                    let code = data
                        .get("code")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("member_provider_error")
                        .to_owned();
                    let http_status = data
                        .get("http_status")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|value| u16::try_from(value).ok());
                    let kind_for_late = kind.clone();
                    let code_for_late = code.clone();
                    let storage = storage.clone();
                    let runs = runs.clone();
                    let storage_for_late = storage.clone();
                    let runs_for_late = runs.clone();
                    let finalized = tokio::task::spawn_blocking(move || {
                        with_terminal_storage(&storage, &runs, |store| {
                            if let Some(progress) = progress.as_ref() {
                                store.fail_member_run_progress(
                                    session,
                                    run_id,
                                    member_id,
                                    &kind,
                                    &code,
                                    http_status,
                                    progress,
                                )
                            } else {
                                store.fail_member_run_v2(
                                    session,
                                    run_id,
                                    member_id,
                                    &kind,
                                    &code,
                                    http_status,
                                )
                            }
                        })
                    })
                    .await
                    .ok()
                    .and_then(Result::ok);
                    if finalized.as_ref().is_some_and(|value| value.late) {
                        record_auto_late_failure(
                            storage_for_late,
                            runs_for_late,
                            session,
                            run_id,
                            member_id,
                            kind_for_late,
                            code_for_late,
                        )
                        .await;
                    }
                    finalized
                }
            };
            if final_result.is_none() {
                // A join/storage/finalizer failure leaves the durable run and
                // dispatch untouched. Stop new automatic work and retain the
                // active registry entry for explicit stop or startup recovery.
                dispatch_ready.store(false, Ordering::SeqCst);
                log::warn!("team member finalizer failed; recovery required for run {run_id}");
                if activity_ready.load(Ordering::SeqCst) {
                    let dispatch_id = runs.active(run_id).and_then(|active| active.2);
                    let _ = events.send(wire::notification(
                        "team.activity",
                        json!({
                            "session_id": session,
                            "kind": "recovery_required",
                            "dispatch_id": dispatch_id,
                            "run_id": run_id,
                            "task_id": null,
                            "member_id": member_id,
                            "status": "finalizer_failed",
                        }),
                    ));
                }
                return;
            }
            // A late/duplicate finalize records its late evidence but must not
            // repeat the completion notification. task_status is the status read
            // back after the finalize, never an assumption that the task moved.
            if activity_ready.load(Ordering::SeqCst)
                && let Some(finalized) = &final_result
                && !finalized.late
            {
                let status = finalized
                    .completion_status
                    .as_deref()
                    .unwrap_or(&finalized.run.status);
                let _ = events.send(wire::notification(
                    "team.activity",
                    json!({
                        "session_id": session,
                        "kind": "completion",
                        "dispatch_id": finalized.run.dispatch_id,
                        "run_id": finalized.run.id,
                        "task_id": finalized.run.task_id,
                        "member_id": member_id,
                        "status": status,
                        "task_status": &finalized.task_status,
                    }),
                ));
            }
            runs.unregister(run_id);
            if let Some(finalized) = &final_result
                && !finalized.late
                && finalized.notice_input_id.is_some()
            {
                // Commit and member-run cleanup precede this best-effort kick.
                // Failure leaves the same-id pending input for later/cold wake.
                if let Err(error) = runtime.notify_team_input(session).await {
                    log::warn!(
                        "member completion committed but leader notify failed for run {run_id}: {error}"
                    );
                }
            }
            let _ = sender.send(session);
        });
        drop(providers);
        true
    }
}

fn team_storage_unavailable() -> RpcError {
    RpcError::new(wire::STORAGE_ERROR, "team storage is unavailable")
}

fn with_terminal_storage<T>(
    storage: &Mutex<Storage>,
    runs: &ActiveRunRegistry,
    work: impl FnOnce(&mut Storage) -> Result<T, RpcError>,
) -> Result<T, RpcError> {
    let mut store = storage.lock().map_err(|_| team_storage_unavailable())?;
    runs.with_terminal_gate(|| work(&mut store))
}

#[derive(Debug, PartialEq)]
enum WorkerPoll<T> {
    Value(T),
    Empty,
    Error,
}

/// Classify a blocking storage step without collapsing an error into an empty
/// queue. The worker must stop on Error and may continue on Empty.
fn worker_poll<T>(
    result: Result<Result<Option<T>, RpcError>, tokio::task::JoinError>,
) -> WorkerPoll<T> {
    match result {
        Ok(Ok(Some(value))) => WorkerPoll::Value(value),
        Ok(Ok(None)) => WorkerPoll::Empty,
        Ok(Err(_)) | Err(_) => WorkerPoll::Error,
    }
}

/// Classify a blocking step whose value is not optional. A storage or join
/// failure is still a stop and must never look like an empty queue.
fn worker_poll_value<T>(
    result: Result<Result<T, RpcError>, tokio::task::JoinError>,
) -> WorkerPoll<T> {
    match result {
        Ok(Ok(value)) => WorkerPoll::Value(value),
        Ok(Err(_)) | Err(_) => WorkerPoll::Error,
    }
}

#[derive(Debug, PartialEq)]
enum CandidatePollAction<T> {
    Continue(T),
    Stop,
}

fn handle_candidate_poll<T>(poll: WorkerPoll<T>) -> CandidatePollAction<T> {
    match poll {
        WorkerPoll::Value(value) => CandidatePollAction::Continue(value),
        // No candidate and both storage/join failures stop this worker loop.
        // They must never be treated as "try another candidate" or dispatch.
        WorkerPoll::Empty | WorkerPoll::Error => CandidatePollAction::Stop,
    }
}

#[derive(Debug, PartialEq)]
enum DispatchPollAction<T> {
    Ready(T),
    Retry,
    Stop,
}

/// Apply the dispatch poll outcome with the loop's cleanup side effect. Empty
/// means this candidate was refused (retry another one); Error means the loop
/// must unregister and stop. Keeping both here makes the join-error path
/// directly executable without fabricating a worker thread panic.
fn handle_dispatch_poll<T>(
    poll: WorkerPoll<T>,
    cleanup: &mut dyn FnMut(),
) -> DispatchPollAction<T> {
    match poll {
        WorkerPoll::Value(value) => DispatchPollAction::Ready(value),
        WorkerPoll::Empty => {
            cleanup();
            DispatchPollAction::Retry
        }
        WorkerPoll::Error => {
            cleanup();
            DispatchPollAction::Stop
        }
    }
}

async fn worker(
    weak: std::sync::Weak<TeamCoordinator>,
    mut receiver: mpsc::UnboundedReceiver<Uuid>,
) {
    while let Some(session) = receiver.recv().await {
        let Some(coordinator) = weak.upgrade() else {
            break;
        };
        if coordinator.stopping.load(Ordering::SeqCst) {
            break;
        }
        let mut excluded_tool_tasks = BTreeSet::new();
        let mut excluded_inbox_members = BTreeSet::new();
        loop {
            coordinator.reap_finished_providers().await;
            if coordinator.stopping.load(Ordering::SeqCst)
                || !coordinator.dispatch_ready.load(Ordering::SeqCst)
                || !coordinator.runs.is_accepting()
            {
                break;
            }
            let Some(runtime) = coordinator.runtime.clone() else {
                break;
            };
            if !runtime.is_active() {
                break;
            }
            match coordinator
                .start_member_delivery(&runtime, session, &mut excluded_inbox_members)
                .await
            {
                Ok(true) => continue,
                Ok(false) => (),
                Err(error) => {
                    if error.code == wire::STORAGE_ERROR {
                        log::warn!("team message wake could not be admitted: {error}");
                    }
                    break;
                }
            }
            let default_selection = runtime.default_selection();
            let excluded = excluded_tool_tasks.clone();
            let catalog_runtime = runtime.clone();
            let decision = {
                let storage = coordinator.storage.clone();
                tokio::task::spawn_blocking(move || {
                    let choices = {
                        let store = storage.lock().map_err(|_| team_storage_unavailable())?;
                        store.auto_dispatch_choices(
                            session,
                            default_selection.as_ref(),
                            &excluded,
                        )?
                    };
                    let Some(choices) = choices else {
                        return Ok(AutoDispatchDecision::default());
                    };
                    // Credentials and client construction must not hold storage.
                    // Read history only for the first worker that passes this scan.
                    choices.select(
                        &|selection, tools| {
                            catalog_runtime.validate_selection(selection)?;
                            if tools {
                                catalog_runtime.member_tool_model(selection)?;
                            }
                            Ok(())
                        },
                        |member_id| {
                            storage
                                .lock()
                                .map_err(|_| team_storage_unavailable())?
                                .member_history(session, member_id)
                        },
                    )
                })
                .await
            };
            let decision = match handle_candidate_poll(worker_poll_value(decision)) {
                CandidatePollAction::Continue(decision) => decision,
                // A storage or join failure stops this worker loop. An empty
                // queue is carried inside the decision, never as an error.
                CandidatePollAction::Stop => break,
            };
            let AutoDispatchDecision {
                task_id,
                candidate,
                skipped,
            } = decision;
            for skip in &skipped {
                log::warn!(
                    "team auto dispatch skipped idle member {} with unsupported model selection {}/{} for task {}: {}",
                    skip.member_id,
                    skip.selection.provider_id,
                    skip.selection.model_id,
                    task_id
                        .map(|id| id.to_string())
                        .unwrap_or_else(|| "none".to_owned()),
                    skip.reason,
                );
            }
            let Some(candidate) = candidate else {
                if let Some(task_id) = task_id
                    && !skipped.is_empty()
                {
                    log::warn!(
                        "team auto dispatch left task {task_id} pending: no idle worker has a model selection the catalog supports"
                    );
                }
                // Only skip a tools task after its entire idle-worker scan.
                // Catalog-only rejection retains the existing stop behavior.
                if let Some(task_id) = task_id
                    && skipped
                        .iter()
                        .any(|skip| skip.reason == "protocol/member_tools_unsupported")
                {
                    excluded_tool_tasks.insert(task_id);
                    continue;
                }
                // Either no ready task or every idle worker was skipped. Both
                // leave the task pending with no dispatch attempt spent.
                break;
            };
            if candidate.task.assignment_mode != ASSIGNMENT_MODE_AUTO {
                break;
            }
            // Recheck against a fresh catalog after the candidate scan. A
            // selection withdrawn before model preparation is still a skip,
            // not a failed attempt. Re-poll to find another idle member.
            let catalog = runtime.registry();
            if let Err(error) = catalog.catalog().resolve(&candidate.selection) {
                log::warn!(
                    "team auto dispatch recheck skipped idle member {} for task {}: {error}; task stays pending",
                    candidate.member.id,
                    candidate.task.id,
                );
                continue;
            }
            let (invocation, limits) = if candidate.tools {
                let model = match runtime.member_tool_model(&candidate.selection) {
                    Ok(model) => model,
                    Err(error)
                        if error.data.as_ref().and_then(|data| data.get("code"))
                            == Some(&serde_json::Value::String(
                                "member_tools_unsupported".into(),
                            )) =>
                    {
                        // Capabilities changed after selection. Re-scan the same
                        // task so another compatible idle worker can take it.
                        continue;
                    }
                    Err(_) => break,
                };
                let settings = runtime.live_settings().unattended_limits();
                if settings.validate().is_err() {
                    break;
                }
                let limits = match serde_json::to_value(&settings) {
                    Ok(limits) => limits,
                    Err(_) => break,
                };
                (
                    ProviderInvocation::Tools(model, Box::new(settings)),
                    Some(limits),
                )
            } else {
                // Resolve credentials and build the client outside storage,
                // before writing an attempt. Retaining just the catalog would
                // still rely on an old key file that a reload can prune.
                let prepared_catalog = catalog.clone();
                let selection = candidate.selection.clone();
                let model =
                    match tokio::task::spawn_blocking(move || prepared_catalog.resolve(&selection))
                        .await
                    {
                        Ok(model) => model,
                        Err(error) => {
                            log::warn!("team model preparation did not finish: {error}");
                            break;
                        }
                    };
                if !Arc::ptr_eq(&catalog, &runtime.registry()) {
                    // A publication during preparation invalidates this
                    // candidate before any run or attempt exists.
                    continue;
                }
                // Preserve the single-request path's terminal handling of
                // genuine preparation failures in the still-current catalog.
                (ProviderInvocation::Single(model), None)
            };
            let run_id = Uuid::new_v4();
            let dispatch_id = Uuid::new_v4();
            let token = CancellationToken::new();
            let member_id = candidate.member.id;
            if !coordinator.runs.register(
                run_id,
                session,
                member_id,
                Some(dispatch_id),
                token.clone(),
            ) {
                break;
            }
            #[cfg(debug_assertions)]
            if coordinator.test_dispatch_error.load(Ordering::SeqCst) {
                // Inject the same shape as a storage error before dispatch
                // writes any task/run/dispatch row, so the real unregister/stop
                // path is exercised and a later notify can recover.
                let injected: Result<
                    Result<Option<crate::team::MemberRun>, RpcError>,
                    tokio::task::JoinError,
                > = Ok(Err(RpcError::new(
                    wire::STORAGE_ERROR,
                    "injected dispatch storage error",
                )));
                let action = handle_dispatch_poll(worker_poll(injected), &mut || {
                    coordinator.runs.unregister(run_id)
                });
                debug_assert!(matches!(action, DispatchPollAction::Stop));
                break;
            }
            let storage = coordinator.storage.clone();
            let process_epoch = coordinator.process_epoch.clone();
            let task_id = candidate.task.id;
            let expected_revision = candidate.task.revision;
            let selection_for_run = candidate.selection.clone();
            let input_for_run = candidate.input.clone();
            let dispatched = tokio::task::spawn_blocking(move || {
                let mut store = storage.lock().map_err(|_| {
                    RpcError::new(wire::STORAGE_ERROR, "team storage is unavailable")
                })?;
                if let Some(limits) = limits.as_ref() {
                    store.dispatch_auto_task_with_limits(
                        session,
                        run_id,
                        dispatch_id,
                        &process_epoch,
                        task_id,
                        member_id,
                        expected_revision,
                        &selection_for_run,
                        &input_for_run,
                        limits,
                    )
                } else {
                    store.dispatch_auto_task(
                        session,
                        run_id,
                        dispatch_id,
                        &process_epoch,
                        task_id,
                        member_id,
                        expected_revision,
                        &selection_for_run,
                        &input_for_run,
                    )
                }
            })
            .await;
            let dispatch_action = handle_dispatch_poll(worker_poll(dispatched), &mut || {
                coordinator.runs.unregister(run_id);
            });
            let _dispatched = match dispatch_action {
                DispatchPollAction::Ready(dispatched) => dispatched,
                DispatchPollAction::Retry => {
                    // Ok(None) means admission or CAS refused this specific
                    // task. Exclude it for this loop and continue with the next
                    // safe candidate; a fresh notify can re-evaluate it.
                    excluded_tool_tasks.insert(task_id);
                    continue;
                }
                // Storage and join errors stop this worker loop.
                DispatchPollAction::Stop => break,
            };
            if coordinator.stopping.load(Ordering::SeqCst)
                || !coordinator.dispatch_ready.load(Ordering::SeqCst)
                || !coordinator.runs.is_accepting()
                || token.is_cancelled()
            {
                coordinator.runs.unregister(run_id);
                break;
            }
            let storage = coordinator.storage.clone();
            let process_epoch = coordinator.process_epoch.clone();
            let marked = tokio::task::spawn_blocking(move || {
                let mut store = storage.lock().map_err(|_| {
                    RpcError::new(wire::STORAGE_ERROR, "team storage is unavailable")
                })?;
                store.mark_dispatch_running(dispatch_id, run_id, &process_epoch)
            })
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);
            if !marked
                || coordinator.stopping.load(Ordering::SeqCst)
                || !coordinator.dispatch_ready.load(Ordering::SeqCst)
                || !coordinator.runs.is_accepting()
                || token.is_cancelled()
            {
                coordinator.runs.unregister(run_id);
                break;
            }
            let storage = coordinator.storage.clone();
            let process_epoch = coordinator.process_epoch.clone();
            let still_running = tokio::task::spawn_blocking(move || {
                let store = storage.lock().map_err(|_| {
                    RpcError::new(wire::STORAGE_ERROR, "team storage is unavailable")
                })?;
                store.dispatch_is_running(dispatch_id, run_id, &process_epoch)
            })
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);
            if !still_running {
                coordinator.runs.unregister(run_id);
                break;
            }
            if coordinator.activity_ready.load(Ordering::SeqCst) {
                let _ = coordinator.events.send(wire::notification(
                    "team.activity",
                    json!({
                        "session_id": session,
                        "kind": "dispatch",
                        "dispatch_id": dispatch_id,
                        "run_id": run_id,
                        "task_id": task_id,
                        "member_id": member_id,
                        "status": "running",
                    }),
                ));
            }
            #[cfg(test)]
            drop(coordinator.test_auto_launch_gate.lock().await);
            let messages = member_messages(
                &candidate.member,
                &candidate.history,
                &candidate.input,
                candidate.tools,
            );
            let sender = coordinator.sender.clone();
            if !coordinator
                .spawn_provider(
                    session, member_id, run_id, messages, token, sender, invocation, false,
                )
                .await
            {
                coordinator.runs.unregister(run_id);
                break;
            }
        }
    }
}

fn member_messages(
    member: &crate::team::TeamMember,
    history: &[TeamMessage],
    input: &str,
    tools: bool,
) -> Vec<serde_json::Value> {
    let persona = if member.context.trim().is_empty() {
        if tools {
            format!(
                "You are the team member {}. Use only the exposed member tools when useful, then reply with text. KB search and item.get are read-only. If kb.proposal.create is present, it records only a pending review candidate and never changes active knowledge.",
                member.name
            )
        } else {
            format!(
                "You are the team member {}. Reply with text only.",
                member.name
            )
        }
    } else {
        member.context.clone()
    };
    let mut messages = Vec::with_capacity(history.len() + 2);
    messages.push(json!({"role":"system","content":persona}));
    for message in history {
        messages.push(json!({"role":message.role,"content":message.content}));
    }
    messages.push(json!({"role":"user","content":input}));
    messages
}

async fn record_auto_late_success(
    storage: Arc<Mutex<Storage>>,
    runs: Arc<ActiveRunRegistry>,
    session: Uuid,
    run_id: Uuid,
    member_id: Uuid,
    output: String,
    finish_reason: String,
) {
    let _ = tokio::task::spawn_blocking(move || {
        with_terminal_storage(&storage, &runs, |store| {
            store.record_late_success(session, run_id, member_id, &output, &finish_reason)
        })
    })
    .await;
}

async fn record_auto_late_failure(
    storage: Arc<Mutex<Storage>>,
    runs: Arc<ActiveRunRegistry>,
    session: Uuid,
    run_id: Uuid,
    member_id: Uuid,
    kind: String,
    code: String,
) {
    let _ = tokio::task::spawn_blocking(move || {
        with_terminal_storage(&storage, &runs, |store| {
            store.record_late_failure(session, run_id, member_id, &kind, &code)
        })
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::team::TaskSave;

    #[tokio::test]
    async fn worker_poll_keeps_empty_distinct_from_storage_and_join_errors() {
        assert!(matches!(
            worker_poll::<u8>(Ok(Ok(Some(7)))),
            WorkerPoll::Value(7)
        ));
        assert!(matches!(worker_poll::<u8>(Ok(Ok(None))), WorkerPoll::Empty));
        assert!(matches!(
            worker_poll::<u8>(Ok(Err(RpcError::new(
                wire::STORAGE_ERROR,
                "storage unavailable"
            )))),
            WorkerPoll::Error
        ));
        let join_error = tokio::spawn(async { panic!("worker join failure") })
            .await
            .expect_err("the spawned task must panic");
        assert!(matches!(
            worker_poll::<u8>(Err(join_error)),
            WorkerPoll::Error
        ));
    }

    #[tokio::test]
    async fn worker_poll_value_never_reports_an_empty_decision() {
        assert!(matches!(
            worker_poll_value::<u8>(Ok(Ok(3))),
            WorkerPoll::Value(3)
        ));
        assert!(matches!(
            worker_poll_value::<u8>(Ok(Err(RpcError::new(
                wire::STORAGE_ERROR,
                "storage unavailable"
            )))),
            WorkerPoll::Error
        ));
        let join_error = tokio::spawn(async { panic!("value join failure") })
            .await
            .expect_err("the spawned task must panic");
        assert!(matches!(
            worker_poll_value::<u8>(Err(join_error)),
            WorkerPoll::Error
        ));
    }

    #[tokio::test]
    async fn candidate_poll_controlled_loop_continues_only_for_values_and_stops_on_empty_or_errors()
    {
        fn drive<T>(polls: Vec<WorkerPoll<T>>) -> (Vec<T>, bool) {
            let mut seen = Vec::new();
            let mut stopped = false;
            for poll in polls {
                match handle_candidate_poll(poll) {
                    CandidatePollAction::Continue(value) => seen.push(value),
                    CandidatePollAction::Stop => {
                        stopped = true;
                        break;
                    }
                }
            }
            (seen, stopped)
        }

        assert_eq!(
            drive(vec![WorkerPoll::Value(1), WorkerPoll::Value(2)]),
            (vec![1, 2], false),
            "a Value candidate continues the loop"
        );
        assert_eq!(
            drive(vec![WorkerPoll::Empty, WorkerPoll::Value(3)]),
            (vec![], true),
            "Empty stops before any later candidate can be dispatched"
        );
        let storage_error = worker_poll::<u8>(Ok(Err(RpcError::new(
            wire::STORAGE_ERROR,
            "storage unavailable",
        ))));
        assert_eq!(
            drive(vec![storage_error, WorkerPoll::Value(3)]),
            (vec![], true),
            "storage Error stops rather than continuing to dispatch"
        );
        let join_error = tokio::spawn(async { panic!("controlled candidate join failure") })
            .await
            .expect_err("the controlled candidate task must panic");
        let join_error = worker_poll::<u8>(Err(join_error));
        assert_eq!(
            drive(vec![join_error, WorkerPoll::Value(3)]),
            (vec![], true),
            "join Error stops rather than continuing to dispatch"
        );
    }

    #[tokio::test]
    async fn dispatch_poll_controlled_loop_cleans_up_retries_and_stops_for_join_errors() {
        fn drive<T>(polls: Vec<WorkerPoll<T>>) -> (Vec<T>, usize, bool) {
            let mut ready = Vec::new();
            let mut cleanups = 0;
            let mut stopped = false;
            for poll in polls {
                let mut cleanup = || cleanups += 1;
                match handle_dispatch_poll(poll, &mut cleanup) {
                    DispatchPollAction::Ready(value) => ready.push(value),
                    DispatchPollAction::Retry => {}
                    DispatchPollAction::Stop => {
                        stopped = true;
                        break;
                    }
                }
            }
            (ready, cleanups, stopped)
        }

        assert_eq!(
            drive(vec![WorkerPoll::Empty, WorkerPoll::Value(9)]),
            (vec![9], 1, false)
        );
        assert_eq!(
            drive(vec![
                WorkerPoll::Empty,
                WorkerPoll::Error::<u8>,
                WorkerPoll::Value(10)
            ]),
            (vec![], 2, true)
        );
        let storage_error = worker_poll::<u8>(Ok(Err(RpcError::new(
            wire::STORAGE_ERROR,
            "storage unavailable",
        ))));
        assert_eq!(
            drive(vec![WorkerPoll::Empty, storage_error]),
            (vec![], 2, true)
        );
        let join_error = tokio::spawn(async { panic!("controlled join failure") })
            .await
            .expect_err("the controlled task must panic");
        let join_error = worker_poll::<u8>(Err(join_error));
        assert_eq!(
            drive(vec![WorkerPoll::Empty, join_error]),
            (vec![], 2, true)
        );
    }

    #[tokio::test]
    async fn shutdown_budget_aborts_a_provider_that_ignores_cancellation() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "coordinator budget")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        let selection = crate::storage::ModelSelection {
            provider_id: "mock".into(),
            model_id: "mock".into(),
        };
        let member = storage
            .create_member(session, "alpha", Some(&selection), "alpha")
            .unwrap();
        let task = storage
            .save_task(
                session,
                &TaskSave {
                    id: None,
                    subject: "slow".into(),
                    description: String::new(),
                    status: None,
                    assignment_mode: Some(crate::team::ASSIGNMENT_MODE_AUTO.into()),
                    tools: None,
                    owner_member_id: None,
                    clear_owner: false,
                    blocked_by: Vec::new(),
                    clear_blocked_by: false,
                    write_scopes: Vec::new(),
                    priority: None,
                    revision: None,
                },
                None,
            )
            .unwrap();
        let candidate = storage
            .auto_dispatch_candidate(session, None)
            .unwrap()
            .unwrap();
        let run_id = Uuid::new_v4();
        let dispatch_id = Uuid::new_v4();
        let run = storage
            .dispatch_auto_task(
                session,
                run_id,
                dispatch_id,
                "epoch",
                task.id,
                member.id,
                candidate.task.revision,
                &candidate.selection,
                &candidate.input,
            )
            .unwrap()
            .unwrap();
        let started = storage
            .mark_dispatch_running(dispatch_id, run.id, "epoch")
            .unwrap();
        assert!(started);

        let (sender, _receiver) = mpsc::unbounded_channel();
        let (events, _) = tokio::sync::broadcast::channel(8);
        let providers = Arc::new(AsyncMutex::new(JoinSet::new()));
        providers
            .lock()
            .await
            .spawn(async { std::future::pending::<()>().await });
        let coordinator = TeamCoordinator {
            storage: Arc::new(Mutex::new(storage)),
            runtime: None,
            runs: ActiveRunRegistry::new(),
            events,
            process_epoch: "epoch".into(),
            sender,
            worker: AsyncMutex::new(None),
            providers: providers.clone(),
            stopping: Arc::new(AtomicBool::new(false)),
            dispatch_ready: Arc::new(AtomicBool::new(true)),
            activity_ready: Arc::new(AtomicBool::new(true)),
            #[cfg(test)]
            test_auto_launch_gate: AsyncMutex::new(()),
            #[cfg(debug_assertions)]
            test_dispatch_error: Arc::new(AtomicBool::new(false)),
        };
        coordinator.set_readiness(false, true);
        assert!(!coordinator.dispatch_ready.load(Ordering::SeqCst));
        assert!(coordinator.activity_ready.load(Ordering::SeqCst));
        coordinator.set_readiness(true, true);
        coordinator.runs.begin_shutdown();
        let start = std::time::Instant::now();
        assert!(!coordinator.shutdown(Duration::from_millis(50)).await);
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "drain exceeded budget: {:?}",
            start.elapsed()
        );
        assert!(!coordinator.dispatch_ready.load(Ordering::SeqCst));
        assert!(!coordinator.activity_ready.load(Ordering::SeqCst));
        coordinator.set_readiness(true, true);
        assert!(!coordinator.dispatch_ready.load(Ordering::SeqCst));
        assert!(!coordinator.activity_ready.load(Ordering::SeqCst));
        assert!(
            coordinator
                .runs
                .with_terminal_gate(|| Ok::<_, RpcError>(()))
                .is_err(),
            "terminal writes must stay gated after timeout"
        );
        drop(providers);
        drop(coordinator);

        let mut reopened = Storage::open(&data, &workspace).unwrap();
        let report = reopened.recover_team_dispatches("epoch2").unwrap();
        assert_eq!(report.orphaned_runs, 1);
        let completions = reopened.completion_list(session, 10).unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].status, "orphaned");
        assert_eq!(completions[0].task_id, Some(task.id));
        let task = reopened
            .tasks(session)
            .unwrap()
            .into_iter()
            .find(|candidate| candidate.id == task.id)
            .unwrap();
        assert_eq!(task.status, "blocked");
        assert_eq!(task.owner_member_id, None);
    }

    #[tokio::test]
    async fn coordinator_prepares_models_without_holding_storage() {
        use crate::providers::catalog::{ModelDefinition, ProviderCatalog, ProviderDefinition};
        use crate::providers::chat::Profile;
        use crate::providers::registry::ProviderRegistry;
        use crate::storage::ModelSelection;

        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "preflight")
            .unwrap()
            .id;
        store.ensure_team(session).unwrap();
        let mut catalog = ProviderCatalog::default();
        let members = ["first", "second"].map(|id| {
            catalog.providers.insert(
                id.into(),
                ProviderDefinition {
                    name: id.into(),
                    profile: Profile::OpenAi,
                    base_url: "http://127.0.0.1:1".into(),
                    api_key_env: format!("PA_TEST_KEY_{}", id.to_uppercase()),
                    models: [("model".into(), ModelDefinition::default())].into(),
                    ..ProviderDefinition::default()
                },
            );
            let selection = ModelSelection {
                provider_id: id.into(),
                model_id: "model".into(),
            };
            store
                .create_member(session, id, Some(&selection), "")
                .unwrap()
                .id
        });
        let queued = store
            .send_message(session, None, Some(members[1]), "queued delivery")
            .unwrap();
        let task = store
            .save_task(
                session,
                &serde_json::from_value(json!({
                    "subject":"queued tools task", "assignment_mode":"auto", "tools":true,
                }))
                .unwrap(),
                None,
            )
            .unwrap();
        let store = Arc::new(Mutex::new(store));
        let (observed, mut lookups) = mpsc::unbounded_channel();
        let lookup_store = store.clone();
        let registry = ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(move |name| {
                let unlocked = lookup_store.try_lock().is_ok();
                let _ = observed.send((name.to_owned(), unlocked));
                // No available credentials, so neither producer sends a request.
                None
            }),
        )
        .unwrap();
        let (events, _) = tokio::sync::broadcast::channel(8);
        let runtime = RuntimeService::new_configured(
            store.clone(),
            Arc::new(crate::tools::ToolHost::new(&workspace, Default::default()).unwrap()),
            Arc::new(registry),
            Default::default(),
            Default::default(),
            events.clone(),
        );
        runtime.recover().await.unwrap();
        // Exercise only the coordinator: no activation sweep or scheduler may
        // race the lock probe.
        runtime.ready.store(true, Ordering::SeqCst);
        let coordinator = TeamCoordinator::start(
            store.clone(),
            Some(runtime),
            ActiveRunRegistry::new(),
            events,
            "preflight".into(),
        )
        .await
        .unwrap();
        coordinator.set_readiness(true, true);
        coordinator.notify(session);
        let mut calls = Vec::new();
        for _ in 0..3 {
            calls.push(
                tokio::time::timeout(Duration::from_secs(3), lookups.recv())
                    .await
                    .expect("a coordinator credential lookup")
                    .unwrap(),
            );
        }
        assert!(coordinator.shutdown(Duration::from_secs(1)).await);
        assert_eq!(
            calls,
            vec![
                ("PA_TEST_KEY_SECOND".into(), true), // addressed delivery first
                ("PA_TEST_KEY_FIRST".into(), true),  // automatic tools task
                ("PA_TEST_KEY_SECOND".into(), true), // next idle worker on failure
            ]
        );
        let store = store.lock().unwrap();
        assert_eq!(store.message_receipt(queued.id).unwrap(), (None, None));
        assert_eq!(store.tasks(session).unwrap(), vec![task]);
        assert!(store.completion_list(session, 10).unwrap().is_empty());
        for member in members {
            assert!(store.member_runs(session, member).unwrap().is_empty());
        }
    }
}
