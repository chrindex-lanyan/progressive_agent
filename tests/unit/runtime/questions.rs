use super::*;

#[test]
fn h10_schema_budget_covers_main_request_and_generic_help_delta() {
    let temp = tempfile::tempdir().unwrap();
    let host = crate::tools::ToolHost::new(temp.path(), ToolSettings::default()).unwrap();
    let current = wire_definitions(crate::runtime::questions::definitions());
    let previous = wire_definitions(Vec::new());
    let environment = host.context_info();
    let current_prompt =
        prompts::compose_system(prompts::DEFAULT_SYSTEM_PROMPT, &environment, &current);
    let previous_prompt =
        prompts::compose_system(prompts::DEFAULT_SYSTEM_PROMPT, &environment, &previous);
    let tools_delta =
        serde_json::to_vec(&current).unwrap().len() - serde_json::to_vec(&previous).unwrap().len();
    let prompt_delta = serde_json::to_vec(&current_prompt).unwrap().len()
        - serde_json::to_vec(&previous_prompt).unwrap().len();
    let main_delta = tools_delta + prompt_delta + 2;
    let help_delta = tools_delta * 2 + prompt_delta + 2;
    assert!(main_delta > 0 && help_delta >= main_delta);
    let schema = crate::runtime::questions::definitions().remove(0);
    assert_eq!(
        schema["function"]["parameters"]["properties"]["options"]["uniqueItems"],
        true
    );
    assert!(
        schema["function"]["parameters"]["properties"]["question"]
            .get("maxLength")
            .is_none()
    );
    assert!(
        schema["function"]["parameters"]["properties"]["options"]["items"]
            .get("maxLength")
            .is_none()
    );
    println!("H-10 schema delta main={main_delta} generic_help={help_delta}");
    assert!(
        help_delta <= H10_TOOL_SCHEMA_BUDGET_DELTA,
        "H-10 generic-help delta {help_delta} exceeds {H10_TOOL_SCHEMA_BUDGET_DELTA}"
    );
}

fn question_call(id: &str, timeout_seconds: u64) -> (u16, Value) {
    calls(&[(
        id,
        "user.question",
        json!({
            "question":"Choose a path",
            "kind":"multi_choice",
            "options":["alpha","beta","gamma"],
            "allow_text":true,
            "timeout_seconds":timeout_seconds
        }),
    )])
}

async fn pending_question(f: &Fixture) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let listed = f.runtime.questions(f.session, 50).await.unwrap();
            if let Some(question) = listed["questions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|question| question["status"] == "pending")
            {
                return question.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("question did not become pending")
}

async fn question(f: &Fixture, id: Uuid) -> Value {
    f.runtime.questions(f.session, 50).await.unwrap()["questions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|question| question["id"] == json!(id))
        .cloned()
        .expect("question missing")
}

fn tool_messages(request: &Value) -> Vec<Value> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| serde_json::from_str(message["content"].as_str().unwrap()).unwrap())
        .collect()
}

fn question_id(value: &Value) -> Uuid {
    Uuid::parse_str(value["id"].as_str().unwrap()).unwrap()
}

async fn input_count(f: &Fixture) -> usize {
    let session = f.session;
    f.runtime
        .db(move |store| Ok(store.list_inputs(session)?.len()))
        .await
        .unwrap()
}

fn assert_no_approval(history: &[JournalEvent]) {
    assert!(history.iter().all(|event| {
        !matches!(
            event.kind.as_str(),
            "approval.requested" | "approval.decided"
        )
    }));
}

