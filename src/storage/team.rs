//! Durable team/board/task state. SQLite is the team business source of
//! truth; member model output and opt-in tool-loop evidence are stored here.
use super::*;
use crate::team::*;
use chrono::Duration as ChronoDuration;
use std::collections::{BTreeMap, BTreeSet};

#[path = "team_delivery.rs"]
mod delivery;

const BOARD_PAGE_KEYS: usize = 64;
const BOARD_PAGE_BYTES: usize = crate::wire::MAX_FRAME_BYTES / 2;

const TEAM_SCHEMA: &str = "team schema is unavailable";
const MAX_MEMBER_STEP_REQUEST_BYTES: usize = 16 * 1024 * 1024;
const MAX_MEMBER_TOOL_ARGUMENT_BYTES: usize = 256 * 1024;
const MAX_MEMBER_TOOL_PROVIDER_ID_BYTES: usize = 256;
const MAX_MEMBER_TOOL_NAME_BYTES: usize = 128;
const MAX_MEMBER_LIMITS_BYTES: usize = 64 * 1024;
type MemberToolState = (String, Option<String>, Option<String>, Option<String>);
type RunningRunRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    i64,
    String,
    i64,
);
type MemberStepResponseState = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

struct PersistedToolCall {
    provider_tool_id: String,
    tool_name: String,
    arguments_raw: String,
    format_error: bool,
}

impl PersistedToolCall {
    /// Provider output is untrusted and may exceed the durable identity bounds.
    /// Terminal evidence must still be recorded, but control characters and
    /// unbounded values never enter the tool table or activity projections.
    /// The original bounded step response remains the source of the raw value.
    fn new(provider_tool_id: &str, tool_name: &str, arguments_raw: &str) -> Self {
        let (provider_tool_id, invalid_provider_id) = bounded_provider_field(
            provider_tool_id,
            MAX_MEMBER_TOOL_PROVIDER_ID_BYTES,
            "provider-id",
        );
        let (tool_name, invalid_tool_name) =
            bounded_provider_field(tool_name, MAX_MEMBER_TOOL_NAME_BYTES, "tool-name");
        let (arguments_raw, invalid_arguments) =
            if arguments_raw.len() <= MAX_MEMBER_TOOL_ARGUMENT_BYTES {
                (arguments_raw.to_owned(), false)
            } else {
                (
                    json!({
                        "code":"member_tool_arguments_redacted",
                        "original_bytes":arguments_raw.len(),
                        "sha256":format!("{:x}",Sha256::digest(arguments_raw.as_bytes())),
                    })
                    .to_string(),
                    true,
                )
            };
        Self {
            provider_tool_id,
            tool_name,
            arguments_raw,
            format_error: invalid_provider_id || invalid_tool_name || invalid_arguments,
        }
    }
}

fn bounded_provider_field(raw: &str, max_bytes: usize, label: &str) -> (String, bool) {
    if !raw.trim().is_empty() && raw.len() <= max_bytes && !raw.chars().any(char::is_control) {
        (raw.to_owned(), false)
    } else {
        (
            format!("invalid-{label}:{:x}", Sha256::digest(raw.as_bytes())),
            true,
        )
    }
}

/// Bound a selection rejection to a short stable reason. Provider data is
/// `kind`/`code` only; the fallback message is our own bounded text.
fn skipped_selection_reason(error: &RpcError) -> String {
    let field = |name: &str| {
        error
            .data
            .as_ref()
            .and_then(|data| data.get(name))
            .and_then(Value::as_str)
    };
    let reason = match (field("kind"), field("code")) {
        (Some(kind), Some(code)) => format!("{kind}/{code}"),
        (Some(kind), None) => kind.to_owned(),
        (None, Some(code)) => code.to_owned(),
        (None, None) => error.message.clone(),
    };
    reason.chars().take(160).collect()
}

fn active_ms_at(created_at: &str, now: &str, current: u64) -> u64 {
    let Ok(created) = chrono::DateTime::parse_from_rfc3339(created_at) else {
        return current;
    };
    let Ok(now) = chrono::DateTime::parse_from_rfc3339(now) else {
        return current;
    };
    let elapsed = now.signed_duration_since(created).num_milliseconds();
    if elapsed <= 0 {
        current
    } else {
        current.max(u64::try_from(elapsed).unwrap_or(u64::MAX))
    }
}

fn persisted_tool_calls(response_json: &str) -> Option<Vec<PersistedToolCall>> {
    let value: Value = serde_json::from_str(response_json).ok()?;
    let calls = value
        .pointer("/message/tool_calls")
        .and_then(Value::as_array)
        .or_else(|| value.get("tool_calls").and_then(Value::as_array))?;
    let mut calls_out = Vec::with_capacity(calls.len());
    for call in calls {
        let provider_tool_id = call.get("id").and_then(Value::as_str).unwrap_or("");
        let tool_name = call
            .pointer("/function/name")
            .or_else(|| call.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let arguments = call
            .pointer("/function/arguments")
            .or_else(|| call.get("arguments"));
        let arguments_raw = match arguments {
            Some(Value::String(value)) => value.clone(),
            Some(value) => value.to_string(),
            None => "{}".to_owned(),
        };
        calls_out.push(PersistedToolCall::new(
            provider_tool_id,
            tool_name,
            &arguments_raw,
        ));
    }
    Some(calls_out)
}

fn insert_missing_tool_evidence(
    tx: &Transaction<'_>,
    run_id: &str,
    team_id: &str,
    member_id: &str,
    now: &str,
) -> rusqlite::Result<usize> {
    let mut steps = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT step_index,response_json FROM team_member_steps
             WHERE run_id=?1 AND member_id=?2 AND response_json IS NOT NULL
             ORDER BY step_index",
        )?;
        let rows = stmt.query_map(params![run_id, member_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            steps.push(row?);
        }
    }
    let mut inserted = 0usize;
    for (step_index, response_json) in steps {
        let Some(calls) = persisted_tool_calls(&response_json) else {
            continue;
        };
        let mut seen = BTreeSet::new();
        for call in calls {
            if !seen.insert(call.provider_tool_id.clone()) {
                continue;
            }
            let exists: i64 = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM team_member_tool_calls
                 WHERE run_id=?1 AND member_id=?2 AND step_index=?3 AND provider_tool_id=?4)",
                params![run_id, member_id, step_index, call.provider_tool_id],
                |row| row.get(0),
            )?;
            if exists != 0 {
                continue;
            }
            tx.execute(
                "INSERT INTO team_member_tool_calls(id,team_id,member_id,run_id,step_index,
                 provider_tool_id,tool_name,arguments_raw,status,effect,result_json,
                 counted,format_error,created_at,finished_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'interrupted','none',?9,0,?10,?11,?11)
                 ON CONFLICT(id) DO NOTHING",
                params![
                    Uuid::new_v4().to_string(),
                    team_id,
                    member_id,
                    run_id,
                    step_index,
                    call.provider_tool_id,
                    call.tool_name,
                    call.arguments_raw,
                    r#"{"code":"member_tool_interrupted","not_executed":true}"#,
                    i64::from(call.format_error),
                    now
                ],
            )?;
            inserted = inserted.saturating_add(1);
        }
    }
    Ok(inserted)
}

fn settle_unfinished_tool_evidence(
    tx: &Transaction<'_>,
    run_id: &str,
    now: &str,
) -> rusqlite::Result<usize> {
    let interrupted = tx.execute(
        "UPDATE team_member_tool_calls
         SET status='interrupted',effect='none',finished_at=?1
         WHERE run_id=?2 AND status IN ('intent','prepared')",
        params![now, run_id],
    )?;
    let started_reads = tx.execute(
        "UPDATE team_member_tool_calls
         SET status='interrupted',effect='none',finished_at=?1
         WHERE run_id=?2 AND status='started'
           AND tool_name IN ('kb.search','kb.item.get','kb.category.list')",
        params![now, run_id],
    )?;
    let unknown = tx.execute(
        "UPDATE team_member_tool_calls
         SET status='unknown',effect='unknown',finished_at=?1
         WHERE run_id=?2 AND status='started'
           AND tool_name NOT IN ('kb.search','kb.item.get','kb.category.list')",
        params![now, run_id],
    )?;
    Ok(interrupted
        .saturating_add(started_reads)
        .saturating_add(unknown))
}

fn valid_non_nil_uuid(value: &Value) -> bool {
    value
        .as_str()
        .and_then(|value| Uuid::parse_str(value).ok())
        .is_some_and(|value| !value.is_nil())
}

fn is_member_kb_proposal(name: &str) -> bool {
    matches!(name, "kb.proposal.create" | "kb.proposal.create_new")
}

/// The member adapter alone must not decide whether a write was confirmed.
/// record_member_tool_result validates the complete pending envelope before
/// any row mutation, so a malformed or dishonest caller cannot claim success.
fn valid_confirmed_proposal_envelope(result: &Value) -> bool {
    let Some(pending) = result.get("result").and_then(Value::as_object) else {
        return false;
    };
    result.get("status").and_then(Value::as_str) == Some("completed")
        && result.get("effect").and_then(Value::as_str) == Some("confirmed")
        && pending.get("status").and_then(Value::as_str) == Some("pending_review")
        && pending.get("applied").and_then(Value::as_bool) == Some(false)
        && pending.get("requires_review").and_then(Value::as_bool) == Some(true)
        && pending.get("proposal_id").is_some_and(valid_non_nil_uuid)
}

fn validate_member_tool_effect(
    tool_name: &str,
    effect: &str,
    result: &Value,
) -> std::result::Result<(), RpcError> {
    if tool_name == crate::team::MESSAGE_SEND_TOOL {
        let completed = result.get("status").and_then(Value::as_str) == Some("completed");
        if completed != (effect == "confirmed") || effect == "read" {
            return Err(RpcError::invalid_params("invalid team message effect"));
        }
        return Ok(());
    }
    if effect == "confirmed" {
        if !is_member_kb_proposal(tool_name) || !valid_confirmed_proposal_envelope(result) {
            return Err(RpcError::invalid_params(
                "confirmed effect requires a complete pending proposal envelope",
            ));
        }
        return Ok(());
    }
    if is_member_kb_proposal(tool_name) {
        if effect == "read" {
            return Err(RpcError::invalid_params(
                "a proposal cannot have a read effect",
            ));
        }
        if result.get("status").and_then(Value::as_str) == Some("completed") {
            return Err(RpcError::invalid_params(
                "a completed proposal result requires the confirmed effect",
            ));
        }
    }
    Ok(())
}

fn team_row(row: &Row<'_>) -> rusqlite::Result<Team> {
    Ok(Team {
        id: uuid_column(row, 0)?,
        root_session_id: uuid_column(row, 1)?,
        leader_member_id: uuid_column(row, 2)?,
        revision: row.get(3)?,
        created_at: row.get(4)?,
    })
}

