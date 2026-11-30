//! Durable structured user questions and idempotent answer operations.
//! Answers are not approvals, inputs, permissions, or wake requests.

use super::*;

const MAX_QUESTION_BYTES: usize = 4096;
const MAX_OPTION_LABEL_BYTES: usize = 256;
const MAX_ANSWER_TEXT_BYTES: usize = 8000;
const MAX_OPTIONS: usize = 8;

fn invalid(message: &str) -> RpcError {
    RpcError::invalid_params(message)
}

fn valid_text(value: &str, max_bytes: usize, multiline: bool) -> bool {
    !value.trim().is_empty()
        && value.len() <= max_bytes
        && value
            .chars()
            .all(|ch| !ch.is_control() || (multiline && matches!(ch, '\n' | '\r' | '\t')))
}

pub(crate) fn validate_question_request(request: &Value) -> Result<(), RpcError> {
    let Some(question) = request["question"].as_str() else {
        return Err(invalid("question must be a string"));
    };
    if !valid_text(question, MAX_QUESTION_BYTES, true) {
        return Err(invalid("question must be nonblank and at most 4096 bytes"));
    }
    let kind = request["kind"].as_str().unwrap_or_default();
    if !matches!(kind, "text" | "single_choice" | "multi_choice") {
        return Err(invalid("unsupported question kind"));
    }
    let options = request["options"].as_array().cloned().unwrap_or_default();
    if kind == "text" {
        if !options.is_empty() || request["allow_text"].as_bool().unwrap_or(false) {
            return Err(invalid("text questions cannot have options or allow_text"));
        }
    } else if !(2..=MAX_OPTIONS).contains(&options.len()) {
        return Err(invalid("choice questions require 2..8 options"));
    }
    if !request["allow_text"].is_boolean() {
        return Err(invalid("allow_text must be boolean"));
    }
    if request["timeout_seconds"]
        .as_u64()
        .is_none_or(|value| !(1..=3600).contains(&value))
    {
        return Err(invalid("timeout_seconds must be between 1 and 3600"));
    }
    let Some(deadline) = request["deadline_utc"].as_str() else {
        return Err(invalid("deadline_utc must be an RFC3339 timestamp"));
    };
    chrono::DateTime::parse_from_rfc3339(deadline)
        .map_err(|_| invalid("deadline_utc must be an RFC3339 timestamp"))?;
    let mut ids = HashSet::new();
    let mut labels = HashSet::new();
    for (index, option) in options.iter().enumerate() {
        let expected = format!("opt_{}", index + 1);
        if option["id"].as_str() != Some(expected.as_str()) {
            return Err(invalid("option ids must be Core-assigned opt_1..opt_n"));
        }
        let Some(label) = option["label"].as_str() else {
            return Err(invalid("option label must be a string"));
        };
        if !valid_text(label, MAX_OPTION_LABEL_BYTES, false) {
            return Err(invalid(
                "option labels must be nonblank and at most 256 bytes",
            ));
        }
        if !ids.insert(expected) || !labels.insert(label) {
            return Err(invalid("option ids and labels must be unique"));
        }
    }
    Ok(())
}