#[tokio::test]
async fn question_full_turn_answer_replay_and_duplicate_consume_once() {
    let f = fixture(
        vec![
            question_call("question-answer", 30),
            text("answer received"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    let pending = pending_question(&f).await;
    let id = question_id(&pending);
    assert!(
        events(&f).await.iter().all(|event| {
            !(event.kind == "tool.started" && event.payload["call_id"] == json!(id))
        })
    );
    let before_inputs = input_count(&f).await;
    let operation = Uuid::new_v4();
    let answer = f
        .runtime
        .answer_question(
            f.session,
            id,
            operation,
            json!({"option_ids":["opt_3","opt_1"]}),
        )
        .await
        .unwrap();
    assert_eq!(answer["accepted"], true);
    assert_eq!(answer["effective"], true);
    assert_eq!(
        answer["question"]["answer"]["answer"]["option_ids"],
        json!(["opt_1", "opt_3"])
    );
    let answer_id = answer["answer"]["answer_id"].clone();
    let replay = f
        .runtime
        .answer_question(
            f.session,
            id,
            operation,
            json!({"option_ids":["opt_1","opt_3"]}),
        )
        .await
        .unwrap();
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["answer"]["answer_id"], answer_id);
    let duplicate = f
        .runtime
        .answer_question(
            f.session,
            id,
            Uuid::new_v4(),
            json!({"option_ids":["opt_3","opt_1"]}),
        )
        .await
        .unwrap();
    assert_eq!(duplicate["already_answered"], true);
    assert_eq!(duplicate["effective"], false);
    done(&f).await;

    let history = events(&f).await;
    for kind in [
        "question.requested",
        "question.answered",
        "tool.started",
        "tool.result",
    ] {
        assert_eq!(
            history
                .iter()
                .filter(|event| {
                    event.kind == kind
                        && (event.payload["question"]["id"] == json!(id)
                            || event.payload["call_id"] == json!(id))
                })
                .count(),
            1,
            "{kind} must occur exactly once"
        );
    }
    assert_no_approval(&history);
    assert_eq!(input_count(&f).await, before_inputs);
    assert_eq!(
        f.mock.requests.lock().unwrap().len(),
        2,
        "duplicate answers never kick the model"
    );
    let requests = f.mock.requests.lock().unwrap();
    let tools = tool_messages(&requests[1]);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["status"], "completed");
    assert_eq!(tools[0]["effect"], "none");
    assert_eq!(tools[0]["result"]["code"], "answered");
    assert_eq!(tools[0]["result"]["answer_id"], answer_id);
    assert_eq!(tools[0]["result"]["approval_granted"], false);
}

#[tokio::test]
async fn review_answer_waiting_for_storage_cannot_cross_question_deadline() {
    let f = fixture(
        vec![
            question_call("review-deadline", 1),
            text("timeout received"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.question_answer_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    let pending = pending_question(&f).await;
    let id = question_id(&pending);
    let runtime = f.runtime.clone();
    let session = f.session;
    let answer = tokio::spawn(async move {
        runtime
            .answer_question(
                session,
                id,
                Uuid::new_v4(),
                json!({"text":"must not survive the deadline"}),
            )
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    gate.release.notify_one();
    let response = tokio::time::timeout(Duration::from_secs(5), answer)
        .await
        .unwrap()
        .unwrap();
    done(&f).await;
    assert_eq!(response["accepted"], false);
    assert_eq!(response["effective"], false);
    assert_eq!(response["late"], true);
    assert!(question(&f, id).await["answer"].is_null());
    assert_eq!(question(&f, id).await["status"], "expired");
    let requests = f.mock.requests.lock().unwrap();
    let tools = tool_messages(&requests[1]);
    assert_eq!(tools[0]["result"]["code"], "needs_input");
    assert_eq!(tools[0]["result"]["reason"], "timeout");
}

#[tokio::test]
async fn question_answer_accepted_before_deadline_is_effective_after_deadline() {
    let f = fixture(
        vec![
            question_call("commit-before-deadline", 30),
            text("answer received"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let gate = Arc::new(ModelAdmissionGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.question_answer_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    let id = question_id(&pending_question(&f).await);
    let runtime = f.runtime.clone();
    let session = f.session;
    let answer = tokio::spawn(async move {
        runtime
            .answer_question(session, id, Uuid::new_v4(), json!({"text":"in time"}))
            .await
            .unwrap()
    });
    // Let the Store commit, then pause before delivery to the waiting owner.
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    let committed = question(&f, id).await;
    assert_eq!(committed["status"], "answered");
    {
        let mut coordinator = f.runtime.lock();
        let waiting = coordinator
            .sessions
            .get_mut(&f.session)
            .unwrap()
            .owner
            .as_mut()
            .unwrap()
            .question_waiting
            .as_mut()
            .unwrap();
        // Move the delivery-side cutoff to now without a wall-clock sleep.
        waiting.deadline = std::time::Instant::now();
    }
    gate.release.notify_one();
    let response = answer.await.unwrap();
    assert_eq!(response["accepted"], true);
    assert_eq!(response["effective"], true);
    assert_eq!(response["late"], false);
    assert_eq!(
        response["answer"]["answer_id"],
        committed["answer"]["answer_id"]
    );
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let tools = tool_messages(&requests[1]);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["result"]["code"], "answered");
    assert_eq!(
        tools[0]["result"]["answer_id"],
        response["answer"]["answer_id"]
    );
}

#[tokio::test]
async fn question_cancel_timeout_and_late_answer_never_fabricate_or_enqueue() {
    for timeout_case in [false, true] {
        let mut settings = RuntimeSettings::default();
        if timeout_case {
            settings.approval_timeout_seconds = 1;
        }
        let f = fixture(
            vec![question_call("question-close", 1), text("close received")],
            settings,
        )
        .await;
        submit(&f).await;
        let pending = pending_question(&f).await;
        let id = question_id(&pending);
        if !timeout_case {
            let cancelled = f.runtime.cancel_question(f.session, id).await.unwrap();
            assert_eq!(cancelled["effective"], true);
            let repeated = f.runtime.cancel_question(f.session, id).await.unwrap();
            assert_eq!(repeated["already_closed"], true);
            assert_eq!(repeated["effective"], false);
        }
        done(&f).await;
        let closed = question(&f, id).await;
        assert_eq!(
            closed["status"],
            if timeout_case { "expired" } else { "cancelled" }
        );
        let before_inputs = input_count(&f).await;
        let late = f
            .runtime
            .answer_question(
                f.session,
                id,
                Uuid::new_v4(),
                json!({"text":"late secret must not be accepted"}),
            )
            .await
            .unwrap();
        assert_eq!(late["accepted"], false);
        assert_eq!(late["late"], true);
        assert_eq!(late["effective"], false);
        assert_eq!(input_count(&f).await, before_inputs);
        let history = events(&f).await;
        assert_eq!(
            history
                .iter()
                .filter(|event| event.kind == "tool.result")
                .count(),
            1
        );
        assert!(history.iter().all(|event| event.kind != "tool.started"));
        assert!(
            history
                .iter()
                .filter(|event| {
                    event.kind == "audit.note"
                        && event.payload["action"] == "user_question_late_answer"
                })
                .all(|event| !event.payload.to_string().contains("late secret"))
        );
        assert_no_approval(&history);
        let requests = f.mock.requests.lock().unwrap();
        let tools = tool_messages(&requests[1]);
        assert_eq!(tools[0]["result"]["code"], "needs_input");
        assert_eq!(tools[0]["result"]["answer"], Value::Null);
        assert_eq!(
            tools[0]["result"]["reason"],
            if timeout_case {
                "timeout"
            } else {
                "user_cancelled"
            }
        );
    }
}

#[tokio::test]
async fn question_both_stop_modes_close_wait_and_reject_late_answers() {
    for mode in [StopMode::Immediate, StopMode::Boundary] {
        let f = fixture(
            vec![question_call("question-stop", 30)],
            RuntimeSettings::default(),
        )
        .await;
        submit(&f).await;
        let pending = pending_question(&f).await;
        let id = question_id(&pending);
        f.runtime.stop(f.session, mode).await.unwrap();
        done(&f).await;
        assert_eq!(question(&f, id).await["status"], "interrupted");
        let before_inputs = input_count(&f).await;
        let late = f
            .runtime
            .answer_question(f.session, id, Uuid::new_v4(), json!({"text":"after stop"}))
            .await
            .unwrap();
        assert_eq!(late["accepted"], false);
        assert_eq!(late["late"], true);
        assert_eq!(input_count(&f).await, before_inputs);
        let history = events(&f).await;
        let results: Vec<_> = history
            .iter()
            .filter(|event| event.kind == "tool.result")
            .collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].payload["status"], "cancelled");
        assert_eq!(results[0].payload["effect"], "none");
        assert!(history.iter().all(|event| event.kind != "tool.started"));
        assert!(!controls(&f).await.needs_review);
        assert_no_approval(&history);
    }
}

#[tokio::test]
async fn question_noninteractive_returns_immediate_needs_input_without_started() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (run, step) = admission_owner(&f).await;
    {
        let mut coordinator = f.runtime.lock();
        let state = coordinator.sessions.get_mut(&f.session).unwrap();
        state.noninteractive = true;
        state.owner.as_mut().unwrap().step = Some(step.id);
    }
    let message = question_call("noninteractive", 30).1;
    let slots = call_slots(&message).unwrap();
    let slot = slots[0].clone();
    crate::runtime::questions::call(
        &f.runtime,
        f.session,
        run,
        &step,
        &slot,
        json!({"question":"Cannot wait","kind":"text"}),
    )
    .await
    .unwrap();
    let record = question(&f, slot.call_id).await;
    assert_eq!(record["status"], "needs_input");
    assert!(
        f.runtime.lock().sessions[&f.session]
            .owner
            .as_ref()
            .unwrap()
            .question_waiting
            .is_none()
    );
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "tool.result")
            .count(),
        1
    );
    assert!(history.iter().all(|event| event.kind != "tool.started"));
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

async fn seed_recovery_question(f: &Fixture, answered: bool) -> (Uuid, Uuid) {
    let session = f.session;
    let run = Uuid::new_v4();
    f.runtime
        .db(move |store| store.create_run(session, run))
        .await
        .unwrap();
    let message = question_call("recovery-question", 30).1;
    let slots = call_slots(&message).unwrap();
    let slot = slots[0].clone();
    f.runtime
        .append(
            session,
            "model.response",
            json!({"purpose":"main","message":message,"call_slots":slots}),
        )
        .await
        .unwrap();
    let step = Uuid::new_v4();
    let request = json!({
        "question":"Recover this question","kind":"single_choice",
        "options":[{"id":"opt_1","label":"yes"},{"id":"opt_2","label":"no"}],
        "allow_text":false,"timeout_seconds":30,
        "deadline_utc":(chrono::Utc::now()+chrono::Duration::seconds(30)).to_rfc3339(),
        "run_id":run,"step_id":step
    });
    let call_id = slot.call_id;
    let record = f
        .runtime
        .db(move |store| store.create_question(call_id, session, run, step, request, "pending"))
        .await
        .unwrap();
    f.runtime
        .append(
            session,
            "tool.intent",
            json!({
                "run_id":run,"step_id":step,"call_id":call_id,"plan_hash":"recovery-hash"
            }),
        )
        .await
        .unwrap();
    f.runtime
        .append(session, "question.requested", json!({"question":record}))
        .await
        .unwrap();
    if answered {
        f.runtime
            .db(move |store| {
                store.answer_question(
                    session,
                    call_id,
                    Uuid::new_v4(),
                    json!({"option_ids":["opt_2"]}),
                    true,
                )
            })
            .await
            .unwrap();
    }
    (run, call_id)
}

#[tokio::test]
async fn question_recovery_success_clears_prior_failure_streak_on_first_pass() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    for _ in 0..5 {
        f.runtime
            .append(
                f.session,
                "tool.result",
                json!({
                    "call_id":Uuid::new_v4(), "status":"failed", "effect":"none",
                    "tool_layer_failure":true, "format_error":false,
                }),
            )
            .await
            .unwrap();
    }
    let (_, id) = seed_recovery_question(&f, true).await;
    f.runtime.recover().await.unwrap();
    assert_eq!(question(&f, id).await["status"], "answered");
    assert_eq!(f.runtime.lock().sessions[&f.session].failures, 0);
    f.runtime.recover().await.unwrap();
    assert_eq!(f.runtime.lock().sessions[&f.session].failures, 0);
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn question_pending_recovery_is_interrupted_none_without_needs_review() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (_, id) = seed_recovery_question(&f, false).await;
    f.runtime.recover().await.unwrap();
    f.runtime.recover().await.unwrap();
    assert_eq!(question(&f, id).await["status"], "interrupted");
    let history = events(&f).await;
    let results: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "tool.result")
        .collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].payload["status"], "cancelled");
    assert_eq!(results[0].payload["effect"], "none");
    assert!(history.iter().all(|event| event.kind != "tool.started"));
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "question.closed")
            .count(),
        1
    );
    assert!(!controls(&f).await.needs_review);
}

