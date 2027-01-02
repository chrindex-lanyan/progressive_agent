//! Runtime management regressions: real Storage, private coordinator gates, loopback-only model.
//! Seeded unknown outcomes are historical fixtures, never claims that a tool ran.
use super::*;
use crate::journal::{InputOrigin, SessionAction, VerificationResolution};
use crate::providers::chat::Profile;
use crate::tools::ToolSettings;
use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
use std::future::Future;
use std::path::PathBuf;

const EVIDENCE: &str =
    "  Operator checked the isolated fixture; no retry is authorized.\n核验原文  ";
const LEGACY: &str = "legacy user content without a rendering version";

async fn bounded(future: impl Future<Output = ()>) {
    tokio::time::timeout(Duration::from_secs(20), future)
        .await
        .expect("management regression exceeded its bounded deadline");
}

#[derive(Clone, Default)]
struct TextMock {
    requests: Arc<Mutex<Vec<Value>>>,
}

async fn text_chat(State(mock): State<TextMock>, Json(body): Json<Value>) -> impl IntoResponse {
    mock.requests.lock().unwrap().push(body);
    // Deliberately no tool_calls: any old effect replay would be a runtime bug.
    let event = json!({
        "id":"management-text-only", "model":"management-test",
        "choices":[{"index":0,"delta":{"role":"assistant","content":"Verification received; no effects retried."},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
    });
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {event}\n\ndata: [DONE]\n\n"),
    )
}

struct ManagementFixture {
    runtime: Option<Arc<RuntimeService>>,
    server: Option<tokio::task::JoinHandle<()>>,
    mock: TextMock,
    config: Option<ProviderConfig>,
    session: Uuid,
    slots: Vec<CallSlot>,
    originals: Vec<JournalEvent>,
    workspace: PathBuf,
    data: PathBuf,
    _temp: tempfile::TempDir,
}

impl Drop for ManagementFixture {
    fn drop(&mut self) {
        if let Some(runtime) = &self.runtime {
            runtime.shutdown();
        }
        if let Some(server) = &self.server {
            server.abort();
        }
    }
}

fn committed(
    store: &mut Storage,
    session: Uuid,
    id: Uuid,
    kind: &str,
    payload: Value,
) -> JournalEvent {
    match store.append(EventDraft {
        event_id: id,
        session_id: session,
        kind: kind.into(),
        created_at: now(),
        payload,
    }) {
        AppendOutcome::Committed(event) => event,
        outcome => panic!("fixture append did not commit: {outcome:?}"),
    }
}

pub(super) fn seed_unknowns(
    store: &mut Storage,
    session: Uuid,
    count: usize,
) -> (Vec<CallSlot>, Vec<JournalEvent>) {
    seed_unknowns_with_result(
        store,
        session,
        count,
        json!({"code":"outcome_unknown","not_executed":false}),
    )
}

pub(super) fn seed_unknowns_with_result(
    store: &mut Storage,
    session: Uuid,
    count: usize,
    result: Value,
) -> (Vec<CallSlot>, Vec<JournalEvent>) {
    committed(
        store,
        session,
        Uuid::new_v4(),
        "user.message",
        json!({"message":{"role":"user","content":LEGACY}}),
    );
    if count == 0 {
        return (Vec::new(), Vec::new());
    }
    let calls: Vec<_> = (0..count).map(|index| json!({
        "id":format!("historical-call-{index}"),"type":"function",
        "function":{"name":"file_write","arguments":json!({
            "path":format!("must-not-run-{index}.txt"),"content":"must never be written","create_new":true
        }).to_string()}
    })).collect();
    let message = json!({"role":"assistant","content":null,"tool_calls":calls});
    let slots = call_slots(&message).unwrap();
    committed(
        store,
        session,
        Uuid::new_v4(),
        "model.response",
        json!({"purpose":"main","message":message,"call_slots":slots}),
    );
    let originals = slots.iter().map(|slot| {
        let normalized = json!({"status":"unknown","effect":"unknown",
            "result":result,"artifacts":[]});
        committed(store, session, slot.primary_result_event_id, "tool.result", json!({
            "call_id":slot.call_id,"primary_result_event_id":slot.primary_result_event_id,
            "provider_tool_id":slot.provider_tool_id,"status":"unknown","effect":"unknown",
            "tool_layer_failure":false,"format_error":false,
            "message":{"role":"tool","tool_call_id":slot.provider_tool_id,"content":normalized.to_string()}
        }))
    }).collect();
    (slots, originals)
}

fn make_runtime(
    store: Storage,
    workspace: &std::path::Path,
    config: Option<ProviderConfig>,
) -> Arc<RuntimeService> {
    let tools = Arc::new(ToolHost::new(workspace, ToolSettings::default()).unwrap());
    let client = config.as_ref().map(|config| {
        Arc::new(ChatClient::new(config.clone(), "fake-management-loopback-key".into()).unwrap())
    });
    let (events, _) = broadcast::channel(256);
    RuntimeService::new(
        Arc::new(Mutex::new(store)),
        tools,
        client,
        config,
        RuntimeSettings {
            model_retry_limit: 0,
            context_budget_tokens: Some(262144),
            ..RuntimeSettings::default()
        },
        events,
    )
}

impl ManagementFixture {
    async fn new(provider: bool, unknowns: usize, budget: bool, review: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let data = temp.path().join("data");
        std::fs::create_dir(&workspace).unwrap();
        let mut store = Storage::open(&data, &workspace).unwrap();
        let session = store
            .create_session_with_selection(
                Uuid::new_v4(),
                "management regression",
                Some(crate::journal::ModelSelection {
                    provider_id: "legacy".into(),
                    model_id: "default".into(),
                }),
            )
            .unwrap()
            .id;
        let (slots, originals) = seed_unknowns(&mut store, session, unknowns);
        if budget {
            store
                .set_control(session, ControlFlag::BudgetExhausted, true)
                .unwrap();
        }
        if review {
            store
                .set_control(session, ControlFlag::NeedsReview, true)
                .unwrap();
        }
        let mock = TextMock::default();
        let (server, config) = if provider {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let app = Router::new()
                .route("/chat/completions", post(text_chat))
                .with_state(mock.clone());
            let server = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            let config = ProviderConfig {
                profile: Profile::OpenAi,
                base_url: format!("http://{address}"),
                model: "management-test".into(),
                max_output_tokens: 128,
                total_timeout_ms: 2000,
                idle_timeout_ms: 1000,
                ..ProviderConfig::default()
            };
            (Some(server), Some(config))
        } else {
            (None, None)
        };
        let runtime = make_runtime(store, &workspace, config.clone());
        let fixture = Self {
            runtime: Some(runtime),
            server,
            mock,
            config,
            session,
            slots,
            originals,
            workspace,
            data,
            _temp: temp,
        };
        fixture.rt().recover().await.unwrap();
        fixture
    }

    fn rt(&self) -> &Arc<RuntimeService> {
        self.runtime.as_ref().unwrap()
    }

    async fn idle(&self) {
        self.rt().drain(Duration::from_secs(4)).await;
        assert_eq!(
            self.rt().leaders.load(Ordering::SeqCst),
            0,
            "runner did not drain"
        );
        assert!(
            self.rt()
                .lock()
                .sessions
                .values()
                .all(|s| s.owner.is_none())
        );
        assert!(!self.rt().poisoned.load(Ordering::SeqCst));
    }

    async fn close(&mut self) {
        self.rt().shutdown();
        self.idle().await;
        self.runtime.take();
        if let Some(server) = self.server.take() {
            server.abort();
            let result = tokio::time::timeout(Duration::from_secs(1), server)
                .await
                .unwrap();
            assert!(result.is_ok() || result.unwrap_err().is_cancelled());
        }
    }

    async fn reopen(&mut self) {
        self.rt().shutdown();
        self.idle().await;
        let old = self.runtime.take().unwrap();
        let old_runtime = Arc::downgrade(&old);
        let old_storage = Arc::downgrade(&old.store);
        assert_eq!(
            Arc::strong_count(&old),
            1,
            "fixture must own the last runtime reference"
        );
        drop(old);
        assert!(old_runtime.upgrade().is_none());
        assert!(
            old_storage.upgrade().is_none(),
            "must really drop Storage before reopen"
        );
        let store = Storage::open(&self.data, &self.workspace).unwrap();
        let runtime = make_runtime(store, &self.workspace, self.config.clone());
        runtime.recover().await.unwrap();
        self.runtime = Some(runtime);
    }

    async fn controls(&self) -> Value {
        self.rt().state(self.session).await.unwrap()["controls"].clone()
    }

    async fn verify(&self, index: usize, operation: Uuid) -> Value {
        self.rt()
            .verify_effect(
                self.session,
                operation,
                self.slots[index].call_id,
                VerificationResolution::ConfirmedNotExecuted,
                EVIDENCE.into(),
            )
            .await
            .unwrap()
    }

    async fn immutable_primaries(&self) {
        self.immutable_primaries_with_settled(0).await;
    }

    async fn immutable_primaries_with_settled(&self, settled: usize) {
        let history = self.rt().history(self.session).await.unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|event| event.kind == "tool.result")
                .count(),
            self.originals.len() + settled
        );
        assert!(
            !history
                .iter()
                .any(|event| matches!(event.kind.as_str(), "tool.intent" | "tool.started"))
        );
        for original in &self.originals {
            let current = history
                .iter()
                .find(|event| event.event_id == original.event_id)
                .unwrap();
            assert_eq!(current.seq, original.seq);
            assert_eq!(current.payload, original.payload);
            assert_eq!(encode(current).unwrap(), encode(original).unwrap());
        }
        for index in 0..self.slots.len() {
            assert!(
                !self
                    .workspace
                    .join(format!("must-not-run-{index}.txt"))
                    .exists()
            );
        }
    }

    async fn no_requests_or_runs(&self) {
        self.idle().await;
        assert!(self.mock.requests.lock().unwrap().is_empty());
        let state = self.rt().state(self.session).await.unwrap();
        assert_eq!(state["runs"], json!([]));
        assert!(state["active_run_id"].is_null());
        assert!(
            !self
                .rt()
                .history(self.session)
                .await
                .unwrap()
                .iter()
                .any(|event| matches!(
                    event.kind.as_str(),
                    "model.request.started" | "request.snapshot"
                ))
        );
    }
}

