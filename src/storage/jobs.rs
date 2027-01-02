//! Durable noninteractive background jobs and bounded incremental output.
//! Numeric process identifiers never enter these records or authorize a signal.
use super::*;
use crate::context::{JobNoticeOutput, MAX_JOB_NOTICE_OUTPUT_BYTES};

pub const MAX_ACTIVE_JOBS: usize = 4;
pub const MAX_JOBS_PER_SESSION: usize = 64;
pub const MAX_OUTPUT_CHUNKS_PER_PAGE: usize = 32;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackgroundJob {
    pub id: Uuid,
    pub session_id: Uuid,
    pub status: String,
    pub effect: String,
    pub reason: Option<String>,
    pub request: Value,
    pub result: Option<Value>,
    pub output_bytes: u64,
    pub output_truncated: bool,
    pub created_at: String,
    pub updated_at: String,
    pub finished_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackgroundJobOutput {
    pub seq: u64,
    pub stream: String,
    pub offset: u64,
    pub data_base64: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackgroundJobOutputPage {
    pub session_id: Uuid,
    pub job_id: Uuid,
    pub chunks: Vec<BackgroundJobOutput>,
    pub next_seq: u64,
    pub has_more: bool,
    pub output_bytes: u64,
    pub output_truncated: bool,
}

fn terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

fn active(status: &str) -> bool {
    matches!(status, "starting" | "running" | "cancelling")
}

fn job_row(row: &Row<'_>) -> rusqlite::Result<BackgroundJob> {
    let request_json: String = row.get(8)?;
    let result_json: Option<String> = row.get(9)?;
    Ok(BackgroundJob {
        id: uuid_column(row, 0)?,
        session_id: uuid_column(row, 1)?,
        status: row.get(2)?,
        effect: row.get(3)?,
        reason: row.get(4)?,
        request: serde_json::from_str(&request_json).map_err(|_| rusqlite::Error::InvalidQuery)?,
        result: match result_json {
            Some(value) => {
                Some(serde_json::from_str(&value).map_err(|_| rusqlite::Error::InvalidQuery)?)
            }
            None => None,
        },
        output_bytes: row.get::<_, i64>(5)?.max(0) as u64,
        output_truncated: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(10)?,
        finished_at: row.get(11)?,
    })
}

const JOB_COLUMNS: &str = "id,session_id,status,effect,reason,output_bytes,output_truncated,created_at,request_json,result_json,updated_at,finished_at";

fn append_job_event(storage: &mut Storage, draft: EventDraft) -> std::result::Result<(), RpcError> {
    match storage.append(draft) {
        AppendOutcome::Committed(_) => Ok(()),
        AppendOutcome::RejectedBeforeWrite(error) | AppendOutcome::Indeterminate { error, .. } => {
            Err(error)
        }
    }
}

fn result_summary(result: &Value) -> Value {
    let mut summary = json!({
        "code":result["code"],"business_success":result["business_success"],
        "spawned":result["spawned"],"reaped":result["reaped"],
        "output_complete":result["output_complete"],
    });
    if let Some(artifacts) = result.get("artifacts") {
        summary["artifacts"] = artifacts.clone();
    }
    summary
}

fn started_payload(job: &BackgroundJob) -> Value {
    json!({"job_id":job.id,"session_id":job.session_id,"status":"starting","request":job.request})
}

fn full_finished_payload(job: &BackgroundJob) -> Value {
    json!({
        "job_id":job.id,"session_id":job.session_id,"status":job.status,
        "effect":job.effect,"reason":job.reason,"result":job.result,
        "output_bytes":job.output_bytes,"output_truncated":job.output_truncated,
        "created_at":job.created_at,"updated_at":job.updated_at,"finished_at":job.finished_at,
    })
}

fn finished_payload(job: &BackgroundJob) -> Value {
    let mut payload = full_finished_payload(job);
    // The durable status RPC retains the complete result. Journal lines and
    // periodic list responses must remain bounded even when escaped previews
    // expand beyond 1 MiB. Recovery calls this same deterministic projection.
    if serde_json::to_vec(&payload).map_or(usize::MAX, |bytes| bytes.len()) > MAX_LINE_BYTES / 2 {
        let result = job.result.clone().unwrap_or(Value::Null);
        let encoded = serde_json::to_vec(&result).unwrap_or_default();
        let mut summary = result_summary(&result);
        summary["audit_projection"] = json!("bounded_result_v1");
        summary["full_result_sha256"] = json!(format!("{:x}", Sha256::digest(&encoded)));
        summary["full_result_bytes"] = json!(encoded.len());
        payload["result"] = summary;
    }
    payload
}

fn notice_content(job: &BackgroundJob) -> std::result::Result<String, RpcError> {
    let reason = job.reason.as_ref().map(|reason| {
        let mut end = reason.len().min(512);
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        &reason[..end]
    });
    let result = job.result.as_ref().unwrap_or(&Value::Null);
    let last = result["scripts"]
        .as_array()
        .and_then(|rows| rows.last())
        .filter(|row| crate::jobs::reports_last_exit(&job.status, row["business_success"] == true))
        .unwrap_or(result);
    // A continued batch can end with a successful script after an earlier failure.
    let code = |field: &str| {
        result[field]
            .as_i64()
            .filter(|_| job.status == "completed")
            .or_else(|| last[field].as_i64())
            .and_then(|n| i32::try_from(n).ok())
    };
    let outcome = crate::context::JobNoticeResult {
        business_success: result["business_success"].as_bool(),
        exit_code: code("exit_code"),
        signal: code("signal"),
    };
    let content = serde_json::to_string(&json!({
        "job_id":job.id,"status":job.status,"effect":job.effect,"reason":reason,
        "result":outcome,
        "finished_at":job.finished_at,"output_bytes":job.output_bytes,"output_truncated":job.output_truncated,
    })).map_err(storage_error)?;
    crate::context::validate_job_notice(&content).map_err(storage_error)?;
    Ok(content)
}

fn decoded_log(bytes: &[u8]) -> Option<String> {
    let (text, encoding) = crate::platform::decode_command_output(bytes);
    if encoding == "lossy-utf-8" || text.contains(['\0', '\u{fffd}']) {
        return None;
    }
    Some(text.into_owned())
}

impl Storage {
    pub(crate) fn background_job_notice(
        &self,
        session: Uuid,
        id: Uuid,
    ) -> std::result::Result<(String, String, Option<String>), RpcError> {
        let job = self.background_job(session, id)?;
        let content = notice_content(&job)?;
        let delivery = self.job_notice_delivery(&job, &content)?;
        Ok((
            job.finished_at
                .ok_or_else(|| storage_error("job completion has no finish time"))?,
            content,
            delivery,
        ))
    }

    // Only the contiguous tail since admission matters. If that prefix was
    // evicted, leave the cursor-based read path intact without scanning disk.
    fn unread_after_seq<'a>(
        &self,
        job_id: Uuid,
        recent: impl Iterator<Item = &'a JournalEvent>,
    ) -> Option<u64> {
        let id = job_id.to_string();
        let mut results = HashMap::new();
        let mut pages = Vec::new();
        let receipt = |event: &JournalEvent| -> Option<Value> {
            let message =
                crate::projection::model_message_from_reader(&|r| self.read_asset(r), event)
                    .ok()?;
            serde_json::from_str(message["content"].as_str()?).ok()
        };
        for event in recent {
            let p = &event.payload;
            match event.kind.as_str() {
                "job.started" if p["job_id"] == id => {
                    // Replay the read ranges in issue order. A guessed cursor
                    // beyond the delivered prefix cannot acknowledge the gap.
                    return pages
                        .into_iter()
                        .rev()
                        .try_fold(0_u64, |seen, (after, end)| {
                            (after <= seen).then_some(seen.max(end))
                        });
                }
                "tool.result" if p["call_id"] == id => {
                    // After recovery a start may already include local previews.
                    // A terminal SSH status alone does not convey the merged log.
                    let start = receipt(event)?;
                    let scripts = &start["result"]["job"]["result"]["scripts"];
                    if scripts.as_array().is_some_and(|rows| {
                        rows.iter().any(|row| {
                            ["stdout", "stderr"].iter().any(|&key| {
                                row[key]
                                    .as_str()
                                    .or_else(|| row[key]["preview"].as_str())
                                    .is_some_and(|s| !s.is_empty())
                            })
                        })
                    }) {
                        return None;
                    }
                }
                "tool.result" if p["effect"] == "read" => {
                    if let Some(call) = p["call_id"].as_str() {
                        results.insert(call, event);
                    }
                }
                "tool.intent" => {
                    // Discard unrelated results as soon as we pass their intent.
                    let result = p["call_id"].as_str().and_then(|call| results.remove(call));
                    if p["plan"]["name"] != "job.read"
                        || p["plan"]["arguments"]["job_id"]
                            .as_str()
                            .and_then(|value| Uuid::parse_str(value).ok())
                            != Some(job_id)
                    {
                        continue;
                    }
                    // Even a timed-out poll may have delivered complete chunks.
                    let page = receipt(result?)?;
                    if page["result"]["job"]["id"] != id {
                        return None;
                    }
                    if let Some(last) = page["result"]["output"]["chunks"].as_array()?.last() {
                        let after = p["plan"]["arguments"]["after_seq"].as_u64().unwrap_or(0);
                        pages.push((after, last["seq"].as_u64()?));
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn job_notice_delivery(
        &self,
        job: &BackgroundJob,
        content: &str,
    ) -> std::result::Result<Option<String>, RpcError> {
        let result = job.result.as_ref().unwrap_or(&Value::Null);
        if job.status != "completed"
            || job.effect != "confirmed"
            || job.output_truncated
            || result["output_complete"] != true
            || !result["business_success"].is_boolean()
            || job.output_bytes == 0
        {
            return Ok(None);
        }
        let cursor = if let Some(rows) = self.recent_index_rows(job.session_id)? {
            self.unread_after_seq(job.id, rows)
        } else {
            self.live_rows(job.session_id)?
                .and_then(|(_, rows)| self.unread_after_seq(job.id, rows.iter().rev()))
        };
        let Some(after) = cursor else { return Ok(None) };
        let preview = job.output_bytes > MAX_JOB_NOTICE_OUTPUT_BYTES as u64;
        if !preview && after != 0 {
            return Ok(None);
        }

        // Walk the (job_id, seq) index backwards, never materializing the
        // whole log. A preview does not advance the durable read cursor.
        let mut statement = self
            .db
            .prepare_cached(
                "SELECT stream,offset,bytes FROM background_job_output
             WHERE job_id=?1 AND seq>?2 ORDER BY seq DESC",
            )
            .map_err(storage_error)?;
        let mut rows = statement
            .query(params![job.id.to_string(), after])
            .map_err(storage_error)?;
        let mut stdout = (Vec::new(), None);
        let mut stderr = (Vec::new(), None);
        let mut remaining = MAX_JOB_NOTICE_OUTPUT_BYTES;
        while remaining > 0
            && let Some(row) = rows.next().map_err(storage_error)?
        {
            let (stream, start) = match row
                .get_ref(0)
                .map_err(storage_error)?
                .as_str()
                .map_err(storage_error)?
            {
                "stdout" => &mut stdout,
                "stderr" => &mut stderr,
                _ => return Ok(None),
            };
            let bytes = row
                .get_ref(2)
                .map_err(storage_error)?
                .as_blob()
                .map_err(storage_error)?;
            let offset = row.get::<_, usize>(1).map_err(storage_error)?;
            if start.is_some_and(|next| next != offset + bytes.len()) {
                return Ok(None);
            }
            let take = remaining.min(bytes.len());
            stream.extend(bytes.iter().rev().take(take).copied());
            *start = Some(offset + bytes.len() - take);
            remaining -= take;
        }
        if !preview && (stdout.0.len() + stderr.0.len()) as u64 != job.output_bytes {
            return Ok(None);
        }
        let decode = |(mut bytes, start): (Vec<u8>, Option<usize>)| {
            bytes.reverse();
            if start.unwrap_or(0) != 0 {
                if !preview {
                    return None;
                }
                // The window may begin inside a UTF-8 character. Only show
                // complete text, and don't guess a code page from a suffix.
                let skip = bytes
                    .iter()
                    .take(3)
                    .take_while(|b| **b & 0xc0 == 0x80)
                    .count();
                let text = std::str::from_utf8(&bytes[skip..]).ok()?;
                return (!text.contains(['\0', '\u{fffd}'])).then(|| text.to_owned());
            }
            decoded_log(&bytes)
        };
        let (Some(stdout), Some(stderr)) = (decode(stdout), decode(stderr)) else {
            return Ok(None);
        };
        let output = if job.request["source"] == "ssh" {
            // The SSH helper merges both pipes into its stdout channel.
            if !stderr.is_empty() {
                return Ok(None);
            }
            JobNoticeOutput::Ssh { combined: stdout }
        } else {
            JobNoticeOutput::Local { stdout, stderr }
        };
        Ok(crate::context::with_job_notice_output(
            content,
            output,
            preview.then_some(after),
        ))
    }

    pub fn background_job(
        &self,
        session: Uuid,
        id: Uuid,
    ) -> std::result::Result<BackgroundJob, RpcError> {
        self.get_session(session)?;
        self.db
            .query_row(
                &format!("SELECT {JOB_COLUMNS} FROM background_jobs WHERE id=?1 AND session_id=?2"),
                params![id.to_string(), session.to_string()],
                job_row,
            )
            .optional()
            .map_err(storage_error)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "background job not found"))
    }

    fn background_job_by_id(&self, id: Uuid) -> std::result::Result<BackgroundJob, RpcError> {
        self.db
            .query_row(
                &format!("SELECT {JOB_COLUMNS} FROM background_jobs WHERE id=?1"),
                [id.to_string()],
                job_row,
            )
            .optional()
            .map_err(storage_error)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "background job not found"))
    }

    pub fn list_background_jobs(
        &self,
        session: Uuid,
    ) -> std::result::Result<Vec<BackgroundJob>, RpcError> {
        self.get_session(session)?;
        // Use SQLite JSON values (->) so booleans and arrays retain their types.
        // The list never materializes script bodies, arguments or captured output.
        let mut statement = self.db.prepare_cached(
            "SELECT id,session_id,status,effect,reason,output_bytes,output_truncated,created_at,
                    json_object('name',request_json->'name','summary',request_json->'summary',
                                'plan_hash',request_json->'plan_hash','source',request_json->'source'),
                    CASE WHEN result_json IS NOT NULL THEN
                        json_object('code',result_json->'code',
                                    'business_success',result_json->'business_success',
                                    'spawned',result_json->'spawned','reaped',result_json->'reaped',
                                    'output_complete',result_json->'output_complete',
                                    'artifacts',result_json->'artifacts',
                                    'exit_code',coalesce(CASE WHEN status='completed' THEN result_json->>'exit_code' END,
                                                         result_json->>'$.scripts[#-1].exit_code'),
                                    'signal',result_json->'$.scripts[#-1].signal') END,
                    updated_at,finished_at,json_type(result_json,'$.artifacts') IS NOT NULL,
                    result_json->'$.scripts[#-1].business_success' IS 'true'
               FROM background_jobs WHERE session_id=?1 ORDER BY created_at DESC,id DESC LIMIT ?2",
        ).map_err(storage_error)?;
        let rows = statement
            .query_map(
                params![session.to_string(), MAX_JOBS_PER_SESSION as i64],
                |row| {
                    let mut job = job_row(row)?;
                    if job.request["source"] != "ssh"
                        && let Some(request) = job.request.as_object_mut()
                    {
                        request.remove("source");
                    }
                    if let Some(Value::Object(summary)) = &mut job.result {
                        if !row.get::<_, bool>(12)? {
                            summary.remove("artifacts");
                        }
                        let show_exit = crate::jobs::reports_last_exit(&job.status, row.get(13)?);
                        for key in ["exit_code", "signal"] {
                            if !show_exit || !summary.get(key).is_some_and(Value::is_i64) {
                                summary.remove(key);
                            }
                        }
                    }
                    Ok(job)
                },
            )
            .map_err(storage_error)?;
        let mut jobs = rows
            .map(|row| row.map_err(storage_error))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        jobs.reverse();
        Ok(jobs)
    }

    pub fn create_background_job(
        &mut self,
        id: Uuid,
        session: Uuid,
        request: Value,
    ) -> std::result::Result<(BackgroundJob, bool), RpcError> {
        self.get_session(session)?;
        if id.is_nil() {
            return Err(RpcError::invalid_params("nil background job id"));
        }
        if let Some(existing) = self
            .db
            .query_row(
                &format!("SELECT {JOB_COLUMNS} FROM background_jobs WHERE id=?1"),
                [id.to_string()],
                job_row,
            )
            .optional()
            .map_err(storage_error)?
        {
            if existing.session_id != session || existing.request != request {
                return Err(RpcError::new(
                    CONFLICT,
                    "background job id has different parameters",
                ));
            }
            return Ok((existing, true));
        }
        self.require_active(session)?;
        // The terminal notice will use this UUID as both input/operation ID
        // and, when injected, as its journal event ID. Reserve both directions
        // before starting the job; a retry above still returns the original job.
        self.check_new_operation(id)?;
        let occupied: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM inputs WHERE id=?1 UNION ALL SELECT 1 FROM event_index WHERE event_id=?1)",
            [id.to_string()], |row| row.get(0),
        ).map_err(storage_error)?;
        if occupied {
            return Err(RpcError::new(
                CONFLICT,
                "job notice identity is already in use",
            ));
        }
        let request_json = serde_json::to_string(&request).map_err(storage_error)?;
        // Leave room for the job.started envelope, IDs and checksum. A row
        // whose audit line can never fit would also fail on every reopen.
        if request_json.len() > MAX_LINE_BYTES - 1024 {
            return Err(RpcError::invalid_params(
                "background job request exceeds journal capacity",
            ));
        }
        let now = now_timestamp();
        let event_id = Uuid::new_v4();
        let result = (|| -> std::result::Result<BackgroundJob, RpcError> {
            let tx = self.db.transaction().map_err(storage_error)?;
            let active_jobs: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM background_jobs
                 JOIN sessions ON background_jobs.session_id=sessions.id
                 WHERE background_jobs.status IN ('starting','running','cancelling')
                   AND sessions.workspace_id=?1",
                    [self.workspace_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if active_jobs as usize >= MAX_ACTIVE_JOBS {
                return Err(RpcError::new(
                    CONFLICT,
                    "background job concurrency limit reached",
                ));
            }
            let total: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM background_jobs WHERE session_id=?1",
                    [session.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if total as usize >= MAX_JOBS_PER_SESSION {
                let excess = total as usize - MAX_JOBS_PER_SESSION + 1;
                let mut statement = tx
                    .prepare(
                        "SELECT id FROM background_jobs WHERE session_id=?1
                     AND status IN ('completed','failed','cancelled','interrupted')
                     AND NOT EXISTS (SELECT 1 FROM inputs WHERE inputs.id=background_jobs.id
                         AND inputs.origin='job_completion' AND inputs.consumed_by IS NULL)
                     ORDER BY created_at,id LIMIT ?2",
                    )
                    .map_err(storage_error)?;
                let pruned = statement
                    .query_map(params![session.to_string(), excess as i64], |row| {
                        uuid_column(row, 0)
                    })
                    .map_err(storage_error)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(storage_error)?;
                drop(statement);
                if pruned.len() != excess {
                    return Err(RpcError::new(
                        CONFLICT,
                        "background job history has insufficient terminal records for retention",
                    ));
                }
                for old_id in pruned {
                    tx.execute(
                        "DELETE FROM background_job_output WHERE job_id=?1",
                        [old_id.to_string()],
                    )
                    .map_err(storage_error)?;
                    tx.execute(
                        "DELETE FROM background_jobs WHERE id=?1",
                        [old_id.to_string()],
                    )
                    .map_err(storage_error)?;
                }
            }
            let job = BackgroundJob {
                id,
                session_id: session,
                status: "starting".into(),
                effect: "none".into(),
                reason: None,
                request: request.clone(),
                result: None,
                output_bytes: 0,
                output_truncated: false,
                created_at: now.clone(),
                updated_at: now.clone(),
                finished_at: None,
            };
            tx.execute(
                "INSERT INTO background_jobs(id,session_id,status,effect,request_json,created_at,updated_at)
                 VALUES (?1,?2,'starting','none',?3,?4,?4)",
                params![id.to_string(),session.to_string(),request_json,now],
            ).map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(job)
        })();
        let job = self.business_result(result)?;
        append_job_event(
            self,
            EventDraft {
                event_id,
                session_id: session,
                kind: "job.started".into(),
                created_at: now,
                payload: started_payload(&job),
            },
        )?;
        Ok((job, false))
    }

    pub fn mark_background_running(
        &mut self,
        id: Uuid,
    ) -> std::result::Result<BackgroundJob, RpcError> {
        let now = now_timestamp();
        let result = self.db.execute(
            "UPDATE background_jobs SET status='running',updated_at=?2 WHERE id=?1 AND status='starting'",
            params![id.to_string(), now],
        ).map_err(storage_error);
        self.business_result(result)?;
        self.background_job_by_id(id)
    }

    pub fn request_background_cancel(
        &mut self,
        id: Uuid,
        reason: &str,
    ) -> std::result::Result<BackgroundJob, RpcError> {
        let now = now_timestamp();
        let result = self
            .db
            .execute(
                "UPDATE background_jobs SET status='cancelling',reason=?2,updated_at=?3
             WHERE id=?1 AND status IN ('starting','running')",
                params![id.to_string(), reason, now],
            )
            .map_err(storage_error);
        self.business_result(result)?;
        self.background_job_by_id(id)
    }

    pub fn append_background_output(
        &mut self,
        id: Uuid,
        stream: &str,
        offset: u64,
        bytes: &[u8],
    ) -> std::result::Result<u64, RpcError> {
        if !matches!(stream, "stdout" | "stderr") || bytes.is_empty() || bytes.len() > 8192 {
            return Err(RpcError::invalid_params("invalid background output chunk"));
        }
        let now = now_timestamp();
        let result = (|| -> std::result::Result<u64, RpcError> {
            let tx = self.db.transaction().map_err(storage_error)?;
            let status: String = tx
                .query_row(
                    "SELECT status FROM background_jobs WHERE id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if !active(&status) {
                return Err(RpcError::new(
                    CONFLICT,
                    "background job is already terminal",
                ));
            }
            let expected: i64 = tx.query_row(
                "SELECT COALESCE(SUM(LENGTH(bytes)),0) FROM background_job_output WHERE job_id=?1 AND stream=?2",
                params![id.to_string(), stream], |row| row.get(0),
            ).map_err(storage_error)?;
            if expected < 0 || expected as u64 != offset {
                return Err(storage_error("background output offset mismatch"));
            }
            let total: i64 = tx
                .query_row(
                    "SELECT output_bytes FROM background_jobs WHERE id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            let added = i64::try_from(bytes.len())
                .map_err(|_| storage_error("background output length overflow"))?;
            let new_total = total
                .checked_add(added)
                .ok_or_else(|| storage_error("background output total overflow"))?;
            tx.execute(
                "INSERT INTO background_job_output(job_id,stream,offset,bytes,created_at) VALUES (?1,?2,?3,?4,?5)",
                params![id.to_string(),stream,offset.to_string(),bytes,now],
            ).map_err(storage_error)?;
            tx.execute(
                "UPDATE background_jobs SET output_bytes=?2,updated_at=?3 WHERE id=?1",
                params![id.to_string(), new_total, now],
            )
            .map_err(storage_error)?;
            let seq = tx.last_insert_rowid();
            tx.commit().map_err(storage_error)?;
            u64::try_from(seq).map_err(|_| storage_error("background output sequence overflow"))
        })();
        self.business_result(result)
    }

    pub fn background_job_output(
        &self,
        session: Uuid,
        id: Uuid,
        after_seq: u64,
        limit: usize,
    ) -> std::result::Result<BackgroundJobOutputPage, RpcError> {
        self.background_job_snapshot(session, id, after_seq, limit, |_| {})
            .map(|(_, page)| page)
    }

    /// A page can begin inside a UTF-8 code point. At most three preceding
    /// bytes of the same stream can contribute to that first character.
    pub(crate) fn background_utf8_prefix(
        &self,
        id: Uuid,
        stream: &str,
        after_seq: u64,
    ) -> std::result::Result<Vec<u8>, RpcError> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT substr(bytes,-3) FROM background_job_output
             WHERE job_id=?1 AND stream=?2 AND seq<=?3 ORDER BY seq DESC LIMIT 3",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(
                params![id.to_string(), stream, after_seq.to_string()],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .map_err(storage_error)?;
        let mut prefix = Vec::with_capacity(3);
        for row in rows {
            for byte in row.map_err(storage_error)?.into_iter().rev() {
                prefix.push(byte);
                if byte & 0xc0 != 0x80 || prefix.len() == 3 {
                    prefix.reverse();
                    return Ok(
                        if std::str::from_utf8(&prefix).is_err_and(|e| e.error_len().is_none()) {
                            prefix
                        } else {
                            Vec::new()
                        },
                    );
                }
            }
        }
        Ok(Vec::new())
    }

    /// A page can have more rows but none for this stream. Only a continuation
    /// byte on the same pipe can complete its pending UTF-8 suffix.
    pub(crate) fn background_utf8_continues(
        &self,
        id: Uuid,
        stream: &str,
        seq: u64,
    ) -> std::result::Result<bool, RpcError> {
        let next = self
            .db
            .query_row(
                "SELECT substr(bytes,1,1) FROM background_job_output
             WHERE job_id=?1 AND stream=?2 AND seq>?3 ORDER BY seq LIMIT 1",
                params![id.to_string(), stream, seq.to_string()],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()
            .map_err(storage_error)?;
        Ok(next.is_some_and(|bytes| bytes.first().is_some_and(|b| b & 0xc0 == 0x80)))
    }

    pub(crate) fn background_job_snapshot(
        &self,
        session: Uuid,
        id: Uuid,
        after_seq: u64,
        limit: usize,
        mut observe_bytes: impl FnMut(Vec<u8>),
    ) -> std::result::Result<(BackgroundJob, BackgroundJobOutputPage), RpcError> {
        if limit == 0 || limit > MAX_OUTPUT_CHUNKS_PER_PAGE {
            return Err(RpcError::invalid_params(
                "background output limit must be 1..32",
            ));
        }
        let job = self.background_job(session, id)?;
        let mut statement = self
            .db
            .prepare(
                "SELECT seq,stream,offset,bytes,created_at FROM background_job_output
             WHERE job_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
            )
            .map_err(storage_error)?;
        let mut rows = statement
            .query(params![id.to_string(), after_seq.to_string(), limit + 1])
            .map_err(storage_error)?;
        let mut chunks = Vec::new();
        let mut has_more = false;
        while let Some(row) = rows.next().map_err(storage_error)? {
            // The extra row proves another page exists. Leave its bytes and
            // sequence for the next read.
            if chunks.len() == limit {
                has_more = true;
                break;
            }
            let bytes: Vec<u8> = row.get(3).map_err(storage_error)?;
            chunks.push(BackgroundJobOutput {
                seq: row.get(0).map_err(storage_error)?,
                stream: row.get(1).map_err(storage_error)?,
                offset: row.get(2).map_err(storage_error)?,
                data_base64: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    &bytes,
                ),
                created_at: row.get(4).map_err(storage_error)?,
            });
            observe_bytes(bytes);
        }
        let page = BackgroundJobOutputPage {
            session_id: session,
            job_id: id,
            next_seq: chunks.last().map_or(after_seq, |chunk| chunk.seq),
            has_more,
            chunks,
            output_bytes: job.output_bytes,
            output_truncated: job.output_truncated,
        };
        Ok((job, page))
    }

    pub fn finish_background_job(
        &mut self,
        id: Uuid,
        status: &str,
        effect: &str,
        reason: Option<&str>,
        result: Value,
        output_truncated: bool,
    ) -> std::result::Result<BackgroundJob, RpcError> {
        self.finish_background_job_inner(id, status, effect, reason, result, output_truncated, true)
    }

    // Shutdown and startup recovery persist outcomes without creating future wakes.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_background_job_inner(
        &mut self,
        id: Uuid,
        status: &str,
        effect: &str,
        reason: Option<&str>,
        result: Value,
        output_truncated: bool,
        notify: bool,
    ) -> std::result::Result<BackgroundJob, RpcError> {
        if !terminal(status) {
            return Err(RpcError::invalid_params(
                "invalid terminal background job status",
            ));
        }
        let existing = self.background_job_by_id(id)?;
        if terminal(&existing.status) {
            return Ok(existing);
        }
        if !active(&existing.status) {
            return Err(storage_error("invalid background job status"));
        }
        // The process can exit before a cancellation request reaches it.
        // Preserve a confirmed exit even if cancellation was persisted first.
        let exited = status == "completed"
            && result["reaped"] == true
            && result["scripts"]
                .as_array()
                .and_then(|rows| rows.last())
                .is_some_and(|row| row["exit_code"].is_number() || row["signal"].is_number());
        let mut status = if existing.status == "cancelling" && status == "completed" && !exited {
            "cancelled"
        } else {
            status
        };
        let mut effect = effect;
        if status == "cancelled" && result["reaped"] != true {
            status = "failed";
            effect = "unknown";
        }
        let now = now_timestamp();
        let reason = reason
            .or(existing.reason.as_deref().filter(|_| !exited))
            .or_else(|| (status == "cancelled").then_some("cancelled"));
        let result_json = serde_json::to_string(&result).map_err(storage_error)?;
        let mut finished = existing.clone();
        finished.status = status.into();
        finished.effect = effect.into();
        finished.reason = reason.map(str::to_owned);
        finished.result = Some(result);
        finished.output_truncated = output_truncated;
        finished.finished_at = Some(now.clone());
        let notice = if notify {
            Some(notice_content(&finished)?)
        } else {
            None
        };
        let write = (|| -> rusqlite::Result<()> {
            let tx = self
                .db
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "UPDATE background_jobs SET status=?2,effect=?3,reason=?4,result_json=?5,
                 output_truncated=?6,updated_at=?7,finished_at=?7 WHERE id=?1",
                params![
                    id.to_string(),
                    status,
                    effect,
                    reason,
                    result_json,
                    output_truncated,
                    now
                ],
            )?;
            if let Some(content) = notice {
                // Older writers did not reserve both identities. Never replace
                // somebody else's accepted input (or invent a second job ID).
                // Only this known legacy conflict can omit the notice; all
                // other insertion errors still roll back terminal settlement.
                let inserted = tx.execute(
                    "INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin)
                     VALUES (?1,?2,?1,?3,?4,'job_completion')
                     ON CONFLICT(id) DO NOTHING ON CONFLICT(operation_id) DO NOTHING",
                    params![
                        id.to_string(),
                        existing.session_id.to_string(),
                        content,
                        now
                    ],
                )?;
                if inserted == 0 {
                    let legacy_collision: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM inputs WHERE (id=?1 OR operation_id=?1) AND origin!='job_completion')",
                        [id.to_string()], |row| row.get(0),
                    )?;
                    if !legacy_collision {
                        return Err(rusqlite::Error::StatementChangedRows(0));
                    }
                    log::warn!("background job {id}: completion notice identity already in use");
                }
            }
            tx.commit()
        })()
        .map_err(storage_error);
        self.business_result(write)?;
        let job = self.background_job_by_id(id)?;
        append_job_event(
            self,
            EventDraft {
                event_id: Uuid::new_v4(),
                session_id: job.session_id,
                kind: "job.finished".into(),
                created_at: now,
                payload: finished_payload(&job),
            },
        )?;
        Ok(job)
    }

    /// Cheap wake check: no historical input content or attachment decoding.
    pub(crate) fn has_pending_job_notice(
        &self,
        session: Uuid,
    ) -> std::result::Result<bool, RpcError> {
        self.get_session(session)?;
        self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM inputs WHERE session_id=?1 AND origin='job_completion' AND consumed_by IS NULL)",
            [session.to_string()], |row| row.get(0),
        ).map_err(storage_error)
    }

    /// Retract only unconsumed, uninjected notices proven redundant by an
    /// actual committed primary job.read result. Control-plane reads and late
    /// evidence are deliberately absent from this protocol. The caller holds
    /// the Storage mutex; the final delete is a transaction, never fake snapshot
    /// consumption. Recovery repeats this to close the receipt -> delete gap.
    pub(crate) fn reconcile_job_notice_reads(
        &mut self,
        session: Uuid,
    ) -> std::result::Result<(), RpcError> {
        self.get_session(session)?;
        let pending: HashSet<Uuid> = (|| -> rusqlite::Result<_> {
            let mut query = self.db.prepare(
                "SELECT id FROM inputs WHERE session_id=?1 AND origin='job_completion' AND consumed_by IS NULL",
            )?;
            query.query_map([session.to_string()], |row| uuid_column(row, 0))?.collect()
        })().map_err(storage_error)?;
        if pending.is_empty() {
            return Ok(());
        }
        let events = self.verified_journal(session).map_err(storage_error)?;
        let mut protected = HashSet::new();
        for event in &events {
            if event.kind == "user.message" {
                protected.insert(event.event_id);
                if let Some(id) = event.payload["input_id"]
                    .as_str()
                    .and_then(|s| Uuid::parse_str(s).ok())
                {
                    protected.insert(id);
                }
            } else if event.kind == "request.snapshot" {
                let ids: Vec<Uuid> = serde_json::from_value(event.payload["input_ids"].clone())
                    .map_err(storage_error)?;
                protected.extend(ids);
            }
        }
        let reads: HashMap<&str, Uuid> = events
            .iter()
            .filter(|event| event.kind == "tool.intent")
            .filter_map(|event| {
                let p = &event.payload;
                if p["plan"]["name"] != "job.read" || p["plan"]["call_id"] != p["call_id"] {
                    return None;
                }
                Some((
                    p["call_id"].as_str()?,
                    Uuid::parse_str(p["plan"]["arguments"]["job_id"].as_str()?).ok()?,
                ))
            })
            .collect();
        let mut acknowledged = HashSet::new();
        for event in events.iter().filter(|event| event.kind == "tool.result") {
            let p = &event.payload;
            if p["primary_result_event_id"] != json!(event.event_id)
                || p["status"] != "completed"
                || p["effect"] != "read"
                || p["tool_layer_failure"] != false
                || p["format_error"] != false
            {
                continue;
            }
            let Some(id) = p["call_id"]
                .as_str()
                .and_then(|call| reads.get(call))
                .copied()
            else {
                continue;
            };
            if !pending.contains(&id) || protected.contains(&id) {
                continue;
            }
            let message = crate::projection::message_from_reader(&|r| self.read_asset(r), event)?;
            let normalized: Value = serde_json::from_str(
                message["content"]
                    .as_str()
                    .ok_or_else(|| storage_error("job read receipt has no content"))?,
            )
            .map_err(storage_error)?;
            let receipt = &normalized["result"];
            if normalized["status"] != "completed"
                || normalized["effect"] != "read"
                || receipt["timed_out"] != false
            {
                continue;
            }
            let observed: BackgroundJob = match serde_json::from_value(receipt["job"].clone()) {
                Ok(job) => job,
                Err(_) => continue,
            };
            if observed.id != id || observed.session_id != session || !terminal(&observed.status) {
                continue;
            }
            let stored = self.background_job(session, id)?;
            if observed.status != stored.status
                || observed.effect != stored.effect
                || observed.finished_at != stored.finished_at
                || observed.finished_at.is_none()
            {
                continue;
            }
            acknowledged.insert(id);
        }
        if acknowledged.is_empty() {
            return Ok(());
        }
        let result = (|| -> rusqlite::Result<()> {
            let tx = self
                .db
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            for id in acknowledged {
                tx.execute(
                    "DELETE FROM inputs WHERE id=?1 AND session_id=?2
                    AND operation_id=id AND origin='job_completion' AND consumed_by IS NULL",
                    params![id.to_string(), session.to_string()],
                )?;
            }
            tx.commit()
        })()
        .map_err(storage_error);
        self.business_result(result)
    }

    pub fn recover_background_jobs(&mut self) -> Result<()> {
        // A data directory can outlive a workspace switch. Never mutate or append
        // events for sessions outside the currently opened workspace.
        let jobs: Vec<BackgroundJob> = {
            let mut statement = self.db.prepare(
                "SELECT background_jobs.id,background_jobs.session_id,background_jobs.status,
                    background_jobs.effect,background_jobs.reason,background_jobs.output_bytes,
                    background_jobs.output_truncated,background_jobs.created_at,background_jobs.request_json,
                    background_jobs.result_json,background_jobs.updated_at,background_jobs.finished_at
                 FROM background_jobs JOIN sessions ON background_jobs.session_id=sessions.id
                 WHERE sessions.workspace_id=?1 ORDER BY background_jobs.created_at,background_jobs.id",
            )?;
            let rows = statement.query_map([self.workspace_id.to_string()], job_row)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        // Check the entire workspace before repairing missing audit rows. Only
        // live SQL rows need evidence; old pruned job bodies can be discarded.
        let mut by_session = HashMap::<Uuid, HashMap<String, &BackgroundJob>>::new();
        for job in &jobs {
            by_session
                .entry(job.session_id)
                .or_default()
                .insert(job.id.to_string(), job);
        }
        let mut started = HashSet::new();
        let mut finished = HashSet::new();
        for (session, retained) in by_session {
            self.visit_observed_journal(session, |event| {
                let Some(job) = event.payload["job_id"]
                    .as_str()
                    .and_then(|id| retained.get(id))
                else {
                    return Ok(());
                };
                match event.kind.as_str() {
                    "job.started"
                        if !started.insert(job.id) || event.payload != started_payload(job) =>
                    {
                        return Err(storage_error(
                            "background job started audit conflicts with durable record",
                        ));
                    }
                    "job.finished" => {
                        if active(&job.status) {
                            return Err(storage_error(
                                "active background job already has a terminal audit",
                            ));
                        }
                        // v18 wrote full results before bounded audit projections.
                        if !finished.insert(job.id)
                            || (event.payload != finished_payload(job)
                                && event.payload != full_finished_payload(job))
                        {
                            return Err(storage_error(
                                "background job terminal audit conflicts with durable record",
                            ));
                        }
                    }
                    _ => {}
                }
                Ok(())
            })
            .map_err(|error| anyhow::anyhow!(error))?;
        }

        for job in jobs {
            let session = job.session_id;
            if !started.contains(&job.id) {
                append_job_event(
                    self,
                    EventDraft {
                        event_id: Uuid::new_v4(),
                        session_id: session,
                        kind: "job.started".into(),
                        created_at: job.created_at.clone(),
                        payload: started_payload(&job),
                    },
                )
                .map_err(|error| anyhow::anyhow!(error))?;
            }
            if active(&job.status) {
                self.finish_background_job_inner(
                    job.id,"interrupted","unknown",Some("core_restarted"),
                    json!({"code":"core_restarted","business_success":false,"spawned":null,"reaped":false,"output_complete":false}),
                    true, false,
                ).map_err(|error| anyhow::anyhow!(error))?;
                continue;
            }
            if !finished.contains(&job.id) {
                append_job_event(
                    self,
                    EventDraft {
                        event_id: Uuid::new_v4(),
                        session_id: session,
                        kind: "job.finished".into(),
                        created_at: job.finished_at.clone().ok_or_else(|| {
                            anyhow::anyhow!("terminal background job lacks finish time")
                        })?,
                        payload: finished_payload(&job),
                    },
                )
                .map_err(|error| anyhow::anyhow!(error))?;
            }
        }
        Ok(())
    }
}
