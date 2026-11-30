//! User-authored schedules enqueue ordinary inputs; they never grant execution rights.
use super::*;
use chrono::{DateTime, TimeDelta};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SaveAutomation {
    pub id: Uuid,
    pub session_id: Uuid,
    pub expected_revision: u64,
    pub title: String,
    pub prompt: String,
    pub due_at: String,
    pub interval_seconds: Option<u64>,
    /// Display metadata only. All scheduling arithmetic uses UTC instants.
    pub timezone: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Automation {
    pub id: Uuid,
    pub session_id: Uuid,
    pub title: String,
    pub prompt: String,
    pub due_at: String,
    pub interval_seconds: Option<u64>,
    pub timezone: String,
    pub enabled: bool,
    pub deleted: bool,
    pub revision: u64,
    pub next_due_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub status_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AutomationRun {
    pub id: Uuid,
    pub automation_id: Uuid,
    pub session_id: Uuid,
    pub definition_revision: u64,
    pub scheduled_at: String,
    pub input_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub status: String,
    pub reason: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

fn utc(value: &str) -> std::result::Result<DateTime<Utc>, RpcError> {
    DateTime::parse_from_rfc3339(value)
        .map(|v| v.with_timezone(&Utc))
        .ok()
        .filter(|v| (0..=253_402_300_799).contains(&v.timestamp()))
        .ok_or_else(|| RpcError::invalid_params("schedule timestamp must be RFC3339 in 1970..9999"))
}
fn stamp(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Millis, true)
}
fn automation_row(row: &Row<'_>) -> rusqlite::Result<Automation> {
    let definition: String = row.get(2)?;
    let d: SaveAutomation = serde_json::from_str(&definition).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(Automation {
        id: uuid_column(row, 0)?,
        session_id: uuid_column(row, 1)?,
        title: d.title,
        prompt: d.prompt,
        due_at: d.due_at,
        interval_seconds: d.interval_seconds,
        timezone: d.timezone,
        revision: row.get(3)?,
        enabled: row.get(4)?,
        deleted: row.get(5)?,
        next_due_at: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
        status_reason: row.get(9)?,
    })
}
const COLUMNS: &str = "id,session_id,definition_json,revision,enabled,deleted,next_due_at,created_at,updated_at,status_reason";
fn run_row(row: &Row<'_>) -> rusqlite::Result<AutomationRun> {
    let input: Option<String> = row.get(5)?;
    let run: Option<String> = row.get(6)?;
    let parse = |v: String| {
        Uuid::parse_str(&v).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e))
        })
    };
    Ok(AutomationRun {
        id: uuid_column(row, 0)?,
        automation_id: uuid_column(row, 1)?,
        session_id: uuid_column(row, 2)?,
        definition_revision: row.get(3)?,
        scheduled_at: row.get(4)?,
        input_id: input.map(parse).transpose()?,
        run_id: run.map(parse).transpose()?,
        status: row.get(7)?,
        reason: row.get(8)?,
        created_at: row.get(9)?,
        finished_at: row.get(10)?,
    })
}

