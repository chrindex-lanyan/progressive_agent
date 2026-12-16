//! Operator-only read projection; not the member model context.
use super::*;
use serde::{Deserialize, Serialize};

pub(crate) const METHOD: &str = "team.member.observe";
const PAGE_BYTES: usize = 96 * 1024;
const MESSAGE_BYTES: usize = 32 * 1024;
// Display-only step detail attached to recent member messages. The projection
// never includes raw request bodies, system prompts, continuation carriers,
// signatures, tool internals or provider usage metadata.
const MESSAGE_RUN_MAX_STEPS: usize = 64;
const MESSAGE_RUN_TEXT_BYTES: usize = 8 * 1024;
const MESSAGE_RUN_TOOL_BYTES: usize = 8 * 1024;
const MESSAGE_RUN_RUN_BYTES: usize = 128 * 1024;
const MESSAGE_RUN_PAGE_BYTES: usize = 256 * 1024;
// Legacy child-to-child records remain in the audit log, but must not be
// projected as the recipient's assistant output.
const VISIBLE_ROLE: &str = "role IN ('user','assistant') AND
    (sender_member_id IS NULL OR sender_member_id=member_id
     OR sender_member_id=(SELECT leader_member_id FROM teams WHERE id=team_messages.team_id))";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    session_id: Uuid,
    member_id: Uuid,
    #[serde(default, deserialize_with = "present")]
    limit: Option<usize>,
    #[serde(default, deserialize_with = "present")]
    before_message_id: Option<Uuid>,
    #[serde(default, deserialize_with = "present")]
    run_id: Option<Uuid>,
    #[serde(default, deserialize_with = "present")]
    after_step: Option<u32>,
}