#[tokio::test]
async fn lifecycle_without_provider_gates_writes_filters_lists_and_preserves_flags() {
    bounded(async {
        let mut f = ManagementFixture::new(false, 0, true, true).await;
        assert_eq!(f.rt().configuration_status()["configured"], false);
        for (action, lifecycle) in [
            (SessionAction::Archive, SessionLifecycle::Archived),
            (SessionAction::Delete, SessionLifecycle::Deleted),
        ] {
            let operation = Uuid::new_v4();
            let result = f
                .rt()
                .lifecycle(f.session, operation, action.clone())
                .await
                .unwrap();
            assert_eq!(result["requires_resume"], false);
            assert_eq!(result["state"]["management_pending"], false);
            assert_eq!(result["state"]["stop_mode"], "immediate");
            let session = f.session;
            f.rt()
                .db(move |store| {
                    assert_eq!(store.session_metadata(session)?.lifecycle, lifecycle);
                    assert!(!store.list_sessions()?.iter().any(|info| info.id == session));
                    assert!(
                        store
                            .list_sessions_lifecycle(Some(lifecycle))?
                            .iter()
                            .any(|info| info.id == session)
                    );
                    assert!(
                        store
                            .list_sessions_lifecycle(None)?
                            .iter()
                            .any(|info| info.id == session)
                    );
                    assert_eq!(
                        store
                            .enqueue_input(session, Uuid::new_v4(), "rejected new input")
                            .unwrap_err()
                            .code,
                        CONFLICT
                    );
                    assert_eq!(
                        store.create_run(session, Uuid::new_v4()).unwrap_err().code,
                        CONFLICT
                    );
                    Ok(())
                })
                .await
                .unwrap();
            assert_eq!(
                f.rt().resume(f.session, true).await.unwrap_err().code,
                CONFLICT
            );
            let transcript = f.rt().transcript(f.session, 0, 128).await.unwrap();
            assert!(
                transcript["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["message"]["content"] == LEGACY)
            );
            f.rt().replay(f.session).await.unwrap();
            f.rt()
                .lifecycle(f.session, Uuid::new_v4(), SessionAction::Restore)
                .await
                .unwrap();
            assert_eq!(
                f.controls().await,
                json!({"user_stopped":false,"budget_exhausted":true,"needs_review":true})
            );
            let before = f.rt().state(f.session).await.unwrap();
            let history = encode(&f.rt().history(f.session).await.unwrap()).unwrap();
            let retry = f
                .rt()
                .lifecycle(f.session, operation, action)
                .await
                .unwrap();
            assert_eq!(retry["already_recorded"], true);
            assert_eq!(retry["metadata"]["lifecycle"], "active");
            let after = f.rt().state(f.session).await.unwrap();
            assert_eq!(after, before);
            assert_eq!(
                encode(&f.rt().history(f.session).await.unwrap()).unwrap(),
                history
            );
        }
        f.no_requests_or_runs().await;
        f.close().await;
    })
    .await;
}

#[tokio::test]
async fn old_archive_retry_after_restore_and_resume_does_not_pause_again() {
    bounded(async {
        let mut f = ManagementFixture::new(false, 0, false, false).await;
        let operation = Uuid::new_v4();
        f.rt()
            .lifecycle(f.session, operation, SessionAction::Archive)
            .await
            .unwrap();
        assert_eq!(
            f.controls().await["user_stopped"],
            false,
            "archiving a completed session must not create a user stop"
        );
        f.rt()
            .lifecycle(f.session, Uuid::new_v4(), SessionAction::Restore)
            .await
            .unwrap();
        assert_eq!(
            f.controls().await["user_stopped"],
            false,
            "restoring a completed session must not require a resume"
        );
        f.rt().resume(f.session, false).await.unwrap();
        assert_eq!(f.controls().await["user_stopped"], false);
        let before = f.rt().state(f.session).await.unwrap();
        let history = encode(&f.rt().history(f.session).await.unwrap()).unwrap();
        f.rt()
            .lifecycle(f.session, operation, SessionAction::Archive)
            .await
            .unwrap();
        assert_eq!(f.rt().state(f.session).await.unwrap(), before);
        assert_eq!(
            encode(&f.rt().history(f.session).await.unwrap()).unwrap(),
            history
        );
        f.close().await;
    })
    .await;
}

#[tokio::test]
async fn active_and_waiting_owners_reject_management_before_any_control_or_lifecycle_write() {
    bounded(async {
        let mut f = ManagementFixture::new(false, 1, false, false).await;
        for waiting in [false, true] {
            let session = f.session;
            let run = Uuid::new_v4();
            f.rt()
                .db(move |store| {
                    store.create_run(session, run)?;
                    if waiting {
                        store.update_run(run, "waiting_approval", 0, 0, None)?;
                    }
                    Ok(())
                })
                .await
                .unwrap();
            let cancel = CancellationToken::new();
            {
                let mut c = f.rt().lock();
                c.sessions.get_mut(&session).unwrap().owner = Some(Owner {
                    _workspace: f.rt().workspace_gate.execute().unwrap(),
                    run,
                    generation: f.rt().generation,
                    step: None,
                    frozen_model: None,
                    cancel: cancel.clone(),
                    steps: 0,
                    requests: 0,
                    tools: 0,
                    paused: waiting,
                    permits: HashMap::new(),
                    waiting: waiting.then(|| {
                        Waiting::new(Uuid::new_v4(), run, Instant::now() + Duration::from_secs(5))
                    }),
                    question_waiting: None,
                    attempted_inputs: HashSet::new(),
                    team_dispatches: Default::default(),
                    successful_work_tools: 0,
                    auto_continue_started_in_run: false,
                    auto_continue_candidate: false,
                });
            }
            let before = f.rt().state(session).await.unwrap();
            let revision = f
                .rt()
                .db(move |store| Ok(store.controls_versioned(session)?.revision))
                .await
                .unwrap();
            let history = encode(&f.rt().history(session).await.unwrap()).unwrap();
            for action in [
                SessionAction::Archive,
                SessionAction::Delete,
                SessionAction::Restore,
            ] {
                assert_eq!(
                    f.rt()
                        .lifecycle(session, Uuid::new_v4(), action)
                        .await
                        .unwrap_err()
                        .code,
                    BUSY
                );
            }
            assert_eq!(
                f.rt()
                    .verify_effect(
                        session,
                        Uuid::new_v4(),
                        f.slots[0].call_id,
                        VerificationResolution::ConfirmedCompleted,
                        EVIDENCE.into()
                    )
                    .await
                    .unwrap_err()
                    .code,
                BUSY
            );
            assert_eq!(f.rt().state(session).await.unwrap(), before);
            assert_eq!(
                encode(&f.rt().history(session).await.unwrap()).unwrap(),
                history
            );
            assert_eq!(
                f.rt()
                    .db(move |store| Ok(store.controls_versioned(session)?.revision))
                    .await
                    .unwrap(),
                revision
            );
            assert!(
                !cancel.is_cancelled(),
                "failed management must not stop the owner"
            );
            f.rt().lock().sessions.get_mut(&session).unwrap().owner = None;
            f.rt()
                .db(move |store| {
                    store.update_run(run, "interrupted", 0, 0, Some("fixture owner released"))
                })
                .await
                .unwrap();
        }
        f.immutable_primaries().await;
        f.close().await;
    })
    .await;
}

#[tokio::test]
async fn two_unknowns_require_two_immutable_verifications_and_idempotent_evidence() {
    bounded(async {
        let mut f = ManagementFixture::new(false, 2, true, false).await;
        let pending = f.rt().verification_state(f.session).await.unwrap();
        assert_eq!(pending["unresolved_total"], 2);
        for slot in &f.slots {
            assert!(
                pending["unresolved"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|call| call["call_id"] == json!(slot.call_id)
                        && call["primary_event_id"] == json!(slot.primary_result_event_id))
            );
        }
        let operation = Uuid::new_v4();
        let first = f.verify(0, operation).await;
        assert_eq!(
            f.controls().await,
            json!({"user_stopped":true,"budget_exhausted":true,"needs_review":true})
        );
        assert_eq!(
            f.rt().verification_state(f.session).await.unwrap()["unresolved_total"],
            1
        );
        assert_eq!(
            f.rt().resume(f.session, true).await.unwrap_err().code,
            CONFLICT
        );
        let second = f.verify(1, Uuid::new_v4()).await;
        assert_ne!(
            first["verification"]["primary_event_id"],
            second["verification"]["primary_event_id"]
        );
        assert_eq!(
            f.controls().await,
            json!({"user_stopped":true,"budget_exhausted":true,"needs_review":false})
        );
        let before = encode(&f.rt().history(f.session).await.unwrap()).unwrap();
        let duplicate = f.verify(0, operation).await;
        assert_eq!(duplicate["verification"], first["verification"]);
        assert_eq!(duplicate["already_recorded"], true);
        assert_eq!(
            encode(&f.rt().history(f.session).await.unwrap()).unwrap(),
            before
        );
        for (op, resolution, evidence) in [
            (
                operation,
                VerificationResolution::ConfirmedCompleted,
                EVIDENCE,
            ),
            (
                Uuid::new_v4(),
                VerificationResolution::ConfirmedCompleted,
                EVIDENCE,
            ),
            (
                operation,
                VerificationResolution::ConfirmedNotExecuted,
                "changed evidence",
            ),
            (
                Uuid::new_v4(),
                VerificationResolution::ConfirmedNotExecuted,
                "changed evidence",
            ),
        ] {
            assert_eq!(
                f.rt()
                    .verify_effect(
                        f.session,
                        op,
                        f.slots[0].call_id,
                        resolution,
                        evidence.into()
                    )
                    .await
                    .unwrap_err()
                    .code,
                CONFLICT
            );
        }
        let session = f.session;
        f.rt()
            .db(move |store| {
                let records = store.list_verifications(session)?;
                let inputs = store.list_inputs(session)?;
                assert_eq!(records.len(), 2);
                assert_eq!(inputs.len(), 2);
                for record in records {
                    assert_eq!(record.evidence, EVIDENCE);
                    let audit = store.event_status(session, record.event_id)?.unwrap();
                    assert_eq!(audit.kind, "tool.late_evidence");
                    assert_eq!(audit.payload["origin"], "operator_verification");
                    assert_eq!(audit.payload["verification"], json!(record));
                    assert_eq!(
                        all_events(store, session)?
                            .iter()
                            .filter(|event| event.kind == "tool.late_evidence"
                                && event.payload["verification"]["call_id"]
                                    == json!(record.call_id))
                            .count(),
                        1
                    );
                    let input = inputs
                        .iter()
                        .find(|input| input.id == record.input_id)
                        .unwrap();
                    assert_eq!(input.origin, InputOrigin::OperatorVerification);
                    assert!(input.consumed_by.is_none());
                    assert!(input.content.contains(EVIDENCE));
                }
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(
            f.rt().verification_state(f.session).await.unwrap()["unresolved_total"],
            0
        );
        f.immutable_primaries().await;
        f.close().await;
    })
    .await;
}

async fn assert_one_verified_text_request(f: &ManagementFixture) {
    f.idle().await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(
        requests.len(),
        1,
        "exactly one legal post-verification model request"
    );
    let body = &requests[0];
    let messages = body["messages"].as_array().unwrap();
    assert!(
        messages
            .iter()
            .any(|message| message == &json!({"role":"user","content":LEGACY}))
    );
    let session = f.session;
    let inputs = f
        .rt()
        .db(move |store| store.list_inputs(session))
        .await
        .unwrap();
    assert_eq!(inputs.len(), f.slots.len());
    let history = f.rt().history(session).await.unwrap();
    for input in inputs {
        assert_eq!(input.origin, InputOrigin::OperatorVerification);
        assert!(input.consumed_by.is_some());
        let injected = history
            .iter()
            .find(|event| event.event_id == input.id)
            .unwrap();
        assert_eq!(injected.kind, "user.message");
        assert_eq!(injected.payload["origin"], "operator_verification");
        assert_eq!(injected.payload["original_content"], input.content);
        assert_eq!(injected.payload["created_at"], input.created_at);
        assert_eq!(injected.payload["timezone"], "UTC");
        assert_eq!(injected.payload["rendering_version"], 1);
        let frozen_time = injected.payload["injected_at"].as_str().unwrap();
        chrono::DateTime::parse_from_rfc3339(frozen_time).unwrap();
        let expected = crate::context::render_injected(
            input.origin,
            &input.created_at,
            frozen_time,
            &input.content,
        )
        .unwrap();
        assert_eq!(injected.payload["message"], expected.message);
        assert_eq!(
            messages
                .iter()
                .filter(|message| *message == &expected.message)
                .count(),
            1
        );
        let content = expected.message["content"].as_str().unwrap();
        assert!(content.contains("source=operator_verification"));
        assert!(content.contains("Harness-recorded operator verification"));
        assert!(content.contains(&format!("injected_at={frozen_time}")));
        assert!(content.ends_with(&input.content));
        assert_ne!(content, input.content);
    }
    for original in &f.originals {
        assert_eq!(
            messages
                .iter()
                .filter(|message| *message == &original.payload["message"])
                .count(),
            1
        );
    }
    let snapshots: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "request.snapshot")
        .collect();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "model.request.started")
            .count(),
        1
    );
    let asset: AssetRef =
        serde_json::from_value(snapshots[0].payload["request_body_asset"].clone()).unwrap();
    let bytes = f
        .rt()
        .db(move |store| store.read_asset(&asset))
        .await
        .unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), *body);
    assert_eq!(
        digest(&bytes),
        snapshots[0].payload["request_sha256"].as_str().unwrap()
    );
    let replay = f.rt().replay(session).await.unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["requests"].as_array().unwrap().len(), 1);
    assert_eq!(replay["network_called"], false);
    assert_eq!(replay["tools_called"], false);
    let runs = f.rt().state(session).await.unwrap()["runs"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["requests"], 1);
    assert_eq!(
        runs[0]["status"], "completed",
        "verified historical unknowns must not reopen review at runner settlement"
    );
    assert_eq!(f.controls().await["needs_review"], false);
    f.immutable_primaries().await;
}

