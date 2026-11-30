//! S-01 additions for real Runtime steps, not isolated ToolHost calls.
//! Contract 198-211: streaming (203), already-running A / unstarted B (205),
//! independent gates (209), and real process-generation restart (198, 207).
//! Linux process evidence is intentional; no claim about other platforms.
#![cfg(target_os = "linux")]

use super::*;
use crate::journal::VerificationResolution;
use crate::providers::chat::Profile;
use crate::tools::{ExecutorSpec, ToolSettings};
use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
use futures_util::{FutureExt, stream};
use std::convert::Infallible;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::Stdio;

#[derive(Clone, Copy)]
enum StopSequence {
    Boundary,
    Immediate,
    Upgrade,
}

#[derive(Clone, Copy)]
enum Case {
    Stream(StopSequence),
    Running(StopSequence),
    ToolBudget,
    ToolExhaustion,
    ActiveDeadline,
    StepLimitStopped,
    RequestLimitStopped,
    StepExhaustion,
    RequestExhaustion,
    DenyB,
    TimeoutB,
    RestartBoundary,
    RestartUnknown,
}

#[derive(Clone)]
struct Mock {
    requests: Arc<Mutex<Vec<Value>>>,
    release: Arc<Notify>,
    streaming: bool,
    calls: Value,
}

fn chunk(delta: Value, finish: Value) -> String {
    let event = json!({"id":"stop-matrix","model":"stop-matrix",
        "choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    format!("data: {event}\n\n")
}

async fn chat(State(mock): State<Mock>, Json(body): Json<Value>) -> impl IntoResponse {
    let first = {
        let mut requests = mock.requests.lock().unwrap();
        requests.push(body);
        requests.len() == 1
    };
    let pieces = if !first {
        // Any unexpected next request is counted, and terminates without effects.
        vec![
            chunk(
                json!({"role":"assistant","content":"No old calls retried."}),
                json!("stop"),
            ) + "data: [DONE]\n\n",
        ]
    } else if mock.streaming {
        // A complete-looking call is still only a preview: no finish_reason/DONE.
        vec![
            chunk(
                json!({"role":"assistant","tool_calls":mock.calls}),
                Value::Null,
            ),
            chunk(json!({}), json!("tool_calls")) + "data: [DONE]\n\n",
        ]
    } else {
        vec![
            chunk(
                json!({"role":"assistant","tool_calls":mock.calls}),
                json!("tool_calls"),
            ) + "data: [DONE]\n\n",
        ]
    };
    let body = stream::unfold(
        (0usize, pieces, mock.release),
        |(index, pieces, release)| async move {
            if index >= pieces.len() {
                return None;
            }
            if index == 1 {
                release.notified().await;
            }
            let bytes = axum::body::Bytes::from(pieces[index].clone());
            Some((Ok::<_, Infallible>(bytes), (index + 1, pieces, release)))
        },
    );
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        axum::body::Body::from_stream(body),
    )
}

fn tools(workspace: &Path) -> Arc<ToolHost> {
    let mut settings = ToolSettings {
        timeout_ms: 12_000,
        ..ToolSettings::default()
    };
    // Explicit registered executor and environment policy, never ambient PATH.
    settings.executors.insert(
        "matrix-sh".into(),
        ExecutorSpec {
            program: PathBuf::from("/bin/sh"),
            env_allowlist: Vec::new(),
        },
    );
    Arc::new(ToolHost::new(workspace, settings).unwrap())
}

fn runtime(
    store: Storage,
    workspace: &Path,
    config: &ProviderConfig,
    settings: RuntimeSettings,
) -> Arc<RuntimeService> {
    let (events, _) = broadcast::channel(256);
    RuntimeService::new(
        Arc::new(Mutex::new(store)),
        tools(workspace),
        Some(Arc::new(
            ChatClient::new(config.clone(), "fake-stop-matrix-loopback-key".into()).unwrap(),
        )),
        Some(config.clone()),
        settings,
        events,
    )
}

struct Fixture {
    runtime: Option<Arc<RuntimeService>>,
    server: Option<tokio::task::JoinHandle<()>>,
    // A separately owned, non-tool process proves cancellation is not global.
    sentinel: Option<tokio::process::Child>,
    mock: Mock,
    config: ProviderConfig,
    settings: RuntimeSettings,
    session: Uuid,
    workspace: PathBuf,
    data: PathBuf,
    _temp: tempfile::TempDir,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(rt) = &self.runtime {
            rt.shutdown();
        }
        if let Some(server) = &self.server {
            server.abort();
        }
        // Normal/panic/inner-timeout cleanup below also explicitly waits this child.
        if let Some(child) = &mut self.sentinel {
            let _ = child.start_kill();
        }
    }
}