// Optional fields may be omitted, but a supplied value must have the wire type.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Serialize)]
pub(crate) struct Observation {
    session_id: Uuid,
    #[serde(flatten)]
    page: Page,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Page {
    Member {
        member: Member,
        history: History,
        runs: Vec<Run>,
        tools: Vec<Tool>,
    },
    Run {
        member_id: Uuid,
        run_id: Uuid,
        record: RunRecord,
        steps: Option<Vec<Step>>,
        next_after_step: Option<u32>,
    },
}

#[derive(Serialize)]
struct RunRecord {
    status: String,
    task_id: Option<Uuid>,
    dispatch_id: Option<Uuid>,
    completion_id: Option<Uuid>,
    created_at: String,
    finished_at: Option<String>,
    failure: Option<Failure>,
}

#[derive(Serialize)]
struct Failure {
    record_id: Uuid,
    kind: Option<String>,
    code: Option<String>,
    http_status: Option<u16>,
}

// Older or imported rows may contain arbitrary text. Only expose known Core
// classifications; the row ID and timestamp still locate unclassified evidence.
fn observed_failure(
    row: &rusqlite::Row<'_>,
    column: usize,
    record_id: Uuid,
) -> rusqlite::Result<Option<Failure>> {
    let kind: Option<String> = row.get(column)?;
    let code: Option<String> = row.get(column + 1)?;
    let status: Option<i64> = row.get(column + 2)?;
    if kind.is_none() && code.is_none() && status.is_none() {
        return Ok(None);
    }
    Ok(Some(Failure {
        record_id,
        kind: kind.filter(|v| {
            matches!(
                v.as_str(),
                "budget"
                    | "cancelled"
                    | "configuration"
                    | "http"
                    | "incomplete"
                    | "orphaned"
                    | "policy"
                    | "protocol"
                    | "provider"
                    | "rate_limit"
                    | "server"
                    | "timeout"
                    | "tool"
                    | "transport"
                    | "unsupported"
            )
        }),
        code: code.filter(|v| {
            matches!(
                v.as_str(),
                "http_status"
                    | "http_transport"
                    | "transport_timeout"
                    | "total_deadline"
                    | "stream_idle"
                    | "response_headers_idle"
                    | "provider_rate_limit"
                    | "provider_server_error"
                    | "provider_error"
                    | "provider_error_event"
                    | "member_provider_error"
                    | "model_admission_refused"
                    | "member_stopped"
                    | "cancelled"
                    | "startup_recovery"
                    | "member_step_budget"
                    | "member_request_budget"
                    | "member_tool_budget"
                    | "member_context_budget"
                    | "member_time_budget"
                    | "member_tool_outcome_unknown"
                    | "member_empty_output"
                    | "member_no_text"
                    | "output_length"
                    | "restricted_output"
                    | "tool_call_batch_limit"
            )
        }),
        http_status: status
            .filter(|value| (100..=599).contains(value))
            .map(|value| value as u16),
    }))
}

#[derive(Serialize)]
struct Step {
    index: u32,
    status: String,
    // Decimal text keeps the full reported u64 exact in a browser.
    reported_total_tokens: Option<String>,
    reported_prompt_tokens: Option<String>,
    reported_completion_tokens: Option<String>,
    reported_cached_tokens: Option<String>,
    created_at: String,
    completed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<Failure>,
}

#[derive(Serialize)]
struct Member {
    id: Uuid,
    name: String,
    status: String,
}

#[derive(Serialize)]
struct History {
    messages: Vec<Message>,
    before_message_id: Option<Uuid>,
}

#[derive(Serialize)]
struct Message {
    id: Uuid,
    role: String,
    content: String,
    created_at: String,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    run: Option<MessageRun>,
}

#[derive(Serialize)]
struct MessageRun {
    run_id: Uuid,
    status: String,
    steps: Vec<MessageStep>,
    truncated: bool,
}

#[derive(Serialize)]
struct MessageStep {
    index: u32,
    status: String,
    created_at: String,
    completed_at: Option<String>,
    finish_reason: Option<String>,
    content: Option<String>,
    reasoning_content: Option<String>,
    content_truncated: bool,
    reasoning_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<Failure>,
    tools: Vec<MessageTool>,
    truncated: bool,
}

#[derive(Serialize)]
struct MessageTool {
    provider_tool_id: String,
    name: String,
    arguments: String,
    result: Option<String>,
    status: String,
    effect: Option<String>,
    created_at: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    arguments_truncated: bool,
    result_truncated: bool,
}

#[derive(Serialize)]
struct Run {
    run_id: Uuid,
    status: String,
    task_id: Option<Uuid>,
    dispatch_id: Option<Uuid>,
    dispatch_attempt: Option<u64>,
    step_usage: Option<StepUsage>,
    steps: Option<u64>,
    requests: Option<u64>,
    tool_calls: Option<u64>,
    active_ms: Option<u64>,
    usage_tokens: Option<u64>,
    created_at: String,
    finished_at: Option<String>,
}

#[derive(Serialize)]
struct StepUsage {
    prepared: u64,
    reported: u64,
}

#[derive(Serialize)]
struct Tool {
    run_id: Uuid,
    name: String,
    status: String,
    created_at: String,
    finished_at: Option<String>,
}

/// Convert a bounded SQLite BLOB preview into UTF-8 without splitting a
/// multi-byte scalar. The query fetches `max + 1` bytes so truncation is exact.
fn bounded_utf8_column(bytes: Option<Vec<u8>>, max: usize) -> (Option<String>, bool) {
    let Some(mut bytes) = bytes else {
        return (None, false);
    };
    let truncated = bytes.len() > max;
    bytes.truncate(max);
    if let Err(error) = std::str::from_utf8(&bytes) {
        if !truncated || error.error_len().is_some() {
            return (None, truncated);
        }
        bytes.truncate(error.valid_up_to());
    }
    if bytes.is_empty() {
        (None, truncated)
    } else {
        (String::from_utf8(bytes).ok(), truncated)
    }
}

impl Storage {
    pub(crate) fn observe_team_member(&self, args: Request) -> Result<Observation, RpcError> {
        let limit = args
            .limit
            .unwrap_or(if args.run_id.is_some() { 20 } else { 30 });
        if args.after_step == Some(0)
            || (args.after_step.is_some() && args.run_id.is_none())
            || (args.run_id.is_some() && args.before_message_id.is_some())
        {
            return Err(RpcError::invalid_params(
                "cursor must match the requested observation page",
            ));
        }
        if !(1..=64).contains(&limit) {
            return Err(RpcError::invalid_params("limit must be 1..64"));
        }
        if args.session_id.is_nil()
            || args.member_id.is_nil()
            || args.run_id.is_some_and(|id| id.is_nil())
            || args.before_message_id.is_some_and(|id| id.is_nil())
        {
            return Err(RpcError::invalid_params("observation IDs must not be nil"));
        }
        // Same session scope as other Storage reads. Offline retirement removes
        // the canonical session row, so a receipt cannot serve as a read target.
        self.get_session(args.session_id)?;
        let session = args.session_id.to_string();
        let lifecycle: String = self
            .db
            .query_row(
                "SELECT lifecycle FROM session_metadata WHERE session_id=?1",
                [&session],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        match lifecycle.as_str() {
            "active" | "archived" => {}
            "deleted" => {
                return Err(RpcError::new(CONFLICT, "session is deleted")
                    .with_data(json!({"code":"team_observe_session_deleted"})));
            }
            _ => return Err(storage_error("invalid persisted lifecycle")),
        }

        let member_id = args.member_id.to_string();
        let (team_id, member) = self.db.query_row(
            "SELECT t.id,m.name,m.status FROM teams t JOIN team_members m ON m.team_id=t.id
             WHERE t.root_session_id=?1 AND m.id=?2 AND m.role='member' AND m.id<>t.leader_member_id",
            params![session, member_id],
            |row| Ok((row.get::<_, String>(0)?, Member {
                id: args.member_id, name: row.get(1)?, status: row.get(2)?,
            })),
        ).optional().map_err(storage_error)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "team member not found in session"))?;