#[tokio::test]
async fn explicit_resume_preserves_budget_until_reset_and_injects_frozen_operator_source() {
    bounded(async {
        let mut f = ManagementFixture::new(true, 2, true, false).await;
        f.verify(0, Uuid::new_v4()).await;
        f.verify(1, Uuid::new_v4()).await;
        f.rt().activate();
        f.no_requests_or_runs().await;
        f.rt().resume(f.session, false).await.unwrap();
        assert_eq!(
            f.controls().await,
            json!({"user_stopped":false,"budget_exhausted":true,"needs_review":false})
        );
        f.no_requests_or_runs().await;
        f.rt().resume(f.session, true).await.unwrap();
        assert_one_verified_text_request(&f).await;
        assert_eq!(
            f.controls().await,
            json!({"user_stopped":false,"budget_exhausted":false,"needs_review":false})
        );
        f.close().await;
    })
    .await;
}

async fn seed_settled_calls(f: &ManagementFixture, count: usize, bytes: usize) {
    let session = f.session;
    f.rt().db(move |store| {
        let calls: Vec<_> = (0..count).map(|i| json!({"id":format!("settled-{i}"),"type":"function","function":{"name":"file_read","arguments":"{}"}})).collect();
        let message = json!({"role":"assistant","content":"x".repeat(bytes),"tool_calls":calls});
        let slots = call_slots(&message)?;
        let manifest = store.put_asset(&encode(&slots)?)?;
        committed(store, session, Uuid::new_v4(), "model.response", json!({"purpose":"main","message":message,"call_slots_asset":manifest}));
        for slot in slots {
            committed(store, session, slot.primary_result_event_id, "tool.result", json!({"call_id":slot.call_id,"status":"ok","effect":"read","message":{"role":"tool","tool_call_id":slot.provider_tool_id,"content":"ok"}}));
        }
        Ok(())
    }).await.unwrap();
}

