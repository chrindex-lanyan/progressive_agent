//! Runtime-owned structured user questions.
//! Waiting never holds the coordinator lock and never creates an approval permit.

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

use super::state::{CallSlot, QuestionWaitOutcome, QuestionWaiting, Step};
use super::{RuntimeService, problem};
use crate::storage::{
    ControlFlag, QuestionAnswerOutcome, QuestionRecord, validate_question_request,
};
use crate::tools::ToolOutcome;
use crate::wire::{NOT_FOUND, RpcError};

pub(super) const TOOL_NAME: &str = "user.question";

#[cfg(test)]
pub(super) static TEST_CREATE_REACHED: std::sync::LazyLock<tokio::sync::Barrier> =
    std::sync::LazyLock::new(|| tokio::sync::Barrier::new(2));
#[cfg(test)]
pub(super) static TEST_CREATE_RELEASE: std::sync::LazyLock<tokio::sync::Barrier> =
    std::sync::LazyLock::new(|| tokio::sync::Barrier::new(2));
#[cfg(test)]
static TEST_CREATE_SESSION: std::sync::Mutex<Option<Uuid>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(super) fn pause_question_create_for_test(session: Option<Uuid>) {
    *TEST_CREATE_SESSION.lock().unwrap() = session;
}

#[cfg(test)]
async fn question_create_test_pause(session: Uuid) {
    if *TEST_CREATE_SESSION.lock().unwrap() == Some(session) {
        TEST_CREATE_REACHED.wait().await;
        TEST_CREATE_RELEASE.wait().await;
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionArgs {
    question: String,
    kind: String,
    options: Option<Vec<String>>,
    #[serde(default)]
    allow_text: bool,
    timeout_seconds: Option<u64>,
}

pub(super) fn definitions() -> Vec<Value> {
    vec![json!({"type":"function","function":{"name":TOOL_NAME,
    "description":"Ask one text, single-choice, or multi-choice question; wait for answer, cancellation, timeout, or needs_input. Not approval; no default.",
    "parameters":{"type":"object","additionalProperties":false,"required":["question","kind"],"properties":{
        "question":{"type":"string","minLength":1,"description":"Nonblank, at most 4096 UTF-8 bytes"},
        "kind":{"type":"string","enum":["text","single_choice","multi_choice"]},
        "options":{"type":"array","minItems":2,"maxItems":8,"uniqueItems":true,"description":"Unique labels, each at most 256 UTF-8 bytes; omit for text","items":{"type":"string","minLength":1}},
        "allow_text":{"type":"boolean","default":false,"description":"Choices only; false for kind=text"},
        "timeout_seconds":{"type":"integer","minimum":1,"maximum":3600}
    }}}})]
}

pub(super) fn help_selected(args: &Value) -> bool {
    args["names"].as_array().is_some_and(|names| {
        names
            .iter()
            .any(|name| name == TOOL_NAME || name == "user_question")
    })
}

pub(super) fn extend_help_schema(registry: &mut [Value]) {
    super::extend_help_names(registry, &[TOOL_NAME]);
}

fn request_for(step: &Step, run: Uuid, args: &QuestionArgs) -> Result<(Value, Instant), RpcError> {
    if args
        .timeout_seconds
        .is_some_and(|value| !(1..=3600).contains(&value))
    {
        return Err(problem("timeout_seconds must be between 1 and 3600"));
    }
    let timeout = args
        .timeout_seconds
        .unwrap_or(300)
        .min(step.settings.approval_timeout_seconds.max(1));
    let options: Vec<Value> = args
        .options
        .clone()
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(index, label)| json!({"id":format!("opt_{}",index+1),"label":label}))
        .collect();
    // Capture both clocks before storage and journal I/O so persistence
    // latency cannot extend the deadline observed by the in-memory waiter.
    let monotonic_started = Instant::now();
    let wall_started = chrono::Utc::now();
    let request = json!({
        "question":args.question.clone(),
        "kind":args.kind.clone(),
        "options":options,
        "allow_text":args.allow_text,
        "timeout_seconds":timeout,
        "deadline_utc":(wall_started+chrono::Duration::seconds(timeout as i64)).to_rfc3339(),
        "run_id":run,
        "step_id":step.id,
    });
    validate_question_request(&request)?;
    Ok((request, monotonic_started + Duration::from_secs(timeout)))
}

pub(super) async fn call(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
) -> Result<(), RpcError> {
    runtime.wait_control(session, run, step.id).await?;
    let args = match serde_json::from_value::<QuestionArgs>(args) {
        Ok(args) => args,
        Err(_) => {
            return runtime
                .tool_rejection(session, slot, "invalid_question_arguments", true)
                .await;
        }
    };
    let (request, deadline) = match request_for(step, run, &args) {
        Ok(parts) => parts,
        Err(_) => {
            return runtime
                .tool_rejection(session, slot, "invalid_question_arguments", true)
                .await;
        }
    };
    let question_id = slot.call_id;
    let arguments = json!({"question_id":question_id,"request":request});
    let hash = format!("{:x}", Sha256::digest(arguments.to_string().as_bytes()));
    let plan = json!({"call_id":slot.call_id,"name":TOOL_NAME,"arguments":arguments,
        "risk":"allow","risk_reasons":[],"summary":"Ask the user one structured question","plan_hash":hash});
    runtime
        .append(
            session,
            "tool.intent",
            json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "plan":plan,"plan_hash":hash}),
        )
        .await?;
    let noninteractive = runtime
        .lock()
        .sessions
        .get(&session)
        .is_some_and(|state| state.noninteractive);
    let gate = runtime.question_gate(session).await?;
    let guard = gate.lock().await;
    let status = if noninteractive {
        "needs_input"
    } else {
        "pending"
    };
    let record_request = request.clone();
    let step_id = step.id;
    let record = runtime
        .db(move |store| {
            store.create_question(question_id, session, run, step_id, record_request, status)
        })
        .await?;
    #[cfg(test)]
    question_create_test_pause(session).await;
    if let Err(error) = runtime
        .append(
            session,
            "question.requested",
            json!({"question":record.clone()}),
        )
        .await
    {
        // Do not leave a unique pending row behind when its request evidence
        // could not be committed. The runner will settle the call as failed.
        let _ = runtime
            .db(move |store| {
                store.close_question(
                    session,
                    question_id,
                    "interrupted",
                    "question_request_evidence_failed",
                )
            })
            .await;
        return Err(error);
    }
    if noninteractive {
        drop(guard);
        runtime
            .settle(session, slot, outcome_for_record(&record), false, false)
            .await?;
        if runtime
            .db(move |store| store.automation_run_active(session, run))
            .await?
        {
            runtime.flag(session, ControlFlag::UserStopped).await?;
        }
        return Ok(());
    }
    let installed = {
        let mut coordinator = runtime.lock();
        match coordinator
            .sessions
            .get_mut(&session)
            .and_then(|state| state.owner.as_mut())
        {
            Some(owner)
                if owner.run == run
                    && !owner.cancel.is_cancelled()
                    && owner.waiting.is_none()
                    && owner.question_waiting.is_none() =>
            {
                owner.active_elapsed += owner.active_since.elapsed();
                owner.paused = true;
                owner.question_waiting = Some(QuestionWaiting {
                    id: question_id,
                    run,
                    outcome: None,
                    deadline,
                });
                true
            }
            _ => false,
        }
    };
    if !installed {
        let record =
            close_with_event(runtime, session, question_id, "interrupted", "owner_ended").await?;
        drop(guard);
        return runtime
            .settle(session, slot, outcome_for_record(&record), false, false)
            .await;
    }
    drop(guard);
    if let Ok(state) = runtime.state_window(session).await {
        runtime.emit("session.state", state);
    }
    let cancel = runtime.token(session, run)?;
    let wait_reason = loop {
        let changed = runtime.changed.notified();
        tokio::pin!(changed);
        // Register before inspecting the Owner so notify_waiters cannot fall
        // between the state check and the first poll of this future.
        changed.as_mut().enable();
        let reason = {
            let coordinator = runtime.lock();
            let Some(state) = coordinator.sessions.get(&session) else {
                break "stopped";
            };
            let Some(owner) = state.owner.as_ref() else {
                break "stopped";
            };
            if owner.run != run
                || owner.cancel.is_cancelled()
                || state.controls.user_stopped
                || runtime.closing.load(std::sync::atomic::Ordering::SeqCst)
            {
                "stopped"
            } else if let Some(outcome) = owner
                .question_waiting
                .as_ref()
                .and_then(|waiting| waiting.outcome)
            {
                match outcome {
                    QuestionWaitOutcome::Answered => "answered",
                    QuestionWaitOutcome::Cancelled => "cancelled",
                }
            } else if Instant::now() >= deadline {
                "expired"
            } else {
                "waiting"
            }
        };
        if reason != "waiting" {
            break reason;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break "stopped",
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => break "expired",
            _ = changed => {}
        }
    };
    let gate = runtime.question_gate(session).await?;
    let guard = gate.lock().await;
    {
        let mut coordinator = runtime.lock();
        if let Some(owner) = coordinator
            .sessions
            .get_mut(&session)
            .and_then(|state| state.owner.as_mut())
            && owner.run == run
        {
            owner.question_waiting = None;
            owner.paused = false;
            owner.active_since = Instant::now();
        }
    }
    let mut record = runtime
        .db(move |store| store.find_question(session, question_id))
        .await?;
    if record.status == "pending" {
        let (status, reason) = match wait_reason {
            "expired" => ("expired", "question_timeout"),
            "cancelled" => ("cancelled", "user_cancelled"),
            _ => ("interrupted", "session_stopped"),
        };
        record = close_with_event(runtime, session, question_id, status, reason).await?;
    }
    if record.status == "answered" {
        ensure_question_answered(runtime, &record).await?;
        ensure_started_evidence(runtime, &record, slot).await?;
    } else if matches!(
        record.status.as_str(),
        "cancelled" | "expired" | "interrupted"
    ) {
        ensure_question_closed(runtime, &record).await?;
    }
    drop(guard);
    runtime
        .settle(session, slot, outcome_for_record(&record), false, false)
        .await
}