pub(crate) fn normalize_question_answer(
    request: &Value,
    answer: &Value,
) -> Result<Value, RpcError> {
    let Some(object) = answer.as_object() else {
        return Err(invalid("answer must be an object"));
    };
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "text" | "option_ids"))
    {
        return Err(invalid("answer contains an unknown field"));
    }
    let text = match answer.get("text") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if valid_text(value, MAX_ANSWER_TEXT_BYTES, true) => {
            Some(value.clone())
        }
        _ => {
            return Err(invalid(
                "answer text must be nonblank and at most 8000 bytes",
            ));
        }
    };
    let supplied_ids = match answer.get("option_ids") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("option_ids must contain strings"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(invalid("option_ids must be an array")),
    };
    let mut unique = HashSet::new();
    if supplied_ids.iter().any(|id| !unique.insert(id.clone())) {
        return Err(invalid("option_ids cannot contain duplicates"));
    }
    let options = request["options"].as_array().cloned().unwrap_or_default();
    let known: HashSet<String> = options
        .iter()
        .filter_map(|option| option["id"].as_str().map(str::to_owned))
        .collect();
    if supplied_ids.iter().any(|id| !known.contains(id)) {
        return Err(invalid("answer contains an unknown option id"));
    }
    let option_ids: Vec<String> = options
        .iter()
        .filter_map(|option| option["id"].as_str())
        .filter(|id| unique.contains(*id))
        .map(str::to_owned)
        .collect();
    if text.is_some() && !option_ids.is_empty() {
        return Err(invalid("choose options or custom text, not both"));
    }
    let kind = request["kind"].as_str().unwrap_or_default();
    match kind {
        "text" if text.is_some() && option_ids.is_empty() => {}
        "single_choice" if option_ids.len() == 1 && text.is_none() => {}
        "multi_choice" if !option_ids.is_empty() && text.is_none() => {}
        "single_choice" | "multi_choice"
            if text.is_some()
                && option_ids.is_empty()
                && request["allow_text"].as_bool().unwrap_or(false) => {}
        _ => return Err(invalid("answer does not match the question kind")),
    }
    Ok(json!({"text":text,"option_ids":option_ids}))
}

#[derive(Debug)]
struct AnswerOperation {
    session_id: Uuid,
    question_id: Uuid,
    answer_digest: String,
    outcome: String,
}