impl Storage {
    pub fn automation_get(
        &self,
        session: Uuid,
        id: Uuid,
    ) -> std::result::Result<Automation, RpcError> {
        self.get_session(session)?;
        self.db
            .query_row(
                &format!("SELECT {COLUMNS} FROM automations WHERE id=?1 AND session_id=?2"),
                params![id.to_string(), session.to_string()],
                automation_row,
            )
            .optional()
            .map_err(storage_error)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "automation not found"))
    }
    pub fn automation_list(&self, session: Uuid) -> std::result::Result<Vec<Automation>, RpcError> {
        self.get_session(session)?;
        let mut stmt=self.db.prepare(&format!("SELECT {COLUMNS} FROM automations WHERE session_id=?1 AND deleted=0 ORDER BY created_at,id LIMIT 32")).map_err(storage_error)?;
        stmt.query_map([session.to_string()], automation_row)
            .map_err(storage_error)?
            .collect::<rusqlite::Result<_>>()
            .map_err(storage_error)
    }
    pub fn automation_save(
        &mut self,
        mut args: SaveAutomation,
    ) -> std::result::Result<Automation, RpcError> {
        self.require_active(args.session_id)?;
        if args.id.is_nil()
            || args.title.trim().is_empty()
            || args.title.len() > 256
            || args.prompt.trim().is_empty()
            || args.prompt.len() > 16384
            || args.timezone.is_empty()
            || args.timezone.len() > 64
            || !args
                .timezone
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/_+-:".contains(&b))
            || args
                .interval_seconds
                .is_some_and(|v| !(60..=31_536_000).contains(&v))
            || args.expected_revision >= i64::MAX as u64
            || crate::commands::parse(&args.prompt)?.is_some()
        {
            return Err(RpcError::invalid_params("invalid automation definition"));
        }
        args.due_at = stamp(utc(&args.due_at)?);
        // Normalize the CAS token out of the immutable create identity.
        let expected = args.expected_revision;
        args.expected_revision = 0;
        let definition = serde_json::to_string(&args).map_err(storage_error)?;
        let digest = format!("{:x}", Sha256::digest(definition.as_bytes()));
        let existing = self.automation_get(args.session_id, args.id);
        match existing {
            Ok(old) => {
                if expected == 0 {
                    let saved: String = self
                        .db
                        .query_row(
                            "SELECT create_digest FROM automations WHERE id=?1",
                            [args.id.to_string()],
                            |r| r.get(0),
                        )
                        .map_err(storage_error)?;
                    if saved == digest && !old.deleted {
                        return Ok(old);
                    }
                }
                if old.deleted || old.revision != expected || expected == 0 {
                    return Err(RpcError::new(CONFLICT, "automation revision changed"));
                }
                let next_due =
                    if args.due_at != old.due_at || args.interval_seconds != old.interval_seconds {
                        Some(args.due_at.clone())
                    } else {
                        old.next_due_at
                    };
                if args.enabled && next_due.is_none() {
                    return Err(RpcError::new(
                        CONFLICT,
                        "completed one-shot requires a new due_at",
                    ));
                }
                let result=self.db.execute("UPDATE automations SET definition_json=?1,revision=revision+1,enabled=?2,next_due_at=?3,updated_at=?4,status_reason=NULL WHERE id=?5 AND revision=?6",
                    params![definition,args.enabled,next_due,now_timestamp(),args.id.to_string(),expected]).map_err(storage_error);
                self.business_result(result)?;
            }
            Err(e) if e.code == NOT_FOUND => {
                if expected != 0 {
                    return Err(RpcError::new(CONFLICT, "automation does not exist"));
                }
                let collision: bool = self
                    .db
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM automations WHERE id=?1)",
                        [args.id.to_string()],
                        |r| r.get(0),
                    )
                    .map_err(storage_error)?;
                if collision {
                    return Err(RpcError::new(CONFLICT, "automation id already exists"));
                }
                let (total,session_total):(u64,u64)=self.db.query_row("SELECT COUNT(*),COALESCE(SUM(session_id=?1 AND deleted=0),0) FROM automations",[args.session_id.to_string()],|r|Ok((r.get(0)?,r.get(1)?))).map_err(storage_error)?;
                if total >= 1024 || session_total >= 32 {
                    return Err(RpcError::new(
                        CONFLICT,
                        "automation definition quota reached",
                    ));
                }
                let now = now_timestamp();
                let result=self.db.execute("INSERT INTO automations(id,session_id,definition_json,create_digest,revision,enabled,next_due_at,created_at,updated_at) VALUES(?1,?2,?3,?4,1,?5,?6,?7,?7)",
                    params![args.id.to_string(),args.session_id.to_string(),definition,digest,args.enabled,args.due_at,now]).map_err(storage_error);
                self.business_result(result)?;
            }
            Err(e) => return Err(e),
        }
        self.automation_get(args.session_id, args.id)
    }
    pub fn automation_control(
        &mut self,
        session: Uuid,
        id: Uuid,
        revision: u64,
        enabled: bool,
        delete: bool,
    ) -> std::result::Result<Automation, RpcError> {
        let old = self.automation_get(session, id)?;
        if old.deleted || old.revision != revision || revision >= i64::MAX as u64 {
            return Err(RpcError::new(CONFLICT, "automation revision changed"));
        }
        if enabled {
            self.require_active(session)?;
            if old.next_due_at.is_none() {
                return Err(RpcError::new(
                    CONFLICT,
                    "completed one-shot requires a new due_at",
                ));
            }
        }
        let result=self.db.execute("UPDATE automations SET enabled=?1,deleted=?2,revision=revision+1,updated_at=?3,status_reason=NULL WHERE id=?4 AND revision=?5",params![enabled&&!delete,delete,now_timestamp(),id.to_string(),revision]).map_err(storage_error);
        self.business_result(result)?;
        self.automation_get(session, id)
    }
    pub fn automation_runs(
        &self,
        session: Uuid,
        id: Uuid,
        offset: u64,
        limit: u64,
    ) -> std::result::Result<Vec<AutomationRun>, RpcError> {
        self.automation_get(session, id)?;
        if limit == 0 || limit > 100 || offset > 10000 {
            return Err(RpcError::invalid_params(
                "automation results pagination exceeds limits",
            ));
        }
        let mut stmt=self.db.prepare("SELECT id,automation_id,session_id,definition_revision,scheduled_at,input_id,run_id,status,reason,created_at,finished_at FROM automation_runs WHERE automation_id=?1 ORDER BY created_at DESC,id DESC LIMIT ?2 OFFSET ?3").map_err(storage_error)?;
        stmt.query_map(params![id.to_string(), limit, offset], run_row)
            .map_err(storage_error)?
            .collect::<rusqlite::Result<_>>()
            .map_err(storage_error)
    }
    pub(crate) fn automation_due(
        &self,
        now: DateTime<Utc>,
    ) -> std::result::Result<Vec<Automation>, RpcError> {
        self.check_healthy()?;
        let mut stmt=self.db.prepare(&format!("SELECT {COLUMNS} FROM automations a WHERE enabled=1 AND deleted=0 AND next_due_at<=?1 AND session_id IN (SELECT id FROM sessions WHERE workspace_id=?2) AND NOT EXISTS(SELECT 1 FROM automation_runs r WHERE r.session_id=a.session_id AND r.status IN ('queued','running')) AND (EXISTS(SELECT 1 FROM session_controls c WHERE c.session_id=a.session_id AND (c.user_stopped=1 OR c.budget_exhausted=1 OR c.needs_review=1)) OR (NOT EXISTS(SELECT 1 FROM runs r WHERE r.session_id=a.session_id AND r.status IN ('active','waiting_approval')) AND NOT EXISTS(SELECT 1 FROM inputs i WHERE i.session_id=a.session_id AND i.consumed_by IS NULL))) ORDER BY next_due_at,id LIMIT 16")).map_err(storage_error)?;
        stmt.query_map(
            params![stamp(now), self.workspace_id.to_string()],
            automation_row,
        )
        .map_err(storage_error)?
        .collect::<rusqlite::Result<_>>()
        .map_err(storage_error)
    }
    /// Definition/occurrence/next due/input commit together under the shared Store mutex.
    pub(crate) fn automation_claim(
        &mut self,
        session: Uuid,
        id: Uuid,
        revision: u64,
        now: DateTime<Utc>,
        unavailable: Option<&str>,
    ) -> std::result::Result<bool, RpcError> {
        if !self.workspace_gate.is_active() {
            return Ok(false);
        }
        let a = self.automation_get(session, id)?;
        if !a.enabled || a.deleted || a.revision != revision {
            return Ok(false);
        }
        let Some(due) = a.next_due_at.as_deref().map(utc).transpose()? else {
            return Ok(false);
        };
        if due > now {
            return Ok(false);
        }
        let count: u64 = self
            .db
            .query_row(
                "SELECT COUNT(*) FROM automation_runs WHERE automation_id=?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .map_err(storage_error)?;
        if count >= 4096 {
            let result=self.db.execute("UPDATE automations SET enabled=0,revision=revision+1,status_reason='history_limit',updated_at=?1 WHERE id=?2",params![now_timestamp(),id.to_string()]).map_err(storage_error);
            self.business_result(result)?;
            return Ok(false);
        }
        let controls = self.controls(session)?;
        let lifecycle = self.session_metadata(session)?.lifecycle;
        let reason = if lifecycle != SessionLifecycle::Active {
            Some("session_inactive")
        } else if controls.needs_review {
            Some("needs_review")
        } else if controls.user_stopped {
            Some("user_stopped")
        } else if controls.budget_exhausted {
            Some("budget_exhausted")
        } else {
            unavailable
        };
        let busy:bool=self.db.query_row("SELECT EXISTS(SELECT 1 FROM automation_runs WHERE session_id=?1 AND status IN ('queued','running')) OR EXISTS(SELECT 1 FROM runs WHERE session_id=?1 AND status IN ('active','waiting_approval')) OR EXISTS(SELECT 1 FROM inputs WHERE session_id=?1 AND consumed_by IS NULL)",[session.to_string()],|r|r.get(0)).map_err(storage_error)?;
        if busy && reason.is_none() {
            return Ok(false);
        }
        let next = match a.interval_seconds {
            Some(interval) => {
                let steps = (now.signed_duration_since(due).num_seconds() as u64) / interval + 1;
                let seconds = steps
                    .checked_mul(interval)
                    .and_then(|v| i64::try_from(v).ok())
                    .ok_or_else(|| RpcError::invalid_params("schedule overflow"))?;
                due.checked_add_signed(TimeDelta::seconds(seconds))
                    .filter(|v| v.timestamp() <= 253_402_300_799)
                    .map(stamp)
            }
            None => None,
        };
        let occurrence = Uuid::new_v4();
        self.check_new_operation(occurrence)?;
        let time = stamp(now);
        let result = (|| {
            let tx = self
                .db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage_error)?;
            if reason.is_none() {
                tx.execute("INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin) VALUES(?1,?2,?1,?3,?4,'user')",params![occurrence.to_string(),session.to_string(),a.prompt,time]).map_err(storage_error)?;
            }
            tx.execute("INSERT INTO automation_runs(id,automation_id,session_id,definition_revision,scheduled_at,input_id,status,reason,created_at,finished_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",params![occurrence.to_string(),id.to_string(),session.to_string(),revision,stamp(due),reason.is_none().then(||occurrence.to_string()),if reason.is_none(){"queued"}else{"needs_attention"},reason,time,reason.map(|_|time.clone())]).map_err(storage_error)?;
            tx.execute("UPDATE automations SET next_due_at=?1,enabled=?2,revision=revision+1,updated_at=?3,status_reason=?5 WHERE id=?4",params![next,next.is_some()&&reason.is_none(),time,id.to_string(),reason]).map_err(storage_error)?;
            tx.commit().map_err(storage_error)
        })();
        self.business_result(result)?;
        Ok(reason.is_none())
    }
    pub(crate) fn automation_start_inputs(
        &mut self,
        session: Uuid,
        inputs: &[Uuid],
        run: Uuid,
    ) -> std::result::Result<(), RpcError> {
        self.get_session(session)?;
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            for input in inputs {
                tx.execute("UPDATE automation_runs SET status='running',run_id=?1 WHERE session_id=?2 AND input_id=?3 AND status='queued'",params![run.to_string(),session.to_string(),input.to_string()]).map_err(storage_error)?;
            }
            tx.commit().map_err(storage_error)
        })();
        self.business_result(result)
    }
    pub(crate) fn automation_run_active(
        &self,
        session: Uuid,
        run: Uuid,
    ) -> std::result::Result<bool, RpcError> {
        self.get_session(session)?;
        self.db.query_row("SELECT EXISTS(SELECT 1 FROM automation_runs WHERE session_id=?1 AND run_id=?2 AND status='running')",params![session.to_string(),run.to_string()],|r|r.get(0)).map_err(storage_error)
    }
    pub(crate) fn automation_attention_reason(
        &self,
        session: Uuid,
        run: Uuid,
        status: &str,
        reason: Option<&str>,
    ) -> std::result::Result<Option<String>, RpcError> {
        if !self.automation_run_active(session, run)? {
            return Ok(None);
        }
        let needs_input:bool=self.db.query_row("SELECT EXISTS(SELECT 1 FROM user_questions WHERE session_id=?1 AND run_id=?2 AND status!='answered')",params![session.to_string(),run.to_string()],|r|r.get(0)).map_err(storage_error)?;
        let denied = self
            .list_approvals(session)?
            .iter()
            .any(|a| a.request["run_id"] == json!(run) && a.status == "denied");
        Ok(if needs_input {
            Some("needs_input")
        } else if denied {
            Some("approval_denied")
        } else if status != "completed" {
            Some(reason.unwrap_or("runtime_failed"))
        } else {
            None
        }
        .map(str::to_owned))
    }
    pub(crate) fn automation_finish_run(
        &mut self,
        session: Uuid,
        run: Uuid,
        status: &str,
        reason: Option<&str>,
    ) -> std::result::Result<bool, RpcError> {
        self.get_session(session)?;
        if !self.automation_run_active(session, run)? {
            return Ok(false);
        }
        let attention = self.automation_attention_reason(session, run, status, reason)?;
        let reason = attention.as_deref();
        let success = reason.is_none();
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            if !success {
                tx.execute("UPDATE automations SET enabled=0,revision=revision+1,updated_at=?1,status_reason=?4 WHERE id IN (SELECT automation_id FROM automation_runs WHERE session_id=?2 AND run_id=?3 AND status='running')",params![now_timestamp(),session.to_string(),run.to_string(),reason.unwrap_or("runtime_failed")]).map_err(storage_error)?;
            }
            let changed=tx.execute("UPDATE automation_runs SET status=?1,reason=?2,finished_at=?3 WHERE session_id=?4 AND run_id=?5 AND status='running'",params![if success{"completed"}else{"needs_attention"},if success{None}else{Some(reason.unwrap_or("runtime_failed"))},now_timestamp(),session.to_string(),run.to_string()]).map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(changed > 0 && !success)
        })();
        self.business_result(result)
    }
    pub(crate) fn automation_recovery_runs(
        &self,
    ) -> std::result::Result<Vec<(Uuid, Uuid)>, RpcError> {
        self.check_healthy()?;
        let mut stmt=self.db.prepare("SELECT DISTINCT session_id,run_id FROM automation_runs WHERE status='running' AND session_id IN (SELECT id FROM sessions WHERE workspace_id=?1)").map_err(storage_error)?;
        stmt.query_map([self.workspace_id.to_string()], |r| {
            Ok((uuid_column(r, 0)?, uuid_column(r, 1)?))
        })
        .map_err(storage_error)?
        .collect::<rusqlite::Result<_>>()
        .map_err(storage_error)
    }
}