fn live_question_deadline(runtime: &RuntimeService, record: &QuestionRecord) -> Option<Instant> {
    let coordinator = runtime.lock();
    let state = coordinator.sessions.get(&record.session_id)?;
    if !state.is_active()
        || state.controls.user_stopped
        || state.control_pending
        || state.management.is_some()
        || runtime.closing.load(std::sync::atomic::Ordering::SeqCst)
    {
        return None;
    }
    let owner = state.owner.as_ref()?;
    if owner.run != record.run_id
        || owner.step != Some(record.step_id)
        || owner.cancel.is_cancelled()
    {
        return None;
    }
    let waiting = owner.question_waiting.as_ref()?;
    (waiting.id == record.id && waiting.run == record.run_id).then_some(waiting.deadline)
}

fn deliver_cancel(runtime: &RuntimeService, record: &QuestionRecord) -> bool {
    let mut coordinator = runtime.lock();
    let Some(state) = coordinator.sessions.get_mut(&record.session_id) else {
        return false;
    };
    let live = state.is_active()
        && !state.controls.user_stopped
        && !state.control_pending
        && state.management.is_none()
        && !runtime.closing.load(std::sync::atomic::Ordering::SeqCst)
        && state.owner.as_ref().is_some_and(|owner| {
            owner.run == record.run_id
                && owner.step == Some(record.step_id)
                && !owner.cancel.is_cancelled()
                && owner.question_waiting.as_ref().is_some_and(|waiting| {
                    waiting.id == record.id
                        && waiting.run == record.run_id
                        && waiting.deadline > Instant::now()
                })
        });
    if !live {
        return false;
    }
    if let Some(waiting) = state
        .owner
        .as_mut()
        .and_then(|owner| owner.question_waiting.as_mut())
    {
        waiting.outcome = Some(QuestionWaitOutcome::Cancelled);
        return true;
    }
    false
}

