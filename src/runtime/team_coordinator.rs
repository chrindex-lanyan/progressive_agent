//! Addressed-message wake coordinator for team child agents.
//!
//! It wakes only from an explicit Core/runtime notify after a committed
//! `team_spawn` or `team_message` delivery. There is no polling loop,
//! background task queue, or retry loop.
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
use crate::team::{FinalizedRun, MemberRunProgress, TeamMember, TeamMessage};
use crate::wire::{self, RpcError};

#[cfg(debug_assertions)]
pub(super) static FAIL_NEXT_FINALIZER: Mutex<Vec<Uuid>> = Mutex::new(Vec::new());

struct RunGuard {
    runs: Arc<ActiveRunRegistry>,
    run_id: Uuid,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        self.runs.unregister(self.run_id);
    }
}

pub struct TeamCoordinator {
    storage: Arc<Mutex<Storage>>,
    runtime: Option<Arc<RuntimeService>>,
    runs: Arc<ActiveRunRegistry>,
    events: tokio::sync::broadcast::Sender<serde_json::Value>,
    process_epoch: String,
    sender: mpsc::UnboundedSender<Option<Uuid>>,
    worker: AsyncMutex<Option<JoinHandle<()>>>,
    providers: Arc<AsyncMutex<JoinSet<()>>>,
    stopping: Arc<AtomicBool>,
    dispatch_ready: Arc<AtomicBool>,
    activity_ready: Arc<AtomicBool>,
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
        });
        let weak = Arc::downgrade(&coordinator);
        let handle = tokio::spawn(async move {
            worker(weak, receiver).await;
        });
        *coordinator.worker.lock().await = Some(handle);
        Ok(coordinator)
    }

    pub fn notify(&self, session: Uuid) {
        let _ = self.sender.send(Some(session));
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
        if !self.stopping.swap(true, Ordering::SeqCst) {
            let _ = self.sender.send(None);
        }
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

    async fn reap_finished_providers(&self) {
        let mut providers = self.providers.lock().await;
        while let Some(result) = providers.try_join_next() {
            if let Err(error) = result {
                log::warn!("team provider task ended abnormally: {error}");
            }
        }
    }

    pub async fn shutdown(&self, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        self.begin_shutdown();
        let mut drained = true;
        if let Some(mut handle) = self.worker.lock().await.take()
            && tokio::time::timeout_at(deadline, &mut handle)
                .await
                .is_err()
        {
            handle.abort();
            let _ = handle.await;
            drained = false;
        }
        let mut providers = self.providers.lock().await;
        loop {
            if providers.is_empty() {
                return drained;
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
                Ok(None) => return drained,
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
                let model = selection.as_ref().and_then(|selection| {
                    catalog
                        .resolve_with_thinking(selection, member.thinking_level.as_deref())
                        .ok()
                });
                Ok(Some((member, trigger, selection, model)))
            })
            .await
            .map_err(|_| team_storage_unavailable())??;
            let Some((member, trigger, selection, model)) = candidate else {
                return Ok(false);
            };
            let member_id = member.id;
            let Some(model) = model else {
                log::warn!("team message failed: no supported model for member {member_id}");
                let fallback_selection = selection.unwrap_or(crate::storage::ModelSelection {
                    provider_id: "unavailable".into(),
                    model_id: "unavailable".into(),
                });
                let run_limits =
                    serde_json::to_value(runtime.live_settings()).unwrap_or_else(|_| json!({}));
                let max_active_workers = runtime.live_settings().max_team_members as usize;
                let failed_run_id = Uuid::new_v4();
                let storage = self.storage.clone();
                let runs = self.runs.clone();
                let failed = tokio::task::spawn_blocking(move || {
                    with_terminal_storage(&storage, &runs, |store| {
                        let run = store.start_member_message_run(
                            session,
                            failed_run_id,
                            member_id,
                            &fallback_selection,
                            &run_limits,
                            trigger,
                            max_active_workers,
                        )?;
                        store.fail_member_run_progress(
                            session,
                            run.id,
                            member_id,
                            "configuration",
                            "member_model_unavailable",
                            None,
                            &crate::team::MemberRunProgress::default(),
                        )
                    })
                })
                .await;
                match failed {
                    Ok(Ok(finalized)) if !finalized.late => {
                        self.runs.notify_changed();
                        if finalized.notice_input_id.is_some()
                            && let Err(error) = runtime.notify_team_input(session).await
                        {
                            log::warn!(
                                "member model failure committed but leader notify failed for run {failed_run_id}: {error}"
                            );
                        }
                        if self.activity_ready.load(Ordering::SeqCst) {
                            let _ = self.events.send(wire::notification(
                                "team.activity",
                                json!({
                                    "session_id": session,
                                    "kind": "run",
                                    "run_id": failed_run_id,
                                    "member_id": member_id,
                                    "status": "failed",
                                }),
                            ));
                        }
                        return Ok(true);
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        log::warn!(
                            "failed to record unavailable member run {failed_run_id}: {err:?}"
                        );
                    }
                    Err(err) => {
                        log::warn!("member failure recorder task panicked: {err}");
                    }
                }
                // A committed failure consumes just its trigger. Skip this member
                // for the rest of the wake only when we made no progress.
                excluded.insert(member_id);
                continue;
            };
            let settings = runtime.live_settings();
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
            let max_active_workers = runtime.live_settings().max_team_members as usize;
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
                        max_active_workers,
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
            let (messages, member_instructions) = match runtime
                .member_system_prompt(&member, model.capabilities.tools)
                .await
            {
                Ok((system, instructions)) => {
                    (member_messages(system, &history, &run.input), instructions)
                }
                Err(error) => {
                    log::warn!(
                        "member {member_id} wake rejected: member role prompt unavailable: {error}"
                    );
                    let finalized = finalize_member_run(
                        self.storage.clone(),
                        self.runs.clone(),
                        session,
                        run_id,
                        member_id,
                        FinalizeAction::Fail {
                            kind: "protocol".into(),
                            code: "project_instructions_unavailable".into(),
                            http_status: None,
                        },
                        MemberRunProgress::default(),
                    )
                    .await;
                    match finalized {
                        Some(finalized) => {
                            self.runs.unregister(run_id);
                            self.runs.notify_changed();
                            if !finalized.late
                                && finalized.notice_input_id.is_some()
                                && let Err(error) = runtime.notify_team_input(session).await
                            {
                                log::warn!(
                                    "member prompt failure committed but leader notify failed for run {run_id}: {error}"
                                );
                            }
                            if self.activity_ready.load(Ordering::SeqCst) && !finalized.late {
                                let status = finalized
                                    .completion_status
                                    .as_deref()
                                    .unwrap_or(&finalized.run.status);
                                let _ = self.events.send(wire::notification(
                                    "team.activity",
                                    json!({
                                        "session_id": session,
                                        "kind": "run",
                                        "run_id": run_id,
                                        "member_id": member_id,
                                        "status": status,
                                    }),
                                ));
                            }
                            return Ok(true);
                        }
                        None => {
                            // The durable finalizer failed. Reuse the normal
                            // quarantine path so this member cannot stay
                            // running-but-unregistered.
                            let storage = self.storage.clone();
                            let runs = self.runs.clone();
                            let quarantined = tokio::task::spawn_blocking(move || {
                                with_terminal_storage(&storage, &runs, |store| {
                                    store.quarantine_member_with_change(session, member_id)
                                })
                            })
                            .await;
                            self.runs.unregister(run_id);
                            self.runs.notify_changed();
                            if matches!(quarantined, Ok(Ok(_))) {
                                log::warn!(
                                    "member prompt failure finalizer failed; member {member_id} quarantined for run {run_id}"
                                );
                                if let Err(error) = runtime.notify_team_input(session).await {
                                    log::warn!(
                                        "member {member_id} quarantined but leader notify failed: {error}"
                                    );
                                }
                                if self.activity_ready.load(Ordering::SeqCst) {
                                    let _ = self.events.send(wire::notification(
                                        "team.activity",
                                        json!({
                                            "session_id": session,
                                            "kind": "recovery_required",
                                            "dispatch_id": null,
                                            "run_id": run_id,
                                            "task_id": null,
                                            "member_id": member_id,
                                            "status": "member_disabled",
                                        }),
                                    ));
                                }
                                return Ok(true);
                            }
                            self.dispatch_ready.store(false, Ordering::SeqCst);
                            log::warn!(
                                "member prompt failure finalizer failed; recovery required for run {run_id}"
                            );
                            if self.activity_ready.load(Ordering::SeqCst) {
                                let _ = self.events.send(wire::notification(
                                    "team.activity",
                                    json!({
                                        "session_id": session,
                                        "kind": "recovery_required",
                                        "dispatch_id": null,
                                        "run_id": run_id,
                                        "task_id": null,
                                        "member_id": member_id,
                                        "status": "finalizer_failed",
                                    }),
                                ));
                            }
                            return Err(team_storage_unavailable());
                        }
                    }
                }
            };
            if self.activity_ready.load(Ordering::SeqCst) {
                let _ = self.events.send(wire::notification("team.activity", json!({
                    "session_id":session, "kind":"run", "run_id":run_id, "member_id":member_id, "status":"running",
                })));
            }
            if !self
                .spawn_provider(
                    session,
                    member,
                    run_id,
                    messages,
                    member_instructions,
                    token,
                    self.sender.clone(),
                    model,
                    settings,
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
        member: TeamMember,
        run_id: Uuid,
        messages: Vec<serde_json::Value>,
        instructions: crate::instructions::InstructionLoad,
        token: CancellationToken,
        sender: mpsc::UnboundedSender<Option<Uuid>>,
        model: ActiveModel,
        settings: RuntimeSettings,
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
        let member_id = member.id;
        let mut providers = self.providers.lock().await;
        providers.spawn(async move {
            let _run_guard = RunGuard {
                runs: runs.clone(),
                run_id,
            };
            if stopping.load(Ordering::SeqCst)
                || !dispatch_ready.load(Ordering::SeqCst)
                || !runs.is_accepting()
                || token.is_cancelled()
            {
                return;
            }
            let result = Box::pin(runtime.member_loop(
                runs.clone(),
                session,
                run_id,
                &member,
                model,
                settings,
                messages,
                instructions,
                token.clone(),
                Some(process_epoch),
                true,
            ))
            .await
            .map(|success| (success.resolved, success.completion, success.progress))
            .map_err(|failure| (failure.error, failure.progress));
            if !runs.is_accepting() {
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
                        let storage_for_late = storage.clone();
                        let runs_for_late = runs.clone();
                        let failed = finalize_member_run(
                            storage.clone(),
                            runs.clone(),
                            session,
                            run_id,
                            member_id,
                            FinalizeAction::Fail {
                                kind: "protocol".into(),
                                code: "member_no_text".into(),
                                http_status: None,
                            },
                            progress,
                        )
                        .await;
                        if failed.as_ref().is_some_and(|value| value.late) {
                            record_late_failure(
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
                        let storage_for_late = storage.clone();
                        let runs_for_late = runs.clone();
                        let finalized = finalize_member_run(
                            storage.clone(),
                            runs.clone(),
                            session,
                            run_id,
                            member_id,
                            FinalizeAction::Complete {
                                output,
                                finish_reason,
                                usage,
                            },
                            progress,
                        )
                        .await;
                        if finalized.as_ref().is_some_and(|value| value.late) {
                            record_late_success(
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
                    let storage_for_late = storage.clone();
                    let runs_for_late = runs.clone();
                    let finalized = finalize_member_run(
                        storage.clone(),
                        runs.clone(),
                        session,
                        run_id,
                        member_id,
                        FinalizeAction::Fail {
                            kind,
                            code,
                            http_status,
                        },
                        progress,
                    )
                    .await;
                    if finalized.as_ref().is_some_and(|value| value.late) {
                        record_late_failure(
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
                // The durable finalizer failed. First try to quarantine only
                // this member through the existing stop path:
                // this marks the run failed, cancels undelivered work and marks
                // the member stopped in a fresh transaction. If that also fails,
                // storage-wide consistency is unknown and dispatch must stop.
                let storage_for_quarantine = storage.clone();
                let runs_for_quarantine = runs.clone();
                let quarantined = tokio::task::spawn_blocking(move || {
                    with_terminal_storage(&storage_for_quarantine, &runs_for_quarantine, |store| {
                        store.quarantine_member_with_change(session, member_id)
                    })
                })
                .await;
                if matches!(quarantined, Ok(Ok(_))) {
                    log::warn!(
                        "team member finalizer failed; member {member_id} quarantined for run {run_id}"
                    );
                    // Stopping sets the member to stopped and commits the
                    // leader-visible settlement notice in the same transaction.
                    // The leader decides whether and how to spawn a replacement.
                    if let Err(error) = runtime.notify_team_input(session).await {
                        log::warn!(
                            "member {member_id} quarantined but leader notify failed: {error}"
                        );
                    }
                    if activity_ready.load(Ordering::SeqCst) {
                        let _ = events.send(wire::notification(
                            "team.activity",
                            json!({
                                "session_id": session,
                                "kind": "recovery_required",
                                "dispatch_id": null,
                                "run_id": run_id,
                                "task_id": null,
                                "member_id": member_id,
                                "status": "member_disabled",
                            }),
                        ));
                    }
                    // Quarantine released this member's active-worker slot.
                    // Re-enter the coordinator so pending deliveries can use
                    // the freed capacity instead of waiting for an unrelated
                    // notification.
                    let _ = sender.send(Some(session));
                    return;
                }
                // The durable finalizer and the fresh quarantine transaction
                // both failed; stop new dispatch until restart rather than
                // queueing work against uncertain storage.
                dispatch_ready.store(false, Ordering::SeqCst);
                log::warn!("team member finalizer failed; recovery required for run {run_id}");
                if activity_ready.load(Ordering::SeqCst) {
                    let _ = events.send(wire::notification(
                        "team.activity",
                        json!({
                            "session_id": session,
                            "kind": "recovery_required",
                            "dispatch_id": null,
                            "run_id": run_id,
                            "task_id": null,
                            "member_id": member_id,
                            "status": "finalizer_failed",
                        }),
                    ));
                }
                return;
            }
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
            if let Some(finalized) = &final_result
                && !finalized.late
                && finalized.notice_input_id.is_some()
                && let Err(error) = runtime.notify_team_input(session).await
            {
                log::warn!(
                    "member completion committed but leader notify failed for run {run_id}: {error}"
                );
            }
            let _ = sender.send(Some(session));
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

#[derive(Clone)]
enum FinalizeAction {
    Complete {
        output: String,
        finish_reason: String,
        usage: Option<serde_json::Value>,
    },
    Fail {
        kind: String,
        code: String,
        http_status: Option<u16>,
    },
}

/// Retry the idempotent terminal transaction once when it reports a storage
/// error. Deterministic validation/conflict errors are not retried; a
/// persistent storage failure still falls back to fail-closed dispatch.
async fn finalize_member_run(
    storage: Arc<Mutex<Storage>>,
    runs: Arc<ActiveRunRegistry>,
    session: Uuid,
    run_id: Uuid,
    member_id: Uuid,
    action: FinalizeAction,
    progress: MemberRunProgress,
) -> Option<FinalizedRun> {
    #[cfg(debug_assertions)]
    {
        let mut pending = FAIL_NEXT_FINALIZER
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(index) = pending.iter().position(|id| *id == member_id) {
            pending.remove(index);
            return None;
        }
    }
    for attempt in 0..2 {
        let storage = storage.clone();
        let runs_for_write = runs.clone();
        let action = action.clone();
        let progress = progress.clone();
        let result = tokio::task::spawn_blocking(move || {
            with_terminal_storage(&storage, &runs_for_write, |store| match action {
                FinalizeAction::Complete {
                    output,
                    finish_reason,
                    usage,
                } => store.complete_member_run_progress(
                    session,
                    run_id,
                    member_id,
                    &output,
                    &finish_reason,
                    usage.as_ref(),
                    &progress,
                ),
                FinalizeAction::Fail {
                    kind,
                    code,
                    http_status,
                } => store.fail_member_run_progress(
                    session,
                    run_id,
                    member_id,
                    &kind,
                    &code,
                    http_status,
                    &progress,
                ),
            })
        })
        .await;
        match result {
            Ok(Ok(value)) => return Some(value),
            Ok(Err(error)) => {
                log::warn!("member finalizer attempt {} failed: {error:?}", attempt + 1);
                if error.code != wire::STORAGE_ERROR || !runs.is_accepting() {
                    break;
                }
            }
            Err(error) => {
                log::warn!(
                    "member finalizer task attempt {} failed: {error}",
                    attempt + 1
                );
                break;
            }
        }
        if attempt == 0 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    None
}

async fn worker(
    weak: std::sync::Weak<TeamCoordinator>,
    mut receiver: mpsc::UnboundedReceiver<Option<Uuid>>,
) {
    while let Some(session) = receiver.recv().await.flatten() {
        let Some(coordinator) = weak.upgrade() else {
            break;
        };
        if coordinator.stopping.load(Ordering::SeqCst) {
            break;
        }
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
                Ok(false) => break,
                Err(error) => {
                    if error.code == wire::STORAGE_ERROR {
                        log::warn!("team message wake could not be admitted: {error}");
                    }
                    break;
                }
            }
        }
    }
}

fn member_messages(system: String, history: &[TeamMessage], input: &str) -> Vec<serde_json::Value> {
    let mut messages = Vec::with_capacity(history.len() + 2);
    messages.push(json!({"role":"system","content":system}));
    for message in history {
        messages.push(json!({"role":message.role,"content":message.content}));
    }
    messages.push(json!({"role":"user","content":input}));
    messages
}

async fn record_late_success(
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

async fn record_late_failure(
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
        let message = storage
            .send_message(session, None, Some(member.id), "slow work")
            .unwrap();
        let limits = serde_json::to_value(RuntimeSettings::default()).unwrap();
        let run_id = Uuid::new_v4();
        storage
            .start_member_message_run(
                session,
                run_id,
                member.id,
                &selection,
                &limits,
                message.id,
                crate::team::MAX_TEAM_MEMBERS,
            )
            .unwrap();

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
        };
        coordinator.set_readiness(false, true);
        assert!(!coordinator.dispatch_ready.load(Ordering::SeqCst));
        assert!(coordinator.activity_ready.load(Ordering::SeqCst));
        coordinator.set_readiness(true, true);
        coordinator.runs.begin_shutdown();
        let storage = coordinator.storage.clone();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        let (finished, observed) = tokio::sync::oneshot::channel();
        *coordinator.worker.lock().await = Some(tokio::spawn(async move {
            tokio::task::spawn_blocking(move || {
                let _store = storage.lock().unwrap();
                entered.send(()).unwrap();
                resume.blocking_recv().unwrap();
            })
            .await
            .unwrap();
            finished.send(()).unwrap();
        }));
        started.await.unwrap();
        let start = std::time::Instant::now();
        let (drained, ()) = tokio::join!(biased;
            coordinator.shutdown(Duration::from_millis(50)),
            async { release.send(()).unwrap() }
        );
        assert!(!drained);
        assert!(
            observed.await.is_ok(),
            "shutdown detached an in-flight storage operation"
        );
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
        let _queued = store
            .send_message(session, None, Some(members[1]), "queued delivery")
            .unwrap();
        let store = Arc::new(Mutex::new(store));
        let (observed, mut lookups) = mpsc::unbounded_channel();
        let lookup_store = store.clone();
        let registry = ProviderRegistry::with_test_lookup(
            catalog,
            Arc::new(move |name| {
                let unlocked = lookup_store.try_lock().is_ok();
                let _ = observed.send((name.to_owned(), unlocked));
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
        let call = tokio::time::timeout(Duration::from_secs(3), lookups.recv())
            .await
            .expect("a coordinator credential lookup")
            .unwrap();
        assert!(coordinator.shutdown(Duration::from_secs(1)).await);
        assert_eq!(call, ("PA_TEST_KEY_SECOND".into(), true));
        let store = store.lock().unwrap();
        // Model resolution occurred outside the storage lock, and the unavailable member
        // run must settle cleanly as failed rather than leaving a zombie running row.
        assert!(!store.completion_list(session, 10).unwrap().is_empty());
        let mut failed_count = 0usize;
        for member in members {
            for run in store.member_runs(session, member).unwrap() {
                assert_ne!(
                    run.status, "running",
                    "zombie running row left for {member}"
                );
                if run.status == "failed" {
                    failed_count += 1;
                }
            }
        }
        assert!(failed_count >= 1);
    }
}