impl Fixture {
    async fn new(case: Case) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let data = temp.path().join("data");
        std::fs::create_dir(&workspace).unwrap();
        // Both shells use only builtins while waiting. No uncontrolled grandchildren,
        // guessed sleep, external command lookup, or effects outside this workspace.
        let script = "printf 'A\n' >> A-started; /bin/sh -c 'while [ ! -f release ]; do :; done' & child=$!; printf '%s %s\n' \"$$\" \"$child\" > A-pids; wait \"$child\"; printf 'A\n' >> A-finished";
        // Each registered test shell requires its own manual approval in workspace-write.
        let calls = json!([
            {"index":0,"id":"a","type":"function","function":{"name":"command_execute",
                "arguments":json!({"description":"Run stop-matrix fixture","scripts":[{"executor":"matrix-sh","args":["-c",script]}],"timeout_ms":12000}).to_string()}},
            {"index":1,"id":"b","type":"function","function":{"name":"command_execute",
                "arguments":json!({"description":"Write test marker","scripts":[{"executor":"matrix-sh","args":["-c","printf '%s' 'B once' > B-marker"]}]}).to_string()}}
        ]);
        let mock = Mock {
            requests: Arc::new(Mutex::new(Vec::new())),
            release: Arc::new(Notify::new()),
            streaming: matches!(case, Case::Stream(_)),
            calls,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = ProviderConfig {
            profile: Profile::OpenAi,
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            model: "stop-matrix".into(),
            max_output_tokens: 1024,
            total_timeout_ms: 12_000,
            idle_timeout_ms: 10_000,
            ..ProviderConfig::default()
        };
        let app = Router::new()
            .route("/chat/completions", post(chat))
            .with_state(mock.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut settings = RuntimeSettings {
            max_steps: 4,
            max_requests: 4,
            max_tool_calls: 4,
            max_turn_seconds: 10,
            approval_timeout_seconds: 5,
            model_retry_limit: 0,
            context_budget_tokens: Some(262144),
            ..RuntimeSettings::default()
        };
        match case {
            Case::ToolBudget | Case::ToolExhaustion => settings.max_tool_calls = 1,
            Case::ActiveDeadline => settings.max_turn_seconds = 2,
            Case::StepLimitStopped | Case::StepExhaustion => settings.max_steps = 1,
            Case::RequestLimitStopped | Case::RequestExhaustion => settings.max_requests = 1,
            Case::TimeoutB => settings.approval_timeout_seconds = 1,
            _ => {}
        }
        let mut store = Storage::open(&data, &workspace).unwrap();
        let session = store
            .create_session_with_selection(
                Uuid::new_v4(),
                "S-01 stop matrix",
                Some(ModelSelection {
                    provider_id: "legacy".into(),
                    model_id: "default".into(),
                }),
            )
            .unwrap()
            .id;
        let rt = runtime(store, &workspace, &config, settings.clone());
        rt.recover().await.unwrap();
        let sentinel = tokio::process::Command::new("/bin/sh")
            .args(["-c", "read value"])
            .env_clear()
            .current_dir(&workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        Self {
            runtime: Some(rt),
            server: Some(server),
            sentinel: Some(sentinel),
            mock,
            config,
            settings,
            session,
            workspace,
            data,
            _temp: temp,
        }
    }

    fn rt(&self) -> &Arc<RuntimeService> {
        self.runtime.as_ref().unwrap()
    }

    async fn submit(&self, text: &str) -> Uuid {
        let operation = Uuid::new_v4();
        let result = self
            .rt()
            .submit(self.session, operation, text.into())
            .await
            .unwrap();
        Uuid::parse_str(result["input"]["id"].as_str().unwrap()).unwrap()
    }

    async fn waiting(&self, previous: Option<Uuid>) -> Uuid {
        let mut events = self.rt().events.subscribe();
        loop {
            let id = self
                .rt()
                .lock()
                .sessions
                .get(&self.session)
                .and_then(|s| s.owner.as_ref())
                .and_then(|o| o.waiting.as_ref())
                .filter(|w| Some(w.id) != previous)
                .map(|w| w.id);
            if let Some(id) = id {
                return id;
            }
            events
                .recv()
                .await
                .expect("runtime event stream closed while waiting for approval");
        }
    }

    async fn decide(&self, id: Uuid, approved: bool) {
        // Current public Runtime API: approve -> durable decide_approval -> live wait.
        self.rt()
            .approve(
                self.session,
                id,
                approved,
                "Explicit matrix UI decision".into(),
            )
            .await
            .unwrap();
    }

    async fn stop(&self, sequence: StopSequence) {
        let first = match sequence {
            StopSequence::Immediate => StopMode::Immediate,
            _ => StopMode::Boundary,
        };
        self.rt().stop(self.session, first).await.unwrap();
        self.rt().stop(self.session, first).await.unwrap();
        if matches!(sequence, StopSequence::Upgrade) {
            self.rt()
                .stop(self.session, StopMode::Immediate)
                .await
                .unwrap();
        }
        if !matches!(sequence, StopSequence::Boundary) {
            // A later boundary request cannot downgrade immediate.
            self.rt()
                .stop(self.session, StopMode::Boundary)
                .await
                .unwrap();
            assert_eq!(
                self.rt().lock().sessions[&self.session].stop,
                Some(StopMode::Immediate)
            );
        }
    }

    async fn idle(&self) {
        self.rt().drain(Duration::from_secs(4)).await;
        assert_eq!(
            self.rt().leaders.load(Ordering::SeqCst),
            0,
            "leader did not drain"
        );
        assert!(self.rt().lock().sessions[&self.session].owner.is_none());
        assert!(!self.rt().is_poisoned());
    }

    async fn close(&mut self) {
        self.mock.release.notify_one();
        if let Some(rt) = &self.runtime {
            rt.shutdown();
        }
        if let Some(server) = self.server.take() {
            server.abort();
            let result = server.await;
            assert!(result.is_ok() || result.unwrap_err().is_cancelled());
        }
        if let Some(mut child) = self.sentinel.take() {
            let _ = child.start_kill();
            child.wait().await.unwrap();
        }
        if self.runtime.is_some() {
            self.idle().await;
        }
        self.runtime.take();
    }

    async fn reopen(&mut self) {
        self.rt().shutdown();
        self.idle().await;
        let old = self.runtime.take().unwrap();
        let generation = old.generation;
        let weak_runtime = Arc::downgrade(&old);
        let weak_storage = Arc::downgrade(&old.store);
        drop(old);
        assert!(
            weak_runtime.upgrade().is_none(),
            "Runtime was not really dropped"
        );
        assert!(
            weak_storage.upgrade().is_none(),
            "Storage/instance lock was not really dropped"
        );
        let rt = runtime(
            Storage::open(&self.data, &self.workspace).unwrap(),
            &self.workspace,
            &self.config,
            self.settings.clone(),
        );
        assert_ne!(rt.generation, generation);
        rt.recover().await.unwrap();
        rt.activate();
        self.runtime = Some(rt);
    }

    async fn history(&self) -> Vec<JournalEvent> {
        self.rt().history(self.session).await.unwrap()
    }

    async fn slots(&self) -> Vec<CallSlot> {
        let id = self.session;
        self.rt()
            .db(move |store| {
                let events = all_events(store, id)?;
                let response = events
                    .iter()
                    .find(|e| e.kind == "model.response" && e.payload["purpose"] == "main")
                    .ok_or_else(|| problem("missing complete main response"))?;
                durable_slots(store, response)
            })
            .await
            .unwrap()
    }

    async fn assert_reaped(&self, event: &JournalEvent) {
        let event = event.clone();
        let message = self
            .rt()
            .db(move |store| message_from(store, &event))
            .await
            .unwrap();
        let result: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
        assert_eq!(
            result["result"]["scripts"][0]["reaped"], true,
            "owned A leader was not reaped"
        );
    }

    async fn primaries(&self) -> Vec<JournalEvent> {
        let slots = self.slots().await;
        assert_eq!(slots.len(), 2);
        let history = self.history().await;
        let mut results = Vec::new();
        for slot in slots {
            let matching: Vec<_> = history
                .iter()
                .filter(|e| {
                    e.kind == "tool.result" && e.payload["call_id"] == slot.call_id.to_string()
                })
                .collect();
            assert_eq!(
                matching.len(),
                1,
                "one and only one primary per manifest call"
            );
            assert_eq!(matching[0].event_id, slot.primary_result_event_id);
            assert_eq!(
                matching[0].payload["provider_tool_id"],
                slot.provider_tool_id
            );
            results.push((*matching[0]).clone());
        }
        assert_eq!(
            history.iter().filter(|e| e.kind == "tool.result").count(),
            2
        );
        results
    }

    async fn pending(&self, input: Uuid) {
        let session = self.session;
        assert!(
            self.rt()
                .db(move |store| Ok(store.pending_inputs(session)?.iter().any(|i| i.id == input)))
                .await
                .unwrap()
        );
        self.rt().kick(self.session);
        self.idle().await;
        assert_eq!(
            self.mock.requests.lock().unwrap().len(),
            1,
            "pending input woke stopped turn"
        );
        let state = self.rt().state(self.session).await.unwrap();
        assert_eq!(state["runs"].as_array().unwrap().len(), 1);
    }

    async fn evidence(&self, started: usize, steps: u64) {
        let history = self.history().await;
        assert_eq!(
            self.mock.requests.lock().unwrap().len(),
            1,
            "extra model request"
        );
        assert_eq!(
            history
                .iter()
                .filter(|e| e.kind == "model.request.started")
                .count(),
            1
        );
        assert_eq!(
            history.iter().filter(|e| e.kind == "tool.started").count(),
            started
        );
        let state = self.rt().state(self.session).await.unwrap();
        assert_eq!(state["runs"].as_array().unwrap().len(), 1);
        assert_eq!(
            state["runs"][0]["requests"], 1,
            "refused attempt consumed request budget"
        );
        assert_eq!(state["runs"][0]["steps"], steps);
        let replay = self.rt().replay(self.session).await.unwrap();
        assert_eq!(replay["network_called"], false);
        assert_eq!(replay["tools_called"], false);
        assert_eq!(self.mock.requests.lock().unwrap().len(), 1);
    }

    async fn started(&self) -> Vec<ProcessIdentity> {
        // Poll a factual file predicate cooperatively, not a guessed elapsed delay.
        loop {
            if let Ok(text) = tokio::fs::read_to_string(self.workspace.join("A-pids")).await {
                if !text.ends_with('\n') {
                    tokio::task::yield_now().await;
                    continue;
                }
                let pids: Vec<u32> = text
                    .split_whitespace()
                    .map(|p| p.parse().unwrap())
                    .collect();
                if pids.len() == 2 {
                    assert_eq!(
                        std::fs::read_to_string(self.workspace.join("A-started")).unwrap(),
                        "A\n"
                    );
                    let identities: Vec<_> =
                        pids.into_iter().map(ProcessIdentity::capture).collect();
                    assert!(identities.iter().all(ProcessIdentity::alive));
                    assert!(!self.workspace.join("B-marker").exists());
                    return identities;
                }
            }
            tokio::task::yield_now().await;
        }
    }

    async fn release_a(&self) {
        tokio::fs::write(self.workspace.join("release"), b"release")
            .await
            .unwrap();
    }

    fn sentinel_alive(&mut self) {
        assert!(
            self.sentinel
                .as_mut()
                .unwrap()
                .try_wait()
                .unwrap()
                .is_none(),
            "non-tool process was killed"
        );
    }
}

struct ProcessIdentity {
    pid: u32,
    start: String,
}
impl ProcessIdentity {
    fn stat(pid: u32) -> Option<(String, String)> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, tail) = text.rsplit_once(") ")?;
        let fields: Vec<_> = tail.split_whitespace().collect();
        Some((fields.first()?.to_string(), fields.get(19)?.to_string()))
    }
    fn capture(pid: u32) -> Self {
        let (_, start) = Self::stat(pid).expect("started process identity disappeared before stop");
        Self { pid, start }
    }
    fn alive(&self) -> bool {
        Self::stat(self.pid)
            .is_some_and(|(state, start)| start == self.start && state != "Z" && state != "X")
    }
}