#[tokio::test]
async fn question_answered_recovery_rebuilds_exactly_one_result_without_unknown() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let (_, id) = seed_recovery_question(&f, true).await;
    f.runtime.recover().await.unwrap();
    f.runtime.recover().await.unwrap();
    let record = question(&f, id).await;
    assert_eq!(record["status"], "answered");
    let history = events(&f).await;
    for kind in ["question.answered", "tool.started", "tool.result"] {
        assert_eq!(
            history.iter().filter(|event| event.kind == kind).count(),
            1,
            "{kind}"
        );
    }
    let result = history
        .iter()
        .find(|event| event.kind == "tool.result")
        .unwrap();
    assert_eq!(result.payload["status"], "completed");
    assert_eq!(result.payload["effect"], "none");
    assert!(!controls(&f).await.needs_review);
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn question_waiting_does_not_block_another_session() {
    let f = fixture(
        vec![
            question_call("session-a", 30),
            text("session B done"),
            text("session A done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    let pending = pending_question(&f).await;
    let id = question_id(&pending);
    let other = f
        .runtime
        .db(|store| store.create_session(Uuid::new_v4(), "other session"))
        .await
        .unwrap()
        .id;
    f.runtime
        .submit(other, Uuid::new_v4(), "make progress".into())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let runs = f
                .runtime
                .db(move |store| store.list_runs(other))
                .await
                .unwrap();
            if runs.iter().any(|run| run.status == "completed") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("other session was blocked by question wait");
    assert_eq!(question(&f, id).await["status"], "pending");
    f.runtime
        .answer_question(
            f.session,
            id,
            Uuid::new_v4(),
            json!({"option_ids":["opt_1"]}),
        )
        .await
        .unwrap();
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn question_answer_and_cancel_wait_for_create_installation() {
    for answer_case in [true, false] {
        let f = fixture(
            vec![
                question_call("create-window", 30),
                text("create window settled"),
            ],
            RuntimeSettings::default(),
        )
        .await;
        crate::runtime::questions::pause_question_create_for_test(Some(f.session));
        submit(&f).await;
        crate::runtime::questions::TEST_CREATE_REACHED.wait().await;
        let pending = pending_question(&f).await;
        let id = question_id(&pending);
        let runtime = f.runtime.clone();
        let session = f.session;
        let operation = Uuid::new_v4();
        let task = tokio::spawn(async move {
            if answer_case {
                runtime
                    .answer_question(session, id, operation, json!({"option_ids":["opt_1"]}))
                    .await
                    .unwrap()
            } else {
                runtime.cancel_question(session, id).await.unwrap()
            }
        });
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !task.is_finished(),
            "answer/cancel crossed the create installation gate"
        );
        crate::runtime::questions::TEST_CREATE_RELEASE.wait().await;
        crate::runtime::questions::pause_question_create_for_test(None);
        let result = task.await.unwrap();
        assert_eq!(result["effective"], true);
        if answer_case {
            assert_eq!(result["accepted"], true);
            assert_eq!(result["late"], false);
        }
        done(&f).await;
        let history = events(&f).await;
        let requested = history
            .iter()
            .position(|event| event.kind == "question.requested")
            .unwrap();
        let terminal = history
            .iter()
            .position(|event| {
                event.kind
                    == if answer_case {
                        "question.answered"
                    } else {
                        "question.closed"
                    }
            })
            .unwrap();
        assert!(requested < terminal);
        assert_eq!(
            history
                .iter()
                .filter(|event| {
                    event.kind
                        == if answer_case {
                            "question.answered"
                        } else {
                            "question.closed"
                        }
                })
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn question_real_noninteractive_session_returns_needs_input_and_completes_turn() {
    let mut f = fixture(
        vec![
            question_call("real-noninteractive", 30),
            text("noninteractive done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let session = f
        .runtime
        .db(|store| {
            store.create_session_with_options(Uuid::new_v4(), "noninteractive", None, false)
        })
        .await
        .unwrap()
        .id;
    f.session = session;
    submit(&f).await;
    done(&f).await;
    let records = f.runtime.questions(f.session, 50).await.unwrap();
    let record = records["questions"].as_array().unwrap().first().unwrap();
    assert_eq!(record["status"], "needs_input");
    assert_eq!(record["answer"], Value::Null);
    let history = events(&f).await;
    assert!(history.iter().all(|event| event.kind != "tool.started"));
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let tools = tool_messages(&requests[1]);
    assert_eq!(tools[0]["result"]["code"], "needs_input");
    assert_eq!(tools[0]["result"]["reason"], "non_interactive");
}