#[tokio::test]
#[cfg_attr(
    target_os = "linux",
    ignore = "process-wide I/O accounting; run this test in isolation"
)]
async fn restarted_review_does_not_reread_large_history_for_settled_calls() {
    let mut f = ManagementFixture::new(false, 1, false, false).await;
    let session = f.session;
    seed_settled_calls(&f, 64, 128 * 1024).await;
    // Larger than the I/O ceiling: loading this irrelevant model message alone fails the test.
    let asset = f
        .rt()
        .asset(encode(&json!({"role":"assistant","content":"z".repeat(3*1024*1024)})).unwrap())
        .await
        .unwrap();
    f.rt()
        .append(
            session,
            "model.response",
            json!({"purpose":"main","message_asset":asset,"call_slots":[]}),
        )
        .await
        .unwrap();
    f.reopen().await;
    #[cfg(target_os = "linux")]
    let rchar = || {
        std::fs::read_to_string("/proc/self/io")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("rchar: "))
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    #[cfg(target_os = "linux")]
    let before = rchar();
    let state = f.rt().verification_state(session).await.unwrap();
    assert_eq!(state["unresolved_total"], 1);
    #[cfg(target_os = "linux")]
    {
        let bytes = rchar() - before;
        assert!(bytes < 2 * 1024 * 1024, "review read {bytes} bytes");
    }
}