async fn ended(processes: &[ProcessIdentity]) {
    // No numeric-PID signals here: ownership and termination belong to ToolHost.
    while processes.iter().any(ProcessIdentity::alive) {
        tokio::task::yield_now().await;
    }
}

async fn scenario(f: &mut Fixture, case: Case) {
    let mut previews = f.rt().events.subscribe();
    f.rt().activate();
    f.submit("Run only the two isolated fixture calls").await;
    if let Case::Stream(mode) = case {
        loop {
            let event = previews.recv().await.unwrap();
            if event["method"] == "model.preview" {
                assert_eq!(
                    event["params"]["preview"]["message"]["tool_calls"][0]["id"],
                    "a"
                );
                break;
            }
        }
        assert!(!f.history().await.iter().any(|e| e.kind == "model.response"));
        f.stop(mode).await;
        let pending = f.submit("Remain pending after streamed stop").await;
        if matches!(mode, StopSequence::Boundary) {
            f.mock.release.notify_one();
            let a = f.waiting(None).await;
            f.decide(a, true).await;
            let processes = f.started().await;
            f.release_a().await;
            let b = f.waiting(Some(a)).await;
            f.decide(b, true).await;
            f.idle().await;
            ended(&processes).await;
            let results = f.primaries().await;
            f.assert_reaped(&results[0]).await;
            assert!(results.iter().all(|e| e.payload["status"] == "completed"));
            assert_eq!(
                std::fs::read_to_string(f.workspace.join("B-marker")).unwrap(),
                "B once"
            );
            f.evidence(2, 1).await;
        } else {
            // Keep the server tail gated until cancellation has drained the Runtime.
            f.idle().await;
            let history = f.history().await;
            assert!(!history.iter().any(|e| matches!(
                e.kind.as_str(),
                "model.response" | "tool.intent" | "tool.started" | "tool.result"
            )));
            let failure = history.iter().find(|e| e.kind == "model.failed").unwrap();
            assert!(failure.payload.get("call_slots").is_none());
            assert!(failure.payload.get("message").is_none());
            assert!(!failure.payload["partial_audit_asset"].is_null());
            assert!(!f.workspace.join("A-started").exists());
            assert!(!f.workspace.join("B-marker").exists());
            f.evidence(0, 1).await;
        }
        f.pending(pending).await;
        f.sentinel_alive();
        return;
    }

    let a = f.waiting(None).await;
    f.decide(a, true).await;
    let processes = f.started().await; // Stop is strictly AFTER actual A spawn/effect.
    assert_eq!(
        f.rt().lock().sessions[&f.session]
            .owner
            .as_ref()
            .unwrap()
            .tools,
        1
    );
    let tool_budget = matches!(case, Case::ToolBudget | Case::ToolExhaustion);
    let stopped = !matches!(
        case,
        Case::ToolExhaustion | Case::StepExhaustion | Case::RequestExhaustion
    );
    let sequence = match case {
        Case::Running(mode) => mode,
        Case::RestartUnknown => StopSequence::Upgrade,
        _ => StopSequence::Boundary,
    };
    if stopped {
        f.stop(sequence).await;
    }
    let pending = if stopped {
        Some(f.submit("Pending input cannot clear stop or review").await)
    } else {
        None
    };
    let cancelled = matches!(
        case,
        Case::Running(StopSequence::Immediate | StopSequence::Upgrade)
            | Case::ActiveDeadline
            | Case::RestartUnknown
    );
    let blocked_b = cancelled
        || tool_budget
        || matches!(case, Case::DenyB | Case::TimeoutB | Case::RestartBoundary);
    if !cancelled {
        assert!(
            processes.iter().all(ProcessIdentity::alive),
            "boundary cancelled already-running A"
        );
        f.release_a().await;
        if !tool_budget {
            let b = f.waiting(Some(a)).await;
            assert!(
                !f.workspace.join("B-marker").exists(),
                "stop was mistaken for approval"
            );
            match case {
                Case::DenyB => f.decide(b, false).await,
                Case::TimeoutB => {} // Observe the real configured approval deadline via drain.
                // End the old process owner while B still lacks human approval.
                // The later real drop/reopen must never restore its step qualification.
                Case::RestartBoundary => f.rt().shutdown(),
                _ => f.decide(b, true).await,
            }
        }
    }
    // ActiveDeadline intentionally never releases A; the real active timer cancels it.
    f.idle().await;
    ended(&processes).await;
    f.sentinel_alive();
    let primaries = f.primaries().await;
    f.assert_reaped(&primaries[0]).await;
    if tool_budget || matches!(case, Case::ActiveDeadline) {
        assert_eq!(
            f.rt().approvals(f.session).await.unwrap()["approvals"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "B reached approval despite exhausted budget"
        );
    }
    assert_eq!(
        std::fs::read_to_string(f.workspace.join("A-started")).unwrap(),
        "A\n",
        "A ran more than once"
    );
    assert_eq!(f.workspace.join("B-marker").exists(), !blocked_b);
    if cancelled {
        assert_eq!(primaries[0].payload["effect"], "unknown");
        assert!(!f.workspace.join("A-finished").exists());
        assert_eq!(primaries[1].payload["effect"], "none");
        for reset in [false, true, false] {
            assert_eq!(
                f.rt().resume(f.session, reset).await.unwrap_err().code,
                CONFLICT
            );
            assert_eq!(
                f.rt().state(f.session).await.unwrap()["controls"]["needs_review"],
                true
            );
        }
    } else {
        assert_eq!(primaries[0].payload["status"], "completed");
        assert_eq!(
            std::fs::read_to_string(f.workspace.join("A-finished")).unwrap(),
            "A\n"
        );
        assert_eq!(primaries[1].payload["status"] == "completed", !blocked_b);
    }
    let state = f.rt().state(f.session).await.unwrap();
    let budget_reason = match case {
        Case::ToolExhaustion => Some("turn_tool_call_limit"),
        Case::StepExhaustion => Some("turn_step_limit"),
        Case::RequestExhaustion => Some("turn_request_limit"),
        _ => None,
    };
    if let Some(reason) = budget_reason {
        let history = f.history().await;
        let finished = history.iter().find(|e| e.kind == "run.finished").unwrap();
        assert_eq!(finished.payload["status"], "failed");
        assert_eq!(finished.payload["reason"], reason);
    }
    let exhausted = tool_budget || matches!(case, Case::ActiveDeadline) || budget_reason.is_some();
    assert_eq!(state["controls"]["budget_exhausted"], exhausted);
    assert_eq!(state["controls"]["needs_review"], cancelled);
    // A request-budget rejection may prepare a second step, but never sends request 2.
    let steps = if matches!(case, Case::RequestExhaustion) {
        2
    } else {
        1
    };
    f.evidence(if blocked_b { 1 } else { 2 }, steps).await;
    if let Some(input) = pending {
        f.pending(input).await;
    }

    if matches!(case, Case::RestartBoundary | Case::RestartUnknown) {
        let original_bytes: Vec<_> = primaries.iter().map(|e| encode(e).unwrap()).collect();
        f.reopen().await;
        f.idle().await;
        assert!(f.rt().lock().sessions[&f.session].owner.is_none());
        assert!(
            f.rt().lock().sessions[&f.session].stop_after.is_none(),
            "old current-step qualification survived restart"
        );
        assert_eq!(
            f.rt().state(f.session).await.unwrap()["controls"]["user_stopped"],
            true
        );
        f.pending(pending.unwrap()).await;
        assert_eq!(
            f.primaries()
                .await
                .iter()
                .map(|e| encode(e).unwrap())
                .collect::<Vec<_>>(),
            original_bytes
        );
        if matches!(case, Case::RestartUnknown) {
            for reset in [false, true] {
                assert!(f.rt().resume(f.session, reset).await.is_err());
            }
            assert_eq!(
                f.rt().state(f.session).await.unwrap()["controls"]["needs_review"],
                true
            );
            let slot = f.slots().await.remove(0);
            // Authoritative operator evidence concerns the actual marker effect, not
            // a fabricated successful exit: both owned identities are already ended.
            f.rt().verify_effect(f.session, Uuid::new_v4(), slot.call_id,
                VerificationResolution::ConfirmedCompleted,
                "Inspected isolated workspace: A-started contains exactly one A; owned parent/child ended, A-finished and B-marker absent. The observed marker effect is accounted for; do not retry.".into()).await.unwrap();
            f.pending(pending.unwrap()).await;
            assert_eq!(
                f.rt().state(f.session).await.unwrap()["controls"]["user_stopped"],
                true
            );
            // Verification does not itself wake the session; only this explicit resume.
            f.rt().resume(f.session, false).await.unwrap();
            f.idle().await;
            assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
            assert_eq!(
                f.rt().state(f.session).await.unwrap()["controls"]["needs_review"],
                false
            );
            assert_eq!(
                std::fs::read_to_string(f.workspace.join("A-started")).unwrap(),
                "A\n"
            );
            assert!(!f.workspace.join("B-marker").exists());
            assert_eq!(
                f.primaries()
                    .await
                    .iter()
                    .map(|e| encode(e).unwrap())
                    .collect::<Vec<_>>(),
                original_bytes
            );
        }
    }
}

async fn exercise(case: Case) {
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut f = Fixture::new(case).await;
        // Keep cleanup outside the assertion future: ordinary assertion panics and
        // scenario deadlines still shutdown/drain Runtime and abort+join the server.
        let result = AssertUnwindSafe(tokio::time::timeout(
            Duration::from_secs(13),
            scenario(&mut f, case),
        ))
        .catch_unwind()
        .await;
        f.close().await;
        match result {
            Ok(result) => {
                result.expect("stop-matrix scenario exceeded its cleanup-reserved deadline")
            }
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
    .await
    .expect("S-01 case exceeded total 20 second deadline");
}

#[tokio::test]
async fn s01_stream_boundary_repeated_finishes_only_current_step() {
    exercise(Case::Stream(StopSequence::Boundary)).await;
}
#[tokio::test]
async fn s01_stream_immediate_discards_partial_manifest() {
    exercise(Case::Stream(StopSequence::Immediate)).await;
}
#[tokio::test]
async fn s01_stream_boundary_upgrade_discards_partial_manifest() {
    exercise(Case::Stream(StopSequence::Upgrade)).await;
}
#[tokio::test]
async fn s01_running_boundary_repeated_allows_approved_b_only() {
    exercise(Case::Running(StopSequence::Boundary)).await;
}
#[tokio::test]
async fn s01_running_immediate_cancels_owned_group_and_blocks_b() {
    exercise(Case::Running(StopSequence::Immediate)).await;
}
#[tokio::test]
async fn s01_running_boundary_upgrade_retains_unknown_and_blocks_b() {
    exercise(Case::Running(StopSequence::Upgrade)).await;
}
#[tokio::test]
async fn s01_running_boundary_tool_budget_refuses_b_before_spawn() {
    exercise(Case::ToolBudget).await;
}
#[tokio::test]
async fn s01_running_tool_budget_explains_why_the_turn_failed() {
    exercise(Case::ToolExhaustion).await;
}
#[tokio::test]
async fn s01_running_boundary_active_deadline_keeps_a_fact_and_blocks_b() {
    exercise(Case::ActiveDeadline).await;
}
#[tokio::test]
async fn s01_running_boundary_at_step_limit_does_not_charge_unattempted_step() {
    exercise(Case::StepLimitStopped).await;
}
#[tokio::test]
async fn s01_running_boundary_at_request_limit_does_not_charge_unattempted_request() {
    exercise(Case::RequestLimitStopped).await;
}
#[tokio::test]
async fn s01_running_step_budget_independently_blocks_next_step() {
    exercise(Case::StepExhaustion).await;
}
#[tokio::test]
async fn s01_running_request_budget_independently_blocks_next_send() {
    exercise(Case::RequestExhaustion).await;
}
#[tokio::test]
async fn s01_running_boundary_b_denial_is_not_approval() {
    exercise(Case::DenyB).await;
}
#[tokio::test]
async fn s01_running_boundary_b_timeout_is_not_approval() {
    exercise(Case::TimeoutB).await;
}
#[tokio::test]
async fn s01_restart_boundary_drops_old_step_qualification_and_keeps_pending() {
    exercise(Case::RestartBoundary).await;
}
#[tokio::test]
async fn s01_restart_real_unknown_requires_verification_then_explicit_resume() {
    exercise(Case::RestartUnknown).await;
}