impl Storage {
    pub fn create_question(
        &mut self,
        id: Uuid,
        session: Uuid,
        run: Uuid,
        step: Uuid,
        request: Value,
        status: &str,
    ) -> std::result::Result<QuestionRecord, RpcError> {
        let result = (|| {
            if id.is_nil() || run.is_nil() || step.is_nil() {
                return Err(invalid("question, run and step ids must be nonnil"));
            }
            if request["run_id"] != json!(run) || request["step_id"] != json!(step) {
                return Err(invalid("question request run/step differs from its record"));
            }
            if !matches!(status, "pending" | "needs_input") {
                return Err(invalid("invalid initial question status"));
            }
            validate_question_request(&request)?;
            self.get_session(session)?;
            self.require_active(session)?;
            let run_record = self
                .find_run(run)
                .map_err(storage_error)?
                .ok_or_else(|| invalid("question run does not exist"))?;
            if run_record.session_id != session {
                return Err(RpcError::new(
                    CONFLICT,
                    "question run belongs to another session",
                ));
            }
            if let Some(old) = self.find_question_optional(id)? {
                if old.session_id == session
                    && old.run_id == run
                    && old.step_id == step
                    && old.request == request
                    && old.status == status
                {
                    return Ok(old);
                }
                return Err(RpcError::new(
                    CONFLICT,
                    "question id has different parameters",
                ));
            }
            let pending: bool = self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM user_questions WHERE session_id=?1 AND status='pending')",
                [session.to_string()], |row| row.get(0),
            ).map_err(storage_error)?;
            if pending && status == "pending" {
                return Err(RpcError::new(
                    CONFLICT,
                    "session already has a pending user question",
                ));
            }
            let request_json = serde_json::to_string(&request).map_err(storage_error)?;
            if request_json.len() > 65536 {
                return Err(invalid("question request exceeds 64 KiB"));
            }
            let digest = value_digest(&request).map_err(storage_error)?;
            let now = now_timestamp();
            self.db.execute(
                "INSERT INTO user_questions(id,session_id,run_id,step_id,request_json,request_digest,status,created_at,updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?8)",
                params![id.to_string(),session.to_string(),run.to_string(),step.to_string(),request_json,digest,status,now],
            ).map_err(storage_error)?;
            self.find_question(session, id)
        })();
        self.business_result(result)
    }

    fn find_question_optional(
        &self,
        id: Uuid,
    ) -> std::result::Result<Option<QuestionRecord>, RpcError> {
        self.db.query_row(
            "SELECT id,session_id,run_id,step_id,request_json,request_digest,status,answer_json,answer_digest,reason,created_at,updated_at FROM user_questions WHERE id=?1",
            [id.to_string()], question_row,
        ).optional().map_err(storage_error)
    }

    pub fn find_question(
        &self,
        session: Uuid,
        id: Uuid,
    ) -> std::result::Result<QuestionRecord, RpcError> {
        self.get_session(session)?;
        self.db.query_row(
            "SELECT id,session_id,run_id,step_id,request_json,request_digest,status,answer_json,answer_digest,reason,created_at,updated_at FROM user_questions WHERE id=?1 AND session_id=?2",
            params![id.to_string(),session.to_string()], question_row,
        ).map_err(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => RpcError::new(NOT_FOUND, "question not found"),
            other => storage_error(other),
        })
    }

    pub fn list_questions(
        &self,
        session: Uuid,
        limit: usize,
    ) -> std::result::Result<Vec<QuestionRecord>, RpcError> {
        self.get_session(session)?;
        if !(1..=200).contains(&limit) {
            return Err(invalid("question list limit must be between 1 and 200"));
        }
        let mut statement = self.db.prepare(
            "SELECT id,session_id,run_id,step_id,request_json,request_digest,status,answer_json,answer_digest,reason,created_at,updated_at FROM user_questions WHERE session_id=?1 ORDER BY rowid DESC LIMIT ?2",
        ).map_err(storage_error)?;
        let rows = statement
            .query_map(params![session.to_string(), limit as i64], question_row)
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    fn find_answer_operation(
        &self,
        operation: Uuid,
    ) -> std::result::Result<Option<AnswerOperation>, RpcError> {
        self.db.query_row(
            "SELECT session_id,question_id,answer_digest,outcome FROM user_question_answer_operations WHERE operation_id=?1",
            [operation.to_string()],
            |row| Ok(AnswerOperation {
                session_id: uuid_column(row, 0)?,
                question_id: uuid_column(row, 1)?,
                answer_digest: row.get(2)?,
                outcome: row.get(3)?,
            }),
        ).optional().map_err(storage_error)
    }

    pub fn answer_question(
        &mut self,
        session: Uuid,
        question_id: Uuid,
        operation: Uuid,
        answer: Value,
        allow_pending: bool,
    ) -> std::result::Result<QuestionAnswerOutcome, RpcError> {
        let result = (|| {
            if operation.is_nil() {
                return Err(invalid("operation_id must be nonnil"));
            }
            let normalized = normalize_question_answer(
                &self.find_question(session, question_id)?.request,
                &answer,
            )?;
            let digest = value_digest(&normalized).map_err(storage_error)?;
            let retry_late = if let Some(old) = self.find_answer_operation(operation)? {
                if old.session_id != session
                    || old.question_id != question_id
                    || old.answer_digest != digest
                {
                    return Err(RpcError::new(
                        CONFLICT,
                        "operation_id has different answer parameters",
                    ));
                }
                if old.outcome != "late" || !allow_pending {
                    return Ok(QuestionAnswerOutcome {
                        question: self.find_question(session, question_id)?,
                        outcome: old.outcome,
                        replayed: true,
                    });
                }
                true
            } else {
                false
            };
            if !retry_late {
                self.check_new_operation(operation)?;
            }
            let question = self.find_question(session, question_id)?;
            let now = now_timestamp();
            let mut outcome = "late".to_owned();
            let mut answer_id = None;
            let tx = self.transaction_immediate().map_err(storage_error)?;
            if question.status == "pending" && allow_pending {
                let id = Uuid::new_v4();
                let stored = json!({
                    "answer_id":id,
                    "answer":normalized,
                    "answered_at":now,
                });
                let stored_json = serde_json::to_string(&stored).map_err(storage_error)?;
                let changed = tx.execute(
                    "UPDATE user_questions SET status='answered',answer_json=?1,answer_digest=?2,updated_at=?3 WHERE id=?4 AND status='pending'",
                    params![stored_json,digest,now,question_id.to_string()],
                ).map_err(storage_error)?;
                if changed != 1 {
                    return Err(RpcError::new(
                        CONFLICT,
                        "question state changed before answer commit",
                    ));
                }
                outcome = "answered".into();
                answer_id = Some(id);
            } else if question.status == "answered" {
                let old_digest: String = tx
                    .query_row(
                        "SELECT answer_digest FROM user_questions WHERE id=?1",
                        [question_id.to_string()],
                        |row| row.get(0),
                    )
                    .map_err(storage_error)?;
                if old_digest != digest {
                    return Err(RpcError::new(
                        CONFLICT,
                        "question already has a different answer",
                    ));
                }
                outcome = "already_answered".into();
                answer_id = question
                    .answer
                    .as_ref()
                    .and_then(|value| value["answer_id"].as_str())
                    .and_then(|value| Uuid::parse_str(value).ok());
            }
            tx.execute(
                "INSERT INTO user_question_answer_operations(operation_id,session_id,question_id,answer_digest,outcome,answer_id,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(operation_id) DO UPDATE SET outcome=excluded.outcome,answer_id=excluded.answer_id,created_at=excluded.created_at
                 WHERE user_question_answer_operations.outcome='late'",
                params![operation.to_string(),session.to_string(),question_id.to_string(),digest,outcome,answer_id.map(|id|id.to_string()),now],
            ).map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(QuestionAnswerOutcome {
                question: self.find_question(session, question_id)?,
                outcome,
                replayed: false,
            })
        })();
        self.business_result(result)
    }

    pub fn close_question(
        &mut self,
        session: Uuid,
        question_id: Uuid,
        status: &str,
        reason: &str,
    ) -> std::result::Result<QuestionCloseOutcome, RpcError> {
        let result = (|| {
            if !matches!(status, "cancelled" | "expired" | "interrupted") {
                return Err(invalid("invalid question close status"));
            }
            if !valid_text(reason, 1024, false) {
                return Err(invalid("question close reason is invalid"));
            }
            let question = self.find_question(session, question_id)?;
            if question.status != "pending" {
                return Ok(QuestionCloseOutcome {
                    question,
                    changed: false,
                });
            }
            let changed = self.db.execute(
                "UPDATE user_questions SET status=?1,reason=?2,updated_at=?3 WHERE id=?4 AND status='pending'",
                params![status,reason,now_timestamp(),question_id.to_string()],
            ).map_err(storage_error)?;
            if changed != 1 {
                return Err(RpcError::new(
                    CONFLICT,
                    "question state changed before close commit",
                ));
            }
            Ok(QuestionCloseOutcome {
                question: self.find_question(session, question_id)?,
                changed: true,
            })
        })();
        self.business_result(result)
    }
}

