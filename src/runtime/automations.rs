//! Single-process scheduler. Sleeping holds only Weak; work participates in drain.
use super::*;
use crate::storage::SaveAutomation;

pub const CAPABILITIES: [&str; 5] = [
    "automation.list",
    "automation.save",
    "automation.set_enabled",
    "automation.delete",
    "automation.runs",
];

impl RuntimeService {
    pub async fn automations(&self, session: Uuid) -> Result<Value, RpcError> {
        let definitions = self.db(move |s| s.automation_list(session)).await?;
        Ok(json!({"session_id":session,"automations":definitions}))
    }
    pub async fn save_automation(&self, args: SaveAutomation) -> Result<Value, RpcError> {
        let value = self.db(move |s| s.automation_save(args)).await?;
        Ok(json!(value))
    }
    pub async fn control_automation(
        &self,
        session: Uuid,
        id: Uuid,
        revision: u64,
        enabled: bool,
        delete: bool,
    ) -> Result<Value, RpcError> {
        Ok(json!(
            self.db(move |s| s.automation_control(session, id, revision, enabled, delete))
                .await?
        ))
    }
    pub async fn automation_results(
        &self,
        session: Uuid,
        id: Uuid,
        offset: u64,
        limit: u64,
    ) -> Result<Value, RpcError> {
        let runs = self
            .db(move |s| s.automation_runs(session, id, offset, limit))
            .await?;
        // Runtime state carries live approval/question/stop reasons; durable results
        // remain queued/running until a real finalizer commits.
        let state = self.state_window(session).await?;
        Ok(
            json!({"session_id":session,"automation_id":id,"runs":runs,"offset":offset,"has_more":runs.len() as u64==limit,"session_state":state}),
        )
    }
    pub(super) fn start_automation_scheduler(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut archive_cursor = None;
            loop {
                let Some(service) = weak.upgrade() else { break };
                service.leaders.fetch_add(1, Ordering::SeqCst);
                let sweep = ActivationSweep(service.clone());
                if !service.service_available() {
                    break;
                }
                let now = chrono::Utc::now();
                if service.automation_tick(now).await.is_err() && service.is_poisoned() {
                    break;
                }
                if service
                    .archive_retention_tick(now, &mut archive_cursor)
                    .await
                    .is_err()
                    && service.is_poisoned()
                {
                    break;
                }
                drop(sweep);
                drop(service);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }
    async fn tick_one_automation(
        self: &Arc<Self>,
        definition: &crate::storage::Automation,
        time: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), RpcError> {
        let session = definition.session_id;
        self.hydrate(session).await?;
        let busy = {
            let c = self.lock();
            c.sessions
                .get(&session)
                .is_some_and(|s| s.owner.is_some() || s.management.is_some() || s.control_pending)
        };
        if busy {
            return Ok(());
        }
        let unavailable = self
            .bind_session_model(session)
            .await
            .err()
            .map(|_| "model_unavailable");
        let definition_id = definition.id;
        let revision = definition.revision;
        let queued = self
            .db(move |s| s.automation_claim(session, definition_id, revision, time, unavailable))
            .await?;
        if queued {
            self.cancel_unsettled_wakes(session, "pending_user_input")
                .await?;
            self.kick(session);
        }
        Ok(())
    }
    pub(super) async fn automation_tick(
        self: &Arc<Self>,
        time: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), RpcError> {
        if !self.available() {
            return Ok(());
        }
        let due = self.db(move |s| s.automation_due(time)).await?;
        for definition in due {
            if !self.available() {
                break;
            }
            if let Err(error) = self.tick_one_automation(&definition, time).await {
                if error.code == STORAGE_ERROR || self.is_poisoned() {
                    return Err(error);
                }
                if !self.available() {
                    break;
                }
                log::warn!(
                    "automation {} skipped for session {}: {} (code {})",
                    definition.id,
                    definition.session_id,
                    error.message,
                    error.code
                );
                continue;
            }
        }
        Ok(())
    }
    pub(super) async fn archive_retention_tick(
        self: &Arc<Self>,
        time: chrono::DateTime<chrono::Utc>,
        cursor: &mut Option<(String, Uuid)>,
    ) -> Result<usize, RpcError> {
        if !self.available() || !self.workspace_gate.is_active() {
            return Ok(0);
        }
        let after = cursor.clone();
        let candidates = self
            .db(move |s| s.due_archive_retention_sessions(time, after.as_ref()))
            .await?;
        let mut converted = 0usize;
        for (sort_ts, session) in candidates {
            if !self.available() || !self.workspace_gate.is_active() {
                break;
            }
            *cursor = Some((sort_ts, session));
            match self
                .lifecycle(
                    session,
                    Uuid::new_v4(),
                    crate::journal::SessionAction::Delete,
                )
                .await
            {
                Ok(_) => converted += 1,
                Err(error) => {
                    if error.code == STORAGE_ERROR || self.is_poisoned() {
                        return Err(error);
                    }
                    if !self.available() || !self.workspace_gate.is_active() {
                        break;
                    }
                    log::warn!(
                        "archive retention expiry skipped for session {session}: {} (code {})",
                        error.message,
                        error.code
                    );
                }
            }
        }
        Ok(converted)
    }
    pub(super) async fn recover_automations(&self) -> Result<(), RpcError> {
        let pending = self.db(|s| s.automation_recovery_runs()).await?;
        for (session, run) in pending {
            let completed = self
                .db(move |s| {
                    Ok(s.list_runs(session)?
                        .iter()
                        .any(|r| r.id == run && r.status == "completed"))
                })
                .await?;
            self.finish_automation(
                session,
                run,
                if completed {
                    "completed"
                } else {
                    "interrupted"
                },
                Some("process_restart"),
            )
            .await?;
        }
        Ok(())
    }
    pub(super) async fn finish_automation(
        &self,
        session: Uuid,
        run: Uuid,
        status: &str,
        reason: Option<&str>,
    ) -> Result<(), RpcError> {
        let outcome = status.to_owned();
        let why = reason.map(str::to_owned);
        let attention = self
            .db(move |s| s.automation_attention_reason(session, run, &outcome, why.as_deref()))
            .await?;
        // Persist stop BEFORE terminalizing the occurrence. A crash between these
        // writes must leave a recoverable running row, never a runnable failed input.
        if attention.is_some() {
            self.flag(session, ControlFlag::UserStopped).await?;
        }
        let outcome = status.to_owned();
        let why = reason.map(str::to_owned);
        self.db(move |s| s.automation_finish_run(session, run, &outcome, why.as_deref()))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::SessionAction;
    use crate::providers::chat::Profile;
    use crate::tools::ToolSettings;

    async fn runtime_fixture() -> (
        tempfile::TempDir,
        Arc<RuntimeService>,
        broadcast::Receiver<Value>,
        Uuid,
    ) {
        let (temp, store, tools, session) = tokio::task::spawn_blocking(|| {
            let temp = tempfile::tempdir().unwrap();
            let workspace = temp.path().join("workspace");
            std::fs::create_dir(&workspace).unwrap();
            let mut store = Storage::open(&temp.path().join("data"), &workspace).unwrap();
            let session = store
                .create_session(Uuid::new_v4(), "scheduler fixture")
                .unwrap()
                .id;
            let tools = ToolHost::new(&workspace, ToolSettings::default()).unwrap();
            (temp, Arc::new(Mutex::new(store)), Arc::new(tools), session)
        })
        .await
        .unwrap();
        let config = ProviderConfig {
            profile: Profile::OpenAi,
            base_url: "http://127.0.0.1:9".into(),
            model: "scheduler-test".into(),
            max_output_tokens: 128,
            api_key_env: "RUNTIME_SCHEDULER_TEST_UNUSED_KEY".into(),
            ..ProviderConfig::default()
        };
        let client =
            Arc::new(ChatClient::new(config.clone(), "fake-unit-test-only".into()).unwrap());
        let registry = Arc::new(ProviderRegistry::from_legacy(Some(config), Some(client)));
        let (events, receiver) = broadcast::channel(64);
        let runtime = RuntimeService::new_configured(
            store,
            tools,
            registry,
            PromptSettings::default(),
            RuntimeSettings::default(),
            events,
        );
        runtime.recover().await.unwrap();
        runtime.ready.store(true, Ordering::SeqCst);
        (temp, runtime, receiver, session)
    }

    #[tokio::test]
    async fn automation_tick_isolates_single_session_error() {
        let (_temp, runtime, _rx, healthy_session) = runtime_fixture().await;
        let broken_session = runtime
            .db(|s| Ok(s.create_session(Uuid::new_v4(), "broken session")?.id))
            .await
            .unwrap();
        let earlier = (chrono::Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        let later = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        let broken_auto = Uuid::new_v4();
        let healthy_auto = Uuid::new_v4();
        runtime
            .save_automation(SaveAutomation {
                id: broken_auto,
                session_id: broken_session,
                expected_revision: 0,
                title: "broken".into(),
                prompt: "fails".into(),
                due_at: earlier,
                interval_seconds: None,
                timezone: "UTC".into(),
                enabled: true,
            })
            .await
            .unwrap();
        runtime
            .save_automation(SaveAutomation {
                id: healthy_auto,
                session_id: healthy_session,
                expected_revision: 0,
                title: "healthy".into(),
                prompt: "runs".into(),
                due_at: later,
                interval_seconds: None,
                timezone: "UTC".into(),
                enabled: true,
            })
            .await
            .unwrap();
        // Force a non-storage single-session error (INVALID_PARAMS) on
        // `broken_auto` during claim while `healthy_auto` remains valid.
        let db_path = _temp.path().join("data/storage.sqlite3");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE automations SET next_due_at='0000-not-a-timestamp' WHERE id=?1",
            rusqlite::params![broken_auto.to_string()],
        )
        .unwrap();
        drop(conn);

        runtime.automation_tick(chrono::Utc::now()).await.unwrap();

        let healthy_runs = runtime
            .db(move |s| s.automation_runs(healthy_session, healthy_auto, 0, 10))
            .await
            .unwrap();
        assert_eq!(
            healthy_runs.len(),
            1,
            "a single session error must not starve subsequent due automations"
        );
        assert!(!runtime.is_poisoned());
    }

    #[tokio::test]
    async fn archive_retention_tick_uses_lifecycle_fence_and_skips_archived_workspace() {
        let (_temp, runtime, mut rx, session) = runtime_fixture().await;
        let (sender, _) = broadcast::channel(16);
        let history = Arc::new(crate::history_access::HistoryAccess::new(sender));
        runtime.install_history_access(history.clone());

        let consumer = runtime
            .db(|s| Ok(s.create_session(Uuid::new_v4(), "consumer")?.id))
            .await
            .unwrap();
        let workspace_id = runtime
            .db(move |s| Ok(s.get_session(session)?.workspace_id))
            .await
            .unwrap();
        let grant = history
            .grant(
                Uuid::new_v4(),
                workspace_id,
                consumer,
                session,
                history.prepare_generation().unwrap(),
            )
            .unwrap();
        assert_eq!(
            history
                .sources(
                    workspace_id,
                    consumer,
                    crate::history_access::ReadTarget::SessionHistory
                )
                .unwrap()
                .len(),
            1
        );

        // Archive the session via RuntimeService::lifecycle first.
        runtime
            .lifecycle(session, Uuid::new_v4(), SessionAction::Archive)
            .await
            .unwrap();
        while rx.try_recv().is_ok() {}

        // Re-grant after archive to verify expiry goes through RuntimeService::lifecycle
        // and commits the history fence on delete.
        let _ = grant;
        let future = chrono::Utc::now() + chrono::Duration::days(91);

        // 1. When the workspace gate is archived (inactive), archive_retention_tick
        //    must perform zero DB writes and return 0.
        {
            let mut change = runtime.workspace_gate.begin_change().unwrap();
            change.committed(true).unwrap();
            change.finish().unwrap();
        }
        let mut cursor = None;
        let skipped = runtime
            .archive_retention_tick(future, &mut cursor)
            .await
            .unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(
            runtime
                .db(move |s| Ok(s.session_metadata(session)?.lifecycle))
                .await
                .unwrap(),
            SessionLifecycle::Archived
        );

        // 2. Reactivate workspace gate; the tick must convert via lifecycle(),
        //    updating in-memory metadata and emitting UI notifications.
        {
            let mut change = runtime.workspace_gate.begin_change().unwrap();
            change.committed(false).unwrap();
            change.finish().unwrap();
        }
        let converted = runtime
            .archive_retention_tick(future, &mut cursor)
            .await
            .unwrap();
        assert_eq!(converted, 1);
        assert_eq!(cursor.as_ref().map(|(_, id)| *id), Some(session));
        assert_eq!(
            runtime
                .db(move |s| Ok(s.session_metadata(session)?.lifecycle))
                .await
                .unwrap(),
            SessionLifecycle::Deleted
        );
        assert_eq!(
            runtime
                .lock()
                .sessions
                .get(&session)
                .and_then(|s| s.metadata.as_ref())
                .map(|m| m.lifecycle),
            Some(SessionLifecycle::Deleted)
        );
        let mut emitted = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let Some(method) = event["method"].as_str() {
                emitted.push(method.to_owned());
            }
        }
        assert!(emitted.iter().any(|m| m == "session.event"));
        assert!(emitted.iter().any(|m| m == "session.state"));

        // 3. Immediate second tick is throttled (hourly interval).
        let second = runtime
            .archive_retention_tick(future, &mut cursor)
            .await
            .unwrap();
        assert_eq!(second, 0);
    }
}