fn member_row(row: &Row<'_>) -> rusqlite::Result<TeamMember> {
    let selection_json: Option<String> = row.get(4)?;
    let model_selection = selection_json
        .as_deref()
        .map(decode_business::<ModelSelection>)
        .transpose()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(TeamMember {
        id: uuid_column(row, 0)?,
        team_id: uuid_column(row, 1)?,
        name: row.get(2)?,
        role: row.get(3)?,
        model_selection,
        thinking_level: row.get(10)?,
        status: row.get(5)?,
        context: row.get(6)?,
        revision: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn message_row(row: &Row<'_>) -> rusqlite::Result<TeamMessage> {
    Ok(TeamMessage {
        id: uuid_column(row, 0)?,
        team_id: uuid_column(row, 1)?,
        member_id: optional_uuid_column(row, 2)?,
        sender_member_id: optional_uuid_column(row, 3)?,
        recipient_member_id: optional_uuid_column(row, 4)?,
        role: row.get(5)?,
        content: row.get(6)?,
        status: row.get(7)?,
        created_at: row.get(8)?,
    })
}

fn team_message_operation_reused() -> RpcError {
    RpcError::new(CONFLICT, "team message operation_id was already used")
        .with_data(json!({"code":"team_message_operation_reused"}))
}

fn task_row(row: &Row<'_>) -> rusqlite::Result<TeamTask> {
    let scopes: String = row.get(7)?;
    let write_scopes = serde_json::from_str(&scopes).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let preferred_model_json: Option<String> = row.get(14)?;
    let preferred_model = preferred_model_json
        .as_deref()
        .map(decode_business::<ModelSelection>)
        .transpose()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(TeamTask {
        id: uuid_column(row, 0)?,
        team_id: uuid_column(row, 1)?,
        subject: row.get(2)?,
        description: row.get(3)?,
        status: row.get(4)?,
        assignment_mode: row.get(5)?,
        owner_member_id: optional_uuid_column(row, 6)?,
        preferred_member_id: optional_uuid_column(row, 13)?,
        preferred_model,
        blocked_by: Vec::new(),
        write_scopes,
        priority: row.get(8)?,
        revision: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        tools: row.get::<_, i64>(12)? != 0,
    })
}

fn task_in_team_conn(
    conn: &Connection,
    team_id: Uuid,
    task_id: Uuid,
) -> std::result::Result<Option<TeamTask>, RpcError> {
    let task = conn
        .query_row(
            "SELECT id,team_id,subject,description,status,assignment_mode,owner_member_id,write_scopes_json,priority,revision,created_at,updated_at,tools,preferred_member_id,preferred_model_json
             FROM team_tasks WHERE id=?1 AND team_id=?2",
            params![task_id.to_string(), team_id.to_string()],
            task_row,
        )
        .optional()
        .map_err(storage_error)?;
    let Some(mut task) = task else {
        return Ok(None);
    };
    let mut stmt = conn
        .prepare(
            "SELECT blocked_by_task_id FROM team_task_dependencies WHERE task_id=?1 ORDER BY rowid",
        )
        .map_err(storage_error)?;
    let rows = stmt
        .query_map([task_id.to_string()], |row| uuid_column(row, 0))
        .map_err(storage_error)?;
    task.blocked_by = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    Ok(Some(task))
}

#[derive(Clone, Copy)]
struct TaskAdmission<'a> {
    subject: &'a str,
    description: &'a str,
    assignment_mode: &'a str,
    tools: bool,
    owner_member_id: Option<Uuid>,
    write_scopes: &'a [String],
}

#[derive(Debug)]
struct AdmissionRun {
    id: String,
    member_id: String,
    task_id: Option<String>,
    dispatch_id: Option<String>,
    attempt: i64,
    status: String,
    tools: i64,
    input: String,
    finished_at: Option<String>,
    late_outcome: Option<String>,
    late_at: Option<String>,
    error_kind: Option<String>,
    error_code: Option<String>,
    http_status: Option<u16>,
}

impl AdmissionRun {
    fn has_confirmed_rejection(&self, completion: &AdmissionCompletion) -> bool {
        // Local failure settlement isn't proof of the remote outcome. Require
        // matching durable evidence of a pre-send refusal or a 401, which
        // explicitly says the request was not applied (RFC 9110 §15.5.2).
        self.error_kind == completion.error_kind
            && self.error_code == completion.error_code
            && matches!(
                (
                    self.error_kind.as_deref(),
                    self.error_code.as_deref(),
                    self.http_status
                ),
                (Some("policy"), Some("model_admission_refused"), None)
                    | (Some("http"), Some("http_status"), Some(401))
            )
    }
}

#[derive(Debug)]
struct AdmissionDispatch {
    id: String,
    task_id: String,
    member_id: String,
    run_id: String,
    status: String,
    attempt: i64,
}

#[derive(Debug)]
struct AdmissionCompletion {
    member_id: String,
    run_id: String,
    task_id: Option<String>,
    status: String,
    error_kind: Option<String>,
    error_code: Option<String>,
}

fn push_reason(reasons: &mut Vec<&'static str>, reason: &'static str) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

fn task_has_any_history(
    conn: &Connection,
    team_id: Uuid,
    task_id: Uuid,
) -> std::result::Result<bool, RpcError> {
    let exists: i64 = conn
        .query_row(
            "SELECT
               EXISTS(SELECT 1 FROM team_task_dispatches WHERE team_id=?1 AND task_id=?2)
               OR EXISTS(SELECT 1 FROM team_member_runs WHERE team_id=?1 AND task_id=?2)
               OR EXISTS(
                   SELECT 1 FROM team_completions completion
                   WHERE completion.team_id=?1 AND (
                     completion.task_id=?2 OR completion.run_id IN (
                     SELECT run.id FROM team_member_runs run
                     WHERE run.team_id=?1 AND run.task_id=?2
                   )
                 )
               )
               OR EXISTS(
                   SELECT 1 FROM team_member_tool_calls tool
                   JOIN team_member_runs run ON run.id=tool.run_id
                   WHERE run.team_id=?1 AND run.task_id=?2
               )",
            params![team_id.to_string(), task_id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    Ok(exists != 0)
}

fn manual_task_invoke_denied(task: &TeamTask, reasons: &[&'static str]) -> RpcError {
    RpcError::new(CONFLICT, "manual task invocation is not admitted").with_data(json!({
        "code":"team_task_manual_invoke_denied",
        "reasons":reasons,
        "task_id":task.id,
        "revision":task.revision,
    }))
}

/// Admission for the dispatch-less manual task run shape (task=Some,
/// dispatch=None). Every check runs on the same IMMEDIATE transaction that
/// inserts the user message and run, so a TaskSave/claim cannot interleave.
fn admit_manual_task_in_tx(
    tx: &rusqlite::Transaction<'_>,
    team_id: Uuid,
    member_id: Uuid,
    task_id: Uuid,
    input: &str,
    tools: bool,
) -> std::result::Result<(), RpcError> {
    let task = task_in_team_conn(tx, team_id, task_id)?.ok_or_else(|| {
        RpcError::new(NOT_FOUND, "team task not found").with_data(json!({
            "code":"team_task_not_found",
            "task_id":task_id,
        }))
    })?;
    if task.assignment_mode != ASSIGNMENT_MODE_MANUAL {
        return Err(
            RpcError::new(CONFLICT, "auto tasks cannot be manually invoked").with_data(json!({
                "code":"team_task_manual_binding_denied",
                "task_id":task.id,
            })),
        );
    }
    let active: i64 = tx
        .query_row(
            "SELECT EXISTS(
               SELECT 1 FROM team_member_runs
               WHERE team_id=?1 AND task_id=?2 AND status='running'
             ) OR EXISTS(
               SELECT 1 FROM team_task_dispatches
               WHERE team_id=?1 AND task_id=?2 AND status IN ('dispatched','running')
             )",
            params![team_id.to_string(), task_id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    if active != 0 {
        return Err(manual_task_invoke_denied(&task, &["active_execution"]));
    }
    if task_has_any_history(tx, team_id, task_id)? {
        return Err(manual_task_invoke_denied(
            &task,
            &["manual_history_unsupported"],
        ));
    }
    if task.status != "in_progress" {
        return Err(manual_task_invoke_denied(&task, &["not_in_progress"]));
    }
    if task.owner_member_id != Some(member_id) {
        return Err(manual_task_invoke_denied(&task, &["owner_mismatch"]));
    }
    if input != task_input(&task.subject, &task.description) {
        return Err(
            RpcError::new(CONFLICT, "manual task input does not match the task").with_data(json!({
                "code":"team_task_input_mismatch",
                "task_id":task.id,
            })),
        );
    }
    if tools != task.tools {
        return Err(
            RpcError::new(CONFLICT, "manual task tools policy does not match").with_data(json!({
                "code":"team_task_tools_mismatch",
                "task_id":task.id,
                "task_tools":task.tools,
                "run_tools":tools,
            })),
        );
    }
    Ok(())
}

type CandidateHook<'a> = &'a mut dyn FnMut(&mut Storage, Uuid);
type SaveHook<'a> = &'a mut dyn FnMut(&Connection, Uuid, Uuid);
type RecoveryHook<'a> = &'a mut dyn FnMut(&Transaction<'_>);

fn is_not_claimable_mode_error(error: &RpcError) -> bool {
    error.data.as_ref().is_some_and(|data| {
        data.get("code").and_then(Value::as_str) == Some("team_task_not_claimable")
    })
}

fn is_manual_history_error(error: &RpcError) -> bool {
    error.data.as_ref().is_some_and(|data| {
        data.get("code").and_then(Value::as_str) == Some("team_task_redispatch_denied")
            && data
                .get("reasons")
                .and_then(Value::as_array)
                .is_some_and(|reasons| {
                    reasons
                        .iter()
                        .any(|reason| reason.as_str() == Some("manual_history_unsupported"))
                })
    })
}

fn push_redispatch_denied(reasons: Vec<&'static str>) -> RpcError {
    RpcError::new(
        crate::wire::CONFLICT,
        "team task redispatch is not admitted",
    )
    .with_data(json!({
        "code":"team_task_redispatch_denied",
        "reasons":reasons,
    }))
}

/// Server-authoritative admission for a pending effective task. New tasks are
/// handled by the caller; this function evaluates one stored task and the
/// effective fields of the save/candidate operation. It is read-only and must
/// run inside the same transaction as any write it authorizes.
fn pending_redispatch_reasons(
    conn: &Connection,
    team_id: Uuid,
    task: &TeamTask,
    effective: &TaskAdmission<'_>,
) -> std::result::Result<Vec<&'static str>, RpcError> {
    let mut reasons = Vec::new();
    if task.status != "pending" && task.status != "blocked" {
        push_reason(&mut reasons, "status_not_blocked");
        return Ok(reasons);
    }

    let active: i64 = conn
        .query_row(
            "SELECT EXISTS(
               SELECT 1 FROM team_task_dispatches
               WHERE team_id=?1 AND task_id=?2 AND status IN ('dispatched','running')
             ) OR EXISTS(
               SELECT 1 FROM team_member_runs
               WHERE team_id=?1 AND task_id=?2 AND status='running'
             )",
            params![team_id.to_string(), task.id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    if active != 0 {
        push_reason(&mut reasons, "active_execution");
        return Ok(reasons);
    }

    if !task_has_any_history(conn, team_id, task.id)? {
        return Ok(reasons);
    }

    let runs;
    {
        let mut stmt = conn
            .prepare(
                "SELECT id,member_id,task_id,dispatch_id,attempt,status,tools,input,finished_at,
                        late_outcome,late_at,error_kind,error_code,http_status
                 FROM team_member_runs
                 WHERE team_id=?1 AND task_id=?2
                 ORDER BY created_at,rowid,id",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![team_id.to_string(), task.id.to_string()], |row| {
                Ok(AdmissionRun {
                    id: row.get(0)?,
                    member_id: row.get(1)?,
                    task_id: row.get(2)?,
                    dispatch_id: row.get(3)?,
                    attempt: row.get(4)?,
                    status: row.get(5)?,
                    tools: row.get(6)?,
                    input: row.get(7)?,
                    finished_at: row.get(8)?,
                    late_outcome: row.get(9)?,
                    late_at: row.get(10)?,
                    error_kind: row.get(11)?,
                    error_code: row.get(12)?,
                    http_status: row.get(13)?,
                })
            })
            .map_err(storage_error)?;
        runs = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
    }
    let dispatches;
    {
        let mut stmt = conn
            .prepare(
                "SELECT id,task_id,member_id,run_id,status,attempt
                 FROM team_task_dispatches
                 WHERE team_id=?1 AND task_id=?2
                 ORDER BY created_at,rowid,id",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![team_id.to_string(), task.id.to_string()], |row| {
                Ok(AdmissionDispatch {
                    id: row.get(0)?,
                    task_id: row.get(1)?,
                    member_id: row.get(2)?,
                    run_id: row.get(3)?,
                    status: row.get(4)?,
                    attempt: row.get(5)?,
                })
            })
            .map_err(storage_error)?;
        dispatches = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
    }
    let completions;
    {
        let mut stmt = conn
            .prepare(
                "SELECT completion.member_id,completion.run_id,completion.task_id,completion.status,
                        completion.error_kind,completion.error_code
                 FROM team_completions completion
                 WHERE completion.team_id=?1 AND (
                   completion.task_id=?2 OR completion.run_id IN (
                   SELECT run.id FROM team_member_runs run
                   WHERE run.team_id=?1 AND run.task_id=?2
                 )
                 )
                 ORDER BY completion.created_at,completion.id",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![team_id.to_string(), task.id.to_string()], |row| {
                Ok(AdmissionCompletion {
                    member_id: row.get(0)?,
                    run_id: row.get(1)?,
                    task_id: row.get(2)?,
                    status: row.get(3)?,
                    error_kind: row.get(4)?,
                    error_code: row.get(5)?,
                })
            })
            .map_err(storage_error)?;
        completions = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
    }
    let tool_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM team_member_tool_calls tool
             JOIN team_member_runs run ON run.id=tool.run_id
             WHERE run.team_id=?1 AND run.task_id=?2",
            params![team_id.to_string(), task.id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage_error)?;

    let task_id_text = task.id.to_string();
    let mut unknown = false;
    if runs.len() != dispatches.len() || runs.len() != completions.len() {
        unknown = true;
    }
    let run_by_id: BTreeMap<&str, &AdmissionRun> =
        runs.iter().map(|run| (run.id.as_str(), run)).collect();
    let dispatch_by_run: BTreeMap<&str, &AdmissionDispatch> = dispatches
        .iter()
        .map(|dispatch| (dispatch.run_id.as_str(), dispatch))
        .collect();
    let completion_by_run: BTreeMap<&str, &AdmissionCompletion> = completions
        .iter()
        .map(|completion| (completion.run_id.as_str(), completion))
        .collect();
    for run in &runs {
        let Some(dispatch) = dispatch_by_run.get(run.id.as_str()) else {
            unknown = true;
            continue;
        };
        if dispatch.member_id != run.member_id
            || dispatch.attempt != run.attempt
            || dispatch.status != "failed"
            || dispatch.task_id != task_id_text
            || run.task_id.as_deref() != Some(task_id_text.as_str())
            || run.dispatch_id.as_deref() != Some(dispatch.id.as_str())
        {
            unknown = true;
        }
        let Some(completion) = completion_by_run.get(run.id.as_str()) else {
            unknown = true;
            continue;
        };
        if completion.member_id != run.member_id
            || completion.task_id.as_deref() != Some(task_id_text.as_str())
            || completion.status != "failed"
        {
            unknown = true;
        }
        if run.status != "failed"
            || run.finished_at.is_none()
            || run.late_outcome.is_some()
            || run.late_at.is_some()
            || (run.tools == 0 && !run.has_confirmed_rejection(completion))
        {
            unknown = true;
        }
    }
    for dispatch in &dispatches {
        let Some(run) = run_by_id.get(dispatch.run_id.as_str()) else {
            unknown = true;
            continue;
        };
        if dispatch.member_id != run.member_id
            || dispatch.attempt != run.attempt
            || dispatch.status != "failed"
            || dispatch.task_id != task_id_text
            || run.task_id.as_deref() != Some(task_id_text.as_str())
            || run.dispatch_id.as_deref() != Some(dispatch.id.as_str())
        {
            unknown = true;
        }
    }
    for completion in &completions {
        let Some(run) = run_by_id.get(completion.run_id.as_str()) else {
            unknown = true;
            continue;
        };
        if completion.member_id != run.member_id
            || completion.task_id.as_deref() != Some(task_id_text.as_str())
            || completion.status != "failed"
        {
            unknown = true;
        }
    }
    let mut attempts: Vec<i64> = dispatches.iter().map(|dispatch| dispatch.attempt).collect();
    attempts.sort_unstable();
    let expected: Vec<i64> = (1..=i64::try_from(dispatches.len()).unwrap_or(i64::MAX)).collect();
    if attempts != expected {
        unknown = true;
    }

    if unknown {
        push_reason(&mut reasons, "unknown_or_incomplete");
    }
    if runs.iter().any(|run| run.tools != 0) || tool_rows != 0 {
        push_reason(&mut reasons, "tools_history");
    }
    let stored_input = task_input(&task.subject, &task.description);
    let effective_input = task_input(effective.subject, effective.description);
    if stored_input != effective_input
        || runs
            .iter()
            .any(|run| run.input != stored_input || run.input != effective_input)
    {
        push_reason(&mut reasons, "input_changed");
    }
    if task.assignment_mode != ASSIGNMENT_MODE_AUTO
        || effective.assignment_mode != ASSIGNMENT_MODE_AUTO
    {
        push_reason(&mut reasons, "policy_changed");
    }
    if task.tools || effective.tools {
        push_reason(&mut reasons, "tools_history");
    }
    if task.write_scopes != effective.write_scopes {
        push_reason(&mut reasons, "policy_changed");
    }
    if effective.owner_member_id.is_some() {
        push_reason(&mut reasons, "owner_present");
    }
    if dispatches.len() >= usize::try_from(MAX_TASK_ATTEMPTS).unwrap_or(usize::MAX) {
        push_reason(&mut reasons, "attempt_limit");
    }
    Ok(reasons)
}

fn board_entry_row(row: &Row<'_>) -> rusqlite::Result<BoardEntry> {
    Ok(BoardEntry {
        id: uuid_column(row, 0)?,
        team_id: uuid_column(row, 1)?,
        key: row.get(2)?,
        text: row.get(3)?,
        relative_link: row.get(4)?,
        revision: row.get(5)?,
        created_by: optional_uuid_column(row, 6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn board_lock_row(row: &Row<'_>) -> rusqlite::Result<BoardLock> {
    Ok(BoardLock {
        team_id: uuid_column(row, 0)?,
        key: row.get(1)?,
        mode: row.get(2)?,
        lock_token: uuid_column(row, 3)?,
        owner_member_id: optional_uuid_column(row, 4)?,
        expires_at: row.get(5)?,
        created_at: row.get(6)?,
    })
}

fn board_history_row(row: &Row<'_>) -> rusqlite::Result<BoardHistoryEntry> {
    Ok(BoardHistoryEntry {
        id: uuid_column(row, 0)?,
        team_id: uuid_column(row, 1)?,
        key: row.get(2)?,
        revision: row.get(3)?,
        text: row.get(4)?,
        relative_link: row.get(5)?,
        actor_member_id: optional_uuid_column(row, 6)?,
        operation: row.get(7)?,
        created_at: row.get(8)?,
    })
}

fn completion_row(row: &Row<'_>) -> rusqlite::Result<CompletionView> {
    Ok(CompletionView {
        id: uuid_column(row, 0)?,
        member_id: uuid_column(row, 1)?,
        run_id: uuid_column(row, 2)?,
        task_id: optional_uuid_column(row, 3)?,
        status: row.get(4)?,
        summary: row.get(5)?,
        error_kind: row.get(6)?,
        error_code: row.get(7)?,
        created_at: row.get(8)?,
        notice_input_id: optional_uuid_column(row, 9)?,
    })
}

fn member_step_row(row: &Row<'_>) -> rusqlite::Result<MemberStep> {
    let usage_json: Option<String> = row.get(7)?;
    let usage = usage_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    Ok(MemberStep {
        id: uuid_column(row, 0)?,
        team_id: uuid_column(row, 1)?,
        member_id: uuid_column(row, 2)?,
        run_id: uuid_column(row, 3)?,
        step_index: row.get(4)?,
        request_sha256: row.get(5)?,
        finish_reason: row.get(6)?,
        usage,
        error_kind: row.get(8)?,
        error_code: row.get(9)?,
        http_status: row.get(10)?,
        created_at: row.get(11)?,
        completed_at: row.get(12)?,
    })
}

fn member_tool_call_row(row: &Row<'_>) -> rusqlite::Result<MemberToolCall> {
    Ok(MemberToolCall {
        id: uuid_column(row, 0)?,
        team_id: uuid_column(row, 1)?,
        member_id: uuid_column(row, 2)?,
        run_id: uuid_column(row, 3)?,
        step_index: row.get(4)?,
        provider_tool_id: row.get(5)?,
        tool_name: row.get(6)?,
        status: row.get(7)?,
        risk: row.get(8)?,
        effect: row.get(9)?,
        format_error: row.get::<_, i64>(10)? != 0,
        created_at: row.get(11)?,
        started_at: row.get(12)?,
        finished_at: row.get(13)?,
    })
}

fn member_run_row(row: &Row<'_>) -> rusqlite::Result<MemberRun> {
    let selection_json: Option<String> = row.get(7)?;
    let selection = selection_json
        .as_deref()
        .map(decode_business::<ModelSelection>)
        .transpose()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    let usage_json: Option<String> = row.get(11)?;
    let usage = usage_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                11,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    Ok(MemberRun {
        id: uuid_column(row, 0)?,
        team_id: uuid_column(row, 1)?,
        member_id: uuid_column(row, 2)?,
        task_id: optional_uuid_column(row, 3)?,
        dispatch_id: optional_uuid_column(row, 4)?,
        attempt: row.get(5)?,
        status: row.get(6)?,
        selection,
        input: row.get(8)?,
        output: row.get(9)?,
        finish_reason: row.get(10)?,
        usage,
        error_kind: row.get(12)?,
        error_code: row.get(13)?,
        http_status: row.get(14)?,
        tools: row.get::<_, i64>(17)? != 0,
        steps_used: u64::try_from(row.get::<_, i64>(18)?).unwrap_or(0),
        requests_used: u64::try_from(row.get::<_, i64>(19)?).unwrap_or(0),
        tools_used: u64::try_from(row.get::<_, i64>(20)?).unwrap_or(0),
        active_ms: u64::try_from(row.get::<_, i64>(21)?).unwrap_or(0),
        created_at: row.get(15)?,
        finished_at: row.get(16)?,
    })
}

fn member_limits_unavailable() -> RpcError {
    RpcError::new(CONFLICT, "member tool-loop limits are unavailable")
        .with_data(json!({"code":"member_tools_limits_unavailable"}))
}

fn member_budget_error(budget: &str) -> RpcError {
    RpcError::new(CONFLICT, "member tool-loop budget exhausted")
        .with_data(json!({"code":"member_tool_budget_exhausted","budget":budget}))
}

fn member_limits_u64(limits: &Value, key: &str) -> std::result::Result<u64, RpcError> {
    limits
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(member_limits_unavailable)
}

/// Workbench preferences are not part of the runtime settings sealed for a member.
fn validate_member_limits(limits: &Value) -> std::result::Result<String, RpcError> {
    let object = limits
        .as_object()
        .ok_or_else(|| RpcError::invalid_params("member tool-loop limits must be an object"))?;
    let numeric = [
        ("max_steps", 1u64, 10_000u64),
        ("max_tool_calls", 1, 100_000),
        ("max_requests", 1, 100_000),
        ("max_turn_seconds", 1, 604_800),
        ("empty_reply_limit", 1, 100),
        ("model_retry_limit", 0, 10),
        ("approval_timeout_seconds", 1, 2_592_000),
    ];
    let operator_cap = limits
        .get("context_budget_tokens")
        .ok_or_else(member_limits_unavailable)?;
    if !operator_cap.is_null() {
        let value = operator_cap
            .as_u64()
            .ok_or_else(member_limits_unavailable)?;
        if !(1..=16_777_216).contains(&value) {
            return Err(RpcError::invalid_params(
                "member tool-loop limits field context_budget_tokens is out of range",
            ));
        }
    }
    for (key, min, max) in numeric {
        let value = member_limits_u64(limits, key)?;
        if value < min || value > max {
            return Err(RpcError::invalid_params(format!(
                "member tool-loop limits field {key} is out of range"
            )));
        }
    }
    if !object.get("compaction").is_some_and(Value::is_object) {
        return Err(RpcError::invalid_params(
            "member tool-loop limits must contain the frozen compaction settings",
        ));
    }
    let bytes = serde_json::to_vec(limits).map_err(storage_error)?;
    if bytes.len() > MAX_MEMBER_LIMITS_BYTES {
        return Err(RpcError::invalid_params(
            "member tool-loop limits are too large",
        ));
    }
    // Use the same strict settings schema as the member runtime. Unknown fields
    // must not become part of the execution snapshot or its evidence.
    serde_json::from_slice::<crate::runtime::RuntimeSettings>(&bytes)
        .map_err(|_| RpcError::invalid_params("unknown or invalid member runtime settings"))?;
    String::from_utf8(bytes).map_err(|_| RpcError::invalid_params("member limits are not UTF-8"))
}

fn parse_member_limits(stored: Option<String>) -> std::result::Result<Value, RpcError> {
    let stored = stored.ok_or_else(member_limits_unavailable)?;
    let limits: Value = serde_json::from_str(&stored).map_err(|_| member_limits_unavailable())?;
    validate_member_limits(&limits).map_err(|_| member_limits_unavailable())?;
    Ok(limits)
}

fn ensure_member_run_dispatch(
    tx: &Transaction<'_>,
    run: &MemberRun,
    process_epoch: Option<&str>,
) -> std::result::Result<(), RpcError> {
    let Some(dispatch_id) = run.dispatch_id else {
        return Ok(());
    };
    let epoch = process_epoch.ok_or_else(|| {
        RpcError::new(CONFLICT, "member run dispatch epoch is required")
            .with_data(json!({"code":"member_dispatch_epoch_required"}))
    })?;
    if epoch.is_empty() {
        return Err(
            RpcError::new(CONFLICT, "member run dispatch epoch is required")
                .with_data(json!({"code":"member_dispatch_epoch_required"})),
        );
    }
    let stored: Option<(String, String)> = tx
        .query_row(
            "SELECT status,process_epoch FROM team_task_dispatches
             WHERE id=?1 AND run_id=?2 AND team_id=?3 AND member_id=?4",
            params![
                dispatch_id.to_string(),
                run.id.to_string(),
                run.team_id.to_string(),
                run.member_id.to_string()
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(storage_error)?;
    let Some((status, stored_epoch)) = stored else {
        return Err(
            RpcError::new(CONFLICT, "member run dispatch is unavailable")
                .with_data(json!({"code":"member_dispatch_unavailable"})),
        );
    };
    if !matches!(status.as_str(), "dispatched" | "running") || stored_epoch != epoch {
        return Err(
            RpcError::new(CONFLICT, "member run dispatch ownership changed")
                .with_data(json!({"code":"member_dispatch_ownership_changed"})),
        );
    }
    Ok(())
}

fn ensure_member_tool_run_live(
    tx: &Transaction<'_>,
    run: &MemberRun,
    process_epoch: Option<&str>,
) -> std::result::Result<Value, RpcError> {
    if !run.tools {
        return Err(RpcError::new(CONFLICT, "member run does not use tools"));
    }
    let limits_json: Option<String> = tx
        .query_row(
            "SELECT limits_json FROM team_member_runs
             WHERE id=?1 AND team_id=?2 AND member_id=?3 AND status='running'",
            params![
                run.id.to_string(),
                run.team_id.to_string(),
                run.member_id.to_string()
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage_error)?
        .ok_or_else(|| {
            RpcError::new(CONFLICT, "member run is no longer running")
                .with_data(json!({"code":"member_run_not_running"}))
        })?;
    let limits = parse_member_limits(limits_json)?;
    ensure_member_run_dispatch(tx, run, process_epoch)?;
    Ok(limits)
}

impl Storage {
    pub fn team(&self, session: Uuid) -> std::result::Result<Option<Team>, RpcError> {
        self.get_session(session)?;
        self.db
            .query_row(
                "SELECT id,root_session_id,leader_member_id,revision,created_at FROM teams WHERE root_session_id=?1",
                [session.to_string()],
                team_row,
            )
            .optional()
            .map_err(storage_error)
    }

    fn require_team(&self, session: Uuid) -> std::result::Result<Team, RpcError> {
        self.team(session)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "team is not created for this session"))
    }

    /// Teams are lazy. The stable leader row is inserted with the team in one
    /// transaction; a session never gets a second team.
    pub fn ensure_team(&mut self, session: Uuid) -> std::result::Result<Team, RpcError> {
        self.require_active(session)?;
        if let Some(team) = self.team(session)? {
            return Ok(team);
        }
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            let team_id = Uuid::new_v4();
            let leader_id = Uuid::new_v4();
            let created_at = now_timestamp();
            tx.execute(
                "INSERT INTO teams(id,root_session_id,leader_member_id,revision,created_at) VALUES (?1,?2,?3,0,?4)",
                params![team_id.to_string(), session.to_string(), leader_id.to_string(), created_at],
            )
            .map_err(storage_error)?;
            tx.execute(
                "INSERT INTO team_members(id,team_id,name,role,model_selection_json,status,context,revision,created_at,updated_at)
                 VALUES (?1,?2,'leader','leader',NULL,'active','',0,?3,?3)",
                params![leader_id.to_string(), team_id.to_string(), created_at],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(Team {
                id: team_id,
                root_session_id: session,
                leader_member_id: leader_id,
                revision: 0,
                created_at,
            })
        })();
        self.business_result(result)
    }

    fn member_in_team(
        &self,
        team_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<Option<TeamMember>, RpcError> {
        self.db
            .query_row(
                "SELECT id,team_id,name,role,model_selection_json,status,context,revision,created_at,updated_at,thinking_level
                 FROM team_members WHERE id=?1 AND team_id=?2",
                params![member_id.to_string(), team_id.to_string()],
                member_row,
            )
            .optional()
            .map_err(storage_error)
    }

    pub fn member(
        &self,
        session: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<TeamMember, RpcError> {
        let team = self.require_team(session)?;
        self.member_in_team(team.id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "team member not found"))
    }

    pub fn members(&self, session: Uuid) -> std::result::Result<Vec<TeamMember>, RpcError> {
        self.get_session(session)?;
        let Some(team) = self.team(session)? else {
            return Ok(Vec::new());
        };
        let mut stmt = self
            .db
            .prepare(
                "SELECT id,team_id,name,role,model_selection_json,status,context,revision,created_at,updated_at,thinking_level
                 FROM team_members WHERE team_id=?1
                 ORDER BY CASE role WHEN 'leader' THEN 0 ELSE 1 END, created_at, rowid",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map([team.id.to_string()], member_row)
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    pub fn create_member(
        &mut self,
        session: Uuid,
        name: &str,
        model_selection: Option<&ModelSelection>,
        context: &str,
    ) -> std::result::Result<TeamMember, RpcError> {
        self.create_member_with_options(
            session,
            name,
            model_selection,
            None,
            context,
            MAX_TEAM_MEMBERS,
        )
    }

    pub fn create_member_with_options(
        &mut self,
        session: Uuid,
        name: &str,
        model_selection: Option<&ModelSelection>,
        thinking_level: Option<&str>,
        context: &str,
        max_active_workers: usize,
    ) -> std::result::Result<TeamMember, RpcError> {
        if !valid_member_name(name) {
            return Err(RpcError::invalid_params(
                "member name must be 1..64 trimmed printable bytes and may not be reserved",
            ));
        }
        if !valid_member_context(context) {
            return Err(RpcError::invalid_params(
                "member context is too large or contains unsupported control characters",
            ));
        }
        if let Some(selection) = model_selection {
            validate_selection(selection)?;
        }
        if let Some(level) = thinking_level
            && !crate::team::valid_thinking_level(level)
        {
            return Err(RpcError::invalid_params(
                "member thinking_level must be 1..64 trimmed printable bytes",
            ));
        }
        let limit = max_active_workers.clamp(1, MAX_TEAM_MEMBERS);
        self.require_active(session)?;
        let team = self.ensure_team(session)?;
        let existing = self.members(session)?;
        let active_workers = existing
            .iter()
            .filter(|member| {
                member.role == MEMBER_ROLE_MEMBER && member.status == MEMBER_STATUS_ACTIVE
            })
            .count();
        if active_workers >= limit {
            return Err(
                RpcError::new(CONFLICT, "team member limit reached").with_data(json!({
                    "code": "team_member_limit_reached",
                    "active_workers": active_workers,
                    "max_team_members": limit,
                })),
            );
        }
        if existing
            .iter()
            .any(|member| member.status == MEMBER_STATUS_ACTIVE && member.name == name)
        {
            return Err(RpcError::new(CONFLICT, "team member name already exists"));
        }
        let selection_json = model_selection
            .map(|selection| serde_json::to_string(selection).map_err(storage_error))
            .transpose()?;
        let id = Uuid::new_v4();
        let now = now_timestamp();
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            tx.execute(
                "INSERT INTO team_members(id,team_id,name,role,model_selection_json,thinking_level,status,context,revision,created_at,updated_at)
                 VALUES (?1,?2,?3,'member',?4,?5,'active',?6,0,?7,?7)",
                params![
                    id.to_string(),
                    team.id.to_string(),
                    name,
                    selection_json,
                    thinking_level,
                    context,
                    now
                ],
            )
            .map_err(storage_error)?;
            tx.execute(
                "UPDATE teams SET revision=revision+1 WHERE id=?1",
                [team.id.to_string()],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            self.member_in_team(team.id, id)?
                .ok_or_else(|| storage_error(TEAM_SCHEMA))
        })();
        self.business_result(result)
    }

    /// Archive and cancel an idle child member, freeing its active quota and
    /// name while preserving its historical messages and runs for read-only
    /// observation. Busy members are rejected atomically.
    pub fn archive_idle_member(
        &mut self,
        session: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<TeamMember, RpcError> {
        self.require_active(session)?;
        let team = self.require_team(session)?;
        let now = now_timestamp();
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let current: Option<(String, String)> = tx
                .query_row(
                    "SELECT role,status FROM team_members WHERE id=?1 AND team_id=?2",
                    params![member_id.to_string(), team.id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(storage_error)?;
            let Some((role, status)) = current else {
                return Err(RpcError::new(NOT_FOUND, "team member not found"));
            };
            if role == MEMBER_ROLE_LEADER {
                return Err(
                    RpcError::new(CONFLICT, "the team leader cannot be archived")
                        .with_data(json!({"code": "team_leader_protected"})),
                );
            }
            if status == MEMBER_STATUS_STOPPED {
                return Err(RpcError::new(CONFLICT, "team member is already archived")
                    .with_data(json!({"code": "team_member_already_archived"})));
            }
            let busy: i64 = tx
                .query_row(
                    "SELECT (
                        EXISTS(SELECT 1 FROM team_member_runs
                               WHERE team_id=?1 AND member_id=?2 AND status='running')
                        OR EXISTS(SELECT 1 FROM team_task_dispatches
                                  WHERE team_id=?1 AND member_id=?2 AND status IN ('dispatched','running'))
                        OR EXISTS(SELECT 1 FROM team_tasks
                                  WHERE team_id=?1 AND owner_member_id=?2 AND status='in_progress')
                        OR EXISTS(SELECT 1 FROM team_member_deliveries d
                                  JOIN team_messages m ON m.id=d.message_id
                                  WHERE m.team_id=?1 AND m.member_id=?2
                                    AND m.recipient_member_id=m.member_id
                                    AND d.run_id IS NULL AND d.injected_at IS NULL)
                     )",
                    params![team.id.to_string(), member_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if busy != 0 {
                return Err(RpcError::new(CONFLICT, "cannot archive a busy team member")
                    .with_data(json!({"code": "team_member_busy", "member_id": member_id})));
            }
            tx.execute(
                "UPDATE team_members SET status='stopped',revision=revision+1,updated_at=?1
                 WHERE id=?2 AND team_id=?3",
                params![now, member_id.to_string(), team.id.to_string()],
            )
            .map_err(storage_error)?;
            tx.execute(
                "UPDATE teams SET revision=revision+1 WHERE id=?1",
                [team.id.to_string()],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            self.member_in_team(team.id, member_id)?
                .ok_or_else(|| storage_error(TEAM_SCHEMA))
        })();
        self.business_result(result)
    }

    /// Snapshot member IDs that are currently busy (running, dispatched, owning
    /// an in_progress task, or holding a pending undelivered wake message).
    pub fn busy_member_ids(&self, session: Uuid) -> std::result::Result<BTreeSet<Uuid>, RpcError> {
        self.get_session(session)?;
        let Some(team) = self.team(session)? else {
            return Ok(BTreeSet::new());
        };
        let mut stmt = self
            .db
            .prepare(
                "SELECT member_id FROM team_member_runs WHERE team_id=?1 AND status='running'
                 UNION
                 SELECT member_id FROM team_task_dispatches WHERE team_id=?1 AND status IN ('dispatched','running')
                 UNION
                 SELECT owner_member_id FROM team_tasks WHERE team_id=?1 AND status='in_progress' AND owner_member_id IS NOT NULL
                 UNION
                 SELECT m.member_id FROM team_member_deliveries d
                 JOIN team_messages m ON m.id=d.message_id
                 WHERE m.team_id=?1 AND m.member_id IS NOT NULL AND m.recipient_member_id=m.member_id
                   AND d.run_id IS NULL AND d.injected_at IS NULL",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map([team.id.to_string()], |row| uuid_column(row, 0))
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<BTreeSet<_>>>()
            .map_err(storage_error)
    }

    pub fn stop_member(
        &mut self,
        session: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<TeamMember, RpcError> {
        self.stop_member_with_change(session, member_id)
            .map(|(member, _)| member)
    }

    /// Return whether stopping changed durable team state, for post-commit hints.
    pub(crate) fn stop_member_with_change(
        &mut self,
        session: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<(TeamMember, bool), RpcError> {
        self.require_active(session)?;
        let team = self.require_team(session)?;
        let member = self
            .member_in_team(team.id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "team member not found"))?;
        if member.role == MEMBER_ROLE_LEADER {
            return Err(RpcError::new(CONFLICT, "the team leader cannot be stopped"));
        }
        let now = now_timestamp();
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let current: Option<(String, String)> = tx
                .query_row(
                    "SELECT role,status FROM team_members WHERE id=?1 AND team_id=?2",
                    params![member_id.to_string(), team.id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(storage_error)?;
            let Some((role, current_status)) = current else {
                return Err(RpcError::new(NOT_FOUND, "team member not found"));
            };
            if role == MEMBER_ROLE_LEADER {
                return Err(RpcError::new(CONFLICT, "the team leader cannot be stopped"));
            }
            let mut runs = Vec::new();
            {
                let mut stmt = tx
                    .prepare(
                        "SELECT id,task_id,dispatch_id,status,user_message_id,
                                tools,created_at,active_ms
                         FROM team_member_runs
                         WHERE team_id=?1 AND member_id=?2
                         ORDER BY created_at,id",
                    )
                    .map_err(storage_error)?;
                let rows = stmt
                    .query_map(params![team.id.to_string(), member_id.to_string()], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, String>(6)?,
                            row.get::<_, i64>(7)?,
                        ))
                    })
                    .map_err(storage_error)?;
                for row in rows {
                    runs.push(row.map_err(storage_error)?);
                }
            }
            let mut active_dispatches = Vec::new();
            {
                let mut stmt = tx
                    .prepare(
                        "SELECT id,run_id FROM team_task_dispatches
                         WHERE team_id=?1 AND member_id=?2
                           AND status IN ('dispatched','running')",
                    )
                    .map_err(storage_error)?;
                let rows = stmt
                    .query_map(params![team.id.to_string(), member_id.to_string()], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(storage_error)?;
                for row in rows {
                    active_dispatches.push(row.map_err(storage_error)?);
                }
            }
            let running_run_ids: BTreeSet<&str> = runs
                .iter()
                .filter(|run| run.3 == "running")
                .map(|run| run.0.as_str())
                .collect();
            for (dispatch_id, run_id) in &active_dispatches {
                if !running_run_ids.contains(run_id.as_str()) {
                    return Err(RpcError::new(CONFLICT, "team stop state is inconsistent")
                        .with_data(json!({
                            "code":"team_recovery_inconsistent",
                            "dispatch_id":dispatch_id,
                        })));
                }
            }
            for (
                run_id,
                task_id,
                dispatch_id,
                status,
                user_message_id,
                tools,
                created_at,
                current_active_ms,
            ) in &runs
            {
                if status != "running" {
                    continue;
                }
                match (task_id.as_deref(), dispatch_id.as_deref()) {
                    (None, None) => {}
                    (Some(task_id), Some(dispatch_id)) => {
                        let changed = tx
                            .execute(
                                "UPDATE team_task_dispatches SET status='cancelled',finished_at=?1,
                                 updated_at=?1
                                 WHERE id=?2 AND team_id=?3 AND member_id=?4 AND run_id=?5
                                   AND status IN ('dispatched','running')",
                                params![
                                    now,
                                    dispatch_id,
                                    team.id.to_string(),
                                    member_id.to_string(),
                                    run_id
                                ],
                            )
                            .map_err(storage_error)?;
                        if changed != 1 {
                            return Err(RpcError::new(CONFLICT, "team stop state is inconsistent")
                                .with_data(json!({
                                    "code":"team_recovery_inconsistent",
                                    "dispatch_id":dispatch_id,
                                })));
                        }
                        Self::block_interrupted_task(
                            &tx,
                            &now,
                            task_id,
                            &team.id.to_string(),
                            &member_id.to_string(),
                        )
                        .map_err(storage_error)?;
                    }
                    (Some(task_id), None) => {
                        Self::block_interrupted_task(
                            &tx,
                            &now,
                            task_id,
                            &team.id.to_string(),
                            &member_id.to_string(),
                        )
                        .map_err(storage_error)?;
                    }
                    (None, Some(_)) => {
                        return Err(RpcError::new(CONFLICT, "team stop state is inconsistent")
                            .with_data(json!({
                                "code":"team_recovery_inconsistent",
                                "run_id":run_id,
                            })));
                    }
                }
                let active_ms = if *tools == 1 {
                    active_ms_at(
                        created_at,
                        &now,
                        u64::try_from(*current_active_ms).unwrap_or(0),
                    )
                } else {
                    0
                };
                let changed = tx
                    .execute(
                        "UPDATE team_member_runs SET status='failed',error_kind='cancelled',
                         error_code='member_stopped',finished_at=?1,active_ms=?2
                         WHERE id=?3 AND team_id=?4 AND member_id=?5 AND status='running'",
                        params![
                            now,
                            i64::try_from(active_ms).unwrap_or(i64::MAX),
                            run_id,
                            team.id.to_string(),
                            member_id.to_string()
                        ],
                    )
                    .map_err(storage_error)?;
                if changed != 1 {
                    return Err(RpcError::new(CONFLICT, "team stop state is inconsistent")
                        .with_data(json!({
                            "code":"team_recovery_inconsistent",
                            "run_id":run_id,
                        })));
                }
                tx.execute(
                    "UPDATE team_messages SET status='failed'
                     WHERE id=?1 AND status='pending'",
                    [user_message_id],
                )
                .map_err(storage_error)?;
                if *tools == 1 {
                    insert_missing_tool_evidence(
                        &tx,
                        run_id,
                        &team.id.to_string(),
                        &member_id.to_string(),
                        &now,
                    )
                    .map_err(storage_error)?;
                    settle_unfinished_tool_evidence(&tx, run_id, &now).map_err(storage_error)?;
                }
                tx.execute(
                    "INSERT INTO team_completions(id,team_id,member_id,run_id,task_id,status,summary,error_kind,error_code,created_at)
                     VALUES (?1,?2,?3,?4,?5,'stopped','member stopped','cancelled','member_stopped',?6)
                     ON CONFLICT(member_id,run_id) DO NOTHING",
                    params![
                        Uuid::new_v4().to_string(),
                        team.id.to_string(),
                        member_id.to_string(),
                        run_id,
                        task_id,
                        now
                    ],
                )
                .map_err(storage_error)?;
            }
            let mut claim_report = TeamRecoveryReport::default();
            Self::release_claim_only_tasks(
                &tx,
                &now,
                &mut claim_report,
                Some((team.id, member_id)),
            )?;
            let locks_removed = tx
                .execute(
                    "DELETE FROM board_locks WHERE team_id=?1 AND owner_member_id=?2",
                    params![team.id.to_string(), member_id.to_string()],
                )
                .map_err(storage_error)?;
            let cancelled_deliveries = tx
                .execute(
                    "UPDATE team_messages SET status='failed'
                 WHERE team_id=?1 AND member_id=?2 AND status='delivered'
                   AND id IN (SELECT message_id FROM team_member_deliveries WHERE injected_at IS NULL)",
                    params![team.id.to_string(), member_id.to_string()],
                )
                .map_err(storage_error)?;
            let member_changed = current_status != MEMBER_STATUS_STOPPED;
            if member_changed {
                tx.execute(
                    "UPDATE team_members SET status='stopped',revision=revision+1,updated_at=?1
                     WHERE id=?2 AND team_id=?3",
                    params![now, member_id.to_string(), team.id.to_string()],
                )
                .map_err(storage_error)?;
            }
            let changed = member_changed
                || cancelled_deliveries != 0
                || locks_removed != 0
                || !running_run_ids.is_empty()
                || claim_report.released_claims != 0;
            if changed {
                tx.execute(
                    "UPDATE teams SET revision=revision+1 WHERE id=?1",
                    [team.id.to_string()],
                )
                .map_err(storage_error)?;
            }
            tx.commit().map_err(storage_error)?;
            self.member_in_team(team.id, member_id)?
                .map(|member| (member, changed))
                .ok_or_else(|| storage_error(TEAM_SCHEMA))
        })();
        self.business_result(result)
    }

    /// Best-effort task CAS for an interrupted task-linked auto dispatch. Only
    /// the row still owned by the member in `in_progress` moves to
    /// blocked-for-review; an externally changed row keeps its status, owner,
    /// revision and updated_at, and the interruption finalize still succeeds.
    fn block_interrupted_task(
        tx: &rusqlite::Transaction<'_>,
        now: &str,
        task_id: &str,
        team_id: &str,
        member_id: &str,
    ) -> rusqlite::Result<()> {
        tx.execute(
            "UPDATE team_tasks SET status='blocked',owner_member_id=NULL,
             revision=revision+1,updated_at=?1
             WHERE id=?2 AND team_id=?3 AND status='in_progress'
               AND owner_member_id=?4",
            params![now, task_id, team_id, member_id],
        )?;
        Self::prune_task_claim(tx, task_id, team_id)
    }

    /// Delete one claim marker unless the stored task is still the same live
    /// in_progress claim. Called after every task write so a completed, blocked,
    /// cancelled, released or re-owned row can never be recovered as a claim.
    fn prune_task_claim(
        tx: &rusqlite::Transaction<'_>,
        task_id: &str,
        team_id: &str,
    ) -> rusqlite::Result<()> {
        tx.execute(
            "DELETE FROM team_task_claims
             WHERE task_id=?1 AND team_id=?2
               AND NOT EXISTS(
                   SELECT 1 FROM team_tasks task
                   WHERE task.id=?1 AND task.team_id=?2
                     AND task.status='in_progress'
                     AND task.owner_member_id=team_task_claims.member_id
               )",
            params![task_id, team_id],
        )?;
        Ok(())
    }

    /// Record the durable proof that claim_next/claim_task created this
    /// in_progress+owner row. Overwriting a stale marker is safe because the
    /// claim CAS just proved the row is pending, unowned and history-free.
    fn record_task_claim(
        tx: &rusqlite::Transaction<'_>,
        task_id: &str,
        team_id: &str,
        member_id: &str,
        claimed_at: &str,
    ) -> rusqlite::Result<()> {
        tx.execute(
            "INSERT INTO team_task_claims(task_id,team_id,member_id,claimed_at)
             VALUES (?1,?2,?3,?4)
             ON CONFLICT(task_id) DO UPDATE SET
                 team_id=excluded.team_id,
                 member_id=excluded.member_id,
                 claimed_at=excluded.claimed_at",
            params![task_id, team_id, member_id, claimed_at],
        )?;
        Ok(())
    }

    /// Defensive cleanup for markers written by an older or interrupted build.
    /// It never changes a task; it only drops a marker that no longer matches a
    /// live in_progress+owner row.
    fn prune_stale_task_claims(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<usize> {
        tx.execute(
            "DELETE FROM team_task_claims
             WHERE NOT EXISTS(
                 SELECT 1 FROM team_tasks task
                 WHERE task.id=team_task_claims.task_id
                   AND task.team_id=team_task_claims.team_id
                   AND task.status='in_progress'
                   AND task.owner_member_id=team_task_claims.member_id
             )",
            [],
        )
    }

    /// Release only claim-only orphans: an in_progress+owner row whose durable
    /// claim marker still matches and that has no member run or dispatch row of
    /// any status. A legitimate operator reservation (task.save to
    /// in_progress+owner, then member.invoke) never has a marker, and rows with
    /// execution evidence were already handled by the run/dispatch paths above,
    /// so neither can reach this loop. Every write is idempotent: a second
    /// startup pass finds no matching row and reports zero releases. A member
    /// stop supplies a scope and never prunes or releases another member's claims.
    fn release_claim_only_tasks(
        tx: &rusqlite::Transaction<'_>,
        now: &str,
        report: &mut TeamRecoveryReport,
        stopped_member: Option<(Uuid, Uuid)>,
    ) -> std::result::Result<(), RpcError> {
        if stopped_member.is_none() {
            Self::prune_stale_task_claims(tx).map_err(storage_error)?;
        }
        let scope_team = stopped_member.map(|(team, _)| team.to_string());
        let scope_member = stopped_member.map(|(_, member)| member.to_string());
        let candidates: Vec<(String, String, String, i64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT task.id,task.team_id,task.owner_member_id,task.revision
                     FROM team_tasks task
                     JOIN team_task_claims claim
                       ON claim.task_id=task.id AND claim.team_id=task.team_id
                      AND claim.member_id=task.owner_member_id
                     WHERE task.status='in_progress' AND task.owner_member_id IS NOT NULL
                       AND (?1 IS NULL OR (task.team_id=?1 AND task.owner_member_id=?2))
                       AND NOT EXISTS(SELECT 1 FROM team_member_runs run WHERE run.task_id=task.id)
                       AND NOT EXISTS(
                           SELECT 1 FROM team_task_dispatches dispatch
                           WHERE dispatch.task_id=task.id
                       )
                     ORDER BY task.created_at,task.id",
                )
                .map_err(storage_error)?;
            let rows = stmt
                .query_map(params![scope_team, scope_member], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .map_err(storage_error)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?
        };
        for (task_id, team_id, member_id, revision) in candidates {
            let changed = tx
                .execute(
                    "UPDATE team_tasks SET status='pending',owner_member_id=NULL,
                     revision=revision+1,updated_at=?1
                     WHERE id=?2 AND team_id=?3 AND status='in_progress'
                       AND owner_member_id=?4 AND revision=?5",
                    params![now, task_id, team_id, member_id, revision],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Err(
                    RpcError::new(CONFLICT, "team recovery state is inconsistent").with_data(
                        json!({
                            "code":"team_recovery_inconsistent",
                            "task_id":task_id,
                        }),
                    ),
                );
            }
            let deleted = tx
                .execute(
                    "DELETE FROM team_task_claims
                     WHERE task_id=?1 AND team_id=?2 AND member_id=?3",
                    params![task_id, team_id, member_id],
                )
                .map_err(storage_error)?;
            if deleted != 1 {
                return Err(
                    RpcError::new(CONFLICT, "team recovery state is inconsistent").with_data(
                        json!({
                            "code":"team_recovery_inconsistent",
                            "task_id":task_id,
                        }),
                    ),
                );
            }
            tx.execute(
                "UPDATE teams SET revision=revision+1 WHERE id=?1",
                [team_id.clone()],
            )
            .map_err(storage_error)?;
            // Durable system event: the row is back in the manual queue, and an
            // operator can see why without a fabricated run, dispatch or
            // completion. No task content is copied into the message.
            let cause = if stopped_member.is_some() {
                "member stop"
            } else {
                "startup recovery"
            };
            let content = format!(
                "task {task_id} was returned to pending by {cause}: an interrupted manual claim had no run or dispatch"
            );
            tx.execute(
                "INSERT INTO team_messages(id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at)
                 VALUES (?1,?2,?3,NULL,NULL,'system',?4,'delivered',?5)",
                params![
                    Uuid::new_v4().to_string(),
                    team_id,
                    member_id,
                    content,
                    now
                ],
            )
            .map_err(storage_error)?;
            report.released_claims = report.released_claims.saturating_add(1);
        }
        Ok(())
    }

    pub fn send_message(
        &mut self,
        session: Uuid,
        sender_member_id: Option<Uuid>,
        recipient_member_id: Option<Uuid>,
        content: &str,
    ) -> std::result::Result<TeamMessage, RpcError> {
        self.send_message_with_operation(
            session,
            sender_member_id,
            recipient_member_id,
            content,
            None,
        )
        .map(|outcome| outcome.message)
    }

    /// Leader-directed sends require an operation id; the same key atomically
    /// deduplicates message+input and never creates a second wake.
    pub fn send_message_with_operation(
        &mut self,
        session: Uuid,
        sender_member_id: Option<Uuid>,
        recipient_member_id: Option<Uuid>,
        content: &str,
        operation_id: Option<Uuid>,
    ) -> std::result::Result<SendMessageOutcome, RpcError> {
        if !valid_message(content) {
            return Err(RpcError::invalid_params(
                "team message must be nonblank and at most 32 KiB",
            ));
        }
        if recipient_member_id.is_none() {
            return Err(RpcError::invalid_params(
                "team message requires a recipient",
            ));
        }
        if sender_member_id.is_some() && sender_member_id == recipient_member_id {
            return Err(RpcError::invalid_params(
                "team message sender and recipient must differ",
            ));
        }
        if operation_id.is_some_and(|operation| operation.is_nil()) {
            return Err(RpcError::invalid_params(
                "team message operation_id must be a nonnil UUID",
            ));
        }
        self.require_active(session)?;
        let team = self.require_team(session)?;
        let sender = sender_member_id
            .map(|sender| {
                self.member_in_team(team.id, sender)?
                    .ok_or_else(|| RpcError::new(NOT_FOUND, "sender member not found"))
            })
            .transpose()?;
        let recipient = recipient_member_id
            .map(|recipient| {
                self.member_in_team(team.id, recipient)?
                    .ok_or_else(|| RpcError::new(NOT_FOUND, "recipient member not found"))
            })
            .transpose()?;
        let leader_directed = match (
            sender.as_ref().map(|member| member.role.as_str()),
            recipient.as_ref().map(|member| member.role.as_str()),
        ) {
            (Some(MEMBER_ROLE_MEMBER), Some(MEMBER_ROLE_LEADER)) => true,
            (None | Some(MEMBER_ROLE_LEADER), Some(MEMBER_ROLE_MEMBER)) => false,
            _ => {
                return Err(RpcError::invalid_params(
                    "team messages must go between a leader and a member",
                )
                .with_data(json!({"code":"team_message_direction_invalid"})));
            }
        };
        if leader_directed && operation_id.is_none() {
            return Err(RpcError::invalid_params(
                "leader-directed team messages require operation_id",
            ));
        }
        let operation = operation_id.unwrap_or_else(Uuid::new_v4);
        let member_id = recipient_member_id;
        let role = if leader_directed { "assistant" } else { "user" };
        let team_id = team.id;
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let existing_message: Option<TeamMessage> = tx
                .query_row(
                    "SELECT id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at
                     FROM team_messages WHERE id=?1",
                    [operation.to_string()],
                    message_row,
                )
                .optional()
                .map_err(storage_error)?;
            let existing_input: Option<InputRecord> = tx
                .query_row(
                    "SELECT id,session_id,operation_id,content,created_at,consumed_by,origin,images_json FROM inputs WHERE operation_id=?1",
                    [operation.to_string()],
                    input_row,
                )
                .optional()
                .map_err(storage_error)?;
            let used_elsewhere: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM business_audits WHERE operation_id=?1
                       UNION ALL SELECT 1 FROM verification_aliases WHERE operation_id=?1
                       UNION ALL SELECT 1 FROM operations WHERE operation_id=?1)",
                    [operation.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if let Some(message) = existing_message {
                let matches = message.team_id == team_id
                    && message.member_id == member_id
                    && message.sender_member_id == sender_member_id
                    && message.recipient_member_id == recipient_member_id
                    && (message.role == role
                        || (!leader_directed
                            && sender_member_id.is_some()
                            && message.role == "assistant"))
                    && message.content == content
                    && matches!(message.status.as_str(), "delivered" | "failed");
                if !matches {
                    return Err(team_message_operation_reused());
                }
                if leader_directed {
                    let Some(input) = existing_input else {
                        return Err(team_message_operation_reused());
                    };
                    if input.id != message.id
                        || input.session_id != session
                        || input.operation_id != operation
                        || input.content != content
                        || input.created_at != message.created_at
                        || input.origin != InputOrigin::TeamMessage
                    {
                        return Err(team_message_operation_reused());
                    }
                    return Ok(SendMessageOutcome {
                        message,
                        leader_directed: true,
                        inserted: false,
                    });
                }
                if existing_input.is_some() || used_elsewhere != 0 {
                    return Err(team_message_operation_reused());
                }
                return Ok(SendMessageOutcome {
                    message,
                    leader_directed: false,
                    inserted: false,
                });
            }
            // Only new sends acquire an identity. A legacy message remains
            // retryable even if an older installation admitted a same-ID job.
            let job_reserved: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM background_jobs WHERE id=?1)",
                    [operation.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if existing_input.is_some() || used_elsewhere != 0 || job_reserved {
                return Err(team_message_operation_reused());
            }
            let message = TeamMessage {
                id: operation,
                team_id,
                member_id,
                sender_member_id,
                recipient_member_id,
                role: role.into(),
                content: content.into(),
                status: "delivered".into(),
                created_at: now_timestamp(),
            };
            tx.execute(
                "INSERT INTO team_messages(id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    message.id.to_string(),
                    message.team_id.to_string(),
                    message.member_id.map(|id| id.to_string()),
                    message.sender_member_id.map(|id| id.to_string()),
                    message.recipient_member_id.map(|id| id.to_string()),
                    message.role,
                    message.content,
                    message.status,
                    message.created_at
                ],
            )
            .map_err(storage_error)?;
            if leader_directed {
                tx.execute(
                    "INSERT INTO inputs(id,session_id,operation_id,content,created_at,consumed_by,origin)
                     VALUES (?1,?2,?3,?4,?5,NULL,'team_message')",
                    params![
                        message.id.to_string(),
                        session.to_string(),
                        operation.to_string(),
                        content,
                        message.created_at
                    ],
                )
                .map_err(storage_error)?;
                Self::record_stopped_team_leader_wake(&tx, session, message.id)?;
            } else {
                Self::queue_member_delivery(&tx, message.id).map_err(storage_error)?;
            }
            tx.commit().map_err(storage_error)?;
            Ok(SendMessageOutcome {
                message,
                leader_directed,
                inserted: true,
            })
        })();
        self.business_result(result)
    }

    pub(crate) fn send_leader_message_from_main(
        &mut self,
        session: Uuid,
        member_id: Uuid,
        content: &str,
        operation: Uuid,
    ) -> std::result::Result<SendMessageOutcome, RpcError> {
        if !self.team_mode(session)? {
            return Err(RpcError::new(CONFLICT, "team communication is disabled"));
        }
        let team = self.require_team(session)?;
        self.send_message_with_operation(
            session,
            Some(team.leader_member_id),
            Some(member_id),
            content,
            Some(operation),
        )
    }

    pub(crate) fn send_member_message_from_run(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        content: &str,
        operation: Uuid,
    ) -> std::result::Result<SendMessageOutcome, RpcError> {
        if !self.team_mode(session)? {
            return Err(RpcError::new(CONFLICT, "team communication is disabled"));
        }
        let controls = self.controls(session)?;
        let team = self.require_team(session)?;
        if controls.needs_review
            || controls.budget_exhausted
            || self
                .run_by_id(session, run_id, member_id)?
                .is_none_or(|run| run.status != "running")
            || self
                .member_in_team(team.id, member_id)?
                .is_none_or(|member| {
                    member.role != MEMBER_ROLE_MEMBER || member.status != MEMBER_STATUS_ACTIVE
                })
        {
            return Err(RpcError::new(CONFLICT, "member cannot send from this run"));
        }
        self.send_message_with_operation(
            session,
            Some(member_id),
            Some(team.leader_member_id),
            content,
            Some(operation),
        )
    }

    /// Read the exact frozen team-message source for an already committed
    /// leader-directed input. The runtime re-validates every binding before it
    /// renders or replays that input.
    pub fn team_message_source(
        &self,
        session: Uuid,
        message_id: Uuid,
    ) -> std::result::Result<TeamMessage, RpcError> {
        let (message, sender_role, recipient_role): (TeamMessage, Option<String>, Option<String>) =
            self.db
                .query_row(
                    "SELECT m.id,m.team_id,m.member_id,m.sender_member_id,m.recipient_member_id,
                            m.role,m.content,m.status,m.created_at,sender.role,recipient.role
                     FROM team_messages m
                     JOIN teams t ON t.id=m.team_id
                     LEFT JOIN team_members sender ON sender.id=m.sender_member_id AND sender.team_id=m.team_id
                     LEFT JOIN team_members recipient ON recipient.id=m.recipient_member_id AND recipient.team_id=m.team_id
                     WHERE t.root_session_id=?1 AND m.id=?2",
                    params![session.to_string(), message_id.to_string()],
                    |row| {
                        Ok((
                            message_row(row)?,
                            row.get(9)?,
                            row.get(10)?,
                        ))
                    },
                )
                .optional()
                .map_err(storage_error)?
                .ok_or_else(|| RpcError::new(NOT_FOUND, "team message source not found"))?;
        if sender_role.as_deref() != Some("member")
            || recipient_role.as_deref() != Some("leader")
            || message.role != "assistant"
            || message.status != "delivered"
            || message.member_id != message.recipient_member_id
            || message.sender_member_id == message.recipient_member_id
        {
            return Err(RpcError::new(
                CONFLICT,
                "team message source is not a member-to-leader message",
            ));
        }
        Ok(message)
    }

    /// Execution authority for an automatic completion notice. The UI's derived
    /// notice id is only a hint; every durable relationship and canonical byte
    /// is revalidated here before a leader injection can be constructed.
    pub fn team_completion_source(
        &self,
        session: Uuid,
        completion_id: Uuid,
    ) -> std::result::Result<CompletionNoticeSource, RpcError> {
        let (completion, team_id, run_status, dispatch_status, member_role, input_content): (
            CompletionView,
            Uuid,
            String,
            String,
            String,
            String,
        ) = self
            .db
            .query_row(
                "SELECT completion.id,completion.member_id,completion.run_id,completion.task_id,
                        completion.status,completion.summary,completion.error_kind,
                        completion.error_code,completion.created_at,notice.id,
                        team.id,run.status,dispatch.status,member.role,notice.content
                 FROM team_completions completion
                 JOIN teams team ON team.id=completion.team_id
                 JOIN team_member_runs run ON run.id=completion.run_id
                   AND run.team_id=completion.team_id AND run.member_id=completion.member_id
                   AND run.task_id=completion.task_id
                 JOIN team_task_dispatches dispatch ON dispatch.id=run.dispatch_id
                   AND dispatch.run_id=run.id AND dispatch.team_id=completion.team_id
                   AND dispatch.member_id=completion.member_id AND dispatch.task_id=completion.task_id
                 JOIN team_members member ON member.id=completion.member_id
                   AND member.team_id=completion.team_id
                 JOIN inputs notice ON notice.id=completion.id
                   AND notice.operation_id=completion.id AND notice.origin='team_completion'
                   AND notice.session_id=team.root_session_id
                   AND notice.created_at=completion.created_at
                 WHERE team.root_session_id=?1 AND completion.id=?2",
                params![session.to_string(), completion_id.to_string()],
                |row| {
                    Ok((
                        completion_row(row)?,
                        uuid_column(row, 10)?,
                        row.get(11)?,
                        row.get(12)?,
                        row.get(13)?,
                        row.get(14)?,
                    ))
                },
            )
            .optional()
            .map_err(storage_error)?
            .ok_or_else(|| {
                RpcError::new(NOT_FOUND, "automatic completion notice source not found")
            })?;
        let invalid = || {
            RpcError::new(
                CONFLICT,
                "automatic completion notice source is inconsistent",
            )
            .with_data(json!({"code":"team_completion_source_invalid"}))
        };
        if completion.notice_input_id != Some(completion_id)
            || completion.id != completion_id
            || completion.status != run_status
            || completion.status != dispatch_status
            || !matches!(completion.status.as_str(), "completed" | "failed")
            || member_role != "member"
        {
            return Err(invalid());
        }
        let source =
            CompletionNoticeSource::from_completion(team_id, &completion).map_err(|_| invalid())?;
        if source.notice_content() != input_content {
            return Err(invalid());
        }
        Ok(source)
    }

    /// Execution authority for an independent task-linked manual notice. Only
    /// frozen run/completion facts are authoritative; mutable task fields such
    /// assignment_mode/status/title are intentionally not re-read as policy.
    pub fn team_manual_completion_source(
        &self,
        session: Uuid,
        completion_id: Uuid,
    ) -> std::result::Result<ManualCompletionNoticeSource, RpcError> {
        let (
            completion,
            team_id,
            run_status,
            run_dispatch_id,
            run_attempt,
            member_role,
            input_content,
        ): (
            CompletionView,
            Uuid,
            String,
            Option<Uuid>,
            i64,
            String,
            String,
        ) = self
            .db
            .query_row(
                "SELECT completion.id,completion.member_id,completion.run_id,completion.task_id,
                        completion.status,completion.summary,completion.error_kind,
                        completion.error_code,completion.created_at,notice.id,
                        team.id,run.status,run.dispatch_id,run.attempt,member.role,notice.content
                 FROM team_completions completion
                 JOIN teams team ON team.id=completion.team_id
                 JOIN team_member_runs run ON run.id=completion.run_id
                   AND run.team_id=completion.team_id AND run.member_id=completion.member_id
                   AND run.task_id=completion.task_id
                 JOIN team_tasks task ON task.id=run.task_id AND task.team_id=run.team_id
                 JOIN team_members member ON member.id=completion.member_id
                   AND member.team_id=completion.team_id
                 JOIN inputs notice ON notice.id=completion.id
                   AND notice.operation_id=completion.id AND notice.origin='team_manual_completion'
                   AND notice.session_id=team.root_session_id
                   AND notice.created_at=completion.created_at
                 WHERE team.root_session_id=?1 AND completion.id=?2",
                params![session.to_string(), completion_id.to_string()],
                |row| {
                    Ok((
                        completion_row(row)?,
                        uuid_column(row, 10)?,
                        row.get(11)?,
                        optional_uuid_column(row, 12)?,
                        row.get(13)?,
                        row.get(14)?,
                        row.get(15)?,
                    ))
                },
            )
            .optional()
            .map_err(storage_error)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "manual completion notice source not found"))?;
        let invalid = || {
            RpcError::new(CONFLICT, "manual completion notice source is inconsistent")
                .with_data(json!({"code":"team_manual_completion_source_invalid"}))
        };
        let run_attempt = u64::try_from(run_attempt).map_err(|_| invalid())?;
        if completion.notice_input_id != Some(completion_id)
            || completion.id != completion_id
            || completion.status != run_status
            || !matches!(completion.status.as_str(), "completed" | "failed")
            || member_role != "member"
        {
            return Err(invalid());
        }
        let source = ManualCompletionNoticeSource::from_completion(
            team_id,
            run_dispatch_id,
            run_attempt,
            &completion,
        )
        .map_err(|_| invalid())?;
        if source.notice_content() != input_content {
            return Err(invalid());
        }
        Ok(source)
    }

    pub fn messages(
        &self,
        session: Uuid,
        member_id: Option<Uuid>,
        limit: usize,
    ) -> std::result::Result<Vec<TeamMessage>, RpcError> {
        self.get_session(session)?;
        let Some(team) = self.team(session)? else {
            return Ok(Vec::new());
        };
        if !(1..=1000).contains(&limit) {
            return Err(RpcError::invalid_params("message limit must be 1..1000"));
        }
        let mut stmt = self
            .db
            .prepare(
                "SELECT id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at
                 FROM (
                     SELECT id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at,
                            rowid AS message_order
                     FROM team_messages WHERE team_id=?1 AND (?2 IS NULL OR member_id=?2)
                     ORDER BY created_at DESC,rowid DESC LIMIT ?3
                 ) ORDER BY created_at,message_order",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(
                params![
                    team.id.to_string(),
                    member_id.map(|id| id.to_string()),
                    i64::try_from(limit).unwrap_or(1000)
                ],
                message_row,
            )
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    /// Last N messages for one member, bounded by bytes as well as count.
    pub fn member_history(
        &self,
        session: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<Vec<TeamMessage>, RpcError> {
        self.get_session(session)?;
        let Some(team) = self.team(session)? else {
            return Ok(Vec::new());
        };
        let mut stmt = self
            .db
            .prepare(
                "SELECT m.id,m.team_id,m.member_id,m.sender_member_id,m.recipient_member_id,
                        CASE WHEN m.sender_member_id=team.leader_member_id AND m.recipient_member_id=?2
                             THEN 'user' ELSE m.role END,
                        m.content,m.status,m.created_at,d.injected_at
                 FROM team_messages m JOIN teams team ON team.id=m.team_id
                 LEFT JOIN team_member_deliveries d ON d.message_id=m.id
                 WHERE m.team_id=?1 AND m.member_id=?2 AND m.role IN ('user','assistant')
                   AND (d.message_id IS NULL OR d.injected_at IS NOT NULL)
                   AND (m.sender_member_id IS NULL OR m.sender_member_id=m.member_id
                        OR m.sender_member_id=team.leader_member_id)
                 ORDER BY m.created_at DESC,m.rowid DESC LIMIT ?3",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(
                params![
                    team.id.to_string(),
                    member_id.to_string(),
                    i64::try_from(MEMBER_HISTORY_LIMIT).unwrap_or(50)
                ],
                |row| {
                    let mut message = message_row(row)?;
                    if let Some(at) = row.get::<_, Option<String>>(9)? {
                        message.content = crate::context::render_member_team_content(&message, &at);
                    }
                    Ok(message)
                },
            )
            .map_err(storage_error)?;
        let mut history = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        history.reverse();
        let mut bytes = 0usize;
        let mut keep = history.len();
        for (index, message) in history.iter().enumerate().rev() {
            bytes = bytes.saturating_add(message.content.len());
            if bytes > MEMBER_HISTORY_BYTES {
                keep = index + 1;
                break;
            }
        }
        history.drain(..history.len().saturating_sub(keep));
        Ok(history)
    }

    pub fn tasks(&self, session: Uuid) -> std::result::Result<Vec<TeamTask>, RpcError> {
        self.get_session(session)?;
        let Some(team) = self.team(session)? else {
            return Ok(Vec::new());
        };
        let mut tasks = {
            let mut stmt = self
                .db
                .prepare(
                    "SELECT id,team_id,subject,description,status,assignment_mode,owner_member_id,write_scopes_json,priority,revision,created_at,updated_at,tools,preferred_member_id,preferred_model_json
                     FROM team_tasks WHERE team_id=?1 ORDER BY created_at,rowid",
                )
                .map_err(storage_error)?;
            let rows = stmt
                .query_map([team.id.to_string()], task_row)
                .map_err(storage_error)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?
        };
        let mut edges: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
        {
            let mut stmt = self
                .db
                .prepare(
                    "SELECT edge.task_id,edge.blocked_by_task_id FROM team_task_dependencies edge
                     JOIN team_tasks task ON task.id=edge.task_id WHERE task.team_id=?1
                     ORDER BY edge.rowid",
                )
                .map_err(storage_error)?;
            let rows = stmt
                .query_map([team.id.to_string()], |row| {
                    Ok((uuid_column(row, 0)?, uuid_column(row, 1)?))
                })
                .map_err(storage_error)?;
            for row in rows {
                let (task, dependency) = row.map_err(storage_error)?;
                edges.entry(task).or_default().push(dependency);
            }
        }
        for task in &mut tasks {
            task.blocked_by = edges.remove(&task.id).unwrap_or_default();
        }
        Ok(tasks)
    }

    fn task_in_team(
        &self,
        team_id: Uuid,
        task_id: Uuid,
    ) -> std::result::Result<Option<TeamTask>, RpcError> {
        task_in_team_conn(&self.db, team_id, task_id)
    }

    /// Create or fully replace a task and its dependency edges in one transaction.
    pub fn save_task(
        &mut self,
        session: Uuid,
        save: &TaskSave,
        expected_revision: Option<u64>,
    ) -> std::result::Result<TeamTask, RpcError> {
        self.save_task_inner(session, save, expected_revision, None)
    }

    #[cfg(test)]
    pub(crate) fn save_task_with_after_begin_hook(
        &mut self,
        session: Uuid,
        save: &TaskSave,
        expected_revision: Option<u64>,
        after_begin: SaveHook<'_>,
    ) -> std::result::Result<TeamTask, RpcError> {
        self.save_task_inner(session, save, expected_revision, Some(after_begin))
    }

    fn save_task_inner(
        &mut self,
        session: Uuid,
        save: &TaskSave,
        expected_revision: Option<u64>,
        mut after_begin: Option<SaveHook<'_>>,
    ) -> std::result::Result<TeamTask, RpcError> {
        if !valid_task_subject(&save.subject) {
            return Err(RpcError::invalid_params(
                "task subject must be 1..256 trimmed printable bytes",
            ));
        }
        if !valid_task_description(&save.description) {
            return Err(RpcError::invalid_params("task description is too large"));
        }
        if save.blocked_by.len() > MAX_TASK_DEPENDENCIES {
            return Err(RpcError::invalid_params("too many task dependencies"));
        }
        if save.write_scopes.len() > MAX_WRITE_SCOPES {
            return Err(RpcError::invalid_params("too many task write scopes"));
        }
        let mut blocked_by = Vec::with_capacity(save.blocked_by.len());
        for dependency in &save.blocked_by {
            if dependency.is_nil() || blocked_by.contains(dependency) {
                return Err(RpcError::invalid_params(
                    "task dependencies must be non-nil and unique",
                ));
            }
            blocked_by.push(*dependency);
        }
        let mut write_scopes: Vec<String> = Vec::with_capacity(save.write_scopes.len());
        for scope in &save.write_scopes {
            if !valid_write_scope(scope) {
                return Err(RpcError::invalid_params(
                    "task write scopes must be 1..256 printable bytes",
                ));
            }
            if write_scopes.iter().any(|existing| existing == scope) {
                return Err(RpcError::invalid_params("task write scopes must be unique"));
            }
            write_scopes.push(scope.clone());
        }
        if let Some(priority) = save.priority
            && !(-1000..=1000).contains(&priority)
        {
            return Err(RpcError::invalid_params(
                "task priority must be between -1000 and 1000",
            ));
        }
        self.require_active(session)?;
        let team = self.ensure_team(session)?;
        let requested_id = save.id.unwrap_or_else(Uuid::new_v4);
        if requested_id.is_nil() {
            return Err(RpcError::invalid_params("task id must be non-nil"));
        }
        let existing = self.task_in_team(team.id, requested_id)?;
        // Empty optional fields preserve stored values on a partial update.
        // Explicit clear flags are required to release owner/dependencies.
        if save.clear_owner && save.owner_member_id.is_some() {
            return Err(RpcError::invalid_params(
                "clear_owner conflicts with owner_member_id",
            ));
        }
        if save.clear_blocked_by && !blocked_by.is_empty() {
            return Err(RpcError::invalid_params(
                "clear_blocked_by conflicts with blocked_by",
            ));
        }
        if save.clear_preferred_member && save.preferred_member_id.is_some() {
            return Err(RpcError::invalid_params(
                "clear_preferred_member conflicts with preferred_member_id",
            ));
        }
        if save.clear_preferred_model && save.preferred_model.is_some() {
            return Err(RpcError::invalid_params(
                "clear_preferred_model conflicts with preferred_model",
            ));
        }
        if let Some(model) = &save.preferred_model {
            validate_selection(model)?;
        }
        let preferred_member = if save.clear_preferred_member {
            None
        } else {
            match save.preferred_member_id {
                Some(member_id) => {
                    if member_id.is_nil() {
                        return Err(RpcError::invalid_params(
                            "preferred_member_id must be non-nil",
                        ));
                    }
                    let member = self.member_in_team(team.id, member_id)?.ok_or_else(|| {
                        RpcError::new(NOT_FOUND, "task preferred member not found")
                    })?;
                    if member.role == MEMBER_ROLE_LEADER {
                        return Err(RpcError::invalid_params(
                            "preferred_member_id must refer to a child member",
                        ));
                    }
                    Some(member_id)
                }
                None => existing.as_ref().and_then(|task| task.preferred_member_id),
            }
        };
        let preferred_model = if save.clear_preferred_model {
            None
        } else {
            save.preferred_model.clone().or_else(|| {
                existing
                    .as_ref()
                    .and_then(|task| task.preferred_model.clone())
            })
        };
        let preferred_model_json = preferred_model
            .as_ref()
            .map(|selection| serde_json::to_string(selection).map_err(storage_error))
            .transpose()?;
        if !save.clear_blocked_by
            && blocked_by.is_empty()
            && let Some(existing) = &existing
        {
            blocked_by = existing.blocked_by.clone();
        }
        if write_scopes.is_empty()
            && let Some(existing) = &existing
        {
            write_scopes = existing.write_scopes.clone();
        }
        let status = match (&save.status, &existing) {
            (Some(status), _) => {
                if !valid_task_status(status) {
                    return Err(RpcError::invalid_params("unsupported team task status"));
                }
                status.clone()
            }
            (None, Some(existing)) => existing.status.clone(),
            (None, None) => "pending".into(),
        };
        if save.clear_owner && status == "in_progress" {
            return Err(RpcError::invalid_params(
                "clear_owner requires an explicit pending status",
            ));
        }
        let owner = if save.clear_owner {
            None
        } else {
            match save.owner_member_id {
                Some(owner) => {
                    let member = self
                        .member_in_team(team.id, owner)?
                        .ok_or_else(|| RpcError::new(NOT_FOUND, "task owner member not found"))?;
                    if member.status != MEMBER_STATUS_ACTIVE {
                        return Err(RpcError::new(CONFLICT, "task owner is stopped"));
                    }
                    Some(owner)
                }
                None => existing.as_ref().and_then(|task| task.owner_member_id),
            }
        };
        if status == "in_progress"
            && let Some(owner_id) = owner
        {
            let another_active: i64 = self
                .db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_tasks
                 WHERE team_id=?1 AND owner_member_id=?2 AND status='in_progress' AND id<>?3)",
                    params![
                        team.id.to_string(),
                        owner_id.to_string(),
                        requested_id.to_string()
                    ],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if another_active != 0 {
                return Err(RpcError::new(
                    CONFLICT,
                    "team member already has an in-progress task",
                ));
            }
        }
        let current_revision = existing.as_ref().map(|task| task.revision);
        if existing.is_some() {
            let expected = expected_revision.ok_or_else(|| {
                RpcError::invalid_params("task update requires expected_revision")
            })?;
            if current_revision != Some(expected) {
                return Err(
                    RpcError::new(CONFLICT, "task revision mismatch").with_data(json!({
                        "task_id": requested_id,
                        "current_revision": current_revision,
                    })),
                );
            }
        } else if expected_revision.is_some_and(|revision| revision != 0) {
            return Err(RpcError::invalid_params(
                "task creation accepts only expected_revision 0",
            ));
        }
        let mut nodes = BTreeSet::new();
        {
            let mut stmt = self
                .db
                .prepare("SELECT id FROM team_tasks WHERE team_id=?1")
                .map_err(storage_error)?;
            let rows = stmt
                .query_map([team.id.to_string()], |row| uuid_column(row, 0))
                .map_err(storage_error)?;
            for row in rows {
                nodes.insert(row.map_err(storage_error)?);
            }
        }
        nodes.insert(requested_id);
        let mut edges: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
        {
            let mut stmt = self
                .db
                .prepare(
                    "SELECT edge.task_id,edge.blocked_by_task_id FROM team_task_dependencies edge
                     JOIN team_tasks task ON task.id=edge.task_id WHERE task.team_id=?1",
                )
                .map_err(storage_error)?;
            let rows = stmt
                .query_map([team.id.to_string()], |row| {
                    Ok((uuid_column(row, 0)?, uuid_column(row, 1)?))
                })
                .map_err(storage_error)?;
            for row in rows {
                let (task, dependency) = row.map_err(storage_error)?;
                edges.entry(task).or_default().push(dependency);
            }
        }
        edges.insert(requested_id, blocked_by.clone());
        if !crate::team::acyclic(&nodes, &edges) {
            return Err(RpcError::invalid_params(
                "task dependencies must be acyclic and reference tasks in this team",
            ));
        }
        let now = now_timestamp();
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            if let Some(hook) = after_begin.as_mut() {
                hook(&tx, team.id, requested_id);
            }
            // Re-read the authorization state inside the IMMEDIATE transaction.
            // The expected revision and CAS below make any concurrent change
            // lose; this read is the authoritative one for admission.
            let current = task_in_team_conn(&tx, team.id, requested_id)?;
            if current.as_ref().map(|task| task.revision) != current_revision {
                return Err(RpcError::new(CONFLICT, "task revision mismatch"));
            }
            // A dispatch-less manual run is not protected by the dispatch check
            // below. Conservatively reject the whole save while it runs so the
            // leader cannot clear ownership or rewrite execution intent.
            let active_manual_run: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_member_runs
                     WHERE team_id=?1 AND task_id=?2 AND dispatch_id IS NULL
                       AND status='running')",
                    params![team.id.to_string(), requested_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if active_manual_run != 0 {
                return Err(
                    RpcError::new(CONFLICT, "team task is executing").with_data(json!({
                        "code":"team_task_busy",
                        "task_id":requested_id,
                        "revision":current.as_ref().map(|task| task.revision),
                    })),
                );
            }
            // Recompute every effective field from the authoritative row read
            // above. Revision CAS plus the re-read prevent a concurrent save
            // or dispatch from authorizing a stale value below.
            let blocked_by = if !save.clear_blocked_by && blocked_by.is_empty() {
                current
                    .as_ref()
                    .map(|task| task.blocked_by.clone())
                    .unwrap_or_default()
            } else {
                blocked_by
            };
            let write_scopes = if write_scopes.is_empty() {
                current
                    .as_ref()
                    .map(|task| task.write_scopes.clone())
                    .unwrap_or_default()
            } else {
                write_scopes
            };
            let description = if save.description.is_empty() {
                current
                    .as_ref()
                    .map(|task| task.description.clone())
                    .unwrap_or_default()
            } else {
                save.description.clone()
            };
            let status = match (&save.status, &current) {
                (Some(status), _) => status.clone(),
                (None, Some(task)) => task.status.clone(),
                (None, None) => "pending".into(),
            };
            if let Some(current_task) = current.as_ref()
                && matches!(status.as_str(), "pending" | "blocked")
            {
                let allowed = matches!(current_task.status.as_str(), "pending" | "blocked");
                if !allowed {
                    return Err(push_redispatch_denied(vec!["status_not_blocked"]));
                }
            }
            if save.clear_owner && status == "in_progress" {
                return Err(RpcError::invalid_params(
                    "clear_owner requires an explicit pending status",
                ));
            }
            let owner = if save.clear_owner {
                None
            } else {
                match save.owner_member_id {
                    Some(owner) => Some(owner),
                    None => current.as_ref().and_then(|task| task.owner_member_id),
                }
            };
            let assignment_mode = match save.assignment_mode.as_deref() {
                Some(ASSIGNMENT_MODE_AUTO) => ASSIGNMENT_MODE_AUTO.to_owned(),
                Some(ASSIGNMENT_MODE_MANUAL) => ASSIGNMENT_MODE_MANUAL.to_owned(),
                Some(_) => {
                    return Err(RpcError::invalid_params(
                        "task assignment_mode must be auto or manual",
                    ));
                }
                None => current
                    .as_ref()
                    .map(|task| task.assignment_mode.clone())
                    .unwrap_or_else(|| ASSIGNMENT_MODE_MANUAL.to_owned()),
            };
            let tools = match save.tools {
                Some(tools) => tools,
                None => current.as_ref().is_some_and(|task| task.tools),
            };
            let priority = save
                .priority
                .or_else(|| current.as_ref().map(|task| task.priority))
                .unwrap_or(0);
            if status == "pending"
                && let Some(current_task) = current.as_ref()
                && current_task.assignment_mode == ASSIGNMENT_MODE_MANUAL
                && task_has_any_history(&tx, team.id, requested_id)?
            {
                let mut reasons = pending_redispatch_reasons(
                    &tx,
                    team.id,
                    current_task,
                    &TaskAdmission {
                        subject: &save.subject,
                        description: &description,
                        assignment_mode: &assignment_mode,
                        tools,
                        owner_member_id: owner,
                        write_scopes: &write_scopes,
                    },
                )?;
                push_reason(&mut reasons, "manual_history_unsupported");
                return Err(push_redispatch_denied(reasons));
            }
            let scopes_json = serde_json::to_string(&write_scopes).map_err(storage_error)?;
            if status == "pending"
                && let Some(current) = current.as_ref()
            {
                let reasons = pending_redispatch_reasons(
                    &tx,
                    team.id,
                    current,
                    &TaskAdmission {
                        subject: &save.subject,
                        description: &description,
                        assignment_mode: &assignment_mode,
                        tools,
                        owner_member_id: owner,
                        write_scopes: &write_scopes,
                    },
                )?;
                if !reasons.is_empty() {
                    return Err(push_redispatch_denied(reasons));
                }
            }
            let active_dispatch: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_task_dispatches
                     WHERE team_id=?1 AND task_id=?2 AND status IN ('dispatched','running'))",
                    params![team.id.to_string(), requested_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            let execution_intent_changes = current.as_ref().is_some_and(|stored| {
                stored.status != status
                    || stored.owner_member_id != owner
                    || stored.assignment_mode != assignment_mode
                    || stored.tools != tools
            });
            if active_dispatch != 0 && execution_intent_changes {
                return Err(RpcError::new(CONFLICT, "team task is executing")
                    .with_data(json!({"code":"team_task_busy","task_id":requested_id})));
            }
            if let Some(owner_id) = owner {
                let active: i64 = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM team_members
                         WHERE id=?1 AND team_id=?2 AND status='active')",
                        params![owner_id.to_string(), team.id.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(storage_error)?;
                if active == 0 {
                    return Err(RpcError::new(CONFLICT, "task owner is not active"));
                }
                if status == "in_progress" {
                    let another: i64 = tx
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM team_tasks
                             WHERE team_id=?1 AND owner_member_id=?2
                               AND status='in_progress' AND id<>?3)",
                            params![
                                team.id.to_string(),
                                owner_id.to_string(),
                                requested_id.to_string()
                            ],
                            |row| row.get(0),
                        )
                        .map_err(storage_error)?;
                    if another != 0 {
                        return Err(RpcError::new(
                            CONFLICT,
                            "team member already has an in-progress task",
                        ));
                    }
                }
            }
            if existing.is_some() {
                let changed = tx
                    .execute(
                        "UPDATE team_tasks SET subject=?1,description=?2,status=?3,
                         assignment_mode=?4,owner_member_id=?5,write_scopes_json=?6,priority=?7,
                         revision=revision+1,updated_at=?8,tools=?12,
                         preferred_member_id=?13,preferred_model_json=?14
                         WHERE id=?9 AND team_id=?10 AND revision=?11",
                        params![
                            save.subject,
                            description,
                            status,
                            assignment_mode,
                            owner.map(|id| id.to_string()),
                            scopes_json,
                            priority,
                            now,
                            requested_id.to_string(),
                            team.id.to_string(),
                            i64::try_from(current_revision.unwrap_or(0)).unwrap_or(0),
                            i64::from(tools),
                            preferred_member.map(|id| id.to_string()),
                            preferred_model_json,
                        ],
                    )
                    .map_err(storage_error)?;
                if changed != 1 {
                    return Err(RpcError::new(CONFLICT, "task revision mismatch"));
                }
            } else {
                tx.execute(
                    "INSERT INTO team_tasks(id,team_id,subject,description,status,assignment_mode,
                     owner_member_id,write_scopes_json,priority,revision,created_at,updated_at,tools,
                     preferred_member_id,preferred_model_json)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,0,?10,?10,?11,?12,?13)",
                    params![
                        requested_id.to_string(),
                        team.id.to_string(),
                        save.subject,
                        description,
                        status,
                        assignment_mode,
                        owner.map(|id| id.to_string()),
                        scopes_json,
                        priority,
                        now,
                        i64::from(tools),
                        preferred_member.map(|id| id.to_string()),
                        preferred_model_json,
                    ],
                )
                .map_err(storage_error)?;
            }
            // A marker only survives while the stored row is still the same
            // in_progress claim. A terminal status, an owner change or an
            // operator-owned reservation all invalidate it, so recovery can
            // never mistake a legitimate reservation for a claim-only orphan.
            Self::prune_task_claim(&tx, &requested_id.to_string(), &team.id.to_string())
                .map_err(storage_error)?;
            tx.execute(
                "DELETE FROM team_task_dependencies WHERE task_id=?1",
                [requested_id.to_string()],
            )
            .map_err(storage_error)?;
            for dependency in &blocked_by {
                tx.execute(
                    "INSERT INTO team_task_dependencies(task_id,blocked_by_task_id) VALUES (?1,?2)",
                    params![requested_id.to_string(), dependency.to_string()],
                )
                .map_err(storage_error)?;
            }
            tx.execute(
                "UPDATE teams SET revision=revision+1 WHERE id=?1",
                [team.id.to_string()],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            self.task_in_team(team.id, requested_id)?
                .ok_or_else(|| storage_error(TEAM_SCHEMA))
        })();
        self.business_result(result)
    }

    /// Claim the highest-priority ready internal queue task for an idle worker.
    /// Only an unowned manual pending task is claimable; an auto task belongs to
    /// the automatic dispatcher and is never stolen here. External lead-assigned
    /// work is not stored in this queue; an owned task is a manual assignment and
    /// is never stolen. No provider request is started.
    pub fn claim_next_task(
        &mut self,
        session: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<Option<TeamTask>, RpcError> {
        self.claim_next_task_inner(session, member_id, None)
    }

    #[cfg(test)]
    pub(crate) fn claim_next_task_with_candidate_hook(
        &mut self,
        session: Uuid,
        member_id: Uuid,
        after_candidate: CandidateHook<'_>,
    ) -> std::result::Result<Option<TeamTask>, RpcError> {
        self.claim_next_task_inner(session, member_id, Some(after_candidate))
    }

    fn claim_next_task_inner(
        &mut self,
        session: Uuid,
        member_id: Uuid,
        mut after_candidate: Option<CandidateHook<'_>>,
    ) -> std::result::Result<Option<TeamTask>, RpcError> {
        self.require_active(session)?;
        let team = self.require_team(session)?;
        let member = self
            .member_in_team(team.id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "team member not found"))?;
        self.ensure_claimable_member(session, &member)?;
        let mut excluded = BTreeSet::new();
        loop {
            let tasks = self.tasks(session)?;
            let mut history_task_ids = BTreeSet::new();
            for task in &tasks {
                if task.status == "pending"
                    && (excluded.contains(&task.id)
                        || task_has_any_history(&self.db, team.id, task.id)?)
                {
                    history_task_ids.insert(task.id);
                }
            }
            let task_ids: Vec<String> = tasks.iter().map(|task| task.id.to_string()).collect();
            let owner_ids: Vec<Option<String>> = tasks
                .iter()
                .map(|task| task.owner_member_id.map(|owner| owner.to_string()))
                .collect();
            let dependency_ids: Vec<Vec<String>> = tasks
                .iter()
                .map(|task| {
                    task.blocked_by
                        .iter()
                        .map(Uuid::to_string)
                        .collect::<Vec<_>>()
                })
                .collect();
            let dependency_refs: Vec<Vec<&str>> = dependency_ids
                .iter()
                .map(|dependencies| dependencies.iter().map(String::as_str).collect())
                .collect();
            let views: Vec<crate::team_dispatch::TeamTaskView<'_>> = tasks
                .iter()
                .enumerate()
                .map(|(index, task)| {
                    let unowned = task.owner_member_id.is_none();
                    // claim_next is an explicit manual-queue steal. A task stored
                    // with assignment_mode=auto belongs to the automatic
                    // dispatcher; projecting it as queue-eligible let claim_next
                    // turn it into an in_progress row that no path could execute.
                    let queue_eligible = unowned && task.assignment_mode == ASSIGNMENT_MODE_MANUAL;
                    crate::team_dispatch::TeamTaskView {
                        id: &task_ids[index],
                        status: match task.status.as_str() {
                            "pending" => crate::team_dispatch::TaskStatus::Pending,
                            "in_progress" => crate::team_dispatch::TaskStatus::InProgress,
                            "completed" => crate::team_dispatch::TaskStatus::Completed,
                            "blocked" => crate::team_dispatch::TaskStatus::Blocked,
                            _ => crate::team_dispatch::TaskStatus::Cancelled,
                        },
                        assignment_mode: if queue_eligible {
                            crate::team_dispatch::AssignmentMode::Queue
                        } else {
                            crate::team_dispatch::AssignmentMode::Manual
                        },
                        queue_state: if task.status == "pending"
                            && history_task_ids.contains(&task.id)
                        {
                            crate::team_dispatch::QueueState::Assigned
                        } else {
                            match (queue_eligible, task.status.as_str()) {
                                (true, "pending") => crate::team_dispatch::QueueState::Queued,
                                (_, "in_progress") => crate::team_dispatch::QueueState::InProgress,
                                (_, "completed") => crate::team_dispatch::QueueState::Done,
                                (_, "blocked" | "cancelled") => {
                                    crate::team_dispatch::QueueState::Blocked
                                }
                                _ => crate::team_dispatch::QueueState::Assigned,
                            }
                        },
                        priority: task.priority,
                        created_at: &task.created_at,
                        owner: owner_ids[index].as_deref(),
                        preferred_member_id: None,
                        preferred_model: None,
                        blocked_by: &dependency_refs[index],
                        external_lead_assigned: false,
                        revision: task.revision,
                    }
                })
                .collect();
            let member_key = member.id.to_string();
            let member_view = crate::team_dispatch::TeamMemberView {
                id: &member_key,
                role: crate::team_dispatch::MemberRole::Worker,
                status: crate::team_dispatch::MemberStatus::Idle,
                active_run_id: None,
                model: None,
                external_lead_assigned: false,
            };
            let Some(candidate) = crate::team_dispatch::next_ready_task(&views, &[member_view])
            else {
                return Ok(None);
            };
            let task_id = Uuid::parse_str(candidate.id)
                .map_err(|_| RpcError::new(STORAGE_ERROR, TEAM_SCHEMA))?;
            if let Some(hook) = after_candidate.as_mut() {
                hook(self, task_id);
            }
            match self.claim_task(session, member_id, task_id, candidate.revision) {
                Ok(task) => return Ok(Some(task)),
                Err(error)
                    if is_manual_history_error(&error) || is_not_claimable_mode_error(&error) =>
                {
                    // The candidate became history-bearing or had its stored
                    // assignment_mode switched to auto between selection and the
                    // claim. Never claim it; skip it for this call and continue
                    // with the next eligible candidate instead of blocking the
                    // queue.
                    excluded.insert(task_id);
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn ensure_claimable_member(
        &self,
        session: Uuid,
        member: &TeamMember,
    ) -> std::result::Result<(), RpcError> {
        if member.role != MEMBER_ROLE_MEMBER {
            return Err(RpcError::new(
                CONFLICT,
                "only an internal worker may claim a queue task",
            ));
        }
        if member.status != MEMBER_STATUS_ACTIVE {
            return Err(RpcError::new(CONFLICT, "team member is stopped"));
        }
        if self
            .member_runs(session, member.id)?
            .iter()
            .any(|run| run.status == "running")
        {
            return Err(RpcError::new(CONFLICT, "team member is busy"));
        }
        if self
            .tasks(session)?
            .iter()
            .any(|task| task.owner_member_id == Some(member.id) && task.status == "in_progress")
        {
            return Err(RpcError::new(
                CONFLICT,
                "team member already has an in-progress task",
            ));
        }
        Ok(())
    }

    /// CAS primitive used by claim_next_task and concurrency tests. The UPDATE
    /// itself rechecks every eligibility invariant; the preceding reads only
    /// produce useful caller errors and never authorize the write.
    pub fn claim_task(
        &mut self,
        session: Uuid,
        member_id: Uuid,
        task_id: Uuid,
        expected_revision: u64,
    ) -> std::result::Result<TeamTask, RpcError> {
        self.require_active(session)?;
        let team = self.require_team(session)?;
        let member = self
            .member_in_team(team.id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "team member not found"))?;
        self.ensure_claimable_member(session, &member)?;
        let task = self
            .task_in_team(team.id, task_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "team task not found"))?;
        if task.revision != expected_revision {
            return Err(
                RpcError::new(CONFLICT, "task revision mismatch").with_data(json!({
                    "task_id": task_id,
                    "current_revision": task.revision,
                })),
            );
        }
        if task.status != "pending" || task.owner_member_id.is_some() {
            return Err(
                RpcError::new(CONFLICT, "team task is not claimable").with_data(json!({
                    "task_id": task_id,
                    "current_revision": task.revision,
                })),
            );
        }
        // claim_next/claim_task are manual-queue entry points only. An auto task
        // claimed here would become in_progress with no run or dispatch while the
        // automatic dispatcher only admits pending unowned auto rows and manual
        // invoke refuses non-manual tasks.
        if task.assignment_mode != ASSIGNMENT_MODE_MANUAL {
            return Err(
                RpcError::new(CONFLICT, "team task assignment mode is not claimable").with_data(
                    json!({
                        "code": "team_task_not_claimable",
                        "task_id": task_id,
                        "current_revision": task.revision,
                        "assignment_mode": task.assignment_mode,
                    }),
                ),
            );
        }
        let expected_revision = i64::try_from(expected_revision)
            .map_err(|_| RpcError::invalid_params("task revision is out of range"))?;
        let now = now_timestamp();
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let current = task_in_team_conn(&tx, team.id, task_id)?
                .ok_or_else(|| RpcError::new(NOT_FOUND, "team task not found"))?;
            if i64::try_from(current.revision).unwrap_or(i64::MAX) != expected_revision
                || current.status != "pending"
                || current.owner_member_id.is_some()
                || current.assignment_mode != ASSIGNMENT_MODE_MANUAL
            {
                return Err(RpcError::new(CONFLICT, "team task claim lost the CAS race")
                    .with_data(json!({
                        "task_id": task_id,
                    })));
            }
            if task_has_any_history(&tx, team.id, task_id)? {
                return Err(push_redispatch_denied(vec!["manual_history_unsupported"]));
            }
            let changed = tx.execute(
                "UPDATE team_tasks SET owner_member_id=?1,status='in_progress',revision=revision+1,updated_at=?2
                 WHERE id=?3 AND team_id=?4 AND revision=?5 AND status='pending' AND owner_member_id IS NULL
                   AND assignment_mode='manual'
                   AND EXISTS(
                       SELECT 1 FROM team_members member
                       WHERE member.id=?1 AND member.team_id=?4 AND member.role='member' AND member.status='active'
                   )
                   AND NOT EXISTS(
                       SELECT 1 FROM team_member_runs run
                       WHERE run.team_id=?4 AND run.member_id=?1 AND run.status='running'
                   )
                   AND NOT EXISTS(
                       SELECT 1 FROM team_tasks active
                       WHERE active.team_id=?4 AND active.owner_member_id=?1 AND active.status='in_progress'
                   )
                   AND NOT EXISTS(
                       SELECT 1 FROM team_task_dependencies edge
                       LEFT JOIN team_tasks dependency
                         ON dependency.id=edge.blocked_by_task_id AND dependency.team_id=?4
                       WHERE edge.task_id=?3 AND (dependency.id IS NULL OR dependency.status<>'completed')
                   )",
                params![
                    member_id.to_string(),
                    now,
                    task_id.to_string(),
                    team.id.to_string(),
                    expected_revision,
                ],
            ).map_err(storage_error)?;
            if changed != 1 {
                return Err(RpcError::new(CONFLICT, "team task claim lost the CAS race")
                    .with_data(json!({
                        "task_id": task_id,
                    })));
            }
            // The marker is the durable proof that this in_progress+owner row
            // came from the manual queue entry point. It is written in the same
            // IMMEDIATE transaction as the CAS, so a crash can leave neither a
            // claim without a marker nor a marker without a claim.
            Self::record_task_claim(
                &tx,
                &task_id.to_string(),
                &team.id.to_string(),
                &member_id.to_string(),
                &now,
            )
            .map_err(storage_error)?;
            tx.execute(
                "UPDATE teams SET revision=revision+1 WHERE id=?1",
                [team.id.to_string()],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            self.task_in_team(team.id, task_id)?
                .ok_or_else(|| storage_error(TEAM_SCHEMA))
        })();
        self.business_result(result)
    }

    pub fn board(&self, session: Uuid) -> std::result::Result<BoardView, RpcError> {
        self.board_page(session, None)
    }

    /// Entries and active locks share a key cursor, including lock-only keys.
    pub fn board_page(
        &self,
        session: Uuid,
        after: Option<&str>,
    ) -> std::result::Result<BoardView, RpcError> {
        self.board_page_with_limit(session, after, crate::wire::MAX_FRAME_BYTES)
    }

    pub(crate) fn board_page_with_limit(
        &self,
        session: Uuid,
        after: Option<&str>,
        legacy_bytes: usize,
    ) -> std::result::Result<BoardView, RpcError> {
        if after.is_some_and(|key| !key.is_empty() && !valid_board_key(key)) {
            return Err(RpcError::invalid_params("invalid board cursor"));
        }
        self.get_session(session)?;
        let Some(team) = self.team(session)? else {
            return Ok(BoardView::default());
        };
        let team = team.id.to_string();
        let now = now_timestamp();
        if after.is_none() {
            let full =
                self.read_board_page(&team, "", &now, crate::wire::MAX_FRAME_BYTES, legacy_bytes)?;
            if full.next_key.is_none() {
                return Ok(full);
            }
        }
        self.read_board_page(
            &team,
            after.unwrap_or(""),
            &now,
            BOARD_PAGE_KEYS,
            BOARD_PAGE_BYTES.min(legacy_bytes.saturating_sub(2 * MAX_BOARD_KEY_BYTES + 16)),
        )
    }

    fn read_board_page(
        &self,
        team: &str,
        after: &str,
        now: &str,
        max_keys: usize,
        max_bytes: usize,
    ) -> std::result::Result<BoardView, RpcError> {
        // Merge just the two key indexes; fetching bodies after paging avoids
        // sorting dozens of maximum-size texts before the first row is consumed.
        let mut keys = self.db.prepare(
            "SELECT key FROM board_entries WHERE team_id=?1 AND key>?2
             UNION SELECT entry_key FROM board_locks WHERE team_id=?1 AND entry_key>?2 AND expires_at>?3
             ORDER BY 1 LIMIT ?4"
        ).map_err(storage_error)?;
        let mut entries = self
            .db
            .prepare(
                "SELECT id,team_id,key,text,relative_link,revision,created_by,created_at,updated_at
             FROM board_entries WHERE team_id=?1 AND key=?2",
            )
            .map_err(storage_error)?;
        let mut locks = self
            .db
            .prepare(
                "SELECT team_id,entry_key,mode,lock_token,owner_member_id,expires_at,created_at
             FROM board_locks WHERE team_id=?1 AND entry_key=?2 AND expires_at>?3",
            )
            .map_err(storage_error)?;
        let rows = keys
            .query_map(params![team, after, now, max_keys + 1], |row| {
                row.get::<_, String>(0)
            })
            .map_err(storage_error)?;
        let mut board = BoardView::default();
        let mut used = br#"{"entries":[],"locks":[]}"#.len();
        let mut last = None;
        for (index, key) in rows.enumerate() {
            let key = key.map_err(storage_error)?;
            if index == max_keys {
                board.next_key = last;
                break;
            }
            let entry = entries
                .query_row(params![team, key], board_entry_row)
                .optional()
                .map_err(storage_error)?;
            let lock = locks
                .query_row(params![team, key, now], board_lock_row)
                .optional()
                .map_err(storage_error)?;
            if let Some(ref entry) = entry {
                used += serde_json::to_vec(entry).map_err(storage_error)?.len()
                    + usize::from(!board.entries.is_empty());
            }
            if let Some(ref lock) = lock {
                used += serde_json::to_vec(lock).map_err(storage_error)?.len()
                    + usize::from(!board.locks.is_empty());
            }
            if used > max_bytes {
                if last.is_none() {
                    return Err(RpcError::new(
                        crate::wire::RESPONSE_TOO_LARGE,
                        "board row exceeds the page byte limit",
                    ));
                }
                board.next_key = last;
                break;
            }
            board.entries.extend(entry);
            board.locks.extend(lock);
            last = Some(key);
        }
        Ok(board)
    }

    pub fn acquire_board_lock(
        &mut self,
        session: Uuid,
        key: &str,
        owner_member_id: Option<Uuid>,
        ttl_ms: Option<u64>,
    ) -> std::result::Result<BoardLock, RpcError> {
        if !valid_board_key(key) {
            return Err(RpcError::invalid_params(
                "board key must be 1..128 trimmed printable bytes",
            ));
        }
        let ttl_ms = ttl_ms.unwrap_or(DEFAULT_BOARD_LOCK_TTL_MS);
        if !(1..=MAX_BOARD_LOCK_TTL_MS).contains(&ttl_ms) {
            return Err(RpcError::invalid_params(
                "board lock TTL must be between 1 and 3600000 ms",
            ));
        }
        self.require_active(session)?;
        let team = self.ensure_team(session)?;
        if let Some(owner) = owner_member_id {
            let member = self
                .member_in_team(team.id, owner)?
                .ok_or_else(|| RpcError::new(NOT_FOUND, "board lock owner not found"))?;
            if member.status != MEMBER_STATUS_ACTIVE {
                return Err(RpcError::new(CONFLICT, "board lock owner is stopped"));
            }
        }
        let now = now_timestamp();
        let expires_at = (Utc::now()
            + ChronoDuration::milliseconds(i64::try_from(ttl_ms).unwrap_or(60_000)))
        .to_rfc3339_opts(SecondsFormat::Micros, true);
        let lock = BoardLock {
            team_id: team.id,
            key: key.into(),
            mode: BOARD_LOCK_MODE_WRITE.into(),
            lock_token: Uuid::new_v4(),
            owner_member_id,
            expires_at,
            created_at: now.clone(),
        };
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            tx.execute(
                "DELETE FROM board_locks WHERE team_id=?1 AND entry_key=?2 AND expires_at<=?3",
                params![team.id.to_string(), key, now],
            )
            .map_err(storage_error)?;
            let held: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM board_locks WHERE team_id=?1 AND entry_key=?2)",
                    params![team.id.to_string(), key],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if held {
                return Err(
                    RpcError::new(CONFLICT, "board key already has a write lock")
                        .with_data(json!({"key": key, "current_revision": 0})),
                );
            }
            tx.execute(
                "INSERT INTO board_locks(id,team_id,entry_key,mode,lock_token,owner_member_id,expires_at,created_at)
                 VALUES (?1,?2,?3,'write',?4,?5,?6,?7)",
                params![
                    Uuid::new_v4().to_string(),
                    team.id.to_string(),
                    key,
                    lock.lock_token.to_string(),
                    owner_member_id.map(|id| id.to_string()),
                    lock.expires_at,
                    lock.created_at,
                ],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(lock)
        })();
        self.business_result(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn put_board_entry(
        &mut self,
        session: Uuid,
        key: &str,
        expected_revision: u64,
        text: Option<&str>,
        relative_link: Option<&str>,
        lock_token: Uuid,
        actor_member_id: Option<Uuid>,
    ) -> std::result::Result<BoardEntry, RpcError> {
        if !valid_board_key(key) {
            return Err(RpcError::invalid_params(
                "board key must be 1..128 trimmed printable bytes",
            ));
        }
        let text = text.filter(|value| !value.is_empty());
        let relative_link = relative_link.filter(|value| !value.is_empty());
        match (text, relative_link) {
            (Some(_), Some(_)) | (None, None) => {
                return Err(RpcError::invalid_params(
                    "board write requires exactly one of text or relative_link",
                ));
            }
            (Some(text), None) if !valid_board_text(text) => {
                return Err(RpcError::invalid_params(
                    "board text is too large or contains unsupported characters",
                ));
            }
            (None, Some(link)) if !valid_relative_link(link) => {
                return Err(RpcError::invalid_params(
                    "board relative_link must stay inside the workspace",
                ));
            }
            _ => {}
        }
        self.require_active(session)?;
        let team = self.ensure_team(session)?;
        if let Some(actor) = actor_member_id {
            self.member_in_team(team.id, actor)?
                .ok_or_else(|| RpcError::new(NOT_FOUND, "board actor member not found"))?;
        }
        let now = now_timestamp();
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            let lock_owner = tx
                .query_row(
                    "SELECT owner_member_id FROM board_locks WHERE team_id=?1 AND entry_key=?2
                     AND lock_token=?3 AND expires_at>?4",
                    params![team.id.to_string(), key, lock_token.to_string(), now],
                    |row| optional_uuid_column(row, 0),
                )
                .optional()
                .map_err(storage_error)?;
            let Some(lock_owner) = lock_owner else {
                return Err(RpcError::new(
                    CONFLICT,
                    "board write lock is missing, expired, or owned by another token",
                )
                .with_data(json!({"key": key})));
            };
            if let (Some(owner), Some(actor)) = (lock_owner, actor_member_id)
                && owner != actor
            {
                return Err(RpcError::new(
                    CONFLICT,
                    "board write lock belongs to a different member",
                )
                .with_data(json!({"key": key})));
            }
            let existing = tx
                .query_row(
                    "SELECT id,revision,created_by FROM board_entries WHERE team_id=?1 AND key=?2",
                    params![team.id.to_string(), key],
                    |row| {
                        Ok((
                            uuid_column(row, 0)?,
                            row.get::<_, u64>(1)?,
                            optional_uuid_column(row, 2)?,
                        ))
                    },
                )
                .optional()
                .map_err(storage_error)?;
            let current_revision = existing
                .as_ref()
                .map(|(_, revision, _)| *revision)
                .unwrap_or(0);
            if current_revision != expected_revision {
                return Err(
                    RpcError::new(CONFLICT, "board revision mismatch").with_data(json!({
                        "key": key,
                        "current_revision": current_revision,
                    })),
                );
            }
            let revision = current_revision + 1;
            let entry = BoardEntry {
                id: existing
                    .as_ref()
                    .map(|(id, _, _)| *id)
                    .unwrap_or_else(Uuid::new_v4),
                team_id: team.id,
                key: key.into(),
                text: text.map(str::to_owned),
                relative_link: relative_link.map(str::to_owned),
                revision,
                created_by: existing
                    .as_ref()
                    .and_then(|(_, _, created_by)| *created_by)
                    .or(actor_member_id),
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            if existing.is_some() {
                tx.execute(
                    "UPDATE board_entries SET text=?1,relative_link=?2,revision=?3,updated_at=?4
                     WHERE team_id=?5 AND key=?6",
                    params![
                        entry.text,
                        entry.relative_link,
                        i64::try_from(revision).unwrap_or(0),
                        entry.updated_at,
                        team.id.to_string(),
                        key
                    ],
                )
                .map_err(storage_error)?;
            } else {
                tx.execute(
                    "INSERT INTO board_entries(id,team_id,key,text,relative_link,revision,created_by,created_at,updated_at)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![
                        entry.id.to_string(),
                        team.id.to_string(),
                        key,
                        entry.text,
                        entry.relative_link,
                        i64::try_from(revision).unwrap_or(0),
                        entry.created_by.map(|id| id.to_string()),
                        entry.created_at,
                        entry.updated_at
                    ],
                )
                .map_err(storage_error)?;
            }
            tx.execute(
                "INSERT INTO board_history(id,team_id,entry_key,revision,text,relative_link,actor_member_id,operation,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    Uuid::new_v4().to_string(),
                    team.id.to_string(),
                    key,
                    i64::try_from(revision).unwrap_or(0),
                    entry.text,
                    entry.relative_link,
                    actor_member_id.map(|id| id.to_string()),
                    if expected_revision == 0 { "created" } else { "updated" },
                    entry.created_at
                ],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(entry)
        })();
        self.business_result(result)
    }

    pub fn release_board_lock(
        &mut self,
        session: Uuid,
        key: &str,
        lock_token: Uuid,
    ) -> std::result::Result<BoardLock, RpcError> {
        if !valid_board_key(key) {
            return Err(RpcError::invalid_params("invalid board key"));
        }
        self.require_active(session)?;
        let team = self.require_team(session)?;
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            let lock = tx
                .query_row(
                    "SELECT team_id,entry_key,mode,lock_token,owner_member_id,expires_at,created_at
                     FROM board_locks WHERE team_id=?1 AND entry_key=?2 AND lock_token=?3",
                    params![team.id.to_string(), key, lock_token.to_string()],
                    board_lock_row,
                )
                .optional()
                .map_err(storage_error)?
                .ok_or_else(|| RpcError::new(NOT_FOUND, "board lock is not held by this token"))?;
            tx.execute(
                "DELETE FROM board_locks WHERE team_id=?1 AND entry_key=?2 AND lock_token=?3",
                params![team.id.to_string(), key, lock_token.to_string()],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(lock)
        })();
        self.business_result(result)
    }

    pub fn board_history(
        &self,
        session: Uuid,
        key: &str,
    ) -> std::result::Result<Vec<BoardHistoryEntry>, RpcError> {
        let page =
            self.board_history_with_limit(session, key, None, None, crate::wire::MAX_FRAME_BYTES)?;
        if page.next_revision.is_some() {
            return Err(RpcError::invalid_params(
                "board history requires paging; start with after_revision=0",
            )
            .with_data(json!({"code":"team_board_window_required","after_revision":0})));
        }
        Ok(page.revisions)
    }

    pub fn board_history_page(
        &self,
        session: Uuid,
        key: &str,
        after: u64,
    ) -> std::result::Result<BoardHistoryPage, RpcError> {
        self.board_history_with_limit(
            session,
            key,
            Some(after),
            None,
            crate::wire::MAX_FRAME_BYTES,
        )
    }

    pub(crate) fn board_history_with_limit(
        &self,
        session: Uuid,
        key: &str,
        after: Option<u64>,
        after_id: Option<Uuid>,
        legacy_bytes: usize,
    ) -> std::result::Result<BoardHistoryPage, RpcError> {
        if !valid_board_key(key) || (after_id.is_some() && after.is_none()) {
            return Err(RpcError::invalid_params("invalid board history cursor"));
        }
        let revision = i64::try_from(after.unwrap_or(0))
            .map_err(|_| RpcError::invalid_params("invalid board revision cursor"))?;
        self.get_session(session)?;
        let Some(team) = self.team(session)? else {
            return Ok(BoardHistoryPage::default());
        };
        let team = team.id.to_string();
        let rowid = if let Some(id) = after_id {
            self.db.query_row(
                "SELECT rowid FROM board_history WHERE id=?1 AND team_id=?2 AND entry_key=?3 AND revision=?4",
                params![id.to_string(), team, key, revision], |row| row.get::<_, i64>(0),
            ).optional().map_err(storage_error)?
             .ok_or_else(|| RpcError::invalid_params("board history cursor does not match this revision"))?
        } else if revision == 0 {
            i64::MIN
        } else {
            // Clients using only a revision ask for strictly later revisions.
            i64::MAX
        };
        if after.is_none() {
            let full = self.read_board_history(
                &team,
                key,
                (revision, rowid),
                crate::wire::MAX_FRAME_BYTES,
                legacy_bytes,
            )?;
            if full.next_revision.is_none() {
                return Ok(full);
            }
        }
        self.read_board_history(
            &team,
            key,
            (revision, rowid),
            BOARD_PAGE_KEYS,
            BOARD_PAGE_BYTES.min(legacy_bytes.saturating_sub(112)),
        )
    }

    fn read_board_history(
        &self,
        team: &str,
        key: &str,
        cursor: (i64, i64),
        max_rows: usize,
        max_bytes: usize,
    ) -> std::result::Result<BoardHistoryPage, RpcError> {
        let mut stmt = self.db.prepare(
            "SELECT id,team_id,entry_key,revision,text,relative_link,actor_member_id,operation,created_at
             FROM board_history WHERE team_id=?1 AND entry_key=?2 AND (revision,rowid)>(?3,?4)
             ORDER BY revision,rowid LIMIT ?5"
        ).map_err(storage_error)?;
        let rows = stmt
            .query_map(
                params![team, key, cursor.0, cursor.1, max_rows + 1],
                board_history_row,
            )
            .map_err(storage_error)?;
        let mut page = BoardHistoryPage::default();
        let mut used = 2; // Array brackets in the original response.
        for row in rows {
            let revision = row.map_err(storage_error)?;
            used += serde_json::to_vec(&revision).map_err(storage_error)?.len()
                + usize::from(!page.revisions.is_empty());
            if page.revisions.len() == max_rows || used > max_bytes {
                let last = page.revisions.last().ok_or_else(|| {
                    RpcError::new(
                        crate::wire::RESPONSE_TOO_LARGE,
                        "board revision exceeds the page byte limit",
                    )
                })?;
                page.next_revision = Some(last.revision);
                if revision.revision == last.revision {
                    page.next_id = Some(last.id);
                }
                break;
            }
            page.revisions.push(revision);
        }
        Ok(page)
    }

    pub fn start_member_run(
        &mut self,
        session: Uuid,
        member_id: Uuid,
        selection: Option<&ModelSelection>,
        input: &str,
    ) -> std::result::Result<MemberRun, RpcError> {
        self.start_member_run_with_id(
            session,
            Uuid::new_v4(),
            member_id,
            selection,
            input,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_member_run_with_id(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        selection: Option<&ModelSelection>,
        input: &str,
        task_id: Option<Uuid>,
        dispatch_id: Option<Uuid>,
    ) -> std::result::Result<MemberRun, RpcError> {
        if run_id.is_nil() {
            return Err(RpcError::invalid_params("member run id must be non-nil"));
        }
        if task_id.is_none() && dispatch_id.is_some() {
            return Err(RpcError::invalid_params(
                "member run dispatch requires a task",
            ));
        }
        if !valid_message(input) {
            return Err(RpcError::invalid_params(
                "member input must be nonblank and at most 32 KiB",
            ));
        }
        if let Some(selection) = selection {
            validate_selection(selection)?;
        }
        self.require_active(session)?;
        let team = self.ensure_team(session)?;
        let member = self
            .member_in_team(team.id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "team member not found"))?;
        if member.role != MEMBER_ROLE_MEMBER || member.status != MEMBER_STATUS_ACTIVE {
            return Err(RpcError::new(CONFLICT, "team member is unavailable"));
        }
        let selection_json = selection
            .map(|selection| serde_json::to_string(selection).map_err(storage_error))
            .transpose()?;
        let run = MemberRun {
            id: run_id,
            team_id: team.id,
            member_id,
            task_id,
            dispatch_id,
            attempt: 1,
            status: "running".into(),
            selection: selection.cloned(),
            input: input.into(),
            output: None,
            finish_reason: None,
            usage: None,
            error_kind: None,
            error_code: None,
            http_status: None,
            tools: false,
            steps_used: 0,
            requests_used: 0,
            tools_used: 0,
            active_ms: 0,
            created_at: now_timestamp(),
            finished_at: None,
        };
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let active: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_members
                     WHERE id=?1 AND team_id=?2 AND role='member' AND status='active')",
                    params![member_id.to_string(), team.id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if active == 0 {
                return Err(RpcError::new(CONFLICT, "team member is unavailable"));
            }
            if let (Some(task_id), None) = (task_id, dispatch_id) {
                admit_manual_task_in_tx(&tx, team.id, member_id, task_id, input, false)?;
            }
            let running: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_member_runs
                     WHERE team_id=?1 AND member_id=?2 AND status='running')",
                    params![team.id.to_string(), member_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if running != 0 {
                return Err(RpcError::new(CONFLICT, "team member is busy"));
            }
            let dispatched: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_task_dispatches
                     WHERE team_id=?1 AND member_id=?2 AND status IN ('dispatched','running'))",
                    params![team.id.to_string(), member_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if dispatched != 0 {
                return Err(RpcError::new(CONFLICT, "team member is busy"));
            }
            let message_id = Uuid::new_v4();
            tx.execute(
                "INSERT INTO team_messages(id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at)
                 VALUES (?1,?2,?3,NULL,?3,'user',?4,'pending',?5)",
                params![
                    message_id.to_string(),
                    team.id.to_string(),
                    member_id.to_string(),
                    input,
                    run.created_at
                ],
            )
            .map_err(storage_error)?;
            tx.execute(
                "INSERT INTO team_member_runs(id,team_id,member_id,task_id,dispatch_id,attempt,
                 status,selection_json,input,user_message_id,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,'running',?7,?8,?9,?10)",
                params![
                    run.id.to_string(),
                    team.id.to_string(),
                    member_id.to_string(),
                    task_id.map(|id| id.to_string()),
                    dispatch_id.map(|id| id.to_string()),
                    i64::try_from(run.attempt).unwrap_or(1),
                    selection_json,
                    input,
                    message_id.to_string(),
                    run.created_at
                ],
            )
            .map_err(storage_error)?;
            tx.execute(
                "UPDATE teams SET revision=revision+1 WHERE id=?1",
                [team.id.to_string()],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(run)
        })();
        self.business_result(result)
    }

    /// Start an explicitly opted-in tool-loop member run. Limits are required
    /// and validated before any row is written; the legacy start methods remain
    /// byte-for-byte single-turn and never write limits.
    #[allow(clippy::too_many_arguments)]
    pub fn start_member_tool_run_with_id(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        selection: Option<&ModelSelection>,
        input: &str,
        task_id: Option<Uuid>,
        dispatch_id: Option<Uuid>,
        limits: &Value,
    ) -> std::result::Result<MemberRun, RpcError> {
        self.start_member_tool_run(
            session,
            run_id,
            member_id,
            selection,
            input,
            task_id,
            dispatch_id,
            limits,
            None,
        )
    }

    pub(crate) fn start_member_message_run(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        selection: &ModelSelection,
        limits: &Value,
        trigger: Uuid,
    ) -> std::result::Result<MemberRun, RpcError> {
        let controls = self.controls(session)?;
        if controls.user_stopped || controls.needs_review || controls.budget_exhausted {
            return Err(RpcError::new(CONFLICT, "team message run is gated"));
        }
        self.start_member_tool_run(
            session,
            run_id,
            member_id,
            Some(selection),
            MEMBER_MESSAGE_WAKE_INPUT,
            None,
            None,
            limits,
            Some(trigger),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_member_tool_run(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        selection: Option<&ModelSelection>,
        input: &str,
        task_id: Option<Uuid>,
        dispatch_id: Option<Uuid>,
        limits: &Value,
        trigger: Option<Uuid>,
    ) -> std::result::Result<MemberRun, RpcError> {
        if run_id.is_nil() {
            return Err(RpcError::invalid_params("member run id must be non-nil"));
        }
        if task_id.is_none() && dispatch_id.is_some() {
            return Err(RpcError::invalid_params(
                "member run dispatch requires a task",
            ));
        }
        if !valid_message(input) {
            return Err(RpcError::invalid_params(
                "member input must be nonblank and at most 32 KiB",
            ));
        }
        if let Some(selection) = selection {
            validate_selection(selection)?;
        }
        let limits_json = validate_member_limits(limits)?;
        self.require_active(session)?;
        let team = self.ensure_team(session)?;
        let member = self
            .member_in_team(team.id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "team member not found"))?;
        if member.role != MEMBER_ROLE_MEMBER
            || (member.status != MEMBER_STATUS_ACTIVE && trigger.is_none())
        {
            return Err(RpcError::new(CONFLICT, "team member is unavailable"));
        }
        let selection_json = selection
            .map(|selection| serde_json::to_string(selection).map_err(storage_error))
            .transpose()?;
        let run = MemberRun {
            id: run_id,
            team_id: team.id,
            member_id,
            task_id,
            dispatch_id,
            attempt: 1,
            status: "running".into(),
            selection: selection.cloned(),
            input: input.into(),
            output: None,
            finish_reason: None,
            usage: None,
            error_kind: None,
            error_code: None,
            http_status: None,
            tools: true,
            steps_used: 0,
            requests_used: 0,
            tools_used: 0,
            active_ms: 0,
            created_at: now_timestamp(),
            finished_at: None,
        };
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let active: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_members
                     WHERE id=?1 AND team_id=?2 AND role='member' AND status='active')",
                    params![member_id.to_string(), team.id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if active == 0 {
                if trigger.is_none() {
                    return Err(RpcError::new(CONFLICT, "team member is unavailable"));
                }
                // The wake binding below must succeed or this reactivation is rolled back.
                tx.execute(
                    "UPDATE team_members SET status='active',revision=revision+1,updated_at=?1
                     WHERE id=?2 AND team_id=?3 AND role='member' AND status='stopped'",
                    params![run.created_at, member_id.to_string(), team.id.to_string()],
                )
                .map_err(storage_error)?;
            }
            if let (Some(task_id), None) = (task_id, dispatch_id) {
                admit_manual_task_in_tx(&tx, team.id, member_id, task_id, input, true)?;
            }
            let running: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_member_runs
                     WHERE team_id=?1 AND member_id=?2 AND status='running')",
                    params![team.id.to_string(), member_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if running != 0 {
                return Err(RpcError::new(CONFLICT, "team member is busy"));
            }
            let dispatched: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_task_dispatches
                     WHERE team_id=?1 AND member_id=?2 AND status IN ('dispatched','running'))",
                    params![team.id.to_string(), member_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if dispatched != 0 {
                return Err(RpcError::new(CONFLICT, "team member is busy"));
            }
            let message_id = Uuid::new_v4();
            tx.execute(
                "INSERT INTO team_messages(id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at)
                 VALUES (?1,?2,?3,NULL,?3,'user',?4,'pending',?5)",
                params![
                    message_id.to_string(),
                    team.id.to_string(),
                    member_id.to_string(),
                    input,
                    run.created_at
                ],
            )
            .map_err(storage_error)?;
            tx.execute(
                "INSERT INTO team_member_runs(id,team_id,member_id,task_id,dispatch_id,attempt,
                 status,selection_json,input,user_message_id,created_at,tools,limits_json)
                 VALUES (?1,?2,?3,?4,?5,?6,'running',?7,?8,?9,?10,1,?11)",
                params![
                    run.id.to_string(),
                    team.id.to_string(),
                    member_id.to_string(),
                    task_id.map(|id| id.to_string()),
                    dispatch_id.map(|id| id.to_string()),
                    i64::try_from(run.attempt).unwrap_or(1),
                    selection_json,
                    input,
                    message_id.to_string(),
                    run.created_at,
                    limits_json
                ],
            )
            .map_err(storage_error)?;
            if let Some(trigger) = trigger {
                Self::bind_member_delivery(&tx, team.id, member_id, trigger, run.id)?;
            }
            tx.execute(
                "UPDATE teams SET revision=revision+1 WHERE id=?1",
                [team.id.to_string()],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(run)
        })();
        self.business_result(result)
    }

    pub fn run_by_id(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<Option<MemberRun>, RpcError> {
        self.run_for_session(session, run_id, member_id)
            .map(|value| value.map(|(run, _)| run))
    }

    fn run_for_session(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<Option<(MemberRun, Uuid)>, RpcError> {
        self.db
            .query_row(
                "SELECT run.id,run.team_id,run.member_id,run.task_id,run.dispatch_id,run.attempt,
                        run.status,run.selection_json,run.input,
                        run.output,run.finish_reason,run.usage_json,run.error_kind,run.error_code,
                        run.http_status,run.created_at,run.finished_at,run.tools,run.steps_used,
                        run.requests_used,run.tools_used,run.active_ms,run.user_message_id
                 FROM team_member_runs run JOIN teams team ON team.id=run.team_id
                 WHERE run.id=?1 AND run.member_id=?2 AND team.root_session_id=?3",
                params![
                    run_id.to_string(),
                    member_id.to_string(),
                    session.to_string()
                ],
                |row| Ok((member_run_row(row)?, uuid_column(row, 22)?)),
            )
            .optional()
            .map_err(storage_error)
    }

    fn member_steps_for_run(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<Vec<MemberStep>, RpcError> {
        self.db
            .prepare(
                "SELECT step.id,step.team_id,step.member_id,step.run_id,step.step_index,
                        step.request_sha256,step.finish_reason,step.usage_json,
                        step.error_kind,step.error_code,step.http_status,step.created_at,
                        step.completed_at
                 FROM team_member_steps step
                 JOIN team_member_runs run ON run.id=step.run_id
                 JOIN teams team ON team.id=run.team_id
                 WHERE run.id=?1 AND run.member_id=?2 AND team.root_session_id=?3
                 ORDER BY step.step_index",
            )
            .map_err(storage_error)?
            .query_map(
                params![
                    run_id.to_string(),
                    member_id.to_string(),
                    session.to_string()
                ],
                member_step_row,
            )
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    /// Prepare one provider step before a request is sent. The full canonical
    /// request, model selection and tools are persisted and hashed in the same
    /// transaction that advances steps_used/requests_used.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_member_step(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        step_index: u32,
        request: &Value,
        model_selection: &ModelSelection,
        tools: &Value,
        process_epoch: Option<&str>,
    ) -> std::result::Result<MemberStep, RpcError> {
        self.prepare_member_step_with_deliveries(
            session,
            run_id,
            member_id,
            step_index,
            request,
            model_selection,
            tools,
            process_epoch,
            &[],
            "",
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare_member_step_with_deliveries(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        step_index: u32,
        request: &Value,
        model_selection: &ModelSelection,
        tools: &Value,
        process_epoch: Option<&str>,
        delivery_ids: &[Uuid],
        injected_at: &str,
    ) -> std::result::Result<MemberStep, RpcError> {
        if step_index == 0 {
            return Err(RpcError::invalid_params("step_index must be positive"));
        }
        if !request.is_object() {
            return Err(RpcError::invalid_params(
                "member step request must be an object",
            ));
        }
        if !tools.is_array() {
            return Err(RpcError::invalid_params(
                "member step tools must be an array",
            ));
        }
        validate_selection(model_selection)?;
        self.require_active(session)?;
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if run.status != "running" {
            return Err(RpcError::new(CONFLICT, "member run is no longer running"));
        }
        let request_json = serde_json::to_string(request).map_err(storage_error)?;
        if request_json.len() > MAX_MEMBER_STEP_REQUEST_BYTES {
            return Err(RpcError::invalid_params("member step request is too large"));
        }
        let request_sha256 = format!("{:x}", Sha256::digest(request_json.as_bytes()));
        let model_selection_json = serde_json::to_string(model_selection).map_err(storage_error)?;
        let tools_json = serde_json::to_string(tools).map_err(storage_error)?;
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let live = tx
                .query_row(
                    "SELECT run.status,run.tools,run.selection_json,run.steps_used,
                            run.requests_used,run.limits_json,
                            member.role,member.status
                     FROM team_member_runs run
                     JOIN team_members member ON member.id=run.member_id AND member.team_id=run.team_id
                     JOIN teams team ON team.id=run.team_id
                     WHERE run.id=?1 AND run.member_id=?2 AND team.root_session_id=?3",
                    params![
                        run_id.to_string(),
                        member_id.to_string(),
                        session.to_string()
                    ],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
                            u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
                            row.get::<_, Option<String>>(5)?,
                            row.get::<_, String>(6)?,
                            row.get::<_, String>(7)?,
                        ))
                    },
                )
                .optional()
                .map_err(storage_error)?
                .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
            let (
                status,
                tools_flag,
                selection_json,
                steps,
                requests,
                limits_json,
                role,
                member_status,
            ) = live;
            if status != "running" {
                return Err(RpcError::new(CONFLICT, "member run is no longer running"));
            }
            if tools_flag == 0 {
                return Err(RpcError::new(CONFLICT, "member run does not use tools"));
            }
            if role != MEMBER_ROLE_MEMBER || member_status != MEMBER_STATUS_ACTIVE {
                return Err(RpcError::new(CONFLICT, "team member is unavailable"));
            }
            if selection_json.as_deref() != Some(model_selection_json.as_str()) {
                return Err(RpcError::new(
                    CONFLICT,
                    "member run model selection changed",
                ));
            }
            ensure_member_run_dispatch(&tx, &run, process_epoch)?;
            let limits = parse_member_limits(limits_json)?;
            let expected = steps
                .checked_add(1)
                .ok_or_else(|| member_budget_error("steps"))?;
            if u64::from(step_index) != expected {
                let existing: Option<(String, String, String)> = tx
                    .query_row(
                        "SELECT request_sha256,model_selection_json,tools_json
                         FROM team_member_steps
                         WHERE run_id=?1 AND step_index=?2",
                        params![run_id.to_string(), i64::from(step_index)],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()
                    .map_err(storage_error)?;
                if let Some((stored_sha, stored_selection, stored_tools)) = existing
                    && stored_sha == request_sha256
                    && stored_selection == model_selection_json
                    && stored_tools == tools_json
                {
                    return tx
                        .query_row(
                            "SELECT id,team_id,member_id,run_id,step_index,request_sha256,
                                    finish_reason,usage_json,error_kind,error_code,http_status,
                                    created_at,completed_at
                             FROM team_member_steps WHERE run_id=?1 AND step_index=?2",
                            params![run_id.to_string(), i64::from(step_index)],
                            member_step_row,
                        )
                        .map_err(storage_error);
                }
                return Err(RpcError::new(CONFLICT, "member step order mismatch"));
            }
            let max_steps = member_limits_u64(&limits, "max_steps")?;
            let max_requests = member_limits_u64(&limits, "max_requests")?;
            if expected > max_steps {
                return Err(member_budget_error("steps"));
            }
            if requests + 1 > max_requests {
                return Err(member_budget_error("requests"));
            }
            let step_id = Uuid::new_v4();
            let now = now_timestamp();
            tx.execute(
                "INSERT INTO team_member_steps(id,team_id,member_id,run_id,step_index,
                 request_json,request_sha256,model_selection_json,tools_json,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    step_id.to_string(),
                    run.team_id.to_string(),
                    member_id.to_string(),
                    run_id.to_string(),
                    i64::from(step_index),
                    request_json,
                    request_sha256,
                    model_selection_json,
                    tools_json,
                    now
                ],
            )
            .map_err(storage_error)?;
            let changed = tx
                .execute(
                    "UPDATE team_member_runs
                     SET steps_used=steps_used+1,requests_used=requests_used+1
                     WHERE id=?1 AND member_id=?2 AND status='running'
                       AND steps_used=?3 AND requests_used=?4",
                    params![
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::try_from(steps).unwrap_or(i64::MAX),
                        i64::try_from(requests).unwrap_or(i64::MAX)
                    ],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Err(RpcError::new(CONFLICT, "member run step ownership changed"));
            }
            let step = tx
                .query_row(
                    "SELECT id,team_id,member_id,run_id,step_index,request_sha256,
                            finish_reason,usage_json,error_kind,error_code,http_status,
                            created_at,completed_at
                     FROM team_member_steps WHERE id=?1",
                    [step_id.to_string()],
                    member_step_row,
                )
                .map_err(storage_error)?;
            Self::record_member_deliveries(
                &tx,
                run.team_id,
                member_id,
                run_id,
                delivery_ids,
                injected_at,
            )?;
            tx.commit().map_err(storage_error)?;
            Ok(step)
        })();
        self.business_result(result)
    }

    /// Record a provider response or provider error as step evidence. It never
    /// changes the run, task or completion and therefore remains safe after a
    /// terminal/late transition. First evidence wins; repeated writes are
    /// idempotent and cannot overwrite a completed step.
    #[allow(clippy::too_many_arguments)]
    pub fn record_member_step_response(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        step_index: u32,
        response: Option<&Value>,
        finish_reason: Option<&str>,
        usage: Option<&Value>,
        error: Option<&MemberStepError>,
    ) -> std::result::Result<MemberStep, RpcError> {
        if step_index == 0 || (response.is_none() && error.is_none()) {
            return Err(RpcError::invalid_params(
                "step response requires a response or provider error",
            ));
        }
        if let Some(error) = error {
            if error.kind.trim().is_empty()
                || error.code.trim().is_empty()
                || error.kind.len() > 128
                || error.code.len() > 128
                || error
                    .kind
                    .chars()
                    .chain(error.code.chars())
                    .any(char::is_control)
            {
                return Err(RpcError::invalid_params("member step error is invalid"));
            }
            if error
                .http_status
                .is_some_and(|status| !(100..=599).contains(&status))
            {
                return Err(RpcError::invalid_params(
                    "member step HTTP status is invalid",
                ));
            }
        }
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if !run.tools {
            return Err(RpcError::new(CONFLICT, "member run does not use tools"));
        }
        let response_json = response
            .map(|value| serde_json::to_string(value).map_err(storage_error))
            .transpose()?;
        let usage_json = usage
            .map(|value| serde_json::to_string(value).map_err(storage_error))
            .transpose()?;
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let existing: Option<MemberStepResponseState> = tx
                .query_row(
                    "SELECT response_json,finish_reason,error_kind,error_code,http_status
                     FROM team_member_steps WHERE run_id=?1 AND member_id=?2 AND step_index=?3",
                    params![
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::from(step_index)
                    ],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .optional()
                .map_err(storage_error)?;
            let Some((old_response, old_finish, old_error_kind, old_error_code, old_http)) =
                existing
            else {
                return Err(RpcError::new(NOT_FOUND, "member step not found"));
            };
            if old_response.is_some() || old_error_kind.is_some() || old_error_code.is_some() {
                return tx
                    .query_row(
                        "SELECT id,team_id,member_id,run_id,step_index,request_sha256,
                                finish_reason,usage_json,error_kind,error_code,http_status,
                                created_at,completed_at
                         FROM team_member_steps WHERE run_id=?1 AND member_id=?2 AND step_index=?3",
                        params![
                            run_id.to_string(),
                            member_id.to_string(),
                            i64::from(step_index)
                        ],
                        member_step_row,
                    )
                    .map_err(storage_error);
            }
            let now = now_timestamp();
            let changed = tx
                .execute(
                    "UPDATE team_member_steps
                     SET response_json=?1,finish_reason=?2,usage_json=?3,error_kind=?4,
                         error_code=?5,http_status=?6,completed_at=?7
                     WHERE run_id=?8 AND member_id=?9 AND step_index=?10
                       AND response_json IS NULL AND error_kind IS NULL AND error_code IS NULL",
                    params![
                        response_json,
                        finish_reason.or(old_finish.as_deref()),
                        usage_json,
                        error.map(|value| value.kind.as_str()),
                        error.map(|value| value.code.as_str()),
                        error
                            .and_then(|value| value.http_status)
                            .map(i64::from)
                            .or(old_http),
                        now,
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::from(step_index)
                    ],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Err(RpcError::new(CONFLICT, "member step evidence changed"));
            }
            let step = tx
                .query_row(
                    "SELECT id,team_id,member_id,run_id,step_index,request_sha256,
                            finish_reason,usage_json,error_kind,error_code,http_status,
                            created_at,completed_at
                     FROM team_member_steps WHERE run_id=?1 AND member_id=?2 AND step_index=?3",
                    params![
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::from(step_index)
                    ],
                    member_step_row,
                )
                .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(step)
        })();
        self.business_result(result)
    }

    fn member_tool_calls_for_run(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<Vec<MemberToolCall>, RpcError> {
        self.db
            .prepare(
                "SELECT call.id,call.team_id,call.member_id,call.run_id,call.step_index,
                        call.provider_tool_id,call.tool_name,call.status,call.risk,call.effect,
                        call.format_error,call.created_at,call.started_at,call.finished_at
                 FROM team_member_tool_calls call
                 JOIN team_member_runs run ON run.id=call.run_id
                 JOIN teams team ON team.id=run.team_id
                 WHERE call.run_id=?1 AND call.member_id=?2 AND team.root_session_id=?3
                 ORDER BY call.created_at,call.rowid",
            )
            .map_err(storage_error)?
            .query_map(
                params![
                    run_id.to_string(),
                    member_id.to_string(),
                    session.to_string()
                ],
                member_tool_call_row,
            )
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    fn member_tool_count_for_run(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<i64, RpcError> {
        self.db
            .query_row(
                "SELECT COALESCE(SUM(call.counted),0)
                 FROM team_member_tool_calls call
                 JOIN team_member_runs run ON run.id=call.run_id
                 JOIN teams team ON team.id=run.team_id
                 WHERE call.run_id=?1 AND call.member_id=?2 AND team.root_session_id=?3",
                params![
                    run_id.to_string(),
                    member_id.to_string(),
                    session.to_string()
                ],
                |row| row.get(0),
            )
            .map_err(storage_error)
    }

    /// Persist the model's tool intent before any prepare/execute. The call is
    /// allowed to name any tool here; the runtime is responsible for denying a
    /// non-allowlisted call with a result row, never for executing it.
    #[allow(clippy::too_many_arguments)]
    pub fn record_member_tool_intent(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        step_index: u32,
        call_id: Uuid,
        provider_tool_id: &str,
        tool_name: &str,
        arguments_raw: &str,
        process_epoch: Option<&str>,
    ) -> std::result::Result<MemberToolCall, RpcError> {
        if step_index == 0 || call_id.is_nil() {
            return Err(RpcError::invalid_params("invalid member tool identity"));
        }
        if provider_tool_id.trim().is_empty()
            || provider_tool_id.len() > MAX_MEMBER_TOOL_PROVIDER_ID_BYTES
            || tool_name.trim().is_empty()
            || tool_name.len() > MAX_MEMBER_TOOL_NAME_BYTES
            || arguments_raw.len() > MAX_MEMBER_TOOL_ARGUMENT_BYTES
            || provider_tool_id.chars().any(char::is_control)
            || tool_name.chars().any(char::is_control)
        {
            return Err(RpcError::invalid_params("invalid live member tool intent"));
        }
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if !run.tools {
            return Err(RpcError::new(CONFLICT, "member run does not use tools"));
        }
        self.require_active(session)?;
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let limits = ensure_member_tool_run_live(&tx, &run, process_epoch)?;
            let step_exists: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_member_steps
                     WHERE run_id=?1 AND member_id=?2 AND step_index=?3)",
                    params![
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::from(step_index)
                    ],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if step_exists == 0 {
                return Err(RpcError::new(NOT_FOUND, "member step not found"));
            }
            let existing: Option<(i64, String, String, String)> = tx
                .query_row(
                    "SELECT step_index,provider_tool_id,tool_name,arguments_raw
                     FROM team_member_tool_calls WHERE id=?1 AND run_id=?2 AND member_id=?3",
                    params![
                        call_id.to_string(),
                        run_id.to_string(),
                        member_id.to_string()
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()
                .map_err(storage_error)?;
            if let Some((stored_step, stored_provider, stored_name, stored_args)) = existing {
                if stored_step == i64::from(step_index)
                    && stored_provider == provider_tool_id
                    && stored_name == tool_name
                    && stored_args == arguments_raw
                {
                    return tx
                        .query_row(
                            "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                                    tool_name,status,risk,effect,format_error,created_at,
                                    started_at,finished_at
                             FROM team_member_tool_calls WHERE id=?1",
                            [call_id.to_string()],
                            member_tool_call_row,
                        )
                        .map_err(storage_error);
                }
                return Err(RpcError::new(CONFLICT, "member tool intent changed"));
            }
            let used: u64 = tx
                .query_row(
                    "SELECT tools_used FROM team_member_runs
                     WHERE id=?1 AND member_id=?2 AND status='running'",
                    params![run_id.to_string(), member_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            let max_tools = member_limits_u64(&limits, "max_tool_calls")?;
            if used >= max_tools {
                return Err(member_budget_error("tool_calls"));
            }
            let now = now_timestamp();
            tx.execute(
                "INSERT INTO team_member_tool_calls(id,team_id,member_id,run_id,step_index,
                 provider_tool_id,tool_name,arguments_raw,status,format_error,created_at,counted)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'intent',0,?9,1)",
                params![
                    call_id.to_string(),
                    run.team_id.to_string(),
                    member_id.to_string(),
                    run_id.to_string(),
                    i64::from(step_index),
                    provider_tool_id,
                    tool_name,
                    arguments_raw,
                    now
                ],
            )
            .map_err(storage_error)?;
            let changed = tx
                .execute(
                    "UPDATE team_member_runs SET tools_used=tools_used+1
                     WHERE id=?1 AND member_id=?2 AND status='running' AND tools_used=?3",
                    params![
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::try_from(used).unwrap_or(i64::MAX)
                    ],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Err(RpcError::new(CONFLICT, "member run tool counter changed"));
            }
            let call = tx
                .query_row(
                    "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                            tool_name,status,risk,effect,format_error,created_at,
                            started_at,finished_at
                     FROM team_member_tool_calls WHERE id=?1",
                    [call_id.to_string()],
                    member_tool_call_row,
                )
                .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(call)
        })();
        self.business_result(result)
    }

    /// Persist a tool call that the provider returned after the run already
    /// spent its complete tool-call budget. The row is durable evidence only:
    /// counted=0, status=interrupted, effect=none and no run counter change.
    #[allow(clippy::too_many_arguments)]
    pub fn record_member_tool_budget_rejection(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        step_index: u32,
        call_id: Uuid,
        provider_tool_id: &str,
        tool_name: &str,
        arguments_raw: &str,
        result_value: &Value,
        format_error: bool,
        process_epoch: Option<&str>,
    ) -> std::result::Result<MemberToolCall, RpcError> {
        if step_index == 0 || call_id.is_nil() {
            return Err(RpcError::invalid_params("invalid member tool identity"));
        }
        let persisted = PersistedToolCall::new(provider_tool_id, tool_name, arguments_raw);
        let provider_tool_id = persisted.provider_tool_id.as_str();
        let tool_name = persisted.tool_name.as_str();
        let arguments_raw = persisted.arguments_raw.as_str();
        let format_error = format_error || persisted.format_error;
        let result_json = serde_json::to_string(result_value).map_err(storage_error)?;
        if result_json.len() > MAX_MEMBER_STEP_REQUEST_BYTES {
            return Err(RpcError::invalid_params("member tool result is too large"));
        }
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if !run.tools {
            return Err(RpcError::new(CONFLICT, "member run does not use tools"));
        }
        self.require_active(session)?;
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let limits = ensure_member_tool_run_live(&tx, &run, process_epoch)?;
            let step_exists: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_member_steps
                     WHERE run_id=?1 AND member_id=?2 AND step_index=?3)",
                    params![
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::from(step_index)
                    ],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if step_exists == 0 {
                return Err(RpcError::new(NOT_FOUND, "member step not found"));
            }
            let existing: Option<(i64, String, String, String)> = tx
                .query_row(
                    "SELECT step_index,provider_tool_id,tool_name,arguments_raw
                     FROM team_member_tool_calls WHERE id=?1 AND run_id=?2 AND member_id=?3",
                    params![
                        call_id.to_string(),
                        run_id.to_string(),
                        member_id.to_string()
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()
                .map_err(storage_error)?;
            if let Some((stored_step, stored_provider, stored_name, stored_args)) = existing {
                if stored_step != i64::from(step_index)
                    || stored_provider != provider_tool_id
                    || stored_name != tool_name
                    || stored_args != arguments_raw
                {
                    return Err(RpcError::new(CONFLICT, "member tool intent changed"));
                }
                return tx
                    .query_row(
                        "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                                tool_name,status,risk,effect,format_error,created_at,
                                started_at,finished_at
                         FROM team_member_tool_calls WHERE id=?1",
                        [call_id.to_string()],
                        member_tool_call_row,
                    )
                    .map_err(storage_error);
            }
            let used: u64 = tx
                .query_row(
                    "SELECT tools_used FROM team_member_runs
                     WHERE id=?1 AND member_id=?2 AND status='running'",
                    params![run_id.to_string(), member_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            let max_tools = member_limits_u64(&limits, "max_tool_calls")?;
            if used < max_tools {
                return Err(RpcError::new(
                    CONFLICT,
                    "member tool budget is not exhausted",
                ));
            }
            let now = now_timestamp();
            tx.execute(
                "INSERT INTO team_member_tool_calls(id,team_id,member_id,run_id,step_index,
                 provider_tool_id,tool_name,arguments_raw,status,effect,result_json,
                 counted,format_error,created_at,finished_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'interrupted','none',?9,0,?10,?11,?11)",
                params![
                    call_id.to_string(),
                    run.team_id.to_string(),
                    member_id.to_string(),
                    run_id.to_string(),
                    i64::from(step_index),
                    provider_tool_id,
                    tool_name,
                    arguments_raw,
                    result_json,
                    i64::from(format_error),
                    now
                ],
            )
            .map_err(storage_error)?;
            let call = tx
                .query_row(
                    "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                            tool_name,status,risk,effect,format_error,created_at,
                            started_at,finished_at
                     FROM team_member_tool_calls WHERE id=?1",
                    [call_id.to_string()],
                    member_tool_call_row,
                )
                .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(call)
        })();
        self.business_result(result)
    }

    /// Terminal-safe evidence for a provider tool call whose execution never
    /// reached a durable row. This never executes a tool and never changes the
    /// run/task/completion or a counter.
    #[allow(clippy::too_many_arguments)]
    pub fn record_member_tool_interrupted_evidence(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        step_index: u32,
        call_id: Uuid,
        provider_tool_id: &str,
        tool_name: &str,
        arguments_raw: &str,
        result_value: &Value,
        format_error: bool,
        process_epoch: Option<&str>,
    ) -> std::result::Result<MemberToolCall, RpcError> {
        if step_index == 0 || call_id.is_nil() {
            return Err(RpcError::invalid_params("invalid member tool identity"));
        }
        let persisted = PersistedToolCall::new(provider_tool_id, tool_name, arguments_raw);
        let provider_tool_id = persisted.provider_tool_id.as_str();
        let tool_name = persisted.tool_name.as_str();
        let arguments_raw = persisted.arguments_raw.as_str();
        let format_error = format_error || persisted.format_error;
        let result_json = serde_json::to_string(result_value).map_err(storage_error)?;
        if result_json.len() > MAX_MEMBER_STEP_REQUEST_BYTES {
            return Err(RpcError::invalid_params("member tool result is too large"));
        }
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if !run.tools {
            return Err(RpcError::new(CONFLICT, "member run does not use tools"));
        }
        if run.status == "running" {
            self.require_active(session)?;
        }
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            if run.status == "running" {
                ensure_member_tool_run_live(&tx, &run, process_epoch)?;
            }
            let step_exists: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_member_steps
                     WHERE run_id=?1 AND member_id=?2 AND step_index=?3)",
                    params![
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::from(step_index)
                    ],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if step_exists == 0 {
                return Err(RpcError::new(NOT_FOUND, "member step not found"));
            }
            let existing_by_provider: Option<String> = tx
                .query_row(
                    "SELECT id FROM team_member_tool_calls
                     WHERE run_id=?1 AND member_id=?2 AND step_index=?3
                       AND provider_tool_id=?4
                     ORDER BY rowid LIMIT 1",
                    params![
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::from(step_index),
                        provider_tool_id
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            if let Some(existing_id) = existing_by_provider {
                return tx
                    .query_row(
                        "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                                tool_name,status,risk,effect,format_error,created_at,
                                started_at,finished_at
                         FROM team_member_tool_calls WHERE id=?1",
                        [existing_id],
                        member_tool_call_row,
                    )
                    .map_err(storage_error);
            }
            let same_call: Option<String> = tx
                .query_row(
                    "SELECT provider_tool_id FROM team_member_tool_calls
                     WHERE id=?1 AND run_id=?2 AND member_id=?3",
                    params![
                        call_id.to_string(),
                        run_id.to_string(),
                        member_id.to_string()
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            if same_call.is_some() {
                return Err(RpcError::new(
                    CONFLICT,
                    "member tool call id already belongs to another provider call",
                ));
            }
            let now = now_timestamp();
            tx.execute(
                "INSERT INTO team_member_tool_calls(id,team_id,member_id,run_id,step_index,
                 provider_tool_id,tool_name,arguments_raw,status,effect,result_json,
                 counted,format_error,created_at,finished_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'interrupted','none',?9,0,?10,?11,?11)",
                params![
                    call_id.to_string(),
                    run.team_id.to_string(),
                    member_id.to_string(),
                    run_id.to_string(),
                    i64::from(step_index),
                    provider_tool_id,
                    tool_name,
                    arguments_raw,
                    result_json,
                    i64::from(format_error),
                    now
                ],
            )
            .map_err(storage_error)?;
            let call = tx
                .query_row(
                    "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                            tool_name,status,risk,effect,format_error,created_at,
                            started_at,finished_at
                     FROM team_member_tool_calls WHERE id=?1",
                    [call_id.to_string()],
                    member_tool_call_row,
                )
                .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(call)
        })();
        self.business_result(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_member_tool_prepared(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        step_index: u32,
        call_id: Uuid,
        plan_hash: &str,
        risk: &str,
        effect: &str,
        process_epoch: Option<&str>,
    ) -> std::result::Result<MemberToolCall, RpcError> {
        if call_id.is_nil()
            || plan_hash.trim().is_empty()
            || plan_hash.len() > 128
            || !matches!(risk, "allow" | "ask" | "manual")
            || !matches!(effect, "none" | "read" | "unknown")
        {
            return Err(RpcError::invalid_params("invalid prepared member tool"));
        }
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if !run.tools {
            return Err(RpcError::new(CONFLICT, "member run does not use tools"));
        }
        self.require_active(session)?;
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            ensure_member_tool_run_live(&tx, &run, process_epoch)?;
            let current: Option<MemberToolState> = tx
                .query_row(
                    "SELECT status,risk,effect,plan_hash FROM team_member_tool_calls
                     WHERE id=?1 AND run_id=?2 AND member_id=?3 AND step_index=?4",
                    params![
                        call_id.to_string(),
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::from(step_index)
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()
                .map_err(storage_error)?;
            let Some((status, old_risk, old_effect, old_plan_hash)) = current else {
                return Err(RpcError::new(NOT_FOUND, "member tool call not found"));
            };
            if status == "prepared"
                && old_risk.as_deref() == Some(risk)
                && old_effect.as_deref() == Some(effect)
                && old_plan_hash.as_deref() == Some(plan_hash)
            {
                return tx
                    .query_row(
                        "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                                tool_name,status,risk,effect,format_error,created_at,
                                started_at,finished_at
                         FROM team_member_tool_calls WHERE id=?1",
                        [call_id.to_string()],
                        member_tool_call_row,
                    )
                    .map_err(storage_error);
            }
            if status != "intent" {
                return Err(RpcError::new(
                    CONFLICT,
                    "member tool state is not prepareable",
                ));
            }
            let changed = tx
                .execute(
                    "UPDATE team_member_tool_calls
                     SET status='prepared',plan_hash=?1,risk=?2,effect=?3
                     WHERE id=?4 AND run_id=?5 AND member_id=?6 AND status='intent'",
                    params![
                        plan_hash,
                        risk,
                        effect,
                        call_id.to_string(),
                        run_id.to_string(),
                        member_id.to_string()
                    ],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Err(RpcError::new(CONFLICT, "member tool preparation changed"));
            }
            let call = tx
                .query_row(
                    "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                            tool_name,status,risk,effect,format_error,created_at,
                            started_at,finished_at
                     FROM team_member_tool_calls WHERE id=?1",
                    [call_id.to_string()],
                    member_tool_call_row,
                )
                .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(call)
        })();
        self.business_result(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_member_tool_started(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        step_index: u32,
        call_id: Uuid,
        process_epoch: Option<&str>,
    ) -> std::result::Result<MemberToolCall, RpcError> {
        if call_id.is_nil() {
            return Err(RpcError::invalid_params("member tool id must be non-nil"));
        }
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if !run.tools {
            return Err(RpcError::new(CONFLICT, "member run does not use tools"));
        }
        self.require_active(session)?;
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            ensure_member_tool_run_live(&tx, &run, process_epoch)?;
            let current: Option<(String, Option<String>)> = tx
                .query_row(
                    "SELECT status,started_at FROM team_member_tool_calls
                     WHERE id=?1 AND run_id=?2 AND member_id=?3 AND step_index=?4",
                    params![
                        call_id.to_string(),
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::from(step_index)
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(storage_error)?;
            let Some((status, started_at)) = current else {
                return Err(RpcError::new(NOT_FOUND, "member tool call not found"));
            };
            if status == "started" {
                let _ = started_at;
                return tx
                    .query_row(
                        "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                                tool_name,status,risk,effect,format_error,created_at,
                                started_at,finished_at
                         FROM team_member_tool_calls WHERE id=?1",
                        [call_id.to_string()],
                        member_tool_call_row,
                    )
                    .map_err(storage_error);
            }
            if status != "prepared" {
                return Err(RpcError::new(
                    CONFLICT,
                    "member tool state is not startable",
                ));
            }
            let now = now_timestamp();
            let changed = tx
                .execute(
                    "UPDATE team_member_tool_calls
                     SET status='started',started_at=?1
                     WHERE id=?2 AND run_id=?3 AND member_id=?4 AND status='prepared'",
                    params![
                        now,
                        call_id.to_string(),
                        run_id.to_string(),
                        member_id.to_string()
                    ],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Err(RpcError::new(CONFLICT, "member tool start changed"));
            }
            let call = tx
                .query_row(
                    "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                            tool_name,status,risk,effect,format_error,created_at,
                            started_at,finished_at
                     FROM team_member_tool_calls WHERE id=?1",
                    [call_id.to_string()],
                    member_tool_call_row,
                )
                .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(call)
        })();
        self.business_result(result)
    }

    /// Record a tool result. While the run is live this is an ownership-checked
    /// normal write; after any terminal transition it is evidence only and must
    /// not touch the run, task or completion.
    #[allow(clippy::too_many_arguments)]
    pub fn record_member_tool_result(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        step_index: u32,
        call_id: Uuid,
        result_value: &Value,
        effect: &str,
        format_error: bool,
        process_epoch: Option<&str>,
    ) -> std::result::Result<MemberToolCall, RpcError> {
        if call_id.is_nil() || !matches!(effect, "none" | "read" | "unknown" | "confirmed") {
            return Err(RpcError::invalid_params("invalid member tool result"));
        }
        let result_json = serde_json::to_string(result_value).map_err(storage_error)?;
        if result_json.len() > MAX_MEMBER_STEP_REQUEST_BYTES {
            return Err(RpcError::invalid_params("member tool result is too large"));
        }
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if !run.tools {
            return Err(RpcError::new(CONFLICT, "member run does not use tools"));
        }
        if run.status == "running" {
            self.require_active(session)?;
        }
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let live = run.status == "running";
            if live {
                ensure_member_tool_run_live(&tx, &run, process_epoch)?;
            }
            let current: Option<(String, String, Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT status,tool_name,result_json,started_at
                     FROM team_member_tool_calls
                     WHERE id=?1 AND run_id=?2 AND member_id=?3 AND step_index=?4",
                    params![
                        call_id.to_string(),
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::from(step_index)
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()
                .map_err(storage_error)?;
            let Some((status, tool_name, old_result, old_started)) = current else {
                return Err(RpcError::new(NOT_FOUND, "member tool call not found"));
            };
            validate_member_tool_effect(&tool_name, effect, result_value)?;
            if tool_name == MESSAGE_SEND_TOOL && effect == "confirmed" {
                let id = call_id.to_string();
                let has_message = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_messages m JOIN teams t ON t.id=m.team_id
                     JOIN inputs i ON i.id=m.id AND i.session_id=t.root_session_id AND i.origin='team_message'
                     WHERE m.id=?1 AND m.team_id=?2 AND m.sender_member_id=?3
                       AND m.recipient_member_id=t.leader_member_id AND m.status='delivered')",
                    params![id, run.team_id.to_string(), member_id.to_string()], |row| row.get::<_, bool>(0),
                ).map_err(storage_error)?;
                if !has_message
                    || result_value["result"]["message_id"].as_str() != Some(id.as_str())
                    || result_value["result"]["sent_to_leader"].as_bool() != Some(true)
                {
                    return Err(RpcError::invalid_params(
                        "confirmed effect requires a persisted team message",
                    ));
                }
            }
            if status == "result" || status == "denied" || old_result.is_some() {
                let _ = old_started;
                return tx
                    .query_row(
                        "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                                tool_name,status,risk,effect,format_error,created_at,
                                started_at,finished_at
                         FROM team_member_tool_calls WHERE id=?1",
                        [call_id.to_string()],
                        member_tool_call_row,
                    )
                    .map_err(storage_error);
            }
            if !live && is_member_kb_proposal(&tool_name) && effect != "confirmed" {
                return Err(RpcError::new(
                    CONFLICT,
                    "a late proposal result must remain confirmed evidence",
                ));
            }
            if live && status != "started" {
                return Err(RpcError::new(
                    CONFLICT,
                    "member tool state is not resultable",
                ));
            }
            if !live && (!matches!(status.as_str(), "started" | "unknown") || old_started.is_none())
            {
                return Err(RpcError::new(
                    CONFLICT,
                    "member tool state is not resultable",
                ));
            }
            let now = now_timestamp();
            let allowed = if live {
                "status='started'"
            } else {
                "status IN ('started','unknown') AND started_at IS NOT NULL"
            };
            let changed = tx
                .execute(
                    &format!(
                        "UPDATE team_member_tool_calls
                         SET status='result',effect=?1,result_json=?2,format_error=?3,finished_at=?4
                         WHERE id=?5 AND run_id=?6 AND member_id=?7 AND {allowed}"
                    ),
                    params![
                        effect,
                        result_json,
                        i64::from(format_error),
                        now,
                        call_id.to_string(),
                        run_id.to_string(),
                        member_id.to_string()
                    ],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Err(RpcError::new(CONFLICT, "member tool result changed"));
            }
            let call = tx
                .query_row(
                    "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                            tool_name,status,risk,effect,format_error,created_at,
                            started_at,finished_at
                     FROM team_member_tool_calls WHERE id=?1",
                    [call_id.to_string()],
                    member_tool_call_row,
                )
                .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(call)
        })();
        self.business_result(result)
    }

    /// Persist an explicit unsupported/malformed denial. It is only valid for
    /// a live call that never started; a terminal run cannot create a new denial
    /// (that would turn unknown evidence into a settled rejection).
    #[allow(clippy::too_many_arguments)]
    pub fn record_member_tool_denied(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        step_index: u32,
        call_id: Uuid,
        result_value: &Value,
        effect: &str,
        format_error: bool,
        process_epoch: Option<&str>,
    ) -> std::result::Result<MemberToolCall, RpcError> {
        if call_id.is_nil() || !matches!(effect, "none" | "read" | "unknown") {
            return Err(RpcError::invalid_params("invalid member tool denial"));
        }
        let result_json = serde_json::to_string(result_value).map_err(storage_error)?;
        if result_json.len() > MAX_MEMBER_STEP_REQUEST_BYTES {
            return Err(RpcError::invalid_params("member tool denial is too large"));
        }
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if !run.tools {
            return Err(RpcError::new(CONFLICT, "member run does not use tools"));
        }
        if run.status == "running" {
            self.require_active(session)?;
        }
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let current: Option<String> = tx
                .query_row(
                    "SELECT status FROM team_member_tool_calls
                     WHERE id=?1 AND run_id=?2 AND member_id=?3 AND step_index=?4",
                    params![
                        call_id.to_string(),
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::from(step_index)
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            let Some(current) = current else {
                return Err(if run.status == "running" {
                    RpcError::new(NOT_FOUND, "member tool call not found")
                } else {
                    RpcError::new(CONFLICT, "member tool denial requires a live run")
                });
            };
            if matches!(current.as_str(), "result" | "denied") {
                let call = tx
                    .query_row(
                        "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                                tool_name,status,risk,effect,format_error,created_at,
                                started_at,finished_at
                         FROM team_member_tool_calls WHERE id=?1",
                        [call_id.to_string()],
                        member_tool_call_row,
                    )
                    .map_err(storage_error)?;
                tx.commit().map_err(storage_error)?;
                return Ok(call);
            }
            if run.status != "running" {
                return Err(RpcError::new(
                    CONFLICT,
                    "member tool denial requires a live run",
                ));
            }
            ensure_member_tool_run_live(&tx, &run, process_epoch)?;
            if !matches!(current.as_str(), "intent" | "prepared") {
                return Err(RpcError::new(
                    CONFLICT,
                    "member tool denial cannot follow started state",
                ));
            }
            let now = now_timestamp();
            let changed = tx
                .execute(
                    "UPDATE team_member_tool_calls
                     SET status='denied',effect=?1,result_json=?2,format_error=?3,finished_at=?4
                     WHERE id=?5 AND run_id=?6 AND member_id=?7 AND step_index=?8
                       AND status IN ('intent','prepared')",
                    params![
                        effect,
                        result_json,
                        i64::from(format_error),
                        now,
                        call_id.to_string(),
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::from(step_index)
                    ],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Err(RpcError::new(CONFLICT, "member tool denial changed"));
            }
            let call = tx
                .query_row(
                    "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                            tool_name,status,risk,effect,format_error,created_at,
                            started_at,finished_at
                     FROM team_member_tool_calls WHERE id=?1",
                    [call_id.to_string()],
                    member_tool_call_row,
                )
                .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(call)
        })();
        self.business_result(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn mark_member_tool_unresolved(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        step_index: u32,
        call_id: Uuid,
        status: &str,
        reason: Option<&str>,
        process_epoch: Option<&str>,
    ) -> std::result::Result<MemberToolCall, RpcError> {
        if call_id.is_nil() || !matches!(status, "unknown" | "interrupted") {
            return Err(RpcError::invalid_params("invalid unresolved tool state"));
        }
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if !run.tools {
            return Err(RpcError::new(CONFLICT, "member run does not use tools"));
        }
        if run.status == "running" {
            self.require_active(session)?;
        }
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            if run.status == "running" {
                ensure_member_tool_run_live(&tx, &run, process_epoch)?;
            }
            let current: Option<String> = tx
                .query_row(
                    "SELECT status FROM team_member_tool_calls
                     WHERE id=?1 AND run_id=?2 AND member_id=?3 AND step_index=?4",
                    params![
                        call_id.to_string(),
                        run_id.to_string(),
                        member_id.to_string(),
                        i64::from(step_index)
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            let Some(current) = current else {
                return Err(RpcError::new(NOT_FOUND, "member tool call not found"));
            };
            if matches!(current.as_str(), "result" | "denied") {
                return tx
                    .query_row(
                        "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                                tool_name,status,risk,effect,format_error,created_at,
                                started_at,finished_at
                         FROM team_member_tool_calls WHERE id=?1",
                        [call_id.to_string()],
                        member_tool_call_row,
                    )
                    .map_err(storage_error);
            }
            let now = now_timestamp();
            let effect = if status == "interrupted" {
                "none"
            } else {
                "unknown"
            };
            let note = reason.map(|value| value.chars().take(256).collect::<String>());
            let _ = note;
            let changed = tx
                .execute(
                    "UPDATE team_member_tool_calls
                     SET status=?1,effect=?2,finished_at=?3
                     WHERE id=?4 AND run_id=?5 AND member_id=?6
                       AND status IN ('intent','prepared','started','unknown','interrupted')",
                    params![
                        status,
                        effect,
                        now,
                        call_id.to_string(),
                        run_id.to_string(),
                        member_id.to_string()
                    ],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Err(RpcError::new(
                    CONFLICT,
                    "member tool unresolved state changed",
                ));
            }
            let call = tx
                .query_row(
                    "SELECT id,team_id,member_id,run_id,step_index,provider_tool_id,
                            tool_name,status,risk,effect,format_error,created_at,
                            started_at,finished_at
                     FROM team_member_tool_calls WHERE id=?1",
                    [call_id.to_string()],
                    member_tool_call_row,
                )
                .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(call)
        })();
        self.business_result(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mark_member_tool_unknown(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        step_index: u32,
        call_id: Uuid,
        reason: Option<&str>,
        process_epoch: Option<&str>,
    ) -> std::result::Result<MemberToolCall, RpcError> {
        self.mark_member_tool_unresolved(
            session,
            run_id,
            member_id,
            step_index,
            call_id,
            "unknown",
            reason,
            process_epoch,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mark_member_tool_interrupted(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        step_index: u32,
        call_id: Uuid,
        reason: Option<&str>,
        process_epoch: Option<&str>,
    ) -> std::result::Result<MemberToolCall, RpcError> {
        self.mark_member_tool_unresolved(
            session,
            run_id,
            member_id,
            step_index,
            call_id,
            "interrupted",
            reason,
            process_epoch,
        )
    }

    pub fn member_steps(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<Vec<MemberStep>, RpcError> {
        self.get_session(session)?;
        self.member_steps_for_run(session, run_id, member_id)
    }

    pub fn member_tool_calls(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<Vec<MemberToolCall>, RpcError> {
        self.get_session(session)?;
        self.member_tool_calls_for_run(session, run_id, member_id)
    }

    #[cfg(test)]
    pub(crate) fn member_tool_result_json_for_test(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<Option<String>, RpcError> {
        let value: Option<Option<String>> = self
            .db
            .query_row(
                "SELECT call.result_json
                 FROM team_member_tool_calls call
                 JOIN team_member_runs run ON run.id=call.run_id
                 JOIN teams team ON team.id=run.team_id
                 WHERE call.run_id=?1 AND call.member_id=?2
                   AND team.root_session_id=?3
                 ORDER BY call.rowid LIMIT 1",
                params![
                    run_id.to_string(),
                    member_id.to_string(),
                    session.to_string()
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        Ok(value.flatten())
    }

    fn recent_tools_for_team(
        &self,
        team_id: Uuid,
        limit: usize,
    ) -> std::result::Result<Vec<MemberToolCall>, RpcError> {
        self.db
            .prepare(
                "SELECT call.id,call.team_id,call.member_id,call.run_id,call.step_index,
                        call.provider_tool_id,call.tool_name,call.status,call.risk,call.effect,
                        call.format_error,call.created_at,call.started_at,call.finished_at
                 FROM team_member_tool_calls call
                 WHERE call.team_id=?1
                 ORDER BY call.created_at DESC,call.rowid DESC LIMIT ?2",
            )
            .map_err(storage_error)?
            .query_map(
                params![team_id.to_string(), i64::try_from(limit).unwrap_or(100)],
                member_tool_call_row,
            )
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    pub fn recent_member_tools(
        &self,
        session: Uuid,
        limit: u32,
    ) -> std::result::Result<Vec<MemberToolCall>, RpcError> {
        if !(1..=100).contains(&limit) {
            return Err(RpcError::invalid_params(
                "tool activity limit must be 1..=100",
            ));
        }
        self.get_session(session)?;
        let Some(team) = self.team(session)? else {
            return Ok(Vec::new());
        };
        self.recent_tools_for_team(team.id, usize::try_from(limit).unwrap_or(100))
    }

    /// Verify team-local replay evidence without replaying a provider request or
    /// executing a tool. The report contains counts and issue codes only; raw
    /// requests, responses, arguments and results never leave storage here.
    pub fn verify_member_run_replay(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<MemberReplayReport, RpcError> {
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        let mut report = MemberReplayReport {
            run_id,
            member_id,
            tools: run.tools,
            ..MemberReplayReport::default()
        };
        if !run.tools {
            report.issues.push("run is single-turn".into());
            return Ok(report);
        }
        if run.status == "running" {
            report.issues.push("run is still running".into());
        }
        let steps = self.member_steps_for_run(session, run_id, member_id)?;
        let tools = self.member_tool_calls_for_run(session, run_id, member_id)?;
        let counted = self.member_tool_count_for_run(session, run_id, member_id)?;
        report.steps = steps.len();
        report.tool_calls = tools.len();
        if u64::try_from(steps.len()).ok() != Some(run.steps_used) {
            report.issues.push("step counter mismatch".into());
        }
        if u64::try_from(steps.len()).ok() != Some(run.requests_used) {
            report.issues.push("request counter mismatch".into());
        }
        if u64::try_from(counted).ok() != Some(run.tools_used) {
            report.issues.push("tool counter mismatch".into());
        }
        let mut provider_ids_by_step: BTreeMap<u32, BTreeSet<String>> = BTreeMap::new();
        {
            let mut stmt = self
                .db
                .prepare(
                    "SELECT step_index,request_json,request_sha256,tools_json,
                            response_json,error_kind,error_code
                     FROM team_member_steps
                     WHERE run_id=?1 AND member_id=?2
                     ORDER BY step_index",
                )
                .map_err(storage_error)?;
            let rows = stmt
                .query_map(params![run_id.to_string(), member_id.to_string()], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                    ))
                })
                .map_err(storage_error)?;
            for (index, row) in rows.enumerate() {
                let (
                    step_index,
                    request_json,
                    request_sha256,
                    tools_json,
                    response,
                    error_kind,
                    error_code,
                ) = row.map_err(storage_error)?;
                if step_index != i64::try_from(index + 1).unwrap_or(i64::MAX) {
                    report
                        .issues
                        .push(format!("step {step_index} is out of order"));
                }
                let digest = format!("{:x}", Sha256::digest(request_json.as_bytes()));
                if digest != request_sha256 {
                    report
                        .issues
                        .push(format!("step {step_index} request hash mismatch"));
                }
                if serde_json::from_str::<Value>(&request_json).is_err() {
                    report
                        .issues
                        .push(format!("step {step_index} request is not JSON"));
                }
                if serde_json::from_str::<Value>(&tools_json)
                    .ok()
                    .is_none_or(|value| !value.is_array())
                {
                    report
                        .issues
                        .push(format!("step {step_index} tools are not an array"));
                }
                if response.is_none() && error_kind.is_none() && error_code.is_none() {
                    report
                        .issues
                        .push(format!("step {step_index} has no response or error"));
                }
                let provider_calls = response
                    .as_deref()
                    .and_then(persisted_tool_calls)
                    .unwrap_or_default();
                let step_number = u32::try_from(step_index).unwrap_or(u32::MAX);
                let mut provider_ids = BTreeSet::new();
                for provider_call in provider_calls {
                    if !provider_ids.insert(provider_call.provider_tool_id.clone()) {
                        report.issues.push(format!(
                            "step {step_index} has duplicate provider call {}",
                            provider_call.provider_tool_id
                        ));
                        continue;
                    }
                    let matches = tools
                        .iter()
                        .filter(|call| {
                            call.step_index == step_number
                                && call.provider_tool_id == provider_call.provider_tool_id
                        })
                        .count();
                    if matches == 0 {
                        report.issues.push(format!(
                            "step {step_index} provider call {} has no tool row",
                            provider_call.provider_tool_id
                        ));
                    } else if matches > 1 {
                        report.issues.push(format!(
                            "step {step_index} provider call {} has duplicate tool rows",
                            provider_call.provider_tool_id
                        ));
                    }
                }
                provider_ids_by_step.insert(step_number, provider_ids);
            }
        }
        for call in &tools {
            if !matches!(
                call.status.as_str(),
                "result" | "unknown" | "interrupted" | "denied"
            ) {
                report
                    .issues
                    .push(format!("tool {} is not settled", call.id));
            }
            if !steps.iter().any(|step| step.step_index == call.step_index) {
                report.issues.push(format!(
                    "tool {} references missing step {}",
                    call.id, call.step_index
                ));
            } else if let Some(provider_ids) = provider_ids_by_step.get(&call.step_index) {
                if !provider_ids.contains(&call.provider_tool_id) {
                    report.issues.push(format!(
                        "tool {} is not a provider call of step {}",
                        call.id, call.step_index
                    ));
                }
            } else {
                report.issues.push(format!(
                    "tool {} has no provider call evidence in step {}",
                    call.id, call.step_index
                ));
            }
        }
        report.ok = report.issues.is_empty();
        Ok(report)
    }

    fn completion_identity_for_run(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<(Option<Uuid>, Option<Uuid>), RpcError> {
        self.db
            .query_row(
                "SELECT completion.id,notice.id FROM team_completions completion
                 JOIN teams team ON team.id=completion.team_id
                 LEFT JOIN inputs notice ON notice.id=completion.id
                   AND notice.operation_id=completion.id
                   AND notice.origin IN ('team_completion','team_manual_completion','team_message')
                   AND notice.session_id=team.root_session_id
                   AND notice.created_at=completion.created_at
                 WHERE completion.run_id=?1 AND completion.member_id=?2
                   AND team.root_session_id=?3",
                params![
                    run_id.to_string(),
                    member_id.to_string(),
                    session.to_string()
                ],
                |row| Ok((uuid_column(row, 0)?, optional_uuid_column(row, 1)?)),
            )
            .optional()
            .map_err(storage_error)
            .map(|row| match row {
                Some((completion, notice)) => (Some(completion), notice),
                None => (None, None),
            })
    }

    pub fn completion_id_for_run(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<Option<Uuid>, RpcError> {
        self.completion_identity_for_run(session, run_id, member_id)
            .map(|identity| identity.0)
    }

    fn finalized_run(
        &self,
        session: Uuid,
        run: MemberRun,
        member_id: Uuid,
        late: bool,
    ) -> std::result::Result<FinalizedRun, RpcError> {
        let (completion_id, notice_input_id) =
            self.completion_identity_for_run(session, run.id, member_id)?;
        let completion_status = self.completion_status_for_run(session, run.id, member_id)?;
        let task_status = self.task_status_for_run(session, &run)?;
        Ok(FinalizedRun {
            run,
            late,
            completion_id,
            notice_input_id,
            completion_status,
            task_status,
        })
    }

    /// Read the task row's current status without assuming this finalize moved
    /// it. A predicate mismatch leaves the task where the last writer put it and
    /// observers must still see the truth.
    fn task_status_for_run(
        &self,
        session: Uuid,
        run: &MemberRun,
    ) -> std::result::Result<Option<String>, RpcError> {
        let Some(task_id) = run.task_id else {
            return Ok(None);
        };
        self.db
            .query_row(
                "SELECT task.status FROM team_tasks task
                 JOIN teams team ON team.id=task.team_id
                 WHERE task.id=?1 AND task.team_id=?2 AND team.root_session_id=?3",
                params![
                    task_id.to_string(),
                    run.team_id.to_string(),
                    session.to_string()
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)
    }

    pub fn completion_status_for_run(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<Option<String>, RpcError> {
        self.db
            .query_row(
                "SELECT completion.status FROM team_completions completion
                 JOIN teams team ON team.id=completion.team_id
                 WHERE completion.run_id=?1 AND completion.member_id=?2
                   AND team.root_session_id=?3",
                params![
                    run_id.to_string(),
                    member_id.to_string(),
                    session.to_string()
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)
    }

    fn completion_summary(output: &str, status: &str) -> String {
        let mut summary: String = output.chars().take(1024).collect();
        if summary.trim().is_empty() {
            summary = if status == "completed" {
                "member run completed".into()
            } else {
                "member run failed".into()
            };
        }
        summary
    }

    /// Insert the only durable wake artifact for an eligible automatic
    /// completion. The caller inserts the same-id completion in this transaction.
    fn insert_auto_completion_notice(
        tx: &rusqlite::Transaction<'_>,
        session: Uuid,
        run: &MemberRun,
        completion: &CompletionView,
    ) -> std::result::Result<Option<Uuid>, RpcError> {
        if run.dispatch_id.is_none() {
            return Ok(None);
        }
        if run.id != completion.run_id
            || run.member_id != completion.member_id
            || run.team_id.is_nil()
            || run.task_id != completion.task_id
        {
            return Err(
                RpcError::new(CONFLICT, "automatic completion identity is inconsistent")
                    .with_data(json!({"code":"team_completion_identity_mismatch"})),
            );
        }
        let source =
            CompletionNoticeSource::from_completion(run.team_id, completion).map_err(|reason| {
                RpcError::new(STORAGE_ERROR, "automatic completion notice is invalid")
                    .with_data(json!({"code":"team_completion_notice_invalid","reason":reason}))
            })?;
        let content = source.notice_content();
        if content.is_empty() || content.len() > MAX_COMPLETION_NOTICE_BYTES {
            return Err(RpcError::new(
                STORAGE_ERROR,
                "automatic completion notice exceeds its canonical bound",
            )
            .with_data(json!({"code":"team_completion_notice_invalid"})));
        }
        let id = completion.id.to_string();
        let reused: i64 = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM inputs WHERE id=?1 OR operation_id=?1
                    UNION ALL SELECT 1 FROM business_audits WHERE operation_id=?1 OR event_id=?1
                    UNION ALL SELECT 1 FROM verification_aliases
                      WHERE operation_id=?1 OR canonical_operation_id=?1
                    UNION ALL SELECT 1 FROM operations WHERE operation_id=?1 OR event_id=?1
                    UNION ALL SELECT 1 FROM event_index WHERE event_id=?1
                    UNION ALL SELECT 1 FROM team_messages WHERE id=?1
                    UNION ALL SELECT 1 FROM team_completions WHERE id=?1
                    UNION ALL SELECT 1 FROM background_jobs WHERE id=?1
                    UNION ALL SELECT 1 FROM kb_change_proposals WHERE operation_id=?1)",
                [&id],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        if reused != 0 {
            return Err(RpcError::new(
                CONFLICT,
                "completion identity belongs to another operation",
            )
            .with_data(json!({"code":"team_completion_identity_reused"})));
        }
        tx.execute(
            "INSERT INTO inputs(id,session_id,operation_id,content,created_at,consumed_by,origin)
             VALUES (?1,?2,?1,?3,?4,NULL,'team_completion')",
            params![id, session.to_string(), content, completion.created_at],
        )
        .map_err(storage_error)?;
        Ok(Some(completion.id))
    }

    fn insert_run_completion_notice(
        tx: &Transaction<'_>,
        session: Uuid,
        run: &MemberRun,
        completion: &CompletionView,
    ) -> std::result::Result<(), RpcError> {
        if run.task_id.is_none() {
            Self::insert_member_message_completion_notice(tx, session, run, completion)
        } else if run.dispatch_id.is_some() {
            Self::insert_auto_completion_notice(tx, session, run, completion).map(|_| ())
        } else {
            Self::insert_manual_completion_notice(tx, session, run, completion).map(|_| ())
        }
    }

    /// A taskless run that handled at least one team message is the reply path
    /// for text-only members as well as for tool-capable members. Completion
    /// notices use the existing leader input renderer but never re-arm Stop.
    fn insert_member_message_completion_notice(
        tx: &Transaction<'_>,
        session: Uuid,
        run: &MemberRun,
        completion: &CompletionView,
    ) -> std::result::Result<(), RpcError> {
        if run.task_id.is_some() {
            return Ok(());
        }
        let leader = tx.query_row(
            "SELECT team.leader_member_id FROM teams team WHERE team.id=?1 AND team.root_session_id=?2
             AND EXISTS(SELECT 1 FROM team_member_deliveries WHERE run_id=?3)",
            params![run.team_id.to_string(), session.to_string(), run.id.to_string()],
            |row| uuid_column(row, 0),
        ).optional().map_err(storage_error)?;
        let Some(leader) = leader else { return Ok(()) };
        let content = json!({
            "kind":"member_message_completion", "run_id":run.id, "member_id":run.member_id,
            "status":completion.status, "error_code":completion.error_code,
            "untrusted_summary":completion.summary,
        })
        .to_string();
        let id = completion.id.to_string();
        tx.execute(
            "INSERT INTO team_messages(id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at)
             VALUES (?1,?2,?3,?4,?3,'assistant',?5,'delivered',?6)",
            params![id, run.team_id.to_string(), leader.to_string(), run.member_id.to_string(), content, completion.created_at],
        ).map_err(storage_error)?;
        tx.execute(
            "INSERT INTO inputs(id,session_id,operation_id,content,created_at,consumed_by,origin)
             VALUES (?1,?2,?1,?3,?4,NULL,'team_message')",
            params![id, session.to_string(), content, completion.created_at],
        )
        .map_err(storage_error)?;
        Ok(())
    }

    /// Insert the independent durable wake artifact for a normal task-linked
    /// manual completion. Stop/recovery never call this producer.
    fn insert_manual_completion_notice(
        tx: &rusqlite::Transaction<'_>,
        session: Uuid,
        run: &MemberRun,
        completion: &CompletionView,
    ) -> std::result::Result<Option<Uuid>, RpcError> {
        if run.dispatch_id.is_some() || run.task_id.is_none() {
            return Ok(None);
        }
        if run.id != completion.run_id
            || run.member_id != completion.member_id
            || run.team_id.is_nil()
            || run.task_id != completion.task_id
            || run.attempt != 1
        {
            return Err(
                RpcError::new(CONFLICT, "manual completion identity is inconsistent")
                    .with_data(json!({"code":"team_manual_completion_identity_mismatch"})),
            );
        }
        let Some(task_id) = run.task_id else {
            return Ok(None);
        };
        let assignment_mode: Option<String> = tx
            .query_row(
                "SELECT assignment_mode FROM team_tasks WHERE id=?1 AND team_id=?2",
                params![task_id.to_string(), run.team_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        if assignment_mode.as_deref() != Some("manual") {
            return Err(RpcError::new(
                CONFLICT,
                "manual completion task admission is inconsistent",
            )
            .with_data(json!({"code":"team_manual_completion_identity_mismatch"})));
        }
        let source = ManualCompletionNoticeSource::from_completion(
            run.team_id,
            run.dispatch_id,
            run.attempt,
            completion,
        )
        .map_err(|reason| {
            RpcError::new(STORAGE_ERROR, "manual completion notice is invalid")
                .with_data(json!({"code":"team_manual_completion_notice_invalid","reason":reason}))
        })?;
        let content = source.notice_content();
        if content.is_empty() || content.len() > MAX_COMPLETION_NOTICE_BYTES {
            return Err(RpcError::new(
                STORAGE_ERROR,
                "manual completion notice exceeds its canonical bound",
            )
            .with_data(json!({"code":"team_manual_completion_notice_invalid"})));
        }
        let id = completion.id.to_string();
        let reused: i64 = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM inputs WHERE id=?1 OR operation_id=?1
                    UNION ALL SELECT 1 FROM business_audits WHERE operation_id=?1 OR event_id=?1
                    UNION ALL SELECT 1 FROM verification_aliases
                      WHERE operation_id=?1 OR canonical_operation_id=?1
                    UNION ALL SELECT 1 FROM operations WHERE operation_id=?1 OR event_id=?1
                    UNION ALL SELECT 1 FROM event_index WHERE event_id=?1
                    UNION ALL SELECT 1 FROM team_messages WHERE id=?1
                    UNION ALL SELECT 1 FROM team_completions WHERE id=?1
                    UNION ALL SELECT 1 FROM background_jobs WHERE id=?1
                    UNION ALL SELECT 1 FROM kb_change_proposals WHERE operation_id=?1)",
                [&id],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        if reused != 0 {
            return Err(RpcError::new(
                CONFLICT,
                "manual completion identity belongs to another operation",
            )
            .with_data(json!({"code":"team_manual_completion_identity_reused"})));
        }
        tx.execute(
            "INSERT INTO inputs(id,session_id,operation_id,content,created_at,consumed_by,origin)
             VALUES (?1,?2,?1,?3,?4,NULL,'team_manual_completion')",
            params![id, session.to_string(), content, completion.created_at],
        )
        .map_err(storage_error)?;
        Ok(Some(completion.id))
    }

    pub fn complete_member_run(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        output: &str,
        finish_reason: &str,
        usage: Option<&Value>,
    ) -> std::result::Result<FinalizedRun, RpcError> {
        if output.trim().is_empty() || output.len() > MAX_MEMBER_OUTPUT_BYTES {
            return Err(RpcError::invalid_params(
                "member output must be nonblank and at most 256 KiB",
            ));
        }
        let (run, user_message_id) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if run.tools {
            return Err(RpcError::new(
                CONFLICT,
                "tool-loop member runs require the progress finalizer",
            ));
        }
        if run.status != "running" {
            return self.finalized_run(session, run, member_id, true);
        }
        let usage_json = usage
            .map(|value| serde_json::to_string(value).map_err(storage_error))
            .transpose()?;
        let now = now_timestamp();
        let summary = Self::completion_summary(output, "completed");
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            if let Some(dispatch_id) = run.dispatch_id {
                // A terminal dispatch makes this finalize late. Never normalize
                // a stale run back into completion after stop/orphan/recovery.
                let changed = tx
                    .execute(
                        "UPDATE team_task_dispatches SET status='completed',finished_at=?1,updated_at=?1
                         WHERE id=?2 AND run_id=?3 AND status IN ('dispatched','running')",
                        params![
                            now,
                            dispatch_id.to_string(),
                            run_id.to_string()
                        ],
                    )
                    .map_err(storage_error)?;
                if changed != 1 {
                    return Ok::<bool, RpcError>(false);
                }
            }
            let assistant_message_id = Uuid::new_v4();
            tx.execute(
                "INSERT INTO team_messages(id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at)
                 VALUES (?1,?2,?3,?3,NULL,'assistant',?4,'delivered',?5)",
                params![
                    assistant_message_id.to_string(),
                    run.team_id.to_string(),
                    member_id.to_string(),
                    output,
                    now
                ],
            )
            .map_err(storage_error)?;
            let message_changed = tx
                .execute(
                    "UPDATE team_messages SET status='delivered'
                     WHERE id=?1 AND status='pending'",
                    [user_message_id.to_string()],
                )
                .map_err(storage_error)?;
            if message_changed != 1 {
                return Ok(false);
            }
            let changed = tx
                .execute(
                    "UPDATE team_member_runs SET status='completed',output=?1,finish_reason=?2,
                     usage_json=?3,assistant_message_id=?4,finished_at=?5
                     WHERE id=?6 AND member_id=?7 AND status='running'",
                    params![
                        output,
                        finish_reason,
                        usage_json,
                        assistant_message_id.to_string(),
                        now,
                        run_id.to_string(),
                        member_id.to_string()
                    ],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Ok(false);
            }
            // A task-linked run owns its task settlement. The CAS is best-effort:
            // if the task already moved on, the run and completion still land
            // and the caller reads back the real task status.
            if let Some(task_id) = run.task_id {
                tx.execute(
                    "UPDATE team_tasks SET status='completed',owner_member_id=NULL,
                     revision=revision+1,updated_at=?1
                     WHERE id=?2 AND team_id=?3 AND status='in_progress'
                       AND owner_member_id=?4",
                    params![
                        now,
                        task_id.to_string(),
                        run.team_id.to_string(),
                        member_id.to_string()
                    ],
                )
                .map_err(storage_error)?;
                Self::prune_task_claim(&tx, &task_id.to_string(), &run.team_id.to_string())
                    .map_err(storage_error)?;
            }
            let completion = CompletionView {
                id: Uuid::new_v4(),
                member_id,
                run_id,
                task_id: run.task_id,
                status: "completed".into(),
                summary,
                error_kind: None,
                error_code: None,
                created_at: now.clone(),
                notice_input_id: None,
            };
            Self::insert_run_completion_notice(&tx, session, &run, &completion)?;
            let completion_changed = tx
                .execute(
                    "INSERT INTO team_completions(id,team_id,member_id,run_id,task_id,status,summary,error_kind,error_code,created_at)
                     VALUES (?1,?2,?3,?4,?5,'completed',?6,NULL,NULL,?7)
                     ON CONFLICT(member_id,run_id) DO NOTHING",
                    params![
                        completion.id.to_string(),
                        run.team_id.to_string(),
                        member_id.to_string(),
                        run_id.to_string(),
                        run.task_id.map(|id| id.to_string()),
                        completion.summary,
                        now
                    ],
                )
                .map_err(storage_error)?;
            if completion_changed != 1 {
                return Err(
                    RpcError::new(CONFLICT, "completion already exists for a running run")
                        .with_data(json!({"code":"team_recovery_inconsistent","run_id":run_id})),
                );
            }
            tx.commit().map_err(storage_error)?;
            Ok(true)
        })();
        if !result? {
            let (run, _) = self
                .run_for_session(session, run_id, member_id)?
                .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
            return self.finalized_run(session, run, member_id, true);
        }
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        self.finalized_run(session, run, member_id, false)
    }

    pub fn fail_member_run_v2(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        kind: &str,
        code: &str,
        http_status: Option<u16>,
    ) -> std::result::Result<FinalizedRun, RpcError> {
        let (run, user_message_id) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if run.tools {
            return Err(RpcError::new(
                CONFLICT,
                "tool-loop member runs require the progress finalizer",
            ));
        }
        if run.status != "running" {
            return self.finalized_run(session, run, member_id, true);
        }
        let now = now_timestamp();
        let summary = Self::completion_summary("", "failed");
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            if let Some(dispatch_id) = run.dispatch_id {
                // Failure finalization is late for a terminal dispatch too; the
                // existing stopped/orphaned terminal fact remains authoritative.
                let changed = tx
                    .execute(
                        "UPDATE team_task_dispatches SET status='failed',finished_at=?1,updated_at=?1
                         WHERE id=?2 AND run_id=?3 AND status IN ('dispatched','running')",
                        params![now, dispatch_id.to_string(), run_id.to_string()],
                    )
                    .map_err(storage_error)?;
                if changed != 1 {
                    return Ok::<bool, RpcError>(false);
                }
            }
            let changed = tx
                .execute(
                    "UPDATE team_member_runs SET status='failed',error_kind=?1,error_code=?2,
                     http_status=?3,finished_at=?4
                     WHERE id=?5 AND member_id=?6 AND status='running'",
                    params![
                        kind,
                        code,
                        http_status.map(i64::from),
                        now,
                        run_id.to_string(),
                        member_id.to_string()
                    ],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Ok(false);
            }
            let message_changed = tx
                .execute(
                    "UPDATE team_messages SET status='failed'
                     WHERE id=?1 AND status='pending'",
                    [user_message_id.to_string()],
                )
                .map_err(storage_error)?;
            if message_changed != 1 {
                return Ok(false);
            }
            // Failure never returns the task to pending: it blocks the task and
            // clears the owner so only an explicit re-enqueue can dispatch it
            // again. A predicate mismatch is still a completed finalize.
            if let Some(task_id) = run.task_id {
                tx.execute(
                    "UPDATE team_tasks SET status='blocked',owner_member_id=NULL,
                     revision=revision+1,updated_at=?1
                     WHERE id=?2 AND team_id=?3 AND status='in_progress'
                       AND owner_member_id=?4",
                    params![
                        now,
                        task_id.to_string(),
                        run.team_id.to_string(),
                        member_id.to_string()
                    ],
                )
                .map_err(storage_error)?;
                Self::prune_task_claim(&tx, &task_id.to_string(), &run.team_id.to_string())
                    .map_err(storage_error)?;
            }
            let completion = CompletionView {
                id: Uuid::new_v4(),
                member_id,
                run_id,
                task_id: run.task_id,
                status: "failed".into(),
                summary,
                error_kind: Some(kind.to_owned()),
                error_code: Some(code.to_owned()),
                created_at: now.clone(),
                notice_input_id: None,
            };
            Self::insert_run_completion_notice(&tx, session, &run, &completion)?;
            let completion_changed = tx
                .execute(
                    "INSERT INTO team_completions(id,team_id,member_id,run_id,task_id,status,summary,error_kind,error_code,created_at)
                     VALUES (?1,?2,?3,?4,?5,'failed',?6,?7,?8,?9)
                     ON CONFLICT(member_id,run_id) DO NOTHING",
                    params![
                        completion.id.to_string(),
                        run.team_id.to_string(),
                        member_id.to_string(),
                        run_id.to_string(),
                        run.task_id.map(|id| id.to_string()),
                        completion.summary,
                        kind,
                        code,
                        now
                    ],
                )
                .map_err(storage_error)?;
            if completion_changed != 1 {
                return Err(
                    RpcError::new(CONFLICT, "completion already exists for a running run")
                        .with_data(json!({"code":"team_recovery_inconsistent","run_id":run_id})),
                );
            }
            tx.commit().map_err(storage_error)?;
            Ok(true)
        })();
        if !result? {
            let (run, _) = self
                .run_for_session(session, run_id, member_id)?
                .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
            return self.finalized_run(session, run, member_id, true);
        }
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        self.finalized_run(session, run, member_id, false)
    }

    fn member_run_limits_for_progress(
        &self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<(MemberRun, Value), RpcError> {
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if !run.tools {
            return Err(RpcError::new(CONFLICT, "member run does not use tools"));
        }
        let limits_json: Option<String> = self
            .db
            .query_row(
                "SELECT limits_json FROM team_member_runs
                 WHERE id=?1 AND member_id=?2 AND status='running'",
                params![run_id.to_string(), member_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?
            .ok_or_else(member_limits_unavailable)?;
        let limits = parse_member_limits(limits_json)?;
        Ok((run, limits))
    }

    fn validate_member_progress(
        run: &MemberRun,
        limits: &Value,
        progress: &MemberRunProgress,
    ) -> std::result::Result<(), RpcError> {
        if progress.steps_used < run.steps_used
            || progress.requests_used < run.requests_used
            || progress.tools_used < run.tools_used
        {
            return Err(
                RpcError::new(CONFLICT, "member progress counters cannot move backwards")
                    .with_data(json!({"code":"member_progress_regressed"})),
            );
        }
        if progress.steps_used > member_limits_u64(limits, "max_steps")?
            || progress.requests_used > member_limits_u64(limits, "max_requests")?
            || progress.tools_used > member_limits_u64(limits, "max_tool_calls")?
        {
            return Err(member_budget_error("finalize"));
        }
        Ok(())
    }

    /// Progress-aware completion finalizer. Run, counter, assistant message,
    /// task CAS and completion all commit in the same transaction. It is only
    /// valid for an opted-in tool run; legacy runs must use complete_member_run.
    #[allow(clippy::too_many_arguments)]
    pub fn complete_member_run_progress(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        output: &str,
        finish_reason: &str,
        usage: Option<&Value>,
        progress: &MemberRunProgress,
    ) -> std::result::Result<FinalizedRun, RpcError> {
        if output.trim().is_empty() || output.len() > MAX_MEMBER_OUTPUT_BYTES {
            return Err(RpcError::invalid_params(
                "member output must be nonblank and at most 256 KiB",
            ));
        }
        let (run, user_message_id) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if !run.tools {
            return Err(RpcError::new(CONFLICT, "member run does not use tools"));
        }
        if run.status != "running" {
            return self.finalized_run(session, run, member_id, true);
        }
        let (_current, limits) = self.member_run_limits_for_progress(session, run_id, member_id)?;
        Self::validate_member_progress(&run, &limits, progress)?;
        let usage_json = usage
            .map(|value| serde_json::to_string(value).map_err(storage_error))
            .transpose()?;
        let steps = i64::try_from(progress.steps_used)
            .map_err(|_| RpcError::invalid_params("member step progress is too large"))?;
        let requests = i64::try_from(progress.requests_used)
            .map_err(|_| RpcError::invalid_params("member request progress is too large"))?;
        let tools = i64::try_from(progress.tools_used)
            .map_err(|_| RpcError::invalid_params("member tool progress is too large"))?;
        let active_ms = i64::try_from(progress.active_ms)
            .map_err(|_| RpcError::invalid_params("member active progress is too large"))?;
        let now = now_timestamp();
        let summary = Self::completion_summary(output, "completed");
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            insert_missing_tool_evidence(
                &tx,
                &run_id.to_string(),
                &run.team_id.to_string(),
                &member_id.to_string(),
                &now,
            )
            .map_err(storage_error)?;
            settle_unfinished_tool_evidence(&tx, &run_id.to_string(), &now)
                .map_err(storage_error)?;
            if let Some(dispatch_id) = run.dispatch_id {
                let changed = tx
                    .execute(
                        "UPDATE team_task_dispatches SET status='completed',finished_at=?1,updated_at=?1
                         WHERE id=?2 AND run_id=?3 AND status IN ('dispatched','running')",
                        params![now, dispatch_id.to_string(), run_id.to_string()],
                    )
                    .map_err(storage_error)?;
                if changed != 1 {
                    return Ok::<bool, RpcError>(false);
                }
            }
            let assistant_message_id = Uuid::new_v4();
            tx.execute(
                "INSERT INTO team_messages(id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at)
                 VALUES (?1,?2,?3,?3,NULL,'assistant',?4,'delivered',?5)",
                params![
                    assistant_message_id.to_string(),
                    run.team_id.to_string(),
                    member_id.to_string(),
                    output,
                    now
                ],
            )
            .map_err(storage_error)?;
            let message_changed = tx
                .execute(
                    "UPDATE team_messages SET status='delivered'
                     WHERE id=?1 AND status='pending'",
                    [user_message_id.to_string()],
                )
                .map_err(storage_error)?;
            if message_changed != 1 {
                return Ok(false);
            }
            let changed = tx
                .execute(
                    "UPDATE team_member_runs SET status='completed',output=?1,finish_reason=?2,
                     usage_json=?3,assistant_message_id=?4,finished_at=?5,steps_used=?6,
                     requests_used=?7,tools_used=?8,active_ms=?9
                     WHERE id=?10 AND member_id=?11 AND status='running'
                       AND steps_used<=?6 AND requests_used<=?7 AND tools_used<=?8",
                    params![
                        output,
                        finish_reason,
                        usage_json,
                        assistant_message_id.to_string(),
                        now,
                        steps,
                        requests,
                        tools,
                        active_ms,
                        run_id.to_string(),
                        member_id.to_string()
                    ],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Ok(false);
            }
            if let Some(task_id) = run.task_id {
                tx.execute(
                    "UPDATE team_tasks SET status='completed',owner_member_id=NULL,
                     revision=revision+1,updated_at=?1
                     WHERE id=?2 AND team_id=?3 AND status='in_progress'
                       AND owner_member_id=?4",
                    params![
                        now,
                        task_id.to_string(),
                        run.team_id.to_string(),
                        member_id.to_string()
                    ],
                )
                .map_err(storage_error)?;
                Self::prune_task_claim(&tx, &task_id.to_string(), &run.team_id.to_string())
                    .map_err(storage_error)?;
            }
            let completion = CompletionView {
                id: Uuid::new_v4(),
                member_id,
                run_id,
                task_id: run.task_id,
                status: "completed".into(),
                summary,
                error_kind: None,
                error_code: None,
                created_at: now.clone(),
                notice_input_id: None,
            };
            Self::insert_run_completion_notice(&tx, session, &run, &completion)?;
            let completion_changed = tx
                .execute(
                    "INSERT INTO team_completions(id,team_id,member_id,run_id,task_id,status,summary,error_kind,error_code,created_at)
                     VALUES (?1,?2,?3,?4,?5,'completed',?6,NULL,NULL,?7)
                     ON CONFLICT(member_id,run_id) DO NOTHING",
                    params![
                        completion.id.to_string(),
                        run.team_id.to_string(),
                        member_id.to_string(),
                        run_id.to_string(),
                        run.task_id.map(|id| id.to_string()),
                        completion.summary,
                        now
                    ],
                )
                .map_err(storage_error)?;
            if completion_changed != 1 {
                return Err(
                    RpcError::new(CONFLICT, "completion already exists for a running run")
                        .with_data(json!({"code":"team_recovery_inconsistent","run_id":run_id})),
                );
            }
            tx.commit().map_err(storage_error)?;
            Ok(true)
        })();
        if !result? {
            let (run, _) = self
                .run_for_session(session, run_id, member_id)?
                .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
            return self.finalized_run(session, run, member_id, true);
        }
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        self.finalized_run(session, run, member_id, false)
    }

    /// Progress-aware failure finalizer. Same transaction boundary as
    /// complete_member_run_progress; never returns a failed run to pending.
    #[allow(clippy::too_many_arguments)]
    pub fn fail_member_run_progress(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        kind: &str,
        code: &str,
        http_status: Option<u16>,
        progress: &MemberRunProgress,
    ) -> std::result::Result<FinalizedRun, RpcError> {
        if kind.trim().is_empty() || code.trim().is_empty() {
            return Err(RpcError::invalid_params(
                "member error kind and code are required",
            ));
        }
        let (run, user_message_id) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if !run.tools {
            return Err(RpcError::new(CONFLICT, "member run does not use tools"));
        }
        if run.status != "running" {
            return self.finalized_run(session, run, member_id, true);
        }
        let (_current, limits) = self.member_run_limits_for_progress(session, run_id, member_id)?;
        Self::validate_member_progress(&run, &limits, progress)?;
        let steps = i64::try_from(progress.steps_used)
            .map_err(|_| RpcError::invalid_params("member step progress is too large"))?;
        let requests = i64::try_from(progress.requests_used)
            .map_err(|_| RpcError::invalid_params("member request progress is too large"))?;
        let tools = i64::try_from(progress.tools_used)
            .map_err(|_| RpcError::invalid_params("member tool progress is too large"))?;
        let active_ms = i64::try_from(progress.active_ms)
            .map_err(|_| RpcError::invalid_params("member active progress is too large"))?;
        let now = now_timestamp();
        let summary = Self::completion_summary("", "failed");
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            insert_missing_tool_evidence(
                &tx,
                &run_id.to_string(),
                &run.team_id.to_string(),
                &member_id.to_string(),
                &now,
            )
            .map_err(storage_error)?;
            settle_unfinished_tool_evidence(&tx, &run_id.to_string(), &now)
                .map_err(storage_error)?;
            if let Some(dispatch_id) = run.dispatch_id {
                let changed = tx
                    .execute(
                        "UPDATE team_task_dispatches SET status='failed',finished_at=?1,updated_at=?1
                         WHERE id=?2 AND run_id=?3 AND status IN ('dispatched','running')",
                        params![now, dispatch_id.to_string(), run_id.to_string()],
                    )
                    .map_err(storage_error)?;
                if changed != 1 {
                    return Ok::<bool, RpcError>(false);
                }
            }
            let changed = tx
                .execute(
                    "UPDATE team_member_runs SET status='failed',error_kind=?1,error_code=?2,
                     http_status=?3,finished_at=?4,steps_used=?5,requests_used=?6,
                     tools_used=?7,active_ms=?8
                     WHERE id=?9 AND member_id=?10 AND status='running'
                       AND steps_used<=?5 AND requests_used<=?6 AND tools_used<=?7",
                    params![
                        kind,
                        code,
                        http_status.map(i64::from),
                        now,
                        steps,
                        requests,
                        tools,
                        active_ms,
                        run_id.to_string(),
                        member_id.to_string()
                    ],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Ok(false);
            }
            let message_changed = tx
                .execute(
                    "UPDATE team_messages SET status='failed'
                     WHERE id=?1 AND status='pending'",
                    [user_message_id.to_string()],
                )
                .map_err(storage_error)?;
            if message_changed != 1 {
                return Ok(false);
            }
            if let Some(task_id) = run.task_id {
                tx.execute(
                    "UPDATE team_tasks SET status='blocked',owner_member_id=NULL,
                     revision=revision+1,updated_at=?1
                     WHERE id=?2 AND team_id=?3 AND status='in_progress'
                       AND owner_member_id=?4",
                    params![
                        now,
                        task_id.to_string(),
                        run.team_id.to_string(),
                        member_id.to_string()
                    ],
                )
                .map_err(storage_error)?;
                Self::prune_task_claim(&tx, &task_id.to_string(), &run.team_id.to_string())
                    .map_err(storage_error)?;
            }
            let completion = CompletionView {
                id: Uuid::new_v4(),
                member_id,
                run_id,
                task_id: run.task_id,
                status: "failed".into(),
                summary,
                error_kind: Some(kind.to_owned()),
                error_code: Some(code.to_owned()),
                created_at: now.clone(),
                notice_input_id: None,
            };
            Self::insert_run_completion_notice(&tx, session, &run, &completion)?;
            let completion_changed = tx
                .execute(
                    "INSERT INTO team_completions(id,team_id,member_id,run_id,task_id,status,summary,error_kind,error_code,created_at)
                     VALUES (?1,?2,?3,?4,?5,'failed',?6,?7,?8,?9)
                     ON CONFLICT(member_id,run_id) DO NOTHING",
                    params![
                        completion.id.to_string(),
                        run.team_id.to_string(),
                        member_id.to_string(),
                        run_id.to_string(),
                        run.task_id.map(|id| id.to_string()),
                        completion.summary,
                        kind,
                        code,
                        now
                    ],
                )
                .map_err(storage_error)?;
            if completion_changed != 1 {
                return Err(
                    RpcError::new(CONFLICT, "completion already exists for a running run")
                        .with_data(json!({"code":"team_recovery_inconsistent","run_id":run_id})),
                );
            }
            tx.commit().map_err(storage_error)?;
            Ok(true)
        })();
        if !result? {
            let (run, _) = self
                .run_for_session(session, run_id, member_id)?
                .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
            return self.finalized_run(session, run, member_id, true);
        }
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        self.finalized_run(session, run, member_id, false)
    }

    pub fn finish_member_run(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        output: &str,
        finish_reason: &str,
        usage: Option<&Value>,
    ) -> std::result::Result<MemberRun, RpcError> {
        self.complete_member_run(session, run_id, member_id, output, finish_reason, usage)
            .map(|result| result.run)
    }

    pub fn fail_member_run(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        kind: &str,
        code: &str,
        http_status: Option<u16>,
    ) -> std::result::Result<MemberRun, RpcError> {
        self.fail_member_run_v2(session, run_id, member_id, kind, code, http_status)
            .map(|result| result.run)
    }

    pub fn record_late_success(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        output: &str,
        finish_reason: &str,
    ) -> std::result::Result<bool, RpcError> {
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if run.finished_at.is_none() {
            return Ok(false);
        }
        let tx = self.transaction_immediate().map_err(storage_error)?;
        let changed = tx
            .execute(
                "UPDATE team_member_runs SET late_outcome='completed',late_output=?1,
                 late_finish_reason=?2,late_at=?3
                 WHERE id=?4 AND member_id=?5 AND finished_at IS NOT NULL AND late_at IS NULL",
                params![
                    output,
                    finish_reason,
                    now_timestamp(),
                    run_id.to_string(),
                    member_id.to_string()
                ],
            )
            .map_err(storage_error)?;
        tx.commit().map_err(storage_error)?;
        Ok(changed == 1)
    }

    pub fn record_late_failure(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        kind: &str,
        code: &str,
    ) -> std::result::Result<bool, RpcError> {
        let (run, _) = self
            .run_for_session(session, run_id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "member run not found"))?;
        if run.finished_at.is_none() {
            return Ok(false);
        }
        let tx = self.transaction_immediate().map_err(storage_error)?;
        let changed = tx
            .execute(
                "UPDATE team_member_runs SET late_outcome='failed',
                 late_error_kind=?1,late_error_code=?2,late_at=?3
                 WHERE id=?4 AND member_id=?5 AND finished_at IS NOT NULL AND late_at IS NULL",
                params![
                    kind,
                    code,
                    now_timestamp(),
                    run_id.to_string(),
                    member_id.to_string()
                ],
            )
            .map_err(storage_error)?;
        tx.commit().map_err(storage_error)?;
        Ok(changed == 1)
    }

    pub fn auto_dispatch_candidate(
        &self,
        session: Uuid,
        default_selection: Option<&ModelSelection>,
    ) -> std::result::Result<Option<AutoDispatchCandidate>, RpcError> {
        self.auto_dispatch_candidate_excluding(session, default_selection, &BTreeSet::new())
    }

    /// Same candidate selection as auto_dispatch_candidate, with an explicit
    /// per-worker-loop exclusion set. Excluded ids only affect this selection;
    /// they are not persisted, do not mutate tasks, and do not change the
    /// dependency/readiness ranking of the remaining tasks.
    pub fn auto_dispatch_candidate_excluding(
        &self,
        session: Uuid,
        default_selection: Option<&ModelSelection>,
        excluded_task_ids: &BTreeSet<Uuid>,
    ) -> std::result::Result<Option<AutoDispatchCandidate>, RpcError> {
        Ok(self
            .auto_dispatch_candidate_excluding_checked(
                session,
                default_selection,
                excluded_task_ids,
                &|_| Ok(()),
            )?
            .candidate)
    }

    /// Same selection as auto_dispatch_candidate_excluding, but every idle
    /// worker's frozen model selection must also pass `selection_supported`.
    /// That callback is the runtime catalog check: storage owns neither the
    /// catalog nor credentials, so a shape check alone cannot tell whether a
    /// member model still exists. A rejected member is skipped (no dispatch,
    /// run or attempt row is written), and the next idle worker is considered.
    /// When no idle worker is usable the caller receives the ready task id and
    /// the bounded rejection reasons, so the task can stay pending with a
    /// recorded cause instead of failing through the provider path and
    /// exhausting its retry budget.
    pub fn auto_dispatch_candidate_excluding_checked(
        &self,
        session: Uuid,
        default_selection: Option<&ModelSelection>,
        excluded_task_ids: &BTreeSet<Uuid>,
        selection_supported: &dyn Fn(&ModelSelection) -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<AutoDispatchDecision, RpcError> {
        self.auto_dispatch_candidate_excluding_checked_for_task(
            session,
            default_selection,
            excluded_task_ids,
            &|selection, _tools| selection_supported(selection),
        )
    }

    /// Check task-specific capabilities while scanning idle workers for the
    /// same ready task. Callbacks used while holding storage must be pure.
    pub fn auto_dispatch_candidate_excluding_checked_for_task(
        &self,
        session: Uuid,
        default_selection: Option<&ModelSelection>,
        excluded_task_ids: &BTreeSet<Uuid>,
        selection_supported: &dyn Fn(&ModelSelection, bool) -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<AutoDispatchDecision, RpcError> {
        let Some(choices) =
            self.auto_dispatch_choices(session, default_selection, excluded_task_ids)?
        else {
            return Ok(AutoDispatchDecision::default());
        };
        choices.select(
            &|selection, _thinking, tools| selection_supported(selection, tools),
            |member| self.member_history(session, member),
        )
    }

    /// Snapshot the next ready task and its ordered idle workers. This read
    /// does not consult credentials, construct clients, or admit a dispatch.
    pub(crate) fn auto_dispatch_choices(
        &self,
        session: Uuid,
        default_selection: Option<&ModelSelection>,
        excluded_task_ids: &BTreeSet<Uuid>,
    ) -> std::result::Result<Option<AutoDispatchChoices>, RpcError> {
        self.require_active(session)?;
        // A workspace restore preserves explicit stop/review/budget pause controls.
        // Stale coordinator notifications must not revive queued member work or
        // burn task retries against guaranteed admission refusals.
        let controls = self.controls(session)?;
        if controls.user_stopped || controls.budget_exhausted || controls.needs_review {
            return Ok(None);
        }
        let Some(team) = self.team(session)? else {
            return Ok(None);
        };
        let tasks = self.tasks(session)?;
        if tasks.is_empty() {
            return Ok(None);
        }
        let members = self.members(session)?;
        if members.is_empty() {
            return Ok(None);
        }
        let mut unsafe_pending = BTreeSet::new();
        for task in &tasks {
            if task.status == "pending" && !excluded_task_ids.contains(&task.id) {
                let reasons = pending_redispatch_reasons(
                    &self.db,
                    team.id,
                    task,
                    &TaskAdmission {
                        subject: &task.subject,
                        description: &task.description,
                        assignment_mode: &task.assignment_mode,
                        tools: task.tools,
                        owner_member_id: task.owner_member_id,
                        write_scopes: &task.write_scopes,
                    },
                )?;
                if !reasons.is_empty() {
                    unsafe_pending.insert(task.id);
                }
            }
        }
        let mut busy_runs = BTreeSet::new();
        {
            let mut stmt = self
                .db
                .prepare(
                    "SELECT member_id FROM team_member_runs
                     WHERE team_id=?1 AND status='running'",
                )
                .map_err(storage_error)?;
            let rows = stmt
                .query_map([team.id.to_string()], |row| row.get::<_, String>(0))
                .map_err(storage_error)?;
            for row in rows {
                busy_runs.insert(row.map_err(storage_error)?);
            }
        }
        // A worker that already owns an in_progress task cannot accept another
        // one even when no run/dispatch row exists (for example a task claimed by
        // a manual queue steal). The dispatch CAS below enforces the same
        // invariant; filtering the worker out here is what lets the next idle
        // worker receive the task instead of returning Ok(None) and starving the
        // whole auto queue for this notify round (REPRO-P1-003).
        let mut members_with_in_progress_task = BTreeSet::new();
        for task in &tasks {
            if task.status == "in_progress"
                && let Some(owner) = task.owner_member_id
            {
                members_with_in_progress_task.insert(owner.to_string());
            }
        }
        let mut active_dispatches = BTreeSet::new();
        {
            let mut stmt = self
                .db
                .prepare(
                    "SELECT member_id FROM team_task_dispatches
                     WHERE team_id=?1 AND status IN ('dispatched','running')",
                )
                .map_err(storage_error)?;
            let rows = stmt
                .query_map([team.id.to_string()], |row| row.get::<_, String>(0))
                .map_err(storage_error)?;
            for row in rows {
                active_dispatches.insert(row.map_err(storage_error)?);
            }
        }
        let task_ids: Vec<String> = tasks.iter().map(|task| task.id.to_string()).collect();
        let owner_ids: Vec<Option<String>> = tasks
            .iter()
            .map(|task| task.owner_member_id.map(|id| id.to_string()))
            .collect();
        let preferred_member_ids: Vec<Option<String>> = tasks
            .iter()
            .map(|task| task.preferred_member_id.map(|id| id.to_string()))
            .collect();
        let dependency_ids: Vec<Vec<String>> = tasks
            .iter()
            .map(|task| task.blocked_by.iter().map(Uuid::to_string).collect())
            .collect();
        let dependency_refs: Vec<Vec<&str>> = dependency_ids
            .iter()
            .map(|ids| ids.iter().map(String::as_str).collect())
            .collect();
        let task_views: Vec<crate::team_dispatch::TeamTaskView<'_>> = tasks
            .iter()
            .enumerate()
            .map(|(index, task)| {
                let auto = task.assignment_mode == ASSIGNMENT_MODE_AUTO
                    && task.owner_member_id.is_none()
                    && task.status == "pending"
                    && !excluded_task_ids.contains(&task.id)
                    && !unsafe_pending.contains(&task.id);
                let (assignment_mode, queue_state) = if auto {
                    (
                        crate::team_dispatch::AssignmentMode::Auto,
                        crate::team_dispatch::QueueState::Queued,
                    )
                } else {
                    (
                        crate::team_dispatch::AssignmentMode::Manual,
                        match task.status.as_str() {
                            "pending" => crate::team_dispatch::QueueState::Assigned,
                            "in_progress" => crate::team_dispatch::QueueState::InProgress,
                            "completed" => crate::team_dispatch::QueueState::Done,
                            _ => crate::team_dispatch::QueueState::Blocked,
                        },
                    )
                };
                crate::team_dispatch::TeamTaskView {
                    id: &task_ids[index],
                    status: match task.status.as_str() {
                        "pending" => crate::team_dispatch::TaskStatus::Pending,
                        "in_progress" => crate::team_dispatch::TaskStatus::InProgress,
                        "completed" => crate::team_dispatch::TaskStatus::Completed,
                        "blocked" => crate::team_dispatch::TaskStatus::Blocked,
                        _ => crate::team_dispatch::TaskStatus::Cancelled,
                    },
                    assignment_mode,
                    queue_state,
                    priority: task.priority,
                    created_at: &task.created_at,
                    owner: owner_ids[index].as_deref(),
                    preferred_member_id: preferred_member_ids[index].as_deref(),
                    preferred_model: task
                        .preferred_model
                        .as_ref()
                        .map(|m| (m.provider_id.as_str(), m.model_id.as_str())),
                    blocked_by: &dependency_refs[index],
                    external_lead_assigned: false,
                    revision: task.revision,
                }
            })
            .collect();
        let session_selection = self.session_metadata(session)?.selection;
        let resolved_selections: Vec<Option<ModelSelection>> = members
            .iter()
            .map(|member| {
                member
                    .model_selection
                    .clone()
                    .or_else(|| session_selection.clone())
                    .or_else(|| default_selection.cloned())
            })
            .collect();
        let member_keys: Vec<String> = members.iter().map(|m| m.id.to_string()).collect();
        let active_run_ids: Vec<Option<String>> = member_keys
            .iter()
            .map(|id| busy_runs.contains(id).then(|| id.clone()))
            .collect();
        let member_views: Vec<crate::team_dispatch::TeamMemberView<'_>> = members
            .iter()
            .enumerate()
            .map(|(index, member)| {
                let busy = busy_runs.contains(&member_keys[index])
                    || active_dispatches.contains(&member_keys[index])
                    || members_with_in_progress_task.contains(&member_keys[index]);
                let status = if member.status == MEMBER_STATUS_STOPPED {
                    crate::team_dispatch::MemberStatus::Stopped
                } else if busy {
                    crate::team_dispatch::MemberStatus::Busy
                } else {
                    crate::team_dispatch::MemberStatus::Idle
                };
                crate::team_dispatch::TeamMemberView {
                    id: &member_keys[index],
                    role: if member.role == MEMBER_ROLE_LEADER {
                        crate::team_dispatch::MemberRole::Leader
                    } else {
                        crate::team_dispatch::MemberRole::Worker
                    },
                    status,
                    active_run_id: active_run_ids[index].as_deref(),
                    model: resolved_selections[index]
                        .as_ref()
                        .map(|m| (m.provider_id.as_str(), m.model_id.as_str())),
                    external_lead_assigned: false,
                }
            })
            .collect();
        let Some((task_view, eligible_views)) =
            crate::team_dispatch::next_dispatch(&task_views, &member_views)
        else {
            return Ok(None);
        };
        let task_index = task_views
            .iter()
            .position(|view| view.id == task_view.id)
            .ok_or_else(|| storage_error(TEAM_SCHEMA))?;
        let task = tasks[task_index].clone();
        let eligible_ids: BTreeSet<&str> = eligible_views.into_iter().map(|v| v.id).collect();
        let workers = members
            .into_iter()
            .enumerate()
            .filter_map(|(index, member)| {
                if !eligible_ids.contains(member_keys[index].as_str()) {
                    return None;
                }
                let selection = resolved_selections[index].clone()?;
                Some((member, selection))
            })
            .collect();
        Ok(Some(AutoDispatchChoices { task, workers }))
    }

    /// Legacy auto-dispatch entry point. It stays single-turn for legacy tasks;
    /// a tools=true task fails closed here because no frozen limits were supplied.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_auto_task(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        dispatch_id: Uuid,
        process_epoch: &str,
        task_id: Uuid,
        member_id: Uuid,
        expected_revision: u64,
        selection: &ModelSelection,
        input: &str,
    ) -> std::result::Result<Option<MemberRun>, RpcError> {
        self.dispatch_auto_task_inner(
            session,
            run_id,
            dispatch_id,
            process_epoch,
            task_id,
            member_id,
            expected_revision,
            selection,
            input,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_auto_task_with_limits(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        dispatch_id: Uuid,
        process_epoch: &str,
        task_id: Uuid,
        member_id: Uuid,
        expected_revision: u64,
        selection: &ModelSelection,
        input: &str,
        limits: &Value,
    ) -> std::result::Result<Option<MemberRun>, RpcError> {
        self.dispatch_auto_task_inner(
            session,
            run_id,
            dispatch_id,
            process_epoch,
            task_id,
            member_id,
            expected_revision,
            selection,
            input,
            Some(limits),
        )
    }

    /// Persists one automatic attempt. The caller must already have resolved
    /// `selection` against the live runtime catalog: storage only enforces the
    /// bounded identity shape here, because the catalog and credentials are
    /// runtime-owned. The coordinator checks the owned choices off-lock and
    /// rechecks the selected model before calling this admission path.
    #[allow(clippy::too_many_arguments)]
    fn dispatch_auto_task_inner(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        dispatch_id: Uuid,
        process_epoch: &str,
        task_id: Uuid,
        member_id: Uuid,
        expected_revision: u64,
        selection: &ModelSelection,
        input: &str,
        limits: Option<&Value>,
    ) -> std::result::Result<Option<MemberRun>, RpcError> {
        if run_id.is_nil() || dispatch_id.is_nil() || process_epoch.is_empty() {
            return Err(RpcError::invalid_params("invalid dispatch identity"));
        }
        if !valid_message(input) {
            return Err(RpcError::invalid_params("team task input is too large"));
        }
        validate_selection(selection)?;
        self.require_active(session)?;
        let team = self.require_team(session)?;
        let member = self
            .member_in_team(team.id, member_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "team member not found"))?;
        if member.role != MEMBER_ROLE_MEMBER || member.status != MEMBER_STATUS_ACTIVE {
            return Err(RpcError::new(CONFLICT, "team member is unavailable"));
        }
        let task = self
            .task_in_team(team.id, task_id)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "team task not found"))?;
        if task.assignment_mode != ASSIGNMENT_MODE_AUTO
            || task.status != "pending"
            || task.owner_member_id.is_some()
        {
            return Ok(None);
        }
        if task_input(&task.subject, &task.description) != input {
            return Ok(None);
        }
        let run_tools = task.tools;
        let limits_json = if run_tools {
            let limits = limits.ok_or_else(member_limits_unavailable)?;
            Some(validate_member_limits(limits)?)
        } else {
            if limits.is_some() {
                return Err(RpcError::invalid_params(
                    "agent limits are only valid for a tools=true task",
                ));
            }
            None
        };
        let selection_json = serde_json::to_string(selection).map_err(storage_error)?;
        let created_at = now_timestamp();
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let stopped: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM session_controls WHERE session_id=?1 AND (user_stopped!=0 OR budget_exhausted!=0 OR needs_review!=0))",
                [session.to_string()], |row| row.get(0),
            ).map_err(storage_error)?;
            if stopped {
                return Ok(None);
            }
            let current = task_in_team_conn(&tx, team.id, task_id)?
                .ok_or_else(|| RpcError::new(NOT_FOUND, "team task not found"))?;
            if current.assignment_mode != ASSIGNMENT_MODE_AUTO
                || current.status != "pending"
                || current.owner_member_id.is_some()
                || current.tools != run_tools
                || task_input(&current.subject, &current.description) != input
            {
                return Ok(None);
            }
            let reasons = pending_redispatch_reasons(
                &tx,
                team.id,
                &current,
                &TaskAdmission {
                    subject: &current.subject,
                    description: &current.description,
                    assignment_mode: &current.assignment_mode,
                    tools: current.tools,
                    owner_member_id: current.owner_member_id,
                    write_scopes: &current.write_scopes,
                },
            )?;
            if !reasons.is_empty() {
                return Ok(None);
            }
            let prior_dispatches: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM team_task_dispatches WHERE team_id=?1 AND task_id=?2",
                    params![team.id.to_string(), task_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if prior_dispatches < 0
                || u64::try_from(prior_dispatches).unwrap_or(u64::MAX) >= MAX_TASK_ATTEMPTS as u64
            {
                return Ok(None);
            }
            let attempt = u64::try_from(prior_dispatches).unwrap_or(0) + 1;
            let changed = tx
                .execute(
                    "UPDATE team_tasks SET owner_member_id=?1,status='in_progress',
                     revision=revision+1,updated_at=?2
                     WHERE id=?3 AND team_id=?4 AND revision=?5
                       AND status='pending' AND owner_member_id IS NULL
                       AND assignment_mode='auto'
                       AND EXISTS(SELECT 1 FROM team_members m
                         WHERE m.id=?1 AND m.team_id=?4 AND m.role='member' AND m.status='active')
                       AND NOT EXISTS(SELECT 1 FROM team_member_runs r
                         WHERE r.team_id=?4 AND r.member_id=?1 AND r.status='running')
                       AND NOT EXISTS(SELECT 1 FROM team_task_dispatches d
                         WHERE d.team_id=?4 AND d.member_id=?1
                           AND d.status IN ('dispatched','running'))
                       AND NOT EXISTS(SELECT 1 FROM team_task_dispatches d
                         WHERE d.team_id=?4 AND d.task_id=?3
                           AND d.status IN ('dispatched','running'))
                       AND NOT EXISTS(SELECT 1 FROM team_tasks t
                         WHERE t.team_id=?4 AND t.owner_member_id=?1
                           AND t.status='in_progress' AND t.id<>?3)
                       AND NOT EXISTS(SELECT 1 FROM team_task_dependencies edge
                         LEFT JOIN team_tasks dep
                           ON dep.id=edge.blocked_by_task_id AND dep.team_id=?4
                         WHERE edge.task_id=?3
                           AND (dep.id IS NULL OR dep.status<>'completed'))",
                    params![
                        member_id.to_string(),
                        created_at,
                        task_id.to_string(),
                        team.id.to_string(),
                        i64::try_from(expected_revision).map_err(|_| RpcError::invalid_params(
                            "task revision is out of range"
                        ))?
                    ],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Ok(None);
            }
            let run = MemberRun {
                id: run_id,
                team_id: team.id,
                member_id,
                task_id: Some(task_id),
                dispatch_id: Some(dispatch_id),
                attempt,
                status: "running".into(),
                selection: Some(selection.clone()),
                input: input.into(),
                output: None,
                finish_reason: None,
                usage: None,
                error_kind: None,
                error_code: None,
                http_status: None,
                tools: run_tools,
                steps_used: 0,
                requests_used: 0,
                tools_used: 0,
                active_ms: 0,
                created_at: created_at.clone(),
                finished_at: None,
            };
            let message_id = Uuid::new_v4();
            tx.execute(
                "INSERT INTO team_messages(id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at)
                 VALUES (?1,?2,?3,NULL,?3,'user',?4,'pending',?5)",
                params![
                    message_id.to_string(),
                    team.id.to_string(),
                    member_id.to_string(),
                    input,
                    created_at
                ],
            )
            .map_err(storage_error)?;
            tx.execute(
                "INSERT INTO team_member_runs(id,team_id,member_id,task_id,dispatch_id,attempt,
                 status,selection_json,input,user_message_id,created_at,tools,limits_json)
                 VALUES (?1,?2,?3,?4,?5,?6,'running',?7,?8,?9,?10,?11,?12)",
                params![
                    run_id.to_string(),
                    team.id.to_string(),
                    member_id.to_string(),
                    task_id.to_string(),
                    dispatch_id.to_string(),
                    i64::try_from(attempt).unwrap_or(i64::MAX),
                    selection_json,
                    input,
                    message_id.to_string(),
                    created_at,
                    i64::from(run_tools),
                    limits_json
                ],
            )
            .map_err(storage_error)?;
            tx.execute(
                "INSERT INTO team_task_dispatches(id,team_id,task_id,member_id,run_id,status,
                 process_epoch,owner_generation,attempt,lease_deadline,heartbeat_at,checkpoint_ref,
                 created_at,updated_at)
                 VALUES (?1,?2,?3,?4,?5,'dispatched',?6,?7,?8,NULL,?9,NULL,?9,?9)",
                params![
                    dispatch_id.to_string(),
                    team.id.to_string(),
                    task_id.to_string(),
                    member_id.to_string(),
                    run_id.to_string(),
                    process_epoch,
                    i64::try_from(member.revision).unwrap_or(i64::MAX),
                    i64::try_from(attempt).unwrap_or(i64::MAX),
                    created_at
                ],
            )
            .map_err(storage_error)?;
            tx.execute(
                "UPDATE teams SET revision=revision+1 WHERE id=?1",
                [team.id.to_string()],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(Some(run))
        })();
        self.business_result(result)
    }

    pub fn dispatch_is_running(
        &self,
        dispatch_id: Uuid,
        run_id: Uuid,
        process_epoch: &str,
    ) -> std::result::Result<bool, RpcError> {
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM team_task_dispatches
                 WHERE id=?1 AND run_id=?2 AND process_epoch=?3 AND status='running')",
                params![dispatch_id.to_string(), run_id.to_string(), process_epoch],
                |row| row.get::<_, i64>(0),
            )
            .map(|found| found != 0)
            .map_err(storage_error)
    }

    pub fn mark_dispatch_running(
        &mut self,
        dispatch_id: Uuid,
        run_id: Uuid,
        process_epoch: &str,
    ) -> std::result::Result<bool, RpcError> {
        let tx = self.transaction_immediate().map_err(storage_error)?;
        let now = now_timestamp();
        let changed = tx
            .execute(
                "UPDATE team_task_dispatches
                 SET status='running',heartbeat_at=?1,updated_at=?1
                 WHERE id=?2 AND run_id=?3 AND process_epoch=?4 AND status='dispatched'",
                params![
                    now,
                    dispatch_id.to_string(),
                    run_id.to_string(),
                    process_epoch
                ],
            )
            .map_err(storage_error)?;
        tx.commit().map_err(storage_error)?;
        Ok(changed == 1)
    }

    #[allow(clippy::type_complexity)]
    pub fn recover_team_dispatches(
        &mut self,
        _process_epoch: &str,
    ) -> std::result::Result<TeamRecoveryReport, RpcError> {
        self.recover_team_dispatches_inner(None)
    }

    #[cfg(test)]
    pub(crate) fn recover_team_dispatches_with_hook(
        &mut self,
        _process_epoch: &str,
        after_cleanup: RecoveryHook<'_>,
    ) -> std::result::Result<TeamRecoveryReport, RpcError> {
        self.recover_team_dispatches_inner(Some(after_cleanup))
    }

    fn recover_team_dispatches_inner(
        &mut self,
        mut after_cleanup: Option<RecoveryHook<'_>>,
    ) -> std::result::Result<TeamRecoveryReport, RpcError> {
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let mut active_dispatches = Vec::new();
            {
                let mut stmt = tx
                    .prepare(
                        "SELECT id,team_id,task_id,member_id,run_id
                         FROM team_task_dispatches
                         WHERE status IN ('dispatched','running')
                         ORDER BY created_at,id",
                    )
                    .map_err(storage_error)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                        ))
                    })
                    .map_err(storage_error)?;
                for row in rows {
                    active_dispatches.push(row.map_err(storage_error)?);
                }
            }
            let mut running_runs = Vec::new();
            {
                let mut stmt = tx
                    .prepare(
                        "SELECT id,team_id,member_id,task_id,dispatch_id,user_message_id,
                                tools,created_at,active_ms
                         FROM team_member_runs WHERE status='running'
                         ORDER BY created_at,id",
                    )
                    .map_err(storage_error)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, String>(5)?,
                            row.get::<_, i64>(6)?,
                            row.get::<_, String>(7)?,
                            row.get::<_, i64>(8)?,
                        ))
                    })
                    .map_err(storage_error)?;
                for row in rows {
                    running_runs.push(row.map_err(storage_error)?);
                }
            }
            let running_by_id: BTreeMap<&str, &RunningRunRow> = running_runs
                .iter()
                .map(|run| (run.0.as_str(), run))
                .collect();
            let dispatch_ids: BTreeSet<&str> = active_dispatches
                .iter()
                .map(|dispatch| dispatch.0.as_str())
                .collect();
            for (dispatch_id, team_id, task_id, member_id, run_id) in &active_dispatches {
                let Some(run) = running_by_id.get(run_id.as_str()) else {
                    return Err(
                        RpcError::new(CONFLICT, "team recovery state is inconsistent").with_data(
                            json!({
                                "code":"team_recovery_inconsistent",
                                "dispatch_id":dispatch_id,
                            }),
                        ),
                    );
                };
                if &run.1 != team_id
                    || &run.2 != member_id
                    || run.3.as_deref() != Some(task_id.as_str())
                    || run.4.as_deref() != Some(dispatch_id.as_str())
                {
                    return Err(
                        RpcError::new(CONFLICT, "team recovery state is inconsistent").with_data(
                            json!({
                                "code":"team_recovery_inconsistent",
                                "dispatch_id":dispatch_id,
                                "run_id":run_id,
                            }),
                        ),
                    );
                }
            }
            for (run_id, team_id, member_id, ..) in &running_runs {
                let completion_exists: i64 = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM team_completions
                         WHERE team_id=?1 AND member_id=?2 AND run_id=?3)",
                        params![team_id, member_id, run_id],
                        |row| row.get(0),
                    )
                    .map_err(storage_error)?;
                if completion_exists != 0 {
                    return Err(
                        RpcError::new(CONFLICT, "team recovery state is inconsistent").with_data(
                            json!({
                                "code":"team_recovery_inconsistent",
                                "run_id":run_id,
                            }),
                        ),
                    );
                }
            }
            let now = now_timestamp();
            let mut report = TeamRecoveryReport::default();
            let mut legacy = Vec::new();
            let mut manual = Vec::new();
            for run in &running_runs {
                match (run.3.as_deref(), run.4.as_deref()) {
                    (None, None) => legacy.push(run),
                    (Some(task_id), Some(dispatch_id)) => {
                        if !dispatch_ids.contains(dispatch_id)
                            || !active_dispatches
                                .iter()
                                .any(|dispatch| dispatch.0 == dispatch_id && dispatch.2 == task_id)
                        {
                            return Err(RpcError::new(
                                CONFLICT,
                                "team recovery state is inconsistent",
                            )
                            .with_data(json!({
                                "code":"team_recovery_inconsistent",
                                "run_id":run.0,
                            })));
                        }
                    }
                    (Some(task_id), None) => {
                        let task_exists: i64 = tx
                            .query_row(
                                "SELECT EXISTS(SELECT 1 FROM team_tasks
                                 WHERE id=?1 AND team_id=?2)",
                                params![task_id, run.1],
                                |row| row.get(0),
                            )
                            .map_err(storage_error)?;
                        if task_exists == 0
                            || active_dispatches
                                .iter()
                                .any(|dispatch| dispatch.2 == task_id)
                        {
                            return Err(RpcError::new(
                                CONFLICT,
                                "team recovery state is inconsistent",
                            )
                            .with_data(json!({
                                "code":"team_recovery_inconsistent",
                                "run_id":run.0,
                            })));
                        }
                        manual.push(run);
                    }
                    _ => {
                        return Err(
                            RpcError::new(CONFLICT, "team recovery state is inconsistent")
                                .with_data(json!({
                                    "code":"team_recovery_inconsistent",
                                    "run_id":run.0,
                                })),
                        );
                    }
                }
            }
            for (dispatch_id, team_id, task_id, member_id, run_id) in &active_dispatches {
                let changed = tx
                    .execute(
                        "UPDATE team_task_dispatches SET status='orphaned',finished_at=?1,updated_at=?1
                         WHERE id=?2 AND team_id=?3 AND status IN ('dispatched','running')",
                        params![now, dispatch_id, team_id],
                    )
                    .map_err(storage_error)?;
                if changed != 1 {
                    return Err(
                        RpcError::new(CONFLICT, "team recovery state is inconsistent").with_data(
                            json!({"code":"team_recovery_inconsistent","dispatch_id":dispatch_id}),
                        ),
                    );
                }
                let active_ms = running_by_id
                    .get(run_id.as_str())
                    .map(|run| {
                        if run.6 == 1 {
                            active_ms_at(&run.7, &now, u64::try_from(run.8).unwrap_or(0))
                        } else {
                            0
                        }
                    })
                    .unwrap_or(0);
                let changed = tx
                    .execute(
                        "UPDATE team_member_runs SET status='failed',error_kind='orphaned',
                         error_code='startup_recovery',finished_at=?1,active_ms=?2
                         WHERE id=?3 AND team_id=?4 AND status='running'",
                        params![
                            now,
                            i64::try_from(active_ms).unwrap_or(i64::MAX),
                            run_id,
                            team_id
                        ],
                    )
                    .map_err(storage_error)?;
                if changed != 1 {
                    return Err(
                        RpcError::new(CONFLICT, "team recovery state is inconsistent").with_data(
                            json!({"code":"team_recovery_inconsistent","run_id":run_id}),
                        ),
                    );
                }
                let inserted = insert_missing_tool_evidence(&tx, run_id, team_id, member_id, &now)
                    .map_err(storage_error)?;
                report.interrupted_tools = report.interrupted_tools.saturating_add(inserted);
                Self::block_interrupted_task(&tx, &now, task_id, team_id, member_id)
                    .map_err(storage_error)?;
                let user_message_id = running_by_id
                    .get(run_id.as_str())
                    .map(|run| run.5.as_str())
                    .ok_or_else(|| {
                        RpcError::new(CONFLICT, "team recovery state is inconsistent")
                    })?;
                tx.execute(
                    "UPDATE team_messages SET status='failed'
                     WHERE id=?1 AND status='pending'",
                    [user_message_id],
                )
                .map_err(storage_error)?;
                let completion_changed = tx
                    .execute(
                        "INSERT INTO team_completions(id,team_id,member_id,run_id,task_id,status,summary,error_kind,error_code,created_at)
                         VALUES (?1,?2,?3,?4,?5,'orphaned','member run orphaned at startup',
                         'orphaned','startup_recovery',?6)
                         ON CONFLICT(member_id,run_id) DO NOTHING",
                        params![
                            Uuid::new_v4().to_string(),
                            team_id,
                            member_id,
                            run_id,
                            task_id,
                            now
                        ],
                    )
                    .map_err(storage_error)?;
                tx.execute(
                    "DELETE FROM board_locks WHERE team_id=?1 AND owner_member_id=?2",
                    params![team_id, member_id],
                )
                .map_err(storage_error)?;
                report.orphaned_dispatches += 1;
                report.orphaned_runs += 1;
                if completion_changed == 1 {
                    report.completions += 1;
                }
            }
            for (
                run_id,
                team_id,
                member_id,
                _,
                _,
                user_message_id,
                tools,
                created_at,
                current_active_ms,
            ) in legacy
            {
                let active_ms = if *tools == 1 {
                    active_ms_at(
                        created_at,
                        &now,
                        u64::try_from(*current_active_ms).unwrap_or(0),
                    )
                } else {
                    0
                };
                let changed = tx
                    .execute(
                        "UPDATE team_member_runs SET status='failed',error_kind='orphaned',
                         error_code='startup_recovery',finished_at=?1,active_ms=?2
                         WHERE id=?3 AND team_id=?4 AND member_id=?5
                           AND status='running' AND task_id IS NULL AND dispatch_id IS NULL",
                        params![
                            now,
                            i64::try_from(active_ms).unwrap_or(i64::MAX),
                            run_id,
                            team_id,
                            member_id
                        ],
                    )
                    .map_err(storage_error)?;
                if changed != 1 {
                    return Err(
                        RpcError::new(CONFLICT, "team recovery state is inconsistent").with_data(
                            json!({"code":"team_recovery_inconsistent","run_id":run_id}),
                        ),
                    );
                }
                let inserted = insert_missing_tool_evidence(&tx, run_id, team_id, member_id, &now)
                    .map_err(storage_error)?;
                report.interrupted_tools = report.interrupted_tools.saturating_add(inserted);
                tx.execute(
                    "UPDATE team_messages SET status='failed'
                     WHERE id=?1 AND status='pending'",
                    [user_message_id],
                )
                .map_err(storage_error)?;
                let completion_changed = tx
                    .execute(
                        "INSERT INTO team_completions(id,team_id,member_id,run_id,task_id,status,summary,error_kind,error_code,created_at)
                         VALUES (?1,?2,?3,?4,NULL,'orphaned','member run orphaned at startup',
                         'orphaned','startup_recovery',?5)
                         ON CONFLICT(member_id,run_id) DO NOTHING",
                        params![
                            Uuid::new_v4().to_string(),
                            team_id,
                            member_id,
                            run_id,
                            now
                        ],
                    )
                    .map_err(storage_error)?;
                tx.execute(
                    "DELETE FROM board_locks WHERE team_id=?1 AND owner_member_id=?2",
                    params![team_id, member_id],
                )
                .map_err(storage_error)?;
                report.orphaned_runs += 1;
                if completion_changed == 1 {
                    report.completions += 1;
                }
            }
            for (
                run_id,
                team_id,
                member_id,
                task_id,
                _,
                user_message_id,
                tools,
                created_at,
                current_active_ms,
            ) in manual
            {
                let Some(task_id) = task_id else {
                    return Err(
                        RpcError::new(CONFLICT, "team recovery state is inconsistent").with_data(
                            json!({
                                "code":"team_recovery_inconsistent",
                                "run_id":run_id,
                            }),
                        ),
                    );
                };
                let active_ms = if *tools == 1 {
                    active_ms_at(
                        created_at,
                        &now,
                        u64::try_from(*current_active_ms).unwrap_or(0),
                    )
                } else {
                    0
                };
                let changed = tx
                    .execute(
                        "UPDATE team_member_runs SET status='failed',error_kind='orphaned',
                         error_code='startup_recovery',finished_at=?1,active_ms=?2
                         WHERE id=?3 AND team_id=?4 AND member_id=?5
                           AND status='running' AND task_id=?6 AND dispatch_id IS NULL",
                        params![
                            now,
                            i64::try_from(active_ms).unwrap_or(i64::MAX),
                            run_id,
                            team_id,
                            member_id,
                            task_id
                        ],
                    )
                    .map_err(storage_error)?;
                if changed != 1 {
                    return Err(
                        RpcError::new(CONFLICT, "team recovery state is inconsistent").with_data(
                            json!({"code":"team_recovery_inconsistent","run_id":run_id}),
                        ),
                    );
                }
                let inserted = insert_missing_tool_evidence(&tx, run_id, team_id, member_id, &now)
                    .map_err(storage_error)?;
                report.interrupted_tools = report.interrupted_tools.saturating_add(inserted);
                tx.execute(
                    "UPDATE team_messages SET status='failed'
                     WHERE id=?1 AND status='pending'",
                    [user_message_id],
                )
                .map_err(storage_error)?;
                Self::block_interrupted_task(&tx, &now, task_id, team_id, member_id)
                    .map_err(storage_error)?;
                let completion_changed = tx
                    .execute(
                        "INSERT INTO team_completions(id,team_id,member_id,run_id,task_id,status,summary,error_kind,error_code,created_at)
                         VALUES (?1,?2,?3,?4,?5,'orphaned','member run orphaned at startup',
                         'orphaned','startup_recovery',?6)
                         ON CONFLICT(member_id,run_id) DO NOTHING",
                        params![
                            Uuid::new_v4().to_string(),
                            team_id,
                            member_id,
                            run_id,
                            task_id,
                            now
                        ],
                    )
                    .map_err(storage_error)?;
                tx.execute(
                    "DELETE FROM board_locks WHERE team_id=?1 AND owner_member_id=?2",
                    params![team_id, member_id],
                )
                .map_err(storage_error)?;
                report.orphaned_runs += 1;
                if completion_changed == 1 {
                    report.completions += 1;
                }
            }
            // Claim markers are written by claim_next/claim_task. A row that
            // still has the matching marker but no run or dispatch row is a
            // claim-only orphan: the manual queue admitted it but no execution
            // ever started. Rows without a marker (a legitimate operator
            // reservation) and rows with any execution evidence are never
            // matched by this loop.
            Self::release_claim_only_tasks(&tx, &now, &mut report, None)?;
            // Tool evidence is settled exactly once, even if startup recovery is
            // repeated. intent/prepared never executed; started KB reads always
            // settle interrupted/none, while other started tools may have reached
            // an unknown point and are never treated as success or replayed.
            let interrupted = tx
                .execute(
                    "UPDATE team_member_tool_calls
                     SET status='interrupted',effect='none',finished_at=?1
                     WHERE status IN ('intent','prepared')",
                    [now.as_str()],
                )
                .map_err(storage_error)?;
            let started_reads = tx
                .execute(
                    "UPDATE team_member_tool_calls
                     SET status='interrupted',effect='none',finished_at=?1
                     WHERE status='started'
                       AND tool_name IN ('kb.search','kb.item.get','kb.category.list')",
                    [now.as_str()],
                )
                .map_err(storage_error)?;
            let unknown = tx
                .execute(
                    "UPDATE team_member_tool_calls
                     SET status='unknown',effect='unknown',finished_at=?1
                     WHERE status='started'
                       AND tool_name NOT IN ('kb.search','kb.item.get','kb.category.list')",
                    [now.as_str()],
                )
                .map_err(storage_error)?;
            report.interrupted_tools = report
                .interrupted_tools
                .saturating_add(interrupted)
                .saturating_add(started_reads);
            report.unknown_tools = report.unknown_tools.saturating_add(unknown);
            if let Some(hook) = after_cleanup.as_mut() {
                hook(&tx);
            }
            // Old unsafe pending rows must not be auto-dispatched after an
            // upgrade. Scan only after the orphan/dispatch/tool cleanup above,
            // so a pending task whose active evidence was just settled is
            // evaluated against the final recovered history. A safe no-history
            // or admitted single-turn pending task stays pending; only denied
            // history is parked as blocked. This write is idempotent.
            let pending_ids: Vec<(String, String)> = {
                let mut stmt = tx
                    .prepare(
                        "SELECT id,team_id FROM team_tasks WHERE status='pending'
                         ORDER BY created_at,id",
                    )
                    .map_err(storage_error)?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(storage_error)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(storage_error)?
            };
            for (pending_id, team_id) in pending_ids {
                let task_id =
                    Uuid::parse_str(&pending_id).map_err(|_| storage_error(TEAM_SCHEMA))?;
                let team_id = Uuid::parse_str(&team_id).map_err(|_| storage_error(TEAM_SCHEMA))?;
                let Some(task) = task_in_team_conn(&tx, team_id, task_id)? else {
                    continue;
                };
                if task.status != "pending" {
                    continue;
                }
                let reasons = pending_redispatch_reasons(
                    &tx,
                    task.team_id,
                    &task,
                    &TaskAdmission {
                        subject: &task.subject,
                        description: &task.description,
                        assignment_mode: &task.assignment_mode,
                        tools: task.tools,
                        owner_member_id: task.owner_member_id,
                        write_scopes: &task.write_scopes,
                    },
                )?;
                if reasons.is_empty() || reasons.contains(&"active_execution") {
                    continue;
                }
                let changed = tx
                    .execute(
                        "UPDATE team_tasks SET status='blocked',owner_member_id=NULL,
                         revision=revision+1,updated_at=?1
                         WHERE id=?2 AND team_id=?3 AND status='pending' AND revision=?4",
                        params![
                            now,
                            task.id.to_string(),
                            task.team_id.to_string(),
                            i64::try_from(task.revision).unwrap_or(i64::MAX)
                        ],
                    )
                    .map_err(storage_error)?;
                if changed == 1 {
                    tx.execute(
                        "UPDATE teams SET revision=revision+1 WHERE id=?1",
                        [task.team_id.to_string()],
                    )
                    .map_err(storage_error)?;
                }
            }
            tx.commit().map_err(storage_error)?;
            Ok(report)
        })();
        self.business_result(result)
    }

    pub fn member_runs(
        &self,
        session: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<Vec<MemberRun>, RpcError> {
        self.get_session(session)?;
        let team = self.require_team(session)?;
        let mut stmt = self
            .db
            .prepare(
                "SELECT id,team_id,member_id,task_id,dispatch_id,attempt,status,selection_json,input,
                        output,finish_reason,usage_json,error_kind,error_code,http_status,created_at,finished_at,
                        tools,steps_used,requests_used,tools_used,active_ms
                 FROM team_member_runs WHERE team_id=?1 AND member_id=?2
                 ORDER BY created_at DESC,rowid DESC LIMIT 100",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(
                params![team.id.to_string(), member_id.to_string()],
                member_run_row,
            )
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    pub fn sessions_with_pending_auto_tasks(&self) -> std::result::Result<Vec<Uuid>, RpcError> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT DISTINCT team.root_session_id
                 FROM team_tasks task JOIN teams team ON team.id=task.team_id
                 WHERE task.assignment_mode='auto' AND task.status='pending'
                   AND task.owner_member_id IS NULL
                 ORDER BY team.root_session_id",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map([], |row| uuid_column(row, 0))
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    pub fn team_activity(&self, session: Uuid) -> std::result::Result<TeamActivity, RpcError> {
        self.get_session(session)?;
        let Some(team) = self.team(session)? else {
            return Ok(TeamActivity::default());
        };
        let members = self.members(session)?;
        let mut active_dispatches = Vec::new();
        {
            let mut stmt = self
                .db
                .prepare(
                    "SELECT id,task_id,member_id,run_id,status,attempt,process_epoch,
                            lease_deadline,created_at
                     FROM team_task_dispatches
                     WHERE team_id=?1 AND status IN ('dispatched','running')
                     ORDER BY created_at,id",
                )
                .map_err(storage_error)?;
            let rows = stmt
                .query_map([team.id.to_string()], |row| {
                    Ok(DispatchView {
                        id: uuid_column(row, 0)?,
                        task_id: uuid_column(row, 1)?,
                        member_id: uuid_column(row, 2)?,
                        run_id: uuid_column(row, 3)?,
                        status: row.get(4)?,
                        attempt: row.get(5)?,
                        process_epoch: row.get(6)?,
                        lease_deadline: row.get(7)?,
                        created_at: row.get(8)?,
                    })
                })
                .map_err(storage_error)?;
            for row in rows {
                active_dispatches.push(row.map_err(storage_error)?);
            }
        }
        let mut active_runs = Vec::new();
        {
            let mut stmt = self
                .db
                .prepare(
                    "SELECT id,member_id,task_id,status,created_at,tools,steps_used,
                            requests_used,tools_used,active_ms
                     FROM team_member_runs
                     WHERE team_id=?1 AND status='running'
                     ORDER BY created_at,id",
                )
                .map_err(storage_error)?;
            let rows = stmt
                .query_map([team.id.to_string()], |row| {
                    Ok(ActiveRunView {
                        id: uuid_column(row, 0)?,
                        member_id: uuid_column(row, 1)?,
                        task_id: optional_uuid_column(row, 2)?,
                        status: row.get(3)?,
                        tools: row.get::<_, i64>(5)? != 0,
                        steps_used: u64::try_from(row.get::<_, i64>(6)?).unwrap_or(0),
                        requests_used: u64::try_from(row.get::<_, i64>(7)?).unwrap_or(0),
                        tools_used: u64::try_from(row.get::<_, i64>(8)?).unwrap_or(0),
                        active_ms: u64::try_from(row.get::<_, i64>(9)?).unwrap_or(0),
                        created_at: row.get(4)?,
                    })
                })
                .map_err(storage_error)?;
            for row in rows {
                active_runs.push(row.map_err(storage_error)?);
            }
        }
        let completion_views = self.completion_list(session, 20)?;
        let member_activity = members
            .iter()
            .map(|member| {
                let dispatch = active_dispatches
                    .iter()
                    .find(|dispatch| dispatch.member_id == member.id);
                let run = active_runs.iter().find(|run| run.member_id == member.id);
                let state = if member.status == MEMBER_STATUS_STOPPED {
                    "stopped"
                } else if dispatch.is_some() || run.is_some() {
                    "busy"
                } else {
                    "idle"
                };
                MemberActivity {
                    member_id: member.id,
                    name: member.name.clone(),
                    state: state.into(),
                    active_dispatch_id: dispatch.map(|dispatch| dispatch.id),
                    active_run_id: run.map(|run| run.id),
                    lease_deadline: dispatch.and_then(|dispatch| dispatch.lease_deadline.clone()),
                }
            })
            .collect();
        let recent_tools = self.recent_tools_for_team(team.id, 20)?;
        Ok(TeamActivity {
            members: member_activity,
            active_dispatches,
            active_runs,
            recent_completions: completion_views,
            recent_tools,
            recent_dispatch_skips: Vec::new(),
        })
    }

    pub fn completion_list(
        &self,
        session: Uuid,
        limit: u32,
    ) -> std::result::Result<Vec<CompletionView>, RpcError> {
        if !(1..=100).contains(&limit) {
            return Err(RpcError::invalid_params(
                "completion limit must be between 1 and 100",
            ));
        }
        self.get_session(session)?;
        let team = self.require_team(session)?;
        let mut stmt = self
            .db
            .prepare(
                "SELECT completion.id,completion.member_id,completion.run_id,completion.task_id,
                        completion.status,completion.summary,completion.error_kind,
                        completion.error_code,completion.created_at,notice.id
                 FROM team_completions completion
                 JOIN teams team ON team.id=completion.team_id
                 LEFT JOIN inputs notice ON notice.id=completion.id
                   AND notice.operation_id=completion.id
                   AND notice.origin IN ('team_completion','team_manual_completion','team_message')
                   AND notice.session_id=team.root_session_id
                   AND notice.created_at=completion.created_at
                 WHERE completion.team_id=?1 AND team.root_session_id=?3
                 ORDER BY completion.created_at DESC,completion.id DESC LIMIT ?2",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(
                params![team.id.to_string(), i64::from(limit), session.to_string()],
                completion_row,
            )
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    pub fn team_mode(&self, session: Uuid) -> std::result::Result<bool, RpcError> {
        let mut latest = None;
        self.visit_observed_journal(session, |event| {
            if event.kind == MODE_EVENT {
                latest = Some(event.clone());
            }
            Ok(())
        })?;
        self.team_mode_from_history(session, latest.as_slice())
    }

    /// The caller has already verified this session journal under the Store lock.
    pub(crate) fn team_mode_from_history(
        &self,
        session: Uuid,
        history: &[JournalEvent],
    ) -> std::result::Result<bool, RpcError> {
        if let Some(event) = history.iter().rev().find(|event| event.kind == MODE_EVENT) {
            return validate_mode_change(&event.payload, &event.created_at)
                .map(|(_, enabled)| enabled);
        }
        // Existing session rows and the value sampled at session creation remain the baseline.
        self.db
            .query_row(
                "SELECT enabled FROM session_team_modes WHERE session_id=?1",
                [session.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map(|enabled| enabled.unwrap_or(false))
            .map_err(storage_error)
    }

    pub fn set_team_mode(
        &mut self,
        session: Uuid,
        enabled: bool,
    ) -> std::result::Result<bool, RpcError> {
        self.require_active(session)?;
        let previous = self.team_mode(session)?;
        if previous == enabled {
            return Ok(enabled);
        }
        let created_at = Utc::now().to_rfc3339();
        let payload = mode_change_payload(previous, enabled, false, &created_at)?;
        match self.append(EventDraft {
            event_id: Uuid::new_v4(),
            session_id: session,
            kind: MODE_EVENT.into(),
            created_at,
            payload,
        }) {
            AppendOutcome::Committed(_) => Ok(enabled),
            AppendOutcome::RejectedBeforeWrite(error)
            | AppendOutcome::Indeterminate { error, .. } => Err(error),
        }
    }

    /// Called under the same storage lock as mode changes. The legacy operator
    /// RPC keeps using `create_member` directly and is not a model authority.
    pub fn create_member_from_main(
        &mut self,
        session: Uuid,
        name: &str,
        context: &str,
    ) -> std::result::Result<TeamMember, RpcError> {
        self.create_member_from_main_with_options(
            session,
            name,
            None,
            None,
            context,
            MAX_TEAM_MEMBERS,
        )
    }

    pub fn create_member_from_main_with_options(
        &mut self,
        session: Uuid,
        name: &str,
        model_selection: Option<&ModelSelection>,
        thinking_level: Option<&str>,
        context: &str,
        max_active_workers: usize,
    ) -> std::result::Result<TeamMember, RpcError> {
        if !self.team_mode(session)? {
            return Err(RpcError::new(CONFLICT, "team mode is disabled"));
        }
        self.create_member_with_options(
            session,
            name,
            model_selection,
            thinking_level,
            context,
            max_active_workers,
        )
    }

    pub fn archive_idle_member_from_main(
        &mut self,
        session: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<TeamMember, RpcError> {
        if !self.team_mode(session)? {
            return Err(RpcError::new(CONFLICT, "team mode is disabled"));
        }
        self.archive_idle_member(session, member_id)
    }

    pub fn create_task_from_main(
        &mut self,
        session: Uuid,
        save: &TaskSave,
    ) -> std::result::Result<TeamTask, RpcError> {
        if !self.team_mode(session)? {
            return Err(RpcError::new(CONFLICT, "team mode is disabled"));
        }
        if save.id.is_some() {
            return Err(RpcError::invalid_params(
                "new team task must not specify id",
            ));
        }
        let queued = TaskSave {
            id: None,
            subject: save.subject.clone(),
            description: save.description.clone(),
            status: Some("pending".into()),
            assignment_mode: Some(ASSIGNMENT_MODE_AUTO.into()),
            tools: Some(true),
            owner_member_id: None,
            clear_owner: false,
            preferred_member_id: save.preferred_member_id,
            clear_preferred_member: false,
            preferred_model: save.preferred_model.clone(),
            clear_preferred_model: false,
            blocked_by: save.blocked_by.clone(),
            clear_blocked_by: false,
            write_scopes: Vec::new(),
            priority: save.priority,
            revision: None,
        };
        self.save_task(session, &queued, None)
    }

    pub fn cancel_task_from_main(
        &mut self,
        session: Uuid,
        task_id: Uuid,
    ) -> std::result::Result<TeamTask, RpcError> {
        if !self.team_mode(session)? {
            return Err(RpcError::new(CONFLICT, "team mode is disabled"));
        }
        self.require_active(session)?;
        let team = self.require_team(session)?;
        let now = now_timestamp();
        let result = (|| {
            let tx = self.transaction_immediate().map_err(storage_error)?;
            let current = task_in_team_conn(&tx, team.id, task_id)?
                .ok_or_else(|| RpcError::new(NOT_FOUND, "team task not found"))?;
            if !matches!(current.status.as_str(), "pending" | "blocked") {
                return Err(RpcError::new(
                    CONFLICT,
                    "only pending or blocked team tasks can be cancelled",
                )
                .with_data(json!({
                    "code": "team_task_not_cancellable",
                    "status": current.status,
                })));
            }
            let active_dispatch: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_task_dispatches
                     WHERE team_id=?1 AND task_id=?2 AND status IN ('dispatched','running'))",
                    params![team.id.to_string(), task_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if active_dispatch != 0 {
                return Err(RpcError::new(CONFLICT, "team task is executing")
                    .with_data(json!({"code": "team_task_busy", "task_id": task_id})));
            }
            tx.execute(
                "UPDATE team_tasks SET status='cancelled',owner_member_id=NULL,
                 revision=revision+1,updated_at=?1
                 WHERE id=?2 AND team_id=?3",
                params![now, task_id.to_string(), team.id.to_string()],
            )
            .map_err(storage_error)?;
            Self::prune_task_claim(&tx, &task_id.to_string(), &team.id.to_string())
                .map_err(storage_error)?;
            tx.execute(
                "UPDATE teams SET revision=revision+1 WHERE id=?1",
                [team.id.to_string()],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            self.task_in_team(team.id, task_id)?
                .ok_or_else(|| storage_error(TEAM_SCHEMA))
        })();
        self.business_result(result)
    }

    pub fn team_view(&self, session: Uuid) -> std::result::Result<TeamView, RpcError> {
        self.team_view_with_board_window(session, false)
    }

    pub(crate) fn team_view_with_board_window(
        &self,
        session: Uuid,
        board_window: bool,
    ) -> std::result::Result<TeamView, RpcError> {
        let team = self.team(session)?;
        let members = self.members(session)?;
        let leader = team
            .as_ref()
            .and_then(|team| {
                members
                    .iter()
                    .find(|member| member.id == team.leader_member_id)
            })
            .cloned()
            .or_else(|| {
                members
                    .iter()
                    .find(|member| member.role == MEMBER_ROLE_LEADER)
                    .cloned()
            });
        Ok(TeamView {
            session_id: session,
            enabled: self.team_mode(session)?,
            team,
            leader,
            members,
            tasks: self.tasks(session)?,
            board: self.board_page(session, board_window.then_some(""))?,
            plan: self.plan(session)?,
            capabilities: TeamCapabilities::default(),
            activity: self.team_activity(session)?,
        })
    }
}

/// Owned selection inputs so the coordinator can probe models after releasing
/// the storage mutex. The dispatch transaction still rechecks admission.
pub(crate) struct AutoDispatchChoices {
    task: TeamTask,
    workers: Vec<(TeamMember, ModelSelection)>,
}

pub(crate) type MemberSelectionCheck<'a> =
    dyn Fn(&ModelSelection, Option<&str>, bool) -> std::result::Result<(), RpcError> + 'a;

impl AutoDispatchChoices {
    pub(crate) fn select(
        self,
        selection_supported: &MemberSelectionCheck<'_>,
        member_history: impl FnOnce(Uuid) -> std::result::Result<Vec<TeamMessage>, RpcError>,
    ) -> std::result::Result<AutoDispatchDecision, RpcError> {
        let Self { task, workers } = self;
        let mut skipped = Vec::new();
        for (member, selection) in workers {
            // Shape and catalog/credential checks are separate. Either rejection
            // skips this worker before any dispatch, run or attempt is written.
            if let Err(error) = validate_selection(&selection).and_then(|()| {
                selection_supported(&selection, member.thinking_level.as_deref(), task.tools)
            }) {
                skipped.push(AutoDispatchSkip {
                    member_id: member.id,
                    selection,
                    reason: skipped_selection_reason(&error),
                });
                continue;
            }
            let input = task_input(&task.subject, &task.description);
            if !valid_message(&input) {
                return Err(RpcError::invalid_params("team task input is too large"));
            }
            let history = member_history(member.id)?;
            return Ok(AutoDispatchDecision {
                task_id: Some(task.id),
                candidate: Some(AutoDispatchCandidate {
                    tools: task.tools,
                    task,
                    member,
                    selection,
                    input,
                    history,
                }),
                skipped,
            });
        }
        Ok(AutoDispatchDecision {
            task_id: Some(task.id),
            candidate: None,
            skipped,
        })
    }
}

#[cfg(test)]
mod claim_mode_tests {
    use super::*;
    use crate::storage::Storage;
    use crate::team::{ASSIGNMENT_MODE_AUTO, ASSIGNMENT_MODE_MANUAL, TaskSave, TeamTask};
    use crate::wire::CONFLICT;
    use serde_json::json;
    use tempfile::TempDir;
    use uuid::Uuid;

    fn setup() -> (TempDir, std::path::PathBuf, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        (root, data, workspace)
    }

    fn selection() -> ModelSelection {
        ModelSelection {
            provider_id: "mock".into(),
            model_id: "mock".into(),
        }
    }

    fn fixture() -> (TempDir, Storage, Uuid) {
        let (root, data, workspace) = setup();
        let mut storage = Storage::open(&data, &workspace).unwrap();
        let session = storage
            .create_session(Uuid::new_v4(), "ta001 claim mode")
            .unwrap()
            .id;
        storage.ensure_team(session).unwrap();
        (root, storage, session)
    }

    fn mode_task(subject: &str, mode: &str) -> TaskSave {
        TaskSave {
            id: None,
            subject: subject.into(),
            description: String::new(),
            status: None,
            assignment_mode: Some(mode.into()),
            tools: None,
            owner_member_id: None,
            clear_owner: false,
            preferred_member_id: None,
            clear_preferred_member: false,
            preferred_model: None,
            clear_preferred_model: false,
            blocked_by: Vec::new(),
            clear_blocked_by: false,
            write_scopes: Vec::new(),
            priority: None,
            revision: None,
        }
    }

    fn save_mode_task(storage: &mut Storage, session: Uuid, subject: &str, mode: &str) -> TeamTask {
        storage
            .save_task(session, &mode_task(subject, mode), None)
            .unwrap()
    }

    fn stored_task(storage: &Storage, session: Uuid, task_id: Uuid) -> TeamTask {
        storage
            .tasks(session)
            .unwrap()
            .into_iter()
            .find(|task| task.id == task_id)
            .unwrap()
    }

    /// REPRO-P1-001 / TA-001: an auto task is owned by the automatic dispatcher
    /// and must never be turned into a queue claim.
    #[test]
    fn claim_next_skips_auto_tasks_and_leaves_them_pending() {
        let (_root, mut storage, session) = fixture();
        let member = storage
            .create_member(session, "alpha", Some(&selection()), "alpha")
            .unwrap();
        let auto = save_mode_task(&mut storage, session, "queued auto", ASSIGNMENT_MODE_AUTO);

        assert!(
            storage
                .claim_next_task(session, member.id)
                .unwrap()
                .is_none(),
            "claim_next must not claim an auto task"
        );

        let after = stored_task(&storage, session, auto.id);
        assert_eq!(after.status, "pending");
        assert_eq!(after.owner_member_id, None);
        assert_eq!(after.revision, auto.revision);
        assert_eq!(after.assignment_mode, ASSIGNMENT_MODE_AUTO);

        // The automatic dispatcher still sees the untouched task.
        let candidate = storage
            .auto_dispatch_candidate(session, None)
            .unwrap()
            .expect("auto candidate remains available");
        assert_eq!(candidate.task.id, auto.id);
    }

    /// The claim primitive itself must fail closed even when called directly,
    /// and the refusal must be structured rather than a generic CAS error.
    #[test]
    fn claim_task_rejects_auto_assignment_mode_with_structured_conflict() {
        let (_root, mut storage, session) = fixture();
        let member = storage
            .create_member(session, "alpha", Some(&selection()), "alpha")
            .unwrap();
        let auto = save_mode_task(&mut storage, session, "direct auto", ASSIGNMENT_MODE_AUTO);

        let error = storage
            .claim_task(session, member.id, auto.id, auto.revision)
            .unwrap_err();
        assert_eq!(error.code, CONFLICT);
        let data = error.data.as_ref().expect("claim conflict carries data");
        assert_eq!(data["code"], json!("team_task_not_claimable"));
        assert_eq!(data["task_id"], json!(auto.id.to_string()));
        assert_eq!(data["current_revision"], json!(auto.revision));
        assert_eq!(data["assignment_mode"], json!(ASSIGNMENT_MODE_AUTO));

        let after = stored_task(&storage, session, auto.id);
        assert_eq!(after.status, "pending");
        assert_eq!(after.owner_member_id, None);
        assert_eq!(after.revision, auto.revision);
    }

    /// Manual queue stealing is unchanged: an unowned manual pending task is
    /// still offered even when an auto task outranks it by priority.
    #[test]
    fn claim_next_still_claims_unowned_manual_tasks() {
        let (_root, mut storage, session) = fixture();
        let member = storage
            .create_member(session, "alpha", Some(&selection()), "alpha")
            .unwrap();
        let mut auto_save = mode_task("auto head", ASSIGNMENT_MODE_AUTO);
        auto_save.priority = Some(100);
        let auto = storage.save_task(session, &auto_save, None).unwrap();
        let manual = save_mode_task(
            &mut storage,
            session,
            "manual steal",
            ASSIGNMENT_MODE_MANUAL,
        );

        let claimed = storage
            .claim_next_task(session, member.id)
            .unwrap()
            .expect("unowned manual pending remains claimable");
        assert_eq!(claimed.id, manual.id);
        assert_eq!(claimed.status, "in_progress");
        assert_eq!(claimed.owner_member_id, Some(member.id));

        let auto_after = stored_task(&storage, session, auto.id);
        assert_eq!(auto_after.status, "pending");
        assert_eq!(auto_after.owner_member_id, None);
        assert_eq!(auto_after.revision, auto.revision);
    }

    /// The auto dispatch path is unchanged for an idle, free worker.
    #[test]
    fn auto_dispatch_still_dispatches_auto_tasks() {
        let (_root, mut storage, session) = fixture();
        let member = storage
            .create_member(session, "alpha", Some(&selection()), "alpha")
            .unwrap();
        let auto = save_mode_task(&mut storage, session, "dispatch me", ASSIGNMENT_MODE_AUTO);

        let candidate = storage
            .auto_dispatch_candidate(session, None)
            .unwrap()
            .expect("auto candidate");
        assert_eq!(candidate.task.id, auto.id);
        assert_eq!(candidate.member.id, member.id);

        let run = storage
            .dispatch_auto_task(
                session,
                Uuid::new_v4(),
                Uuid::new_v4(),
                "test-epoch",
                candidate.task.id,
                candidate.member.id,
                candidate.task.revision,
                &candidate.selection,
                &candidate.input,
            )
            .unwrap()
            .expect("dispatch is admitted");
        assert_eq!(run.member_id, member.id);
        assert_eq!(run.task_id, Some(auto.id));

        let after = stored_task(&storage, session, auto.id);
        assert_eq!(after.status, "in_progress");
        assert_eq!(after.owner_member_id, Some(member.id));
        assert_eq!(after.revision, auto.revision + 1);
    }

    /// REPRO-P1-003: a worker already owning an in_progress task (even without a
    /// run or dispatch row, the dead-claim shape) must be skipped so a later idle
    /// worker still receives the pending auto task.
    #[test]
    fn auto_dispatch_skips_a_busy_first_idle_worker() {
        let (_root, mut storage, session) = fixture();
        let alpha = storage
            .create_member(session, "alpha", Some(&selection()), "alpha")
            .unwrap();
        let beta = storage
            .create_member(session, "beta", Some(&selection()), "beta")
            .unwrap();
        let workers: Vec<_> = storage
            .members(session)
            .unwrap()
            .into_iter()
            .filter(|member| member.role == "member")
            .collect();
        assert_eq!(workers.len(), 2);
        // Member order is deterministic (created_at then rowid), so the first
        // worker is alpha. Derive it from the actual projection to keep the
        // assertion meaningful instead of assuming the order.
        let first = workers[0].clone();
        let second = workers[1].clone();
        assert!(
            (first.id == alpha.id && second.id == beta.id)
                || (first.id == beta.id && second.id == alpha.id)
        );

        // Occupy the first worker with a real in_progress task but no run or
        // dispatch row: exactly the shape a manual claim leaves behind.
        let manual = save_mode_task(&mut storage, session, "busy worker", ASSIGNMENT_MODE_MANUAL);
        let claimed = storage
            .claim_next_task(session, first.id)
            .unwrap()
            .expect("manual task is claimable by the free first worker");
        assert_eq!(claimed.id, manual.id);
        assert_eq!(claimed.owner_member_id, Some(first.id));

        let auto = save_mode_task(&mut storage, session, "starving auto", ASSIGNMENT_MODE_AUTO);
        let candidate = storage
            .auto_dispatch_candidate(session, None)
            .unwrap()
            .expect("a later idle worker must still be offered the auto task");
        assert_eq!(candidate.task.id, auto.id);
        assert_eq!(
            candidate.member.id, second.id,
            "the busy worker must be skipped as a dispatch target"
        );

        let run = storage
            .dispatch_auto_task(
                session,
                Uuid::new_v4(),
                Uuid::new_v4(),
                "test-epoch",
                candidate.task.id,
                candidate.member.id,
                candidate.task.revision,
                &candidate.selection,
                &candidate.input,
            )
            .unwrap()
            .expect("dispatch reaches the second idle worker");
        assert_eq!(run.member_id, second.id);

        let after = stored_task(&storage, session, auto.id);
        assert_eq!(after.status, "in_progress");
        assert_eq!(after.owner_member_id, Some(second.id));
        // The one-active-task invariant is untouched: the first worker keeps its
        // own task and never receives the auto task.
        let first_task = stored_task(&storage, session, manual.id);
        assert_eq!(first_task.status, "in_progress");
        assert_eq!(first_task.owner_member_id, Some(first.id));
    }

    /// The catalog is the runtime's authority; this fake mirrors the catalog
    /// rejection shape without any credential or network access.
    fn catalog_selection_supported(
        selection: &ModelSelection,
    ) -> std::result::Result<(), RpcError> {
        if selection.provider_id == "mock" && selection.model_id == "mock" {
            Ok(())
        } else {
            Err(
                RpcError::new(crate::wire::NOT_READY, "model selection is not supported")
                    .with_data(json!({"kind":"provider","code":"model_not_found"})),
            )
        }
    }

    fn dispatch_count(storage: &Storage, task_id: Uuid) -> i64 {
        storage
            .db
            .query_row(
                "SELECT COUNT(*) FROM team_task_dispatches WHERE task_id=?1",
                [task_id.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn member_run_count(storage: &Storage, member_id: Uuid) -> i64 {
        storage
            .db
            .query_row(
                "SELECT COUNT(*) FROM team_member_runs WHERE member_id=?1",
                [member_id.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn dispatch_attempts(storage: &Storage, task_id: Uuid) -> Vec<i64> {
        let mut stmt = storage
            .db
            .prepare("SELECT attempt FROM team_task_dispatches WHERE task_id=?1 ORDER BY attempt")
            .unwrap();
        stmt.query_map([task_id.to_string()], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    /// TA-002: a frozen member selection that the live catalog no longer
    /// resolves must be skipped, not handed to a provider that would fail the
    /// run and block the task. The next idle worker receives the task.
    #[test]
    fn auto_dispatch_skips_an_unsupported_frozen_selection_and_uses_the_next_idle_worker() {
        let (_root, mut storage, session) = fixture();
        let retired = ModelSelection {
            provider_id: "retired".into(),
            model_id: "removed".into(),
        };
        let alpha = storage
            .create_member(session, "alpha", Some(&retired), "alpha")
            .unwrap();
        let beta = storage
            .create_member(session, "beta", Some(&selection()), "beta")
            .unwrap();
        let auto = save_mode_task(&mut storage, session, "catalog drift", ASSIGNMENT_MODE_AUTO);

        let decision = storage
            .auto_dispatch_candidate_excluding_checked(
                session,
                None,
                &BTreeSet::new(),
                &catalog_selection_supported,
            )
            .unwrap();
        assert_eq!(decision.task_id, Some(auto.id));
        assert_eq!(decision.skipped.len(), 1);
        assert_eq!(decision.skipped[0].member_id, alpha.id);
        assert_eq!(decision.skipped[0].selection, retired);
        assert_eq!(
            decision.skipped[0].reason, "provider/model_not_found",
            "the recorded reason must identify catalog drift, not a provider failure"
        );
        let candidate = decision
            .candidate
            .expect("the next idle worker with a supported selection is offered");
        assert_eq!(candidate.member.id, beta.id);
        assert_eq!(candidate.selection, selection());

        let run = storage
            .dispatch_auto_task(
                session,
                Uuid::new_v4(),
                Uuid::new_v4(),
                "test-epoch",
                candidate.task.id,
                candidate.member.id,
                candidate.task.revision,
                &candidate.selection,
                &candidate.input,
            )
            .unwrap()
            .expect("dispatch reaches the supported idle worker");
        assert_eq!(run.member_id, beta.id);
        assert_eq!(dispatch_count(&storage, auto.id), 1);
        assert_eq!(dispatch_attempts(&storage, auto.id), vec![1]);
        assert_eq!(
            member_run_count(&storage, alpha.id),
            0,
            "the skipped worker never starts a run"
        );
        assert_eq!(member_run_count(&storage, beta.id), 1);
        let after = stored_task(&storage, session, auto.id);
        assert_eq!(after.status, "in_progress");
        assert_eq!(after.owner_member_id, Some(beta.id));
    }

    /// TA-002: when every idle worker is stale the task must stay pending. No
    /// dispatch row is written, so the first real attempt is still available
    /// once the catalog (or the member selection) becomes usable again.
    #[test]
    fn auto_dispatch_all_unsupported_keeps_the_task_pending_and_spends_no_attempt() {
        let (_root, mut storage, session) = fixture();
        let retired = ModelSelection {
            provider_id: "retired".into(),
            model_id: "removed".into(),
        };
        let alpha = storage
            .create_member(session, "alpha", Some(&retired), "alpha")
            .unwrap();
        let auto = save_mode_task(
            &mut storage,
            session,
            "no usable worker",
            ASSIGNMENT_MODE_AUTO,
        );

        let decision = storage
            .auto_dispatch_candidate_excluding_checked(
                session,
                None,
                &BTreeSet::new(),
                &catalog_selection_supported,
            )
            .unwrap();
        assert_eq!(decision.task_id, Some(auto.id));
        assert!(decision.candidate.is_none());
        assert_eq!(decision.skipped.len(), 1);
        assert_eq!(decision.skipped[0].member_id, alpha.id);
        assert_eq!(decision.skipped[0].reason, "provider/model_not_found");

        let after = stored_task(&storage, session, auto.id);
        assert_eq!(
            after.status, "pending",
            "a configuration drift is not a run failure"
        );
        assert_eq!(after.owner_member_id, None);
        assert_eq!(after.revision, auto.revision);
        assert_eq!(dispatch_count(&storage, auto.id), 0);
        assert_eq!(member_run_count(&storage, alpha.id), 0);

        // A later pass whose catalog accepts the selection still gets attempt 1;
        // the skipped pass neither blocked the task nor consumed the budget.
        let decision = storage
            .auto_dispatch_candidate_excluding_checked(session, None, &BTreeSet::new(), &|_| {
                Ok::<(), RpcError>(())
            })
            .unwrap();
        assert!(decision.skipped.is_empty());
        let candidate = decision
            .candidate
            .expect("the same worker is usable after the catalog recovers");
        assert_eq!(candidate.member.id, alpha.id);
        storage
            .dispatch_auto_task(
                session,
                Uuid::new_v4(),
                Uuid::new_v4(),
                "test-epoch",
                candidate.task.id,
                candidate.member.id,
                candidate.task.revision,
                &candidate.selection,
                &candidate.input,
            )
            .unwrap()
            .expect("the first admitted attempt is still available");
        assert_eq!(dispatch_attempts(&storage, auto.id), vec![1]);
        let after = stored_task(&storage, session, auto.id);
        assert_eq!(after.status, "in_progress");
        assert_eq!(after.owner_member_id, Some(alpha.id));
    }

    /// A catalog-supported selection keeps the existing choice: the first idle
    /// worker is selected, nothing is skipped and no behavior changes.
    #[test]
    fn auto_dispatch_with_a_supported_selection_keeps_the_existing_choice() {
        let (_root, mut storage, session) = fixture();
        let alpha = storage
            .create_member(session, "alpha", Some(&selection()), "alpha")
            .unwrap();
        storage
            .create_member(session, "beta", Some(&selection()), "beta")
            .unwrap();
        let auto = save_mode_task(&mut storage, session, "supported", ASSIGNMENT_MODE_AUTO);

        let decision = storage
            .auto_dispatch_candidate_excluding_checked(
                session,
                None,
                &BTreeSet::new(),
                &catalog_selection_supported,
            )
            .unwrap();
        assert_eq!(decision.task_id, Some(auto.id));
        assert!(decision.skipped.is_empty());
        let candidate = decision.candidate.expect("supported candidate");
        assert_eq!(candidate.member.id, alpha.id);
        assert_eq!(candidate.selection, selection());
    }

    #[test]
    fn auto_dispatch_skips_sessions_with_budget_exhausted_or_needs_review() {
        for (budget_exhausted, needs_review) in [(true, false), (false, true)] {
            let (_root, mut storage, session) = fixture();
            let alpha = storage
                .create_member(session, "alpha", Some(&selection()), "alpha")
                .unwrap();
            let auto = save_mode_task(
                &mut storage,
                session,
                "paused session task",
                ASSIGNMENT_MODE_AUTO,
            );
            storage
                .commit_controls_if_newer(
                    session,
                    VersionedControls {
                        revision: 1,
                        controls: SessionControls {
                            user_stopped: false,
                            budget_exhausted,
                            needs_review,
                        },
                    },
                )
                .unwrap();

            let decision = storage
                .auto_dispatch_candidate_excluding_checked(
                    session,
                    None,
                    &BTreeSet::new(),
                    &catalog_selection_supported,
                )
                .unwrap();
            assert!(
                decision.candidate.is_none() && decision.task_id.is_none(),
                "auto dispatch must not pick work while budget_exhausted={budget_exhausted} needs_review={needs_review}"
            );
            let admitted = storage
                .dispatch_auto_task(
                    session,
                    Uuid::new_v4(),
                    Uuid::new_v4(),
                    "test-epoch",
                    auto.id,
                    alpha.id,
                    auto.revision,
                    &selection(),
                    &task_input(&auto.subject, &auto.description),
                )
                .unwrap();
            assert!(
                admitted.is_none(),
                "dispatch CAS must also refuse paused session controls"
            );
            assert_eq!(dispatch_count(&storage, auto.id), 0);
            assert_eq!(stored_task(&storage, session, auto.id).status, "pending");
        }
    }

    #[test]
    fn auto_dispatch_excluding_in_progress_task_still_treats_owner_as_busy() {
        let (_root, mut storage, session) = fixture();
        let alpha = storage
            .create_member(session, "alpha", Some(&selection()), "alpha")
            .unwrap();
        let active = save_mode_task(
            &mut storage,
            session,
            "already owned",
            ASSIGNMENT_MODE_MANUAL,
        );
        // Manually claim task 1 into in_progress with no active run/dispatch row.
        let claimed = storage
            .claim_next_task(session, alpha.id)
            .unwrap()
            .expect("manual task is claimable by alpha");
        assert_eq!(claimed.id, active.id);
        assert_eq!(claimed.owner_member_id, Some(alpha.id));
        let queued = save_mode_task(&mut storage, session, "queued auto", ASSIGNMENT_MODE_AUTO);
        let excluded = BTreeSet::from([active.id]);

        // With only alpha present, excluding alpha's in_progress task must NOT make alpha look idle.
        let decision = storage
            .auto_dispatch_candidate_excluding_checked(
                session,
                None,
                &excluded,
                &catalog_selection_supported,
            )
            .unwrap();
        assert!(
            decision.candidate.is_none(),
            "alpha already owns an in_progress task and must stay busy even when that task is excluded"
        );

        // Adding idle beta should select beta rather than alpha.
        let beta = storage
            .create_member(session, "beta", Some(&selection()), "beta")
            .unwrap();
        let decision = storage
            .auto_dispatch_candidate_excluding_checked(
                session,
                None,
                &excluded,
                &catalog_selection_supported,
            )
            .unwrap();
        let candidate = decision.candidate.expect("idle beta should be selected");
        assert_eq!(candidate.task.id, queued.id);
        assert_eq!(candidate.member.id, beta.id);
    }
}