fn deliver_answer(runtime: &RuntimeService, record: &QuestionRecord) -> bool {
    let mut coordinator = runtime.lock();
    let Some(state) = coordinator.sessions.get_mut(&record.session_id) else {
        return false;
    };
    let live = state.is_active()
        && !state.controls.user_stopped
        && !state.control_pending
        && state.management.is_none()
        && !runtime.closing.load(std::sync::atomic::Ordering::SeqCst)
        && state.owner.as_ref().is_some_and(|owner| {
            owner.run == record.run_id
                && owner.step == Some(record.step_id)
                && !owner.cancel.is_cancelled()
                && owner
                    .question_waiting
                    .as_ref()
                    .is_some_and(|waiting| waiting.id == record.id && waiting.run == record.run_id)
        });
    if !live {
        return false;
    }
    if let Some(waiting) = state
        .owner
        .as_mut()
        .and_then(|owner| owner.question_waiting.as_mut())
    {
        waiting.outcome = Some(QuestionWaitOutcome::Answered);
        return true;
    }
    false
}

impl RuntimeService {
    pub(super) async fn question_gate(
        &self,
        session: Uuid,
    ) -> Result<Arc<tokio::sync::Mutex<()>>, RpcError> {
        self.hydrate(session).await?;
        Ok(self
            .lock()
            .sessions
            .entry(session)
            .or_default()
            .question_gate
            .clone())
    }