#[tokio::test]
async fn acknowledge_unknown_preserves_primary_and_resumes_same_session_only_on_request() {
    bounded(async {
        let mut f = ManagementFixture::new(true, 2, false, false).await;
        seed_settled_calls(&f, 16, 8192).await;
        f.reopen().await;
        let session = f.session;
        let (call, primary) = (f.slots[0].call_id, f.slots[0].primary_result_event_id);
        let operation = Uuid::new_v4();
        f.rt().activate();
        let prior = f.controls().await;
        assert_eq!(prior["needs_review"], true);
        assert_eq!(
            f.rt()
                .acknowledge_unknown_effect(session, operation, call, Uuid::new_v4())
                .await
                .unwrap_err()
                .code,
            CONFLICT
        );
        assert_eq!(f.controls().await, prior);
        let first = f
            .rt()
            .acknowledge_unknown_effect(session, operation, call, primary)
            .await
            .unwrap();
        assert_eq!(first["verification"]["resolution"], "acknowledged_unknown");
        assert_eq!(
            first["controls"],
            json!({"user_stopped":true,"budget_exhausted":false,"needs_review":true})
        );
        assert_eq!(first["verification"]["primary_event_id"], json!(primary));
        let alias = Uuid::new_v4();
        let aliased = f
            .rt()
            .acknowledge_unknown_effect(session, alias, call, primary)
            .await
            .unwrap();
        assert_eq!(aliased["operation_id"], json!(alias));
        assert_eq!(aliased["already_recorded"], true);
        assert_eq!(aliased["verification"], first["verification"]);
        assert_eq!(aliased["controls"], first["controls"]);
        let pending = f.rt().verification_state(session).await.unwrap();
        assert_eq!(pending["verifications_total"], 1);
        assert_eq!(pending["unresolved_total"], 1);
        assert_eq!(pending["unresolved"][0]["primary_seq"], f.originals[1].seq);
        assert_eq!(
            f.rt().resume(session, false).await.unwrap_err().code,
            CONFLICT
        );
        f.rt()
            .acknowledge_unknown_effect(
                session,
                Uuid::new_v4(),
                f.slots[1].call_id,
                f.slots[1].primary_result_event_id,
            )
            .await
            .unwrap();
        f.no_requests_or_runs().await;
        f.immutable_primaries_with_settled(16).await;

        f.reopen().await;
        f.rt().activate();
        assert_eq!(
            f.controls().await,
            json!({"user_stopped":true,"budget_exhausted":false,"needs_review":false})
        );
        let again = f
            .rt()
            .acknowledge_unknown_effect(session, operation, call, primary)
            .await
            .unwrap();
        assert_eq!(again["already_recorded"], true);
        assert_eq!(again["verification"], first["verification"]);
        assert_eq!(
            again["controls"],
            json!({"user_stopped":true,"budget_exhausted":false,"needs_review":false})
        );
        assert_eq!(
            f.rt().verification_state(session).await.unwrap()["verifications_total"],
            2
        );
        let text = "A new task independent of the unknown results.";
        let queued = f
            .rt()
            .submit(session, Uuid::new_v4(), text.to_owned())
            .await
            .unwrap();
        assert_eq!(queued["queued"], true);
        f.no_requests_or_runs().await;
        f.rt().resume(session, false).await.unwrap();
        f.idle().await;
        // Another tab can still reconcile the original receipt after Resume.
        let after_resume = f
            .rt()
            .acknowledge_unknown_effect(session, operation, call, primary)
            .await
            .unwrap();
        assert_eq!(after_resume["already_recorded"], true);
        assert_eq!(after_resume["verification"], first["verification"]);
        assert_eq!(
            after_resume["controls"],
            json!({"user_stopped":false,"budget_exhausted":false,"needs_review":false})
        );
        {
            let requests = f.mock.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let messages = requests[0]["messages"].as_array().unwrap();
            assert!(
                messages.iter().any(|m| m["role"] == "user"
                    && m["content"].as_str().is_some_and(|s| s.contains(text)))
            );
            assert_eq!(
                messages
                    .iter()
                    .filter(|m| m["role"] == "user"
                        && m["content"]
                            .as_str()
                            .is_some_and(|s| s.contains("Resolution: acknowledged_unknown")
                                && s.contains("Do not replay this call")))
                    .count(),
                2
            );
            for original in &f.originals {
                assert_eq!(
                    messages
                        .iter()
                        .filter(|m| *m == &original.payload["message"])
                        .count(),
                    1
                );
            }
        }
        assert_eq!(f.controls().await["needs_review"], false);
        f.immutable_primaries_with_settled(16).await;
        f.close().await;
    })
    .await;
}

#[tokio::test]
async fn acknowledge_receipts_and_notifications_stay_bounded_with_large_input_history() {
    bounded(async {
        const BODY_SENTINEL: &str = "large ordinary input beyond the queue preview";
        let mut f = ManagementFixture::new(false, 1, false, false).await;
        let session = f.session;
        f.rt()
            .db(move |store| {
                let text = format!("{}{BODY_SENTINEL}", "x".repeat(96 * 1024));
                for _ in 0..12 {
                    store.enqueue_input(session, Uuid::new_v4(), &text)?;
                }
                Ok(())
            })
            .await
            .unwrap();
        let (call, primary) = (f.slots[0].call_id, f.slots[0].primary_result_event_id);
        let operation = Uuid::new_v4();
        let mut events = f.rt().events.subscribe();
        let first = f.rt().acknowledge_unknown_effect(session, operation, call, primary).await.unwrap();
        let replay = f.rt().acknowledge_unknown_effect(session, operation, call, primary).await.unwrap();

        let (durable_record, expected_controls) = f.rt().db(move |store| {
            Ok((store.verification_status(session, operation)?.unwrap(), store.controls(session)?))
        }).await.unwrap();
        let legacy_state = f.rt().state(session).await.unwrap();
        assert_eq!(legacy_state["inputs"].as_array().unwrap().len(), 13);
        assert!(legacy_state["inputs"][0]["content"].as_str().unwrap().ends_with(BODY_SENTINEL));
        // The old RPC placed this complete state inside each success envelope.
        let legacy_frame = crate::wire::success(json!(1), json!({"verification":durable_record,"state":legacy_state}));
        assert!(serde_json::to_vec(&legacy_frame).unwrap().len() > crate::wire::MAX_FRAME_BYTES);
        let window = f.rt().state_window(session).await.unwrap();
        assert_eq!(window["window"]["pending_inputs"], 13);
        let window_frame = crate::wire::success(json!(1), window).to_string();
        assert!(window_frame.len() < crate::wire::MAX_FRAME_BYTES);
        assert!(!window_frame.contains(BODY_SENTINEL));

        for (receipt, already_recorded) in [(first, false), (replay, true)] {
            assert_eq!(receipt, json!({
                "session_id":session, "operation_id":operation, "already_recorded":already_recorded,
                "verification":durable_record,
                "controls":expected_controls,
            }));
            let frame = crate::wire::success(json!(1), receipt);
            let encoded = serde_json::to_string(&frame).unwrap();
            assert!(encoded.len() < 1024, "acknowledgement returned {} bytes", encoded.len());
            assert!(!encoded.contains(BODY_SENTINEL));
        }
        let mut hints = Vec::new();
        loop {
            let frame = match events.try_recv() {
                Ok(frame) => frame,
                Err(broadcast::error::TryRecvError::Empty) => break,
                Err(error) => panic!("unexpected acknowledgement receiver failure: {error}"),
            };
            let encoded = serde_json::to_string(&frame).unwrap();
            assert!(encoded.len() < 8192 && !encoded.contains(BODY_SENTINEL));
            if frame["method"] == "session.state" {
                hints.push(frame["params"].clone());
            }
        }
        assert_eq!(hints, vec![json!({"session_id":session})]);
        assert_eq!(f.rt().verification_state(session).await.unwrap()["verifications_total"], 1);
        f.no_requests_or_runs().await;
        f.close().await;
    }).await;
}

