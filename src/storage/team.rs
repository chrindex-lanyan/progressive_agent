//! Durable team/board/task state. SQLite is the team business source of
//! truth; member model output and opt-in tool-loop evidence are stored here.
use super::*;
use crate::team::*;
use std::collections::{BTreeMap, BTreeSet};

#[path = "team_delivery.rs"]
mod delivery;

const BOARD_PAGE_KEYS: usize = 64;
const BOARD_PAGE_BYTES: usize = crate::wire::MAX_FRAME_BYTES / 2;

const TEAM_SCHEMA: &str = "team schema is unavailable";
const MAX_MEMBER_STEP_REQUEST_BYTES: usize = 16 * 1024 * 1024;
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

const MAX_CLOSING_TEXT_BYTES: usize = 64 * 1024;

fn bounded_closing_text(content: &str) -> Option<String> {
    if content.trim().is_empty() {
        return None;
    }
    if content.len() <= MAX_CLOSING_TEXT_BYTES {
        return Some(content.to_owned());
    }
    let mut end = MAX_CLOSING_TEXT_BYTES;
    while end > 0 && !content.is_char_boundary(end) {
        end -= 1;
    }
    Some(content[..end].to_owned())
}

fn last_member_assistant_text(
    tx: &Transaction<'_>,
    run_id: &str,
    member_id: &str,
) -> rusqlite::Result<Option<String>> {
    let mut stmt = tx.prepare(
        "SELECT response_json FROM team_member_steps
         WHERE run_id=?1 AND member_id=?2 AND response_json IS NOT NULL
         ORDER BY step_index DESC",
    )?;
    let rows = stmt.query_map(params![run_id, member_id], |row| row.get::<_, String>(0))?;
    for row in rows {
        let response_json = row?;
        let Ok(value) = serde_json::from_str::<Value>(&response_json) else {
            continue;
        };
        let content = value
            .pointer("/message/content")
            .or_else(|| value.get("content"))
            .and_then(Value::as_str);
        if let Some(content) = content
            && let Some(text) = bounded_closing_text(content)
        {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

fn settle_unfinished_tool_evidence(
    tx: &Transaction<'_>,
    run_id: Option<&str>,
    now: &str,
    settle_started_reads: bool,
) -> rusqlite::Result<(usize, usize)> {
    // A failed finalizer may still receive a late result. In that case leave
    // every started call unknown so the result can resolve the evidence.
    let reads = if settle_started_reads {
        json!(MEMBER_READ_ONLY_TOOL_NAMES).to_string()
    } else {
        "[]".to_owned()
    };
    // Only startup recovery scans all runs. Keep the per-run query indexed.
    let scope = if run_id.is_some() {
        " AND run_id=?"
    } else {
        ""
    };
    let interrupted = tx.execute(
        &format!(
            "UPDATE team_member_tool_calls
             SET status='interrupted',effect='none',finished_at=?
             WHERE (status IN ('intent','prepared') OR
                    (status='started' AND tool_name IN (SELECT value FROM json_each(?)))){scope}"
        ),
        rusqlite::params_from_iter([now, &reads].into_iter().chain(run_id)),
    )?;
    let unknown = tx.execute(
        &format!(
            "UPDATE team_member_tool_calls
             SET status='unknown',effect='unknown',finished_at=?
             WHERE status='started'{scope}"
        ),
        rusqlite::params_from_iter([now].into_iter().chain(run_id)),
    )?;
    Ok((interrupted, unknown))
}

fn validate_member_tool_effect(
    tool_name: &str,
    effect: &str,
    result: &Value,
) -> std::result::Result<(), RpcError> {
    if tool_name == crate::team::MESSAGE_TOOL || tool_name == crate::team::LEGACY_MESSAGE_SEND_TOOL
    {
        let completed = result.get("status").and_then(Value::as_str) == Some("completed");
        if completed != (effect == "confirmed") || effect == "read" {
            return Err(RpcError::invalid_params("invalid team message effect"));
        }
        return Ok(());
    }
    let mutating = crate::team::MEMBER_MUTATING_TOOL_NAMES.contains(&tool_name);
    if effect == "confirmed" {
        if !mutating {
            return Err(RpcError::invalid_params(
                "confirmed effect is not valid for read-only member tools",
            ));
        }
        // A later script can fail admission after earlier scripts have
        // finished. Their confirmed effects survive the incomplete batch.
        let partial_command = tool_name == "command.execute"
            && matches!(result["status"].as_str(), Some("failed" | "cancelled"))
            && result["result"]["scripts"].as_array().is_some_and(|rows| {
                !rows.is_empty() && rows.iter().all(|row| row["business_success"] == true)
            })
            && result["result"]["not_started"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty());
        if result["status"] != "completed" && !partial_command {
            return Err(RpcError::invalid_params(
                "confirmed effect requires completed member work",
            ));
        }
    } else if mutating && effect == "read" && tool_name != "command.execute" {
        // A command can run in a read-only SSH sandbox. Its actual effect
        // comes from the executor, independently of the admission category.
        return Err(RpcError::invalid_params(
            "read effect is not valid for mutating member tools",
        ));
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
        read_only: row.get(11)?,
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

type RecoveryHook<'a> = &'a mut dyn FnMut(&Transaction<'_>);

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
        has_full_report: false,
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
        ("empty_reply_limit", 1u64, 100u64),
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

fn active_worker_count(db: &Connection, team_id: Uuid) -> std::result::Result<usize, RpcError> {
    db.query_row(
        "SELECT COUNT(*) FROM team_members
         WHERE team_id=?1 AND role='member' AND status='active'",
        [team_id.to_string()],
        |row| row.get(0),
    )
    .map_err(storage_error)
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
                "SELECT id,team_id,name,role,model_selection_json,status,context,revision,created_at,updated_at,thinking_level,read_only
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
        let Some(team) = self.team(session)? else {
            return Ok(Vec::new());
        };
        self.members_for_team(team.id)
    }

    fn members_for_team(&self, team_id: Uuid) -> std::result::Result<Vec<TeamMember>, RpcError> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT id,team_id,name,role,model_selection_json,status,context,revision,created_at,updated_at,thinking_level,read_only
                 FROM team_members WHERE team_id=?1
                 ORDER BY CASE role WHEN 'leader' THEN 0 ELSE 1 END, created_at, rowid",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map([team_id.to_string()], member_row)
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
            false,
            MAX_TEAM_MEMBERS,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_member_with_options(
        &mut self,
        session: Uuid,
        name: &str,
        model_selection: Option<&ModelSelection>,
        thinking_level: Option<&str>,
        context: &str,
        read_only: bool,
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
                "INSERT INTO team_members(id,team_id,name,role,model_selection_json,thinking_level,status,context,read_only,revision,created_at,updated_at)
                 VALUES (?1,?2,?3,'member',?4,?5,'active',?6,?7,0,?8,?8)",
                params![
                    id.to_string(),
                    team.id.to_string(),
                    name,
                    selection_json,
                    thinking_level,
                    context,
                    read_only,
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
                                    AND m.role='user' AND m.status='delivered'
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
                   AND m.role='user' AND m.status='delivered'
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
        self.stop_member_with_change_reason(session, member_id, "member_stopped")
    }

    /// A leader tool stop carries distinct provenance from a client/operator
    /// stop, while sharing the same durable cancellation and notice path.
    pub(crate) fn stop_member_from_leader_with_change(
        &mut self,
        session: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<(TeamMember, bool), RpcError> {
        self.stop_member_with_change_reason(session, member_id, "stopped_by_leader")
    }

    /// Quarantine a member after a failed finalizer with a distinct durable reason.
    pub(crate) fn quarantine_member_with_change(
        &mut self,
        session: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<(TeamMember, bool), RpcError> {
        self.stop_member_with_change_reason(session, member_id, "finalizer_failed")
    }

    fn stop_member_with_change_reason(
        &mut self,
        session: Uuid,
        member_id: Uuid,
        reason: &str,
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
                    settle_unfinished_tool_evidence(&tx, Some(run_id), &now, true)
                        .map_err(storage_error)?;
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
                // The parent receives one durable settlement notice in the same
                // transaction that stops the member, mirroring the subagent
                // settlement path. A crash after commit still leaves the notice.
                let notice_id = Uuid::new_v4();
                // Match the subagent settlement notice: include the last
                // assistant text produced after this run started, when one
                // exists. A member message already addressed to the leader is
                // not repeated as closing text.
                let closing_text: Option<String> = tx
                    .query_row(
                        "SELECT content FROM team_messages
                         WHERE team_id=?1 AND member_id=?2 AND role='assistant'
                           AND created_at>=?3
                           AND (recipient_member_id IS NULL OR recipient_member_id!=?4)
                         ORDER BY created_at DESC,rowid DESC LIMIT 1",
                        params![
                            team.id.to_string(),
                            member_id.to_string(),
                            created_at,
                            team.leader_member_id.to_string()
                        ],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(storage_error)?;
                let closing_text = match closing_text.and_then(|text| bounded_closing_text(&text)) {
                    Some(text) => Some(text),
                    None => last_member_assistant_text(&tx, run_id, &member_id.to_string())
                        .map_err(storage_error)?,
                };
                let mut notice_value = json!({
                    "kind":"member_stopped",
                    "run_id":run_id,
                    "task_id":task_id,
                    "member_id":member_id,
                    "status":"stopped",
                    "error_kind":"cancelled",
                    "error_code":"member_stopped",
                    "reason":reason,
                    "closing_text":closing_text,
                });
                let mut notice = notice_value.to_string();
                if notice.len() > MAX_MESSAGE_BYTES {
                    // JSON escaping can expand a bounded text. The closing
                    // text is optional; the settlement notice is not.
                    notice_value["closing_text"] = Value::Null;
                    notice = notice_value.to_string();
                }
                tx.execute(
                    "INSERT INTO team_messages(id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at)
                     VALUES (?1,?2,?3,?4,?3,'assistant',?5,'delivered',?6)",
                    params![
                        notice_id.to_string(),
                        team.id.to_string(),
                        team.leader_member_id.to_string(),
                        member_id.to_string(),
                        notice,
                        now
                    ],
                )
                .map_err(storage_error)?;
                tx.execute(
                    "INSERT INTO inputs(id,session_id,operation_id,content,created_at,consumed_by,origin)
                     VALUES (?1,?2,?1,?3,?4,NULL,'team_message')",
                    params![notice_id.to_string(), session.to_string(), notice, now],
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
        self.send_message_inner(
            session,
            sender_member_id,
            recipient_member_id,
            content,
            operation_id,
            None,
        )
    }

    fn send_message_inner(
        &mut self,
        session: Uuid,
        sender_member_id: Option<Uuid>,
        recipient_member_id: Option<Uuid>,
        content: &str,
        operation_id: Option<Uuid>,
        member_run: Option<Uuid>,
    ) -> std::result::Result<SendMessageOutcome, RpcError> {
        if !valid_message(content) {
            return Err(RpcError::invalid_params(
                "team message must be nonblank and at most 256 KiB",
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
                        committed_call: None,
                    });
                }
                if existing_input.is_some() || used_elsewhere != 0 {
                    return Err(team_message_operation_reused());
                }
                return Ok(SendMessageOutcome {
                    message,
                    leader_directed: false,
                    inserted: false,
                    committed_call: None,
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
            // Sending is the entire effect of team.message. Commit its receipt
            // with the leader input so a crash cannot make a delivery unknown.
            let committed_call = if let Some(run) = member_run {
                let receipt = member_message_result(operation);
                let call = tx.query_row(
                    "UPDATE team_member_tool_calls
                     SET status='result',effect='confirmed',result_json=?1,finished_at=?2
                     WHERE id=?3 AND team_id=?4 AND run_id=?5 AND member_id=?6
                       AND tool_name='team.message' AND status='started'
                     RETURNING id,team_id,member_id,run_id,step_index,provider_tool_id,
                               tool_name,status,risk,effect,format_error,created_at,started_at,finished_at",
                    params![receipt.to_string(),message.created_at,operation.to_string(),
                        team_id.to_string(),run.to_string(),sender_member_id.map(|id| id.to_string())],
                    member_tool_call_row,
                ).optional().map_err(storage_error)?
                    .ok_or_else(|| RpcError::new(CONFLICT, "member message call is not started"))?;
                Some(call)
            } else {
                None
            };
            tx.commit().map_err(storage_error)?;
            Ok(SendMessageOutcome {
                message,
                leader_directed,
                inserted: true,
                committed_call,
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
        evidence: Option<&str>,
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
        // Command results are immutable. Freeze the selected excerpt in the
        // same content used for idempotency, delivery and replay.
        let attached = evidence
            .map(|reference| {
                self.member_command_evidence(team.id, run_id, member_id, content, reference)
            })
            .transpose()?;
        self.send_message_inner(
            session,
            Some(member_id),
            Some(team.leader_member_id),
            attached.as_deref().unwrap_or(content),
            Some(operation),
            Some(run_id),
        )
    }

    fn member_command_evidence(
        &self,
        team: Uuid,
        run: Uuid,
        member: Uuid,
        content: &str,
        reference: &str,
    ) -> std::result::Result<String, RpcError> {
        let (id, args, result, started, finished) = self
            .db
            .query_one(
                "SELECT id, arguments_raw, result_json, started_at, finished_at
                 FROM team_member_tool_calls
                 WHERE team_id=?1 AND run_id=?2 AND member_id=?3
                   AND tool_name='command.execute' AND status='result'
                   AND result_json IS NOT NULL AND started_at IS NOT NULL AND finished_at IS NOT NULL
                   AND ('ev.' || substr(id, -12))=?4",
                params![
                    team.to_string(),
                    run.to_string(),
                    member.to_string(),
                    reference
                ],
                |row| {
                    Ok((
                        uuid_column(row, 0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .map_err(|error| match error {
                rusqlite::Error::QueryReturnedNoRows
                | rusqlite::Error::QueryReturnedMoreThanOneRow => {
                    RpcError::invalid_params("invalid_team_evidence")
                }
                other => storage_error(other),
            })?;
        crate::team::evidence::attach(
            content,
            id,
            &args,
            &decode_business(&result)?,
            &started,
            &finished,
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
        let (
            completion,
            team_id,
            run_status,
            dispatch_status,
            member_role,
            input_content,
            run_output,
        ): (
            CompletionView,
            Uuid,
            String,
            String,
            String,
            String,
            Option<String>,
        ) = self
            .db
            .query_row(
                "SELECT completion.id,completion.member_id,completion.run_id,completion.task_id,
                        completion.status,completion.summary,completion.error_kind,
                        completion.error_code,completion.created_at,notice.id,
                        team.id,run.status,dispatch.status,member.role,notice.content,run.output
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
                        row.get::<_, Option<String>>(15)?,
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
        // Old notices predate the report field even though run.output is
        // already non-NULL. Accept the stored canonical bytes from either the
        // report-bearing or the report-less reconstruction, so an upgrade does
        // not strand already-enqueued completions.
        let source = [run_output.as_deref(), None]
            .into_iter()
            .filter_map(|report| {
                CompletionNoticeSource::from_completion(team_id, &completion, report).ok()
            })
            .find(|source| source.notice_content() == input_content)
            .ok_or_else(invalid)?;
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
            run_output,
        ): (
            CompletionView,
            Uuid,
            String,
            Option<Uuid>,
            i64,
            String,
            String,
            Option<String>,
        ) = self
            .db
            .query_row(
                "SELECT completion.id,completion.member_id,completion.run_id,completion.task_id,
                        completion.status,completion.summary,completion.error_kind,
                        completion.error_code,completion.created_at,notice.id,
                        team.id,run.status,run.dispatch_id,run.attempt,member.role,notice.content,
                        run.output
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
                        row.get::<_, Option<String>>(16)?,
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
        // See the automatic source above: keep byte-identical old notices
        // readable when only the report-bearing reconstruction would differ.
        let source = [run_output.as_deref(), None]
            .into_iter()
            .filter_map(|report| {
                ManualCompletionNoticeSource::from_completion(
                    team_id,
                    run_dispatch_id,
                    run_attempt,
                    &completion,
                    report,
                )
                .ok()
            })
            .find(|source| source.notice_content() == input_content)
            .ok_or_else(invalid)?;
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
                "member input must be nonblank and at most 256 KiB",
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
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_member_message_run(
        &mut self,
        session: Uuid,
        run_id: Uuid,
        member_id: Uuid,
        selection: &ModelSelection,
        limits: &Value,
        trigger: Uuid,
        max_active_workers: usize,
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
            Some(max_active_workers),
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
        max_active_workers: Option<usize>,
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
                "member input must be nonblank and at most 256 KiB",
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
                if let Some(max_active_workers) = max_active_workers {
                    let limit = max_active_workers.clamp(1, MAX_TEAM_MEMBERS);
                    let active_workers = active_worker_count(&tx, team.id)?;
                    if active_workers >= limit {
                        return Err(RpcError::new(CONFLICT, "team member limit reached")
                            .with_data(json!({
                                "code": "team_member_limit_reached",
                                "active_workers": active_workers,
                                "max_team_members": limit,
                            })));
                    }
                }
                // A stopped member may keep its name while a replacement is
                // active. Reactivating it would violate the partial unique
                // index on active names; return a clean conflict instead of
                // letting a constraint error poison all storage.
                let name_conflict: i64 = tx
                    .query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM team_members other
                            WHERE other.team_id=?1 AND other.role='member' AND other.status='active'
                              AND other.id<>?2
                              AND other.name=(
                                  SELECT name FROM team_members WHERE id=?2 AND team_id=?1
                              )
                         )",
                        params![team.id.to_string(), member_id.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(storage_error)?;
                if name_conflict != 0 {
                    return Err(
                        RpcError::new(CONFLICT, "team member name is already active").with_data(
                            json!({
                                "code": "team_member_name_conflict",
                                "member_id": member_id,
                            }),
                        ),
                    );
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
                _limits_json,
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
            let _limits = ensure_member_tool_run_live(&tx, &run, process_epoch)?;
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

    /// Persist an explicit not-executed tool rejection as durable evidence.
    /// The caller owns the policy decision; this storage helper only records
    /// the fact with counted=0, status=interrupted, effect=none and no run
    /// counter change.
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
            let _limits = ensure_member_tool_run_live(&tx, &run, process_epoch)?;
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
            if (tool_name == MESSAGE_TOOL || tool_name == LEGACY_MESSAGE_SEND_TOOL)
                && effect == "confirmed"
            {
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
        report: Option<&str>,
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
        let source = CompletionNoticeSource::from_completion(run.team_id, completion, report)
            .map_err(|reason| {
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
                    UNION ALL SELECT 1 FROM background_jobs WHERE id=?1)",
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
        report: Option<&str>,
    ) -> std::result::Result<(), RpcError> {
        if run.task_id.is_none() {
            Self::insert_member_message_completion_notice(tx, session, run, completion, report)
        } else if run.dispatch_id.is_some() {
            Self::insert_auto_completion_notice(tx, session, run, completion, report).map(|_| ())
        } else {
            Self::insert_manual_completion_notice(tx, session, run, completion, report).map(|_| ())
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
        report: Option<&str>,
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
        let content = encode_member_message_completion_notice(
            run.id,
            run.member_id,
            &completion.status,
            completion.error_code.as_deref(),
            &completion.summary,
            report,
        );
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
        report: Option<&str>,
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
            report,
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
                    UNION ALL SELECT 1 FROM background_jobs WHERE id=?1)",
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
                has_full_report: false,
            };
            Self::insert_run_completion_notice(&tx, session, &run, &completion, Some(output))?;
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
                has_full_report: false,
            };
            Self::insert_run_completion_notice(&tx, session, &run, &completion, None)?;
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
        _limits: &Value,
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
            settle_unfinished_tool_evidence(&tx, Some(&run_id.to_string()), &now, true)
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
                has_full_report: false,
            };
            Self::insert_run_completion_notice(&tx, session, &run, &completion, Some(output))?;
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
            settle_unfinished_tool_evidence(&tx, Some(&run_id.to_string()), &now, false)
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
                has_full_report: false,
            };
            Self::insert_run_completion_notice(&tx, session, &run, &completion, None)?;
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

    pub fn recover_team_dispatches(
        &mut self,
        _process_epoch: &str,
    ) -> std::result::Result<TeamRecoveryReport, RpcError> {
        self.recover_team_dispatches_inner(None)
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
            let (interrupted, unknown) =
                settle_unfinished_tool_evidence(&tx, None, &now, true).map_err(storage_error)?;
            report.interrupted_tools = report.interrupted_tools.saturating_add(interrupted);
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
                        completion.error_code,completion.created_at,notice.id,
                        CASE WHEN notice.origin IN ('team_completion','team_manual_completion','team_message')
                                   AND instr(notice.content,'\"untrusted_report\":') > 0
                             THEN 1 ELSE 0 END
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
                |row| {
                    let mut view = completion_row(row)?;
                    view.has_full_report = row.get::<_, i64>(10)? != 0;
                    Ok(view)
                },
            )
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    /// Read the full report carried by one durable completion notice. The list
    /// endpoint only returns a summary and a boolean marker; this endpoint is
    /// the explicit, single-notice opt-in for the full untrusted text.
    pub fn completion_report(
        &self,
        session: Uuid,
        completion_id: Uuid,
    ) -> std::result::Result<Option<(String, bool)>, RpcError> {
        if completion_id.is_nil() {
            return Err(RpcError::invalid_params("completion id must not be nil"));
        }
        self.check_healthy()?;
        self.get_session(session)?;
        let row = self
            .db
            .query_row(
                "SELECT completion.run_id,completion.member_id,notice.origin,notice.content
                 FROM team_completions completion
                 JOIN teams team ON team.id=completion.team_id
                 JOIN inputs notice ON notice.id=completion.id
                   AND notice.operation_id=completion.id
                   AND notice.session_id=team.root_session_id
                   AND notice.created_at=completion.created_at
                 WHERE completion.id=?1 AND team.root_session_id=?2",
                params![completion_id.to_string(), session.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(storage_error)?;
        let Some((run_id, member_id, origin, content)) = row else {
            return Err(RpcError::new(NOT_FOUND, "team completion not found"));
        };
        let invalid = || {
            RpcError::new(CONFLICT, "team completion report is inconsistent")
                .with_data(json!({"code":"team_completion_report_invalid"}))
        };
        if content.is_empty() || content.len() > MAX_COMPLETION_NOTICE_BYTES {
            return Err(invalid());
        }
        match origin.as_str() {
            "team_completion" => {
                let source =
                    CompletionNoticeSource::from_notice_content(&content).map_err(|_| invalid())?;
                source.validate().map_err(|_| invalid())?;
                if source.notice_content() != content {
                    return Err(invalid());
                }
                let truncated = source.untrusted_report_truncated;
                Ok(source.untrusted_report.map(|text| (text, truncated)))
            }
            "team_manual_completion" => {
                let source = ManualCompletionNoticeSource::from_notice_content(&content)
                    .map_err(|_| invalid())?;
                source.validate().map_err(|_| invalid())?;
                if source.notice_content() != content {
                    return Err(invalid());
                }
                let truncated = source.untrusted_report_truncated;
                Ok(source.untrusted_report.map(|text| (text, truncated)))
            }
            "team_message" => {
                let run_id = Uuid::parse_str(&run_id).map_err(|_| invalid())?;
                let member_id = Uuid::parse_str(&member_id).map_err(|_| invalid())?;
                parse_member_message_completion_report(&content, run_id, member_id)
                    .map_err(|_| invalid())
            }
            _ => Ok(None),
        }
    }

    pub fn team_mode(&self, session: Uuid) -> std::result::Result<bool, RpcError> {
        let mut latest = None;
        self.visit_step_facts(session, |event| {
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

    /// Atomically create a named active child member and queue its initial
    /// task message for immediate wake by the TeamCoordinator. Idempotent on
    /// `operation` (the leader tool call ID).
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_member_from_main(
        &mut self,
        session: Uuid,
        name: &str,
        model_selection: Option<&ModelSelection>,
        thinking_level: Option<&str>,
        context: &str,
        read_only: bool,
        task: &str,
        max_active_workers: usize,
        operation: Uuid,
    ) -> std::result::Result<(TeamMember, TeamMessage, bool), RpcError> {
        if !self.team_mode(session)? {
            return Err(RpcError::new(CONFLICT, "team mode is disabled"));
        }
        if operation.is_nil() {
            return Err(RpcError::invalid_params("operation_id must be non-nil"));
        }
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
        if !valid_message(task) {
            return Err(RpcError::invalid_params(
                "task must be nonblank and at most 256 KiB",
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
        let selection_json = model_selection
            .map(|selection| serde_json::to_string(selection).map_err(storage_error))
            .transpose()?;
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
            if let Some(message) = existing_message {
                let Some(member_id) = message.member_id else {
                    return Err(team_message_operation_reused());
                };
                if message.team_id != team.id
                    || message.sender_member_id != Some(team.leader_member_id)
                    || message.recipient_member_id != Some(member_id)
                    || message.role != "user"
                    || message.content != task
                {
                    return Err(team_message_operation_reused());
                }
                let member = tx
                    .query_row(
                        "SELECT id,team_id,name,role,model_selection_json,status,context,revision,created_at,updated_at,thinking_level,read_only
                         FROM team_members WHERE id=?1 AND team_id=?2",
                        params![member_id.to_string(), team.id.to_string()],
                        member_row,
                    )
                    .optional()
                    .map_err(storage_error)?
                    .ok_or_else(team_message_operation_reused)?;
                if member.name != name
                    || member.context != context
                    || member.read_only != read_only
                    || member.model_selection.as_ref() != model_selection
                    || member.thinking_level.as_deref() != thinking_level
                {
                    return Err(team_message_operation_reused());
                }
                return Ok((member, message, false));
            }
            let used_elsewhere: i64 = tx
                .query_row(
                    "SELECT (
                        EXISTS(SELECT 1 FROM inputs WHERE id=?1 OR operation_id=?1)
                        OR EXISTS(SELECT 1 FROM background_jobs WHERE id=?1)
                     )",
                    [operation.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if used_elsewhere != 0 {
                return Err(team_message_operation_reused());
            }
            let active_workers = active_worker_count(&tx, team.id)?;
            if active_workers >= limit {
                return Err(
                    RpcError::new(CONFLICT, "team member limit reached").with_data(json!({
                        "code": "team_member_limit_reached",
                        "active_workers": active_workers,
                        "max_team_members": limit,
                    })),
                );
            }
            let name_exists: i64 = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM team_members
                     WHERE team_id=?1 AND status='active' AND name=?2)",
                    params![team.id.to_string(), name],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if name_exists != 0 {
                return Err(RpcError::new(CONFLICT, "team member name already exists"));
            }
            let member_id = Uuid::new_v4();
            let now = now_timestamp();
            tx.execute(
                "INSERT INTO team_members(id,team_id,name,role,model_selection_json,thinking_level,status,context,read_only,revision,created_at,updated_at)
                 VALUES (?1,?2,?3,'member',?4,?5,'active',?6,?7,0,?8,?8)",
                params![
                    member_id.to_string(),
                    team.id.to_string(),
                    name,
                    selection_json,
                    thinking_level,
                    context,
                    read_only,
                    now
                ],
            )
            .map_err(storage_error)?;
            let message = TeamMessage {
                id: operation,
                team_id: team.id,
                member_id: Some(member_id),
                sender_member_id: Some(team.leader_member_id),
                recipient_member_id: Some(member_id),
                role: "user".into(),
                content: task.into(),
                status: "delivered".into(),
                created_at: now.clone(),
            };
            tx.execute(
                "INSERT INTO team_messages(id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    message.id.to_string(),
                    message.team_id.to_string(),
                    member_id.to_string(),
                    team.leader_member_id.to_string(),
                    member_id.to_string(),
                    message.role,
                    message.content,
                    message.status,
                    message.created_at,
                ],
            )
            .map_err(storage_error)?;
            Self::queue_member_delivery(&tx, message.id).map_err(storage_error)?;
            tx.execute(
                "UPDATE teams SET revision=revision+1 WHERE id=?1",
                [team.id.to_string()],
            )
            .map_err(storage_error)?;
            let member = tx
                .query_row(
                    "SELECT id,team_id,name,role,model_selection_json,status,context,revision,created_at,updated_at,thinking_level,read_only
                     FROM team_members WHERE id=?1 AND team_id=?2",
                    params![member_id.to_string(), team.id.to_string()],
                    member_row,
                )
                .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok((member, message, true))
        })();
        self.business_result(result)
    }

    /// Use the same count as admission without loading every member on each change.
    pub(crate) fn team_member_quota(
        &self,
        team_id: Uuid,
        max_members: usize,
    ) -> std::result::Result<Value, RpcError> {
        let active = active_worker_count(&self.db, team_id)?;
        Ok(json!({"active": active, "max": max_members}))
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

    #[cfg(test)]
    #[cfg(test)]
    pub(crate) fn seed_test_auto_task(
        &mut self,
        session: Uuid,
    ) -> std::result::Result<Uuid, RpcError> {
        let team_id = self
            .team(session)?
            .ok_or_else(|| RpcError::new(CONFLICT, "missing team"))?
            .id;
        let task_id = Uuid::new_v4();
        let ts = Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true);
        self.db
            .execute(
                "INSERT INTO team_tasks(id,team_id,subject,description,status,owner_member_id,write_scopes_json,priority,revision,created_at,updated_at,assignment_mode,tools)
                 VALUES (?1,?2,'automatic completion notice','','pending',NULL,'[]',0,0,?3,?3,'auto',0)",
                params![task_id.to_string(), team_id.to_string(), ts],
            )
            .map_err(storage_error)?;
        Ok(task_id)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn seed_legacy_dispatch_run(
        &mut self,
        session: Uuid,
        member_id: Uuid,
        task_id: Uuid,
        dispatch_id: Uuid,
        run_id: Uuid,
        process_epoch: &str,
        selection: &ModelSelection,
        input: &str,
        limits: Option<&Value>,
    ) -> std::result::Result<MemberRun, RpcError> {
        let team = self.require_team(session)?;
        let now = now_timestamp();
        let selection_json = serde_json::to_string(selection).map_err(storage_error)?;
        let limits_json = limits.map(validate_member_limits).transpose()?;
        let tools = i64::from(limits.is_some());
        let tx = self.transaction_immediate().map_err(storage_error)?;
        tx.execute(
            "UPDATE team_tasks SET status='in_progress',owner_member_id=?1,revision=revision+1,updated_at=?2
             WHERE id=?3 AND team_id=?4",
            params![member_id.to_string(), now, task_id.to_string(), team.id.to_string()],
        )
        .map_err(storage_error)?;
        let message_id = Uuid::new_v4();
        tx.execute(
            "INSERT INTO team_messages(id,team_id,member_id,sender_member_id,recipient_member_id,role,content,status,created_at)
             VALUES (?1,?2,?3,NULL,?3,'user',?4,'pending',?5)",
            params![
                message_id.to_string(),
                team.id.to_string(),
                member_id.to_string(),
                input,
                now,
            ],
        )
        .map_err(storage_error)?;
        tx.execute(
            "INSERT INTO team_member_runs(id,team_id,member_id,task_id,dispatch_id,attempt,status,selection_json,input,output,finish_reason,usage_json,error_kind,error_code,http_status,user_message_id,tools,limits_json,steps_used,requests_used,tools_used,active_ms,created_at,finished_at)
             VALUES (?1,?2,?3,?4,?5,1,'running',?6,?7,NULL,NULL,NULL,NULL,NULL,NULL,?8,?9,?10,0,0,0,0,?11,NULL)",
            params![
                run_id.to_string(),
                team.id.to_string(),
                member_id.to_string(),
                task_id.to_string(),
                dispatch_id.to_string(),
                selection_json,
                input,
                message_id.to_string(),
                tools,
                limits_json,
                now,
            ],
        )
        .map_err(storage_error)?;
        tx.execute(
            "INSERT INTO team_task_dispatches(id,team_id,task_id,member_id,run_id,status,attempt,process_epoch,owner_generation,lease_deadline,created_at,updated_at,finished_at)
             VALUES (?1,?2,?3,?4,?5,'dispatched',1,?6,1,NULL,?7,?7,NULL)",
            params![
                dispatch_id.to_string(),
                team.id.to_string(),
                task_id.to_string(),
                member_id.to_string(),
                run_id.to_string(),
                process_epoch,
                now,
            ],
        )
        .map_err(storage_error)?;
        tx.commit().map_err(storage_error)?;
        self.run_by_id(session, run_id, member_id)?
            .ok_or_else(|| storage_error(TEAM_SCHEMA))
    }
}