    pub async fn questions(&self, session: Uuid, limit: usize) -> Result<Value, RpcError> {
        let records = self
            .db(move |store| store.list_questions(session, limit))
            .await?;
        Ok(json!({"session_id":session,"questions":records}))
    }

    pub async fn answer_question(
        self: &Arc<Self>,
        session: Uuid,
        question_id: Uuid,
        operation: Uuid,
        answer: Value,
    ) -> Result<Value, RpcError> {
        let gate = self.question_gate(session).await?;
        let _guard = gate.lock().await;
        let existing = self
            .db(move |store| store.find_question(session, question_id))
            .await?;
        let deadline = live_question_deadline(self, &existing);
        #[cfg(test)]
        let answer_gate = self.question_answer_gate.lock().unwrap().clone();
        #[cfg(test)]
        if let Some(gate) = &answer_gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        let outcome = self
            .db(move |store| {
                // The question gate serializes answers and closure, but the
                // store queue can outlast the question. Check the monotonic
                // deadline only after acquiring the store, before accepting.
                let allow_pending = deadline.is_some_and(|deadline| Instant::now() < deadline);
                store.answer_question(session, question_id, operation, answer, allow_pending)
            })
            .await?;
        let mut effective = false;
        if matches!(outcome.outcome.as_str(), "answered" | "already_answered") {
            #[cfg(test)]
            if let Some(gate) = &answer_gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            ensure_question_answered(self, &outcome.question).await?;
            // The Store already decided admission under the question gate.
            // Delivery only checks that the same waiter is still live.
            effective = deliver_answer(self, &outcome.question);
        } else if outcome.outcome == "late" && !outcome.replayed {
            self.append(
                session,
                "audit.note",
                json!({
                    "action":"user_question_late_answer","question_id":question_id,
                    "operation_id":operation,"status":outcome.question.status,
                    "accepted":false,"effective":false
                }),
            )
            .await?;
        }
        self.changed.notify_waiters();
        if let Ok(state) = self.state_window(session).await {
            self.emit("session.state", state);
        }
        Ok(answer_response(outcome, effective))
    }

    pub async fn cancel_question(
        self: &Arc<Self>,
        session: Uuid,
        question_id: Uuid,
    ) -> Result<Value, RpcError> {
        let gate = self.question_gate(session).await?;
        let _guard = gate.lock().await;
        let closed = self
            .db(move |store| {
                store.close_question(session, question_id, "cancelled", "user_cancelled")
            })
            .await?;
        ensure_question_closed(self, &closed.question).await?;
        let effective = closed.changed && deliver_cancel(self, &closed.question);
        self.changed.notify_waiters();
        if let Ok(state) = self.state_window(session).await {
            self.emit("session.state", state);
        }
        Ok(
            json!({"question":closed.question,"effective":effective,"already_closed":!closed.changed}),
        )
    }
}

fn answer_response(outcome: QuestionAnswerOutcome, effective: bool) -> Value {
    let accepted = outcome.outcome != "late";
    let answer = outcome.question.answer.clone();
    json!({
        "question":outcome.question,
        "accepted":accepted,
        "effective":effective,
        "already_answered":outcome.outcome == "already_answered",
        "late":outcome.outcome == "late",
        "replayed":outcome.replayed,
        "answer":answer,
    })
}

async fn ensure_question_closed(
    runtime: &RuntimeService,
    record: &QuestionRecord,
) -> Result<(), RpcError> {
    if !matches!(
        record.status.as_str(),
        "cancelled" | "expired" | "interrupted"
    ) {
        return Ok(());
    }
    let session = record.session_id;
    let question_id = record.id;
    let exists = runtime.history(session).await?.iter().any(|event| {
        event.kind == "question.closed" && event.payload["question"]["id"] == json!(question_id)
    });
    if !exists {
        runtime
            .append(session, "question.closed", json!({"question":record}))
            .await?;
    }
    Ok(())
}