#[tokio::test]
async fn fully_verified_storage_drop_reopen_and_activate_stay_parked_until_resume() {
    bounded(async {
        let mut f = ManagementFixture::new(true, 2, false, false).await;
        f.verify(0, Uuid::new_v4()).await;
        f.verify(1, Uuid::new_v4()).await;
        let session = f.session;
        let records = f
            .rt()
            .db(move |store| store.list_verifications(session))
            .await
            .unwrap();
        let inputs = f
            .rt()
            .db(move |store| store.list_inputs(session))
            .await
            .unwrap();
        assert_eq!(f.controls().await["needs_review"], false);
        f.reopen().await;
        f.rt().activate();
        f.no_requests_or_runs().await;
        assert_eq!(f.controls().await["user_stopped"], true);
        assert_eq!(
            f.rt().verification_state(session).await.unwrap()["unresolved_total"],
            0
        );
        assert_eq!(
            f.rt()
                .db(move |store| store.list_verifications(session))
                .await
                .unwrap(),
            records
        );
        assert_eq!(
            encode(
                &f.rt()
                    .db(move |store| store.list_inputs(session))
                    .await
                    .unwrap()
            )
            .unwrap(),
            encode(&inputs).unwrap()
        );
        f.immutable_primaries().await;
        f.rt().resume(session, false).await.unwrap();
        assert_one_verified_text_request(&f).await;
        // Frozen user.message timestamps and the request projection survive another real reopen.
        let injected: Vec<_> = f
            .rt()
            .history(session)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "user.message")
            .collect();
        f.reopen().await;
        let after: Vec<_> = f
            .rt()
            .history(session)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "user.message")
            .collect();
        assert_eq!(encode(&after).unwrap(), encode(&injected).unwrap());
        assert_eq!(f.rt().replay(session).await.unwrap()["replayable"], true);
        assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
        f.close().await;
    })
    .await;
}

#[tokio::test]
async fn recorded_verification_crash_cut_is_closed_only_by_explicit_resume() {
    bounded(async {
        let mut f = ManagementFixture::new(true, 2, true, false).await;
        f.rt().stop(f.session, StopMode::Immediate).await.unwrap();
        let session = f.session;
        // Simulate the precise committed-record / uncommitted-control-close cut using public Store.
        // Do not forge SQL metadata or invoke the Runtime verification closing path.
        for slot in &f.slots {
            let call = slot.call_id;
            let primary = slot.primary_result_event_id;
            f.rt()
                .db(move |store| {
                    store.record_verification(
                        session,
                        Uuid::new_v4(),
                        call,
                        primary,
                        VerificationResolution::ConfirmedCompleted,
                        EVIDENCE,
                    )
                })
                .await
                .unwrap();
        }
        assert_eq!(
            f.controls().await,
            json!({"user_stopped":true,"budget_exhausted":true,"needs_review":true})
        );
        assert!(
            !f.rt()
                .history(session)
                .await
                .unwrap()
                .iter()
                .any(|event| event.payload["type"] == "operator_verification_controls_closed")
        );
        f.reopen().await;
        f.rt().activate();
        f.no_requests_or_runs().await;
        assert_eq!(f.controls().await["needs_review"], true);
        assert_eq!(
            f.rt().verification_state(session).await.unwrap()["verifications_total"],
            2
        );
        f.rt().resume(session, false).await.unwrap();
        assert_eq!(
            f.controls().await,
            json!({"user_stopped":false,"budget_exhausted":true,"needs_review":false})
        );
        f.no_requests_or_runs().await;
        let history = f.rt().history(session).await.unwrap();
        let closed: Vec<_> = history
            .iter()
            .filter(|event| event.payload["type"] == "operator_verification_controls_closed")
            .collect();
        assert_eq!(closed.len(), 1);
        let resumed = history
            .iter()
            .find(|event| event.kind == "control.resume")
            .unwrap();
        assert!(closed[0].seq.parse::<u64>().unwrap() < resumed.seq.parse::<u64>().unwrap());
        f.rt().resume(session, true).await.unwrap();
        assert_one_verified_text_request(&f).await;
        f.close().await;
    })
    .await;
}

#[tokio::test]
async fn missing_authoritative_records_never_blindly_clear_review_on_resume() {
    bounded(async {
        for unknowns in [0, 1] {
            let mut f = ManagementFixture::new(true, unknowns, false, true).await;
            f.rt().stop(f.session, StopMode::Immediate).await.unwrap();
            f.reopen().await;
            f.rt().activate();
            let before = f.controls().await;
            assert_eq!(
                f.rt().resume(f.session, true).await.unwrap_err().code,
                CONFLICT
            );
            assert_eq!(f.controls().await, before);
            assert_eq!(
                f.rt().verification_state(f.session).await.unwrap()["verifications_total"],
                0
            );
            f.no_requests_or_runs().await;
            f.close().await;
        }
    })
    .await;
}