fn question_row(row: &Row<'_>) -> rusqlite::Result<QuestionRecord> {
    let request_text: String = row.get(4)?;
    let request: Value = serde_json::from_str(&request_text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::other(error.to_string())),
        )
    })?;
    let request_digest: String = row.get(5)?;
    let expected = value_digest(&request).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::other(error.to_string())),
        )
    })?;
    if expected != request_digest {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let answer_text: Option<String> = row.get(7)?;
    let answer_digest: Option<String> = row.get(8)?;
    let answer = answer_text
        .map(|text| serde_json::from_str::<Value>(&text))
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    if let Some(value) = &answer {
        let expected = value_digest(&value["answer"]).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::other(error.to_string())),
            )
        })?;
        if answer_digest.as_deref() != Some(expected.as_str()) {
            return Err(rusqlite::Error::InvalidQuery);
        }
    } else if answer_digest.is_some() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let status: String = row.get(6)?;
    let valid_status = matches!(
        status.as_str(),
        "pending" | "answered" | "cancelled" | "expired" | "interrupted" | "needs_input"
    );
    if !valid_status || (status == "answered") != answer.is_some() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(QuestionRecord {
        id: uuid_column(row, 0)?,
        session_id: uuid_column(row, 1)?,
        run_id: uuid_column(row, 2)?,
        step_id: uuid_column(row, 3)?,
        request,
        status,
        answer,
        reason: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
    })
}