async fn close_with_event(
    runtime: &RuntimeService,
    session: Uuid,
    question_id: Uuid,
    status: &str,
    reason: &str,
) -> Result<QuestionRecord, RpcError> {
    let status = status.to_owned();
    let reason = reason.to_owned();
    let closed = runtime
        .db(move |store| store.close_question(session, question_id, &status, &reason))
        .await?;
    ensure_question_closed(runtime, &closed.question).await?;
    Ok(closed.question)
}

async fn ensure_question_answered(
    runtime: &RuntimeService,
    record: &QuestionRecord,
) -> Result<(), RpcError> {
    let session = record.session_id;
    let question_id = record.id;
    let exists = runtime.history(session).await?.iter().any(|event| {
        event.kind == "question.answered" && event.payload["question"]["id"] == json!(question_id)
    });
    if !exists {
        runtime
            .append(session, "question.answered", json!({"question":record}))
            .await?;
    }
    Ok(())
}

async fn ensure_started_evidence(
    runtime: &RuntimeService,
    record: &QuestionRecord,
    slot: &CallSlot,
) -> Result<(), RpcError> {
    let session = record.session_id;
    let history = runtime.history(session).await?;
    if history.iter().any(|event| {
        event.kind == "tool.started" && event.payload["call_id"] == json!(slot.call_id)
    }) {
        return Ok(());
    }
    let plan_hash = history
        .iter()
        .find(|event| {
            event.kind == "tool.intent" && event.payload["call_id"] == json!(slot.call_id)
        })
        .and_then(|event| event.payload["plan_hash"].as_str().map(str::to_owned))
        .unwrap_or_else(|| {
            format!(
                "{:x}",
                Sha256::digest(record.request.to_string().as_bytes())
            )
        });
    runtime
        .append(
            session,
            "tool.started",
            json!({
                "run_id":record.run_id,"step_id":record.step_id,"call_id":slot.call_id,
                "generation":runtime.generation,"plan_hash":plan_hash,
                "meaning":"recorded_user_answer_may_settle_not_approval_or_effect_proof"
            }),
        )
        .await?;
    Ok(())
}

pub(super) fn outcome_for_record(record: &QuestionRecord) -> ToolOutcome {
    if record.status == "answered" {
        let answer = record.answer.clone().unwrap_or_else(|| json!({}));
        let payload = answer["answer"].clone();
        let selected = payload["option_ids"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let selected_options: Vec<Value> = record.request["options"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|option| selected.contains(&option["id"]))
            .collect();
        return ToolOutcome {
            status: "completed".into(),
            effect: "none".into(),
            result: json!({
                "code":"answered","question_id":record.id,
                "answer_id":answer["answer_id"],"kind":record.request["kind"],
                "text":payload["text"],"option_ids":payload["option_ids"],
                "selected_options":selected_options,"approval_granted":false,
                "meaning":"user_answer_is_not_tool_approval"
            }),
            artifacts: vec![],
        };
    }
    let (status, reason) = match record.status.as_str() {
        "expired" => ("completed", "timeout"),
        "cancelled" => ("completed", "user_cancelled"),
        "needs_input" => ("completed", "non_interactive"),
        _ => ("cancelled", "session_stopped"),
    };
    ToolOutcome {
        status: status.into(),
        effect: "none".into(),
        result: json!({
            "code":"needs_input","question_id":record.id,"reason":reason,
            "answer":null,"approval_granted":false,
            "meaning":"no_user_choice_was_recorded"
        }),
        artifacts: vec![],
    }
}

pub(super) async fn reconcile(
    runtime: &RuntimeService,
    session: Uuid,
    slot: &CallSlot,
) -> Result<Option<ToolOutcome>, RpcError> {
    if slot.name != TOOL_NAME {
        return Ok(None);
    }
    let gate = runtime.question_gate(session).await?;
    let _guard = gate.lock().await;
    let question_id = slot.call_id;
    let mut record = match runtime
        .db(move |store| store.find_question(session, question_id))
        .await
    {
        Ok(record) => record,
        Err(error) if error.code == NOT_FOUND => return Ok(None),
        Err(error) => return Err(error),
    };
    if record.status == "pending" {
        record = close_with_event(
            runtime,
            session,
            question_id,
            "interrupted",
            "owner_generation_ended",
        )
        .await?;
    }
    if record.status == "answered" {
        ensure_question_answered(runtime, &record).await?;
        ensure_started_evidence(runtime, &record, slot).await?;
    } else {
        ensure_question_closed(runtime, &record).await?;
    }
    Ok(Some(outcome_for_record(&record)))
}