#[tokio::test]
async fn forged_late_evidence_wrong_primary_and_cross_session_cannot_release_review() {
    bounded(async {
        let mut f = ManagementFixture::new(false, 2, false, false).await;
        let session = f.session;
        f.rt().stop(session, StopMode::Immediate).await.unwrap();
        for slot in &f.slots {
            f.rt().append(session, "tool.late_evidence", json!({
                "call_id":slot.call_id,"primary_result_event_id":slot.primary_result_event_id,
                "operator_verified":true,"resolution":"confirmed_completed","evidence":EVIDENCE
            })).await.unwrap();
        }
        assert_eq!(
            f.rt().verification_state(session).await.unwrap()["unresolved_total"],
            2
        );
        assert_eq!(
            f.rt().resume(session, true).await.unwrap_err().code,
            CONFLICT
        );
        let call = f.slots[0].call_id;
        let wrong_primary = f.slots[1].primary_result_event_id;
        let wrong = f
            .rt()
            .db(move |store| {
                store.record_verification(
                    session,
                    Uuid::new_v4(),
                    call,
                    wrong_primary,
                    VerificationResolution::ConfirmedCompleted,
                    EVIDENCE,
                )
            })
            .await
            .unwrap_err();
        assert_eq!(wrong.code, CONFLICT);
        let other = f
            .rt()
            .db(|store| Ok(store.create_session(Uuid::new_v4(), "other scope")?.id))
            .await
            .unwrap();
        f.rt().hydrate(other).await.unwrap();
        assert_eq!(
            f.rt()
                .verify_effect(
                    other,
                    Uuid::new_v4(),
                    call,
                    VerificationResolution::ConfirmedCompleted,
                    EVIDENCE.into()
                )
                .await
                .unwrap_err()
                .code,
            CONFLICT
        );
        assert_eq!(
            f.rt().state(other).await.unwrap()["controls"]["user_stopped"],
            false
        );
        assert_eq!(
            f.rt()
                .verify_effect(
                    session,
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                    VerificationResolution::ConfirmedCompleted,
                    EVIDENCE.into()
                )
                .await
                .unwrap_err()
                .code,
            CONFLICT
        );
        assert_eq!(
            f.rt().verification_state(session).await.unwrap()["verifications_total"],
            0
        );
        assert_eq!(f.controls().await["needs_review"], true);
        assert_eq!(f.rt().state(session).await.unwrap()["inputs"], json!([]));
        f.immutable_primaries().await;
        f.close().await;
    })
    .await;
}

#[tokio::test]
async fn incomplete_or_ambiguous_manifest_cannot_hide_an_unknown_during_acknowledgement() {
    for shape in ["missing", "empty", "partial", "duplicate"] {
        let mut f = ManagementFixture::new(false, 1, false, false).await;
        let session = f.session;
        let message = json!({"role":"assistant","tool_calls":[
            {"id":"first","type":"function","function":{"name":"file_read","arguments":"{}"}},
            {"id":"second","type":"function","function":{"name":"file_read","arguments":"{}"}}
        ]});
        let slots = call_slots(&message).unwrap();
        let mut payload = json!({"purpose":"main","message":message});
        match shape {
            "missing" => (),
            "empty" => payload["call_slots"] = json!([]),
            "partial" => payload["call_slots"] = json!([slots[0]]),
            _ => payload["call_slots"] = json!([slots[1], slots[1]]),
        }
        f.rt()
            .append(session, "model.response", payload)
            .await
            .unwrap();
        f.rt()
            .append_id(
                session,
                slots[1].primary_result_event_id,
                "tool.result",
                json!({"call_id":slots[1].call_id,"status":"outcome_unknown"}),
            )
            .await
            .unwrap();
        assert_eq!(
            f.rt().verification_state(session).await.unwrap_err().code,
            CONFLICT,
            "{shape}"
        );
        assert_eq!(
            f.rt()
                .acknowledge_unknown_effect(
                    session,
                    Uuid::new_v4(),
                    f.slots[0].call_id,
                    f.slots[0].primary_result_event_id
                )
                .await
                .unwrap_err()
                .code,
            CONFLICT,
            "{shape}"
        );
        assert_eq!(f.controls().await["needs_review"], true, "{shape}");
        assert!(
            f.rt()
                .db(move |s| s.list_verifications(session))
                .await
                .unwrap()
                .is_empty()
        );
        f.close().await;
    }
}

#[tokio::test]
async fn review_checks_inline_manifest_even_without_an_unknown_result() {
    for shape in ["missing", "empty", "wrong_identity", "valid"] {
        let mut f = ManagementFixture::new(true, 1, false, false).await;
        f.reopen().await;
        let session = f.session;
        let message = json!({"role":"assistant","content":null,"tool_calls":[{
            "id":"settled-inline","type":"function","function":{"name":"file_read","arguments":"{}"}
        }]});
        let mut slots = call_slots(&message).unwrap();
        let primary = slots[0].primary_result_event_id;
        let call = slots[0].call_id;
        let mut payload = json!({"purpose":"main","message":message});
        match shape {
            "missing" => (),
            "empty" => payload["call_slots"] = json!([]),
            "wrong_identity" => {
                slots[0].provider_tool_id = "not-the-inline-call".into();
                payload["call_slots"] = json!(slots);
            }
            _ => payload["call_slots"] = json!(slots),
        }
        // A restart would reject the malformed history. Inject B after recovery
        // to exercise the review path independently of startup reconciliation.
        f.rt()
            .append(session, "model.response", payload)
            .await
            .unwrap();
        f.rt()
            .append_id(
                session,
                primary,
                "tool.result",
                json!({
                    "call_id":call,"status":"ok","effect":"read",
                    "message":{"role":"tool","tool_call_id":"settled-inline","content":"ok"}
                }),
            )
            .await
            .unwrap();
        f.rt().activate();
        let before = f.controls().await;
        assert_eq!(before["needs_review"], true);
        let listed = f.rt().verification_state(session).await;
        let operation = Uuid::new_v4();
        let ack = f
            .rt()
            .acknowledge_unknown_effect(
                session,
                operation,
                f.slots[0].call_id,
                f.slots[0].primary_result_event_id,
            )
            .await;
        if shape == "valid" {
            let listed = listed.unwrap();
            assert_eq!(listed["unresolved_total"], 1);
            assert_eq!(
                listed["unresolved"][0]["call_id"],
                json!(f.slots[0].call_id)
            );
            assert_eq!(ack.unwrap()["controls"]["needs_review"], false);
            f.immutable_primaries_with_settled(1).await;
        } else {
            for error in [listed.unwrap_err(), ack.unwrap_err()] {
                assert_eq!(error.code, CONFLICT, "{shape}");
                assert_eq!(
                    error.message, "complete response and call manifest disagree",
                    "{shape}"
                );
            }
            assert_eq!(f.controls().await, before, "{shape}");
            assert!(
                f.rt()
                    .db(move |store| store.list_verifications(session))
                    .await
                    .unwrap()
                    .is_empty(),
                "{shape}"
            );
        }
        f.no_requests_or_runs().await;
        assert!(!f.rt().is_poisoned(), "{shape}");
        f.close().await;
    }
}

#[tokio::test]
async fn verification_requires_manifest_primary_not_an_unattached_unknown_event() {
    bounded(async {
        let mut f = ManagementFixture::new(false, 0, false, true).await;
        let call = Uuid::new_v4();
        let primary = Uuid::new_v4();
        f.rt().append_id(f.session, primary, "tool.result", json!({
            "call_id":call,"primary_result_event_id":primary,"effect":"unknown","status":"unknown",
            "message":{"role":"tool","tool_call_id":"orphan","content":"unknown"}
        })).await.unwrap();
        let before = f.rt().state(f.session).await.unwrap();
        assert_eq!(
            f.rt()
                .verify_effect(
                    f.session,
                    Uuid::new_v4(),
                    call,
                    VerificationResolution::ConfirmedCompleted,
                    EVIDENCE.into()
                )
                .await
                .unwrap_err()
                .code,
            CONFLICT
        );
        assert_eq!(f.rt().state(f.session).await.unwrap(), before);
        assert_eq!(
            f.rt().verification_state(f.session).await.unwrap_err().code,
            CONFLICT
        );
        f.close().await;
    })
    .await;
}