        let page = if let Some(run_id) = args.run_id {
            self.observed_run_steps(
                &team_id,
                args.member_id,
                run_id,
                args.after_step.unwrap_or(0),
                limit,
            )?
        } else {
            Page::Member {
                member,
                history: self.observe_team_history(
                    &team_id,
                    &member_id,
                    limit,
                    args.before_message_id,
                )?,
                runs: self.observed_team_runs(&team_id, &member_id)?,
                tools: self.observed_team_tools(&team_id, &member_id)?,
            }
        };
        Ok(Observation {
            session_id: args.session_id,
            page,
        })
    }

    fn observed_run_steps(
        &self,
        team: &str,
        member_id: Uuid,
        run_id: Uuid,
        after: u32,
        limit: usize,
    ) -> Result<Page, RpcError> {
        let member = member_id.to_string();
        let run = run_id.to_string();
        let (tracked, record) = self
            .db
            .query_row(
                "SELECT tools,status,task_id,dispatch_id,created_at,finished_at,error_kind,error_code,http_status,
                        (SELECT id FROM team_completions WHERE member_id=?2 AND run_id=?3 AND team_id=?1)
                 FROM team_member_runs WHERE id=?3 AND id IN (
                       SELECT id FROM team_member_runs WHERE team_id=?1 AND member_id=?2
                       ORDER BY created_at DESC,id DESC LIMIT 10)",
                params![team, member, run],
                |row| Ok((row.get::<_, bool>(0)?, RunRecord {
                    status: row.get(1)?,
                    task_id: optional_uuid_column(row, 2)?,
                    dispatch_id: optional_uuid_column(row, 3)?,
                    created_at: row.get(4)?,
                    finished_at: row.get(5)?,
                    failure: observed_failure(row, 6, run_id)?,
                        completion_id: optional_uuid_column(row, 9)?,
                })),
            )
            .optional()
            .map_err(storage_error)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "recent member run not found"))?;
        let mut next_after_step = None;
        let steps = if tracked {
            let mut stmt = self
                .db
                .prepare(
                    "WITH selected AS (
                       SELECT step_index,created_at,completed_at,id,error_kind,error_code,http_status,
                              response_json IS NOT NULL AS responded,
                              CASE WHEN completed_at IS NOT NULL AND json_valid(usage_json) THEN usage_json END AS usage
                       FROM team_member_steps INDEXED BY team_member_steps_run
                       WHERE team_id=?1 AND member_id=?2 AND run_id=?3 AND step_index>?4
                     )
                     SELECT step_index,CASE WHEN completed_at IS NULL THEN 'prepared'
                              WHEN error_kind IS NOT NULL OR error_code IS NOT NULL THEN 'failed'
                              WHEN responded THEN 'responded' ELSE 'unknown' END,
                            usage -> '$.total_tokens',created_at,completed_at,id,error_kind,error_code,http_status,
                            usage -> '$.prompt_tokens',usage -> '$.completion_tokens',
                            usage -> '$.prompt_tokens_details.cached_tokens',usage -> '$.prompt_cache_hit_tokens'
                     FROM selected ORDER BY step_index LIMIT ?5",
                )
                .map_err(storage_error)?;
            let rows = stmt
                .query_map(params![team, member, run, after, limit + 1], |row| {
                    let tokens = |index: usize| {
                        row.get::<_, Option<String>>(index)
                            .map(|v| v.filter(|text| text.parse::<u64>().is_ok()))
                    };
                    Ok(Step {
                        index: row.get(0)?,
                        status: row.get(1)?,
                        reported_total_tokens: tokens(2)?,
                        reported_prompt_tokens: tokens(9)?,
                        reported_completion_tokens: tokens(10)?,
                        reported_cached_tokens: tokens(11)?.or(tokens(12)?),
                        created_at: row.get(3)?,
                        completed_at: row.get(4)?,
                        failure: observed_failure(row, 6, uuid_column(row, 5)?)?,
                    })
                })
                .map_err(storage_error)?;
            let mut steps = rows
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?;
            if steps.len() > limit {
                steps.pop();
                next_after_step = steps.last().map(|step| step.index);
            }
            Some(steps)
        } else {
            None
        };
        Ok(Page::Run {
            member_id,
            run_id,
            record,
            steps,
            next_after_step,
        })
    }

    fn observe_team_history(
        &self,
        team_id: &str,
        member_id: &str,
        limit: usize,
        before: Option<Uuid>,
    ) -> Result<History, RpcError> {
        let cursor = before
            .map(|id| {
                self.db
                    .query_row(
                        &format!(
                            "SELECT created_at FROM team_messages
                    WHERE team_id=?1 AND member_id=?2 AND id=?3 AND {VISIBLE_ROLE}"
                        ),
                        params![team_id, member_id, id.to_string()],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(storage_error)?
                    .map(|at| (at, id.to_string()))
                    .ok_or_else(|| {
                        RpcError::invalid_params("cursor is not a visible message for this member")
                            .with_data(json!({"code":"team_observe_invalid_cursor"}))
                    })
            })
            .transpose()?;
        let range = if cursor.is_some() {
            "AND (created_at,id) < (?5,?6)"
        } else {
            ""
        };
        let mut stmt = self
            .db
            .prepare(&format!(
                "SELECT id,CASE WHEN sender_member_id=(SELECT leader_member_id FROM teams WHERE id=team_messages.team_id)
                      AND recipient_member_id=?2 THEN 'user' ELSE role END,
                      substr(CAST(content AS BLOB),1,?4),created_at
             FROM team_messages WHERE team_id=?1 AND member_id=?2 AND {VISIBLE_ROLE} {range}
             ORDER BY created_at DESC,id DESC LIMIT ?3"
            ))
            .map_err(storage_error)?;
        let mut rows = match cursor {
            Some((at, id)) => stmt.query(params![
                team_id,
                member_id,
                limit + 1,
                MESSAGE_BYTES + 1,
                at,
                id
            ]),
            None => stmt.query(params![team_id, member_id, limit + 1, MESSAGE_BYTES + 1]),
        }
        .map_err(storage_error)?;
        let mut messages = Vec::new();
        let mut bytes = 0;
        let mut has_earlier = false;
        while let Some(row) = rows.next().map_err(storage_error)? {
            if messages.len() == limit {
                has_earlier = true;
                break;
            }
            // Read one extra byte to detect truncation without fetching large bodies.
            let mut prefix: Vec<u8> = row.get(2).map_err(storage_error)?;
            let truncated = prefix.len() > MESSAGE_BYTES;
            prefix.truncate(MESSAGE_BYTES);
            if let Err(error) = std::str::from_utf8(&prefix) {
                if !truncated || error.error_len().is_some() {
                    return Err(storage_error("invalid UTF-8 in team message"));
                }
                prefix.truncate(error.valid_up_to());
            }
            if bytes + prefix.len() > PAGE_BYTES {
                // Do not skip or arbitrarily shorten a message to fill the page.
                has_earlier = true;
                break;
            }
            bytes += prefix.len();
            messages.push(Message {
                id: uuid_column(row, 0).map_err(storage_error)?,
                role: row.get(1).map_err(storage_error)?,
                content: String::from_utf8(prefix).map_err(storage_error)?,
                created_at: row.get(3).map_err(storage_error)?,
                truncated,
                run: None,
            });
        }
        let before_message_id = if has_earlier {
            messages.last().map(|m| m.id)
        } else {
            None
        };
        messages.reverse();
        self.attach_member_message_runs(team_id, member_id, &mut messages)?;
        Ok(History {
            messages,
            before_message_id,
        })
    }

    /// Attach bounded, display-only step timelines to the latest messages in a
    /// history page. Assistant messages own completed runs; a running or failed
    /// run without a final assistant message attaches to its user message.
    fn attach_member_message_runs(
        &self,
        team_id: &str,
        member_id: &str,
        messages: &mut [Message],
    ) -> Result<(), RpcError> {
        if messages.is_empty() {
            return Ok(());
        }
        let placeholders = (0..messages.len())
            .map(|index| format!("?{}", index + 3))
            .collect::<Vec<_>>()
            .join(",");
        let mut linked = std::collections::HashMap::new();
        {
            let mut stmt = self
                .db
                .prepare(&format!(
                    "SELECT id,status,COALESCE(assistant_message_id,user_message_id)
                     FROM team_member_runs
                     WHERE team_id=?1 AND member_id=?2
                       AND COALESCE(assistant_message_id,user_message_id) IN ({placeholders})
                     ORDER BY created_at,id"
                ))
                .map_err(storage_error)?;
            let mut values = vec![team_id.to_owned(), member_id.to_owned()];
            values.extend(messages.iter().map(|message| message.id.to_string()));
            let rows = stmt
                .query_map(rusqlite::params_from_iter(values.iter()), |row| {
                    Ok((
                        uuid_column(row, 0)?,
                        row.get::<_, String>(1)?,
                        uuid_column(row, 2)?,
                    ))
                })
                .map_err(storage_error)?;
            for row in rows {
                let (run_id, status, message_id) = row.map_err(storage_error)?;
                linked.insert(message_id, (run_id, status));
            }
        }
        if linked.is_empty() {
            return Ok(());
        }
        let mut budget = MESSAGE_RUN_PAGE_BYTES;
        // Newest messages get the detail budget first; older repeats in the
        // same page fall back to the plain text projection.
        for index in (0..messages.len()).rev() {
            let message_id = messages[index].id;
            let Some((run_id, status)) = linked.get(&message_id) else {
                continue;
            };
            let Some(mut detail) =
                self.observed_message_run(team_id, member_id, *run_id, status)?
            else {
                continue;
            };
            // Respect the per-run byte cap while building steps.
            if let Ok(encoded) = serde_json::to_vec(&detail)
                && encoded.len() > MESSAGE_RUN_RUN_BYTES
            {
                detail.steps.truncate(1);
                if let Ok(first) = serde_json::to_vec(&detail)
                    && first.len() > MESSAGE_RUN_RUN_BYTES
                {
                    detail.steps.clear();
                }
                detail.truncated = true;
            }
            let mut encoded = serde_json::to_vec(&detail).map_err(storage_error)?;
            if encoded.len() > budget {
                let marker = MessageRun {
                    run_id: *run_id,
                    status: status.clone(),
                    steps: Vec::new(),
                    truncated: true,
                };
                encoded = serde_json::to_vec(&marker).map_err(storage_error)?;
                if encoded.len() > budget {
                    continue;
                }
                messages[index].run = Some(marker);
            } else {
                messages[index].run = Some(detail);
            }
            budget = budget.saturating_sub(encoded.len());
        }
        Ok(())
    }

    fn observed_message_run(
        &self,
        team_id: &str,
        member_id: &str,
        run_id: Uuid,
        status: &str,
    ) -> Result<Option<MessageRun>, RpcError> {
        let run_id_text = run_id.to_string();
        let max_bytes = i64::try_from(MESSAGE_RUN_TEXT_BYTES + 1).unwrap_or(i64::MAX);
        let mut stmt = self
            .db
            .prepare(
                "SELECT id,step_index,
                    CASE WHEN response_json IS NOT NULL AND json_valid(response_json)
                         THEN substr(CAST(COALESCE(
                           json_extract(response_json,'$.message.content'),
                           json_extract(response_json,'$.content')) AS BLOB),1,?4)
                    END,
                    CASE WHEN response_json IS NOT NULL AND json_valid(response_json)
                         THEN substr(CAST(COALESCE(
                           json_extract(response_json,'$.message.reasoning_content'),
                           json_extract(response_json,'$.reasoning_content')) AS BLOB),1,?4)
                    END,
                    finish_reason,error_kind,error_code,http_status,created_at,completed_at,
                    response_json IS NOT NULL
                 FROM team_member_steps
                 WHERE team_id=?1 AND member_id=?2 AND run_id=?3
                 ORDER BY step_index LIMIT ?5",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(
                params![
                    team_id,
                    member_id,
                    run_id_text,
                    max_bytes,
                    i64::try_from(MESSAGE_RUN_MAX_STEPS + 1).unwrap_or(i64::MAX)
                ],
                |row| {
                    Ok((
                        uuid_column(row, 0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<Vec<u8>>>(2)?,
                        row.get::<_, Option<Vec<u8>>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<i64>>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, Option<String>>(9)?,
                        row.get::<_, bool>(10)?,
                    ))
                },
            )
            .map_err(storage_error)?;
        let mut steps = Vec::new();
        let mut truncated = false;
        let mut total_bytes = 0usize;
        for row in rows {
            let (
                step_id,
                index,
                content_blob,
                reasoning_blob,
                finish_reason,
                error_kind,
                error_code,
                http_status,
                created_at,
                completed_at,
                has_response,
            ) = row.map_err(storage_error)?;
            if steps.len() >= MESSAGE_RUN_MAX_STEPS {
                truncated = true;
                break;
            }
            let (content, content_truncated) =
                bounded_utf8_column(content_blob, MESSAGE_RUN_TEXT_BYTES);
            let (reasoning_content, reasoning_truncated) =
                bounded_utf8_column(reasoning_blob, MESSAGE_RUN_TEXT_BYTES);
            let failed = error_kind.is_some() || error_code.is_some() || http_status.is_some();
            let step_status = if failed {
                "failed"
            } else if has_response {
                "responded"
            } else {
                "prepared"
            };
            let failure = if failed {
                Some(Failure {
                    record_id: step_id,
                    kind: error_kind.filter(|value| {
                        matches!(
                            value.as_str(),
                            "budget"
                                | "cancelled"
                                | "configuration"
                                | "http"
                                | "incomplete"
                                | "orphaned"
                                | "policy"
                                | "protocol"
                                | "provider"
                                | "rate_limit"
                                | "server"
                                | "timeout"
                                | "tool"
                                | "transport"
                                | "unsupported"
                        )
                    }),
                    code: error_code.filter(|value| {
                        matches!(
                            value.as_str(),
                            "http_status"
                                | "http_transport"
                                | "transport_timeout"
                                | "total_deadline"
                                | "stream_idle"
                                | "response_headers_idle"
                                | "provider_rate_limit"
                                | "provider_server_error"
                                | "provider_error"
                                | "provider_error_event"
                                | "member_provider_error"
                                | "model_admission_refused"
                                | "member_stopped"
                                | "cancelled"
                                | "startup_recovery"
                                | "member_step_budget"
                                | "member_request_budget"
                                | "member_tool_budget"
                                | "member_context_budget"
                                | "member_time_budget"
                                | "member_tool_outcome_unknown"
                                | "member_empty_output"
                                | "member_no_text"
                                | "output_length"
                                | "restricted_output"
                                | "tool_call_batch_limit"
                        )
                    }),
                    http_status: http_status
                        .filter(|value| (100..=599).contains(value))
                        .map(|value| value as u16),
                })
            } else {
                None
            };
            let tools =
                self.observed_message_step_tools(team_id, member_id, &run_id_text, index)?;
            let truncated_tools = tools.0;
            let tools = tools.1;
            let step_truncated = content_truncated || reasoning_truncated || truncated_tools;
            let step = MessageStep {
                index: u32::try_from(index).unwrap_or(0),
                status: step_status.to_owned(),
                created_at,
                completed_at,
                finish_reason,
                content,
                reasoning_content,
                content_truncated,
                reasoning_truncated,
                failure,
                tools,
                truncated: step_truncated,
            };
            let size = serde_json::to_vec(&step).map_err(storage_error)?.len();
            if total_bytes.saturating_add(size) > MESSAGE_RUN_RUN_BYTES {
                truncated = true;
                break;
            }
            total_bytes = total_bytes.saturating_add(size);
            if step_truncated {
                truncated = true;
            }
            steps.push(step);
        }
        if steps.is_empty() {
            return Ok(None);
        }
        Ok(Some(MessageRun {
            run_id,
            status: status.to_owned(),
            steps,
            truncated,
        }))
    }

    fn observed_message_step_tools(
        &self,
        team_id: &str,
        member_id: &str,
        run_id: &str,
        step_index: i64,
    ) -> Result<(bool, Vec<MessageTool>), RpcError> {
        let max_bytes = i64::try_from(MESSAGE_RUN_TOOL_BYTES + 1).unwrap_or(i64::MAX);
        let mut stmt = self
            .db
            .prepare(
                "SELECT provider_tool_id,tool_name,
                    substr(CAST(arguments_raw AS BLOB),1,?5),
                    status,effect,
                    CASE WHEN result_json IS NOT NULL
                         THEN substr(CAST(result_json AS BLOB),1,?6) END,
                    created_at,started_at,finished_at
                 FROM team_member_tool_calls
                 WHERE team_id=?1 AND member_id=?2 AND run_id=?3 AND step_index=?4
                 ORDER BY created_at,rowid LIMIT 65",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(
                params![team_id, member_id, run_id, step_index, max_bytes, max_bytes],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<Vec<u8>>>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<Vec<u8>>>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, Option<String>>(8)?,
                    ))
                },
            )
            .map_err(storage_error)?;
        let mut tools = Vec::new();
        let mut truncated = false;
        for row in rows {
            let (
                provider_tool_id,
                name,
                arguments_blob,
                status,
                effect,
                result_blob,
                created_at,
                started_at,
                finished_at,
            ) = row.map_err(storage_error)?;
            if tools.len() >= 64 {
                truncated = true;
                break;
            }
            let (arguments, arguments_truncated) =
                bounded_utf8_column(arguments_blob, MESSAGE_RUN_TOOL_BYTES);
            let (result, result_truncated) =
                bounded_utf8_column(result_blob, MESSAGE_RUN_TOOL_BYTES);
            if arguments_truncated || result_truncated {
                truncated = true;
            }
            tools.push(MessageTool {
                provider_tool_id,
                name,
                arguments: arguments.unwrap_or_default(),
                result,
                status,
                effect,
                created_at,
                started_at,
                finished_at,
                arguments_truncated,
                result_truncated,
            });
        }
        Ok((truncated, tools))
    }

    fn observed_team_runs(&self, team_id: &str, member_id: &str) -> Result<Vec<Run>, RpcError> {
        // Limits mark runs with durable counters; legacy runs default to zero
        // even when no counter was kept. Do not compute live elapsed time.
        let mut stmt = self
            .db
            .prepare(
                "WITH recent AS (
                   SELECT id,status,task_id,dispatch_id,
                     CASE WHEN limits_json IS NOT NULL OR steps_used>0 THEN steps_used END AS steps,
                     CASE WHEN limits_json IS NOT NULL OR requests_used>0 THEN requests_used END AS requests,
                     CASE WHEN limits_json IS NOT NULL OR tools_used>0 THEN tools_used END AS tool_calls,
                     CASE WHEN active_ms>0 OR (limits_json IS NOT NULL AND finished_at IS NOT NULL)
                          THEN active_ms END AS active_ms,
                     CASE WHEN finished_at IS NOT NULL AND json_valid(usage_json) THEN
                          CASE WHEN json_type(usage_json,'$.total_tokens')='integer'
                               THEN usage_json -> '$.total_tokens' END END AS last_tokens,
                     created_at,finished_at,tools
                   FROM team_member_runs WHERE team_id=?1 AND member_id=?2
                   ORDER BY created_at DESC,id DESC LIMIT 10
                 ), step_reports AS (
                   SELECT s.run_id,
                     CASE WHEN s.completed_at IS NOT NULL AND json_valid(s.usage_json) THEN
                          CASE WHEN json_type(s.usage_json,'$.total_tokens')='integer'
                               THEN s.usage_json -> '$.total_tokens' END END AS total
                   FROM recent r CROSS JOIN team_member_steps AS s INDEXED BY team_member_steps_run
                     ON s.run_id=r.id AND s.team_id=?1 AND s.member_id=?2
                 ), coverage AS (
                   SELECT run_id,COUNT(*) AS prepared,
                     -- Compare the decimal text because SQLite integers stop at i64::MAX.
                     COUNT(*) FILTER (WHERE total GLOB '[0-9]*' AND (length(total)<20 OR
                       (length(total)=20 AND total<='18446744073709551615'))) AS reported
                   FROM step_reports GROUP BY run_id
                 )
                 SELECT r.*,d.attempt,COALESCE(c.prepared,0),COALESCE(c.reported,0)
                 FROM recent r LEFT JOIN coverage c ON c.run_id=r.id
                 LEFT JOIN team_task_dispatches d ON d.id=r.dispatch_id AND d.run_id=r.id
                      AND d.task_id=r.task_id AND d.team_id=?1 AND d.member_id=?2
                 ORDER BY r.created_at DESC,r.id DESC",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![team_id, member_id], |row| {
                Ok(Run {
                    run_id: uuid_column(row, 0)?,
                    status: row.get(1)?,
                    task_id: optional_uuid_column(row, 2)?,
                    dispatch_id: optional_uuid_column(row, 3)?,
                    dispatch_attempt: row.get(12)?,
                    step_usage: if row.get::<_, bool>(11)? {
                        Some(StepUsage {
                            prepared: row.get(13)?,
                            reported: row.get(14)?,
                        })
                    } else {
                        None
                    },
                    steps: row.get(4)?,
                    requests: row.get(5)?,
                    tool_calls: row.get(6)?,
                    active_ms: row.get(7)?,
                    usage_tokens: row
                        .get::<_, Option<String>>(8)?
                        .and_then(|value| serde_json::from_str::<u64>(&value).ok()),
                    created_at: row.get(9)?,
                    finished_at: row.get(10)?,
                })
            })
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<_>>().map_err(storage_error)
    }

    fn observed_team_tools(&self, team_id: &str, member_id: &str) -> Result<Vec<Tool>, RpcError> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT run_id,tool_name,status,created_at,finished_at FROM team_member_tool_calls
             WHERE team_id=?1 AND member_id=?2 ORDER BY created_at DESC,id DESC LIMIT 10",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![team_id, member_id], |row| {
                Ok(Tool {
                    run_id: uuid_column(row, 0)?,
                    name: row.get(1)?,
                    status: row.get(2)?,
                    created_at: row.get(3)?,
                    finished_at: row.get(4)?,
                })
            })
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<_>>().map_err(storage_error)
    }
}