#[tokio::test]
async fn verification_alias_scope_conflicts_do_not_pause_another_session_and_new_alias_needs_stop()
{
    bounded(async {
        let mut f = ManagementFixture::new(false, 1, false, false).await;
        let canonical = Uuid::new_v4();
        let first = f.verify(0, canonical).await;
        let alias = Uuid::new_v4();
        assert_eq!(
            f.verify(0, alias).await["verification"],
            first["verification"]
        );
        let other = f
            .rt()
            .db(|store| Ok(store.create_session(Uuid::new_v4(), "alias target")?.id))
            .await
            .unwrap();
        f.rt().hydrate(other).await.unwrap();
        let before = f.rt().state(other).await.unwrap();
        let history = encode(&f.rt().history(other).await.unwrap()).unwrap();
        for operation in [canonical, alias] {
            assert_eq!(
                f.rt()
                    .verify_effect(
                        other,
                        operation,
                        f.slots[0].call_id,
                        VerificationResolution::ConfirmedNotExecuted,
                        EVIDENCE.into()
                    )
                    .await
                    .unwrap_err()
                    .code,
                CONFLICT
            );
            assert_eq!(
                f.rt()
                    .lifecycle(other, operation, SessionAction::Archive)
                    .await
                    .unwrap_err()
                    .code,
                CONFLICT
            );
        }
        assert_eq!(f.rt().state(other).await.unwrap(), before);
        assert_eq!(
            encode(&f.rt().history(other).await.unwrap()).unwrap(),
            history
        );
        f.rt().resume(f.session, false).await.unwrap();
        assert_eq!(f.controls().await["user_stopped"], false);
        let before = f.rt().state(f.session).await.unwrap();
        // Existing aliases are read-only retries even without a stop. A fresh alias is a write.
        assert_eq!(
            f.verify(0, alias).await["verification"],
            first["verification"]
        );
        assert_eq!(
            f.rt()
                .verify_effect(
                    f.session,
                    Uuid::new_v4(),
                    f.slots[0].call_id,
                    VerificationResolution::ConfirmedNotExecuted,
                    EVIDENCE.into()
                )
                .await
                .unwrap_err()
                .code,
            CONFLICT
        );
        assert_eq!(f.rt().state(f.session).await.unwrap(), before);
        let state = f.rt().verification_state(f.session).await.unwrap();
        assert_eq!(state["verifications_total"], 1);
        assert_eq!(
            f.rt().state(f.session).await.unwrap()["inputs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        f.immutable_primaries().await;
        f.close().await;
    })
    .await;
}

#[tokio::test]
async fn management_gate_queues_submit_without_new_run_and_release_does_not_resume() {
    bounded(async {
        let mut f = ManagementFixture::new(true, 0, false, false).await;
        let session = f.session;
        let operation = Uuid::new_v4();
        // This is a private in-memory coordinator gate, not a production RPC/fault switch.
        f.rt().lock().sessions.get_mut(&session).unwrap().management = Some(operation);
        f.rt().activate();
        assert_eq!(
            f.rt().state(session).await.unwrap()["management_pending"],
            true
        );
        let queued = f
            .rt()
            .submit(session, Uuid::new_v4(), "queued during management".into())
            .await
            .unwrap();
        assert_eq!(queued["queued"], true);
        assert_eq!(f.rt().resume(session, false).await.unwrap_err().code, BUSY);
        assert_eq!(
            f.rt()
                .lifecycle(session, Uuid::new_v4(), SessionAction::Archive)
                .await
                .unwrap_err()
                .code,
            BUSY
        );
        f.no_requests_or_runs().await;
        // Model the durable pause taken by the actual management path while the gate is held.
        f.rt().stop(session, StopMode::Immediate).await.unwrap();
        {
            let mut c = f.rt().lock();
            let state = c.sessions.get_mut(&session).unwrap();
            assert_eq!(state.management, Some(operation));
            state.management = None;
        }
        f.rt().changed.notify_waiters();
        f.rt().activate();
        f.no_requests_or_runs().await;
        let state = f.rt().state(session).await.unwrap();
        assert_eq!(state["management_pending"], false);
        assert_eq!(state["controls"]["user_stopped"], true);
        assert_eq!(state["inputs"].as_array().unwrap().len(), 1);
        assert!(state["inputs"][0]["consumed_by"].is_null());
        f.rt().resume(session, false).await.unwrap();
        f.idle().await;
        let requests = f.mock.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        let injected = f
            .rt()
            .history(session)
            .await
            .unwrap()
            .into_iter()
            .find(|event| {
                event.kind == "user.message"
                    && event.payload["original_content"] == "queued during management"
            })
            .unwrap();
        assert_eq!(injected.payload["origin"], "user");
        assert!(
            requests[0]["messages"]
                .as_array()
                .unwrap()
                .contains(&injected.payload["message"])
        );
        assert_eq!(
            f.rt().state(session).await.unwrap()["runs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        f.close().await;
    })
    .await;
}

#[tokio::test]
async fn complete_manifest_without_committed_unknown_primary_is_not_verifiable() {
    bounded(async {
        let mut f = ManagementFixture::new(false, 0, false, true).await;
        let message = json!({"role":"assistant","content":null,"tool_calls":[{
            "id":"not-yet-settled","type":"function",
            "function":{"name":"file_write","arguments":"{\"path\":\"never.txt\",\"content\":\"never\",\"create_new\":true}"}
        }]});
        let slots = call_slots(&message).unwrap();
        let call = slots[0].call_id;
        let primary = slots[0].primary_result_event_id;
        f.rt().append(f.session, "model.response", json!({
            "purpose":"main","message":message,"call_slots":slots
        })).await.unwrap();
        let before = f.rt().state(f.session).await.unwrap();
        assert_eq!(f.rt().verify_effect(f.session, Uuid::new_v4(), call,
            VerificationResolution::ConfirmedCompleted, EVIDENCE.into()).await.unwrap_err().code, CONFLICT);
        assert_eq!(f.rt().state(f.session).await.unwrap(), before);
        // Even a matching committed result is ineligible when its effect is known.
        f.rt().append_id(f.session, primary, "tool.result", json!({
            "call_id":call,"primary_result_event_id":primary,"effect":"none","status":"interrupted",
            "message":{"role":"tool","tool_call_id":"not-yet-settled","content":"not executed"}
        })).await.unwrap();
        let before_known_result_verification = f.rt().state(f.session).await.unwrap();
        assert_eq!(f.rt().verify_effect(f.session, Uuid::new_v4(), call,
            VerificationResolution::ConfirmedNotExecuted, EVIDENCE.into()).await.unwrap_err().code, CONFLICT);
        assert_eq!(f.rt().state(f.session).await.unwrap(), before_known_result_verification);
        assert_eq!(f.controls().await["needs_review"], true);
        assert_eq!(f.rt().verification_state(f.session).await.unwrap()["verifications_total"], 0);
        f.close().await;
    }).await;
}
