//! Durable member message delivery: wake candidate, run binding, injection receipt,
//! and the storage half of a leader wait.
//!
//! A delivery row is created for an already persisted leader/operator message
//! addressed to a worker. `run_id = NULL` means the message is still queued for a
//! future wake. A bound run without `injected_at` is an admitted delivery that has
//! not entered a model request yet; `injected_at` is the only proof of consumption.
//! Team and member identity are always re-derived from `team_messages` and
//! `team_members`, so this table can never disagree about which team owns a row.
use super::*;
use rusqlite::Transaction;

/// Per-member cap for `team.wait` untrusted text (matches 256 KiB output cap).
const MAX_WAIT_EXCERPT_BYTES: usize = MAX_MEMBER_OUTPUT_BYTES;
/// Total untrusted text cap across all members in a single multi-member
/// `team.wait` snapshot so the response stays safely below the 1 MiB RPC frame.
const MAX_WAIT_SNAPSHOT_TEXT_BYTES: usize = 512 * 1024;

fn delivery_state_conflict(operation: &'static str) -> RpcError {
    RpcError::new(CONFLICT, "member delivery state changed before the write")
        .with_data(json!({"code":"team_member_delivery_conflict","operation":operation}))
}

fn wait_status(stored: &str, completion: Option<&str>) -> String {
    if stored == "running" {
        "running".to_owned()
    } else if let Some(completion) = completion {
        completion.to_owned()
    } else {
        stored.to_owned()
    }
}

fn bounded_wait_excerpt_with_limit(text: &str, max_encoded_bytes: usize) -> (String, bool) {
    let mut slice = text;
    let mut truncated = false;
    if slice.len() > MAX_WAIT_EXCERPT_BYTES {
        let mut end = MAX_WAIT_EXCERPT_BYTES;
        while end > 0 && !slice.is_char_boundary(end) {
            end -= 1;
        }
        slice = &slice[..end];
        truncated = true;
    }
    let (fitted, enc_trunc) =
        crate::team::truncate_str_to_json_encoded_len(slice, max_encoded_bytes);
    (fitted.to_owned(), truncated || enc_trunc)
}

fn bounded_wait_excerpt(text: &str) -> String {
    bounded_wait_excerpt_with_limit(text, MAX_WAIT_SNAPSHOT_TEXT_BYTES).0
}

impl Storage {
    /// Pick one queued leader/operator delivery that an active worker can start.
    ///
    /// Only an unbound delivery is a wake candidate. A worker with a running run
    /// or an active dispatch is busy; `excluded` lets the runtime skip members
    /// whose model cannot be resolved without weakening any storage predicate.
    /// Session controls are part of this read: while a user stop, exhausted
    /// budget, or unknown effect is pending, no delivery may start a run.
    pub fn pending_member_delivery(
        &self,
        session: Uuid,
        excluded: &BTreeSet<Uuid>,
    ) -> std::result::Result<Option<(TeamMember, Uuid)>, RpcError> {
        self.check_healthy()?;
        self.require_active(session)?;
        let controls = self.controls(session)?;
        if controls.user_stopped || controls.budget_exhausted || controls.needs_review {
            return Ok(None);
        }
        let Some(team) = self.team(session)? else {
            return Ok(None);
        };
        let mut sql = String::from(
            "SELECT member.id,member.team_id,member.name,member.role,member.model_selection_json,
                    member.status,member.context,member.revision,member.created_at,member.updated_at,
                    member.thinking_level,member.read_only,delivery.message_id
             FROM team_member_deliveries delivery
             JOIN team_messages message ON message.id=delivery.message_id
             JOIN team_members member ON member.id=message.member_id AND member.team_id=message.team_id
             JOIN teams team ON team.id=message.team_id
             WHERE team.id=?
               AND delivery.run_id IS NULL AND delivery.injected_at IS NULL
               AND message.member_id IS NOT NULL
               AND message.recipient_member_id=message.member_id
               AND message.role='user' AND message.status='delivered'
               AND member.role='member' AND member.status IN ('active','stopped')
               AND NOT EXISTS (
                   SELECT 1 FROM team_member_runs run
                   WHERE run.team_id=message.team_id AND run.member_id=member.id
                     AND run.status='running'
               )
               AND NOT EXISTS (
                   SELECT 1 FROM team_task_dispatches dispatch
                   WHERE dispatch.team_id=message.team_id AND dispatch.member_id=member.id
                     AND dispatch.status IN ('dispatched','running')
               )",
        );
        let mut args = vec![team.id.to_string()];
        if !excluded.is_empty() {
            let mut placeholders = String::new();
            for (index, member_id) in excluded.iter().enumerate() {
                if index > 0 {
                    placeholders.push(',');
                }
                placeholders.push('?');
                args.push(member_id.to_string());
            }
            sql.push_str(&format!(" AND member.id NOT IN ({placeholders})"));
        }
        sql.push_str(" ORDER BY message.created_at, message.rowid LIMIT 1");
        self.db
            .query_row(
                &sql,
                rusqlite::params_from_iter(args.iter().map(String::as_str)),
                |row| -> rusqlite::Result<(TeamMember, Uuid)> {
                    Ok((member_row(row)?, uuid_column(row, 12)?))
                },
            )
            .optional()
            .map_err(storage_error)
    }

    /// Sessions whose active team has a queued delivery that could start a run.
    /// Cold activation rechecks every control condition before it calls into the
    /// runtime; this list is only a durable recovery hint.
    pub fn pending_member_delivery_sessions(&self) -> std::result::Result<Vec<Uuid>, RpcError> {
        self.check_healthy()?;
        let mut stmt = self
            .db
            .prepare(
                "SELECT DISTINCT team.root_session_id
                 FROM team_member_deliveries delivery
                 JOIN team_messages message ON message.id=delivery.message_id
                 JOIN teams team ON team.id=message.team_id
                 JOIN sessions session ON session.id=team.root_session_id
                 JOIN session_metadata meta ON meta.session_id=session.id AND meta.lifecycle='active'
                 JOIN team_members member ON member.id=message.member_id
                                          AND member.team_id=message.team_id
                 WHERE session.workspace_id=?
                   AND delivery.run_id IS NULL AND delivery.injected_at IS NULL
                   AND message.member_id IS NOT NULL
                   AND message.recipient_member_id=message.member_id
                   AND message.role='user' AND message.status='delivered'
                   AND member.role='member' AND member.status IN ('active','stopped')
                   AND NOT EXISTS (
                       SELECT 1 FROM team_member_runs run
                       WHERE run.team_id=message.team_id AND run.member_id=member.id
                         AND run.status='running'
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM team_task_dispatches dispatch
                       WHERE dispatch.team_id=message.team_id AND dispatch.member_id=member.id
                         AND dispatch.status IN ('dispatched','running')
                   )
                 ORDER BY team.root_session_id",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map([self.workspace_id.to_string()], |row| uuid_column(row, 0))
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    /// Deliveries that may enter this exact run's next request, in insertion
    /// order. An unsent delivery from an ended run can join fresh work, but
    /// its old binding keeps it from waking the same member repeatedly.
    pub fn member_step_deliveries(
        &self,
        session: Uuid,
        member_id: Uuid,
        run_id: Uuid,
    ) -> std::result::Result<Vec<TeamMessage>, RpcError> {
        self.check_healthy()?;
        self.get_session(session)?;
        let Some(team) = self.team(session)? else {
            return Ok(Vec::new());
        };
        let run_exists: i64 = self
            .db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM team_member_runs
                 WHERE id=?1 AND team_id=?2 AND member_id=?3)",
                params![
                    run_id.to_string(),
                    team.id.to_string(),
                    member_id.to_string()
                ],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        if run_exists == 0 {
            return Err(RpcError::new(NOT_FOUND, "team member run not found"));
        }
        let limit = i64::try_from(MAX_INBOX_MESSAGES_PER_STEP).unwrap_or(i64::MAX);
        let mut stmt = self
            .db
            .prepare(
                "SELECT message.id,message.team_id,message.member_id,message.sender_member_id,
                        message.recipient_member_id,message.role,message.content,message.status,
                        message.created_at
                 FROM team_member_deliveries delivery
                 JOIN team_messages message ON message.id=delivery.message_id
                 WHERE message.team_id=?1 AND message.member_id=?2
                   AND message.recipient_member_id=message.member_id
                   AND (delivery.run_id IS NULL OR delivery.run_id=?3 OR EXISTS (
                       SELECT 1 FROM team_member_runs old WHERE old.id=delivery.run_id
                         AND old.team_id=message.team_id AND old.member_id=message.member_id
                         AND old.status<>'running' AND old.error_code IS NOT 'member_stopped'))
                   AND delivery.injected_at IS NULL
                   AND message.role='user' AND message.status='delivered'
                 ORDER BY (delivery.run_id=?3) DESC,message.rowid LIMIT ?4",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(
                params![
                    team.id.to_string(),
                    member_id.to_string(),
                    run_id.to_string(),
                    limit
                ],
                message_row,
            )
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    /// Queue one already persisted leader/operator message for a worker wake.
    /// A stopped member can receive a fresh message; reactivation is deferred
    /// until that message is bound to an admitted run.
    pub(crate) fn queue_member_delivery(
        tx: &Transaction<'_>,
        message_id: Uuid,
    ) -> rusqlite::Result<()> {
        tx.execute(
            "INSERT OR IGNORE INTO team_member_deliveries(message_id)
             SELECT message.id
             FROM team_messages message
             JOIN team_members member ON member.id=message.member_id
                                      AND member.team_id=message.team_id
             WHERE message.id=?1
               AND message.member_id IS NOT NULL
               AND message.recipient_member_id=message.member_id
               AND message.role='user' AND message.status='delivered'
               AND member.role='member' AND member.status IN ('active','stopped')",
            [message_id.to_string()],
        )?;
        Ok(())
    }

    /// Bind one queued delivery to an admitted run. The single UPDATE both
    /// revalidates the message/run/team/member identities and changes exactly
    /// one unbound row; a changed count other than one is a stale conflict.
    pub(crate) fn bind_member_delivery(
        tx: &Transaction<'_>,
        team_id: Uuid,
        member_id: Uuid,
        message_id: Uuid,
        run_id: Uuid,
    ) -> std::result::Result<(), RpcError> {
        if [team_id, member_id, message_id, run_id]
            .into_iter()
            .any(|id| id.is_nil())
        {
            return Err(RpcError::invalid_params(
                "member delivery identifiers must be non-nil",
            ));
        }
        let changed = tx
            .execute(
                "UPDATE team_member_deliveries SET run_id=?1
                 WHERE message_id=?2 AND run_id IS NULL AND injected_at IS NULL
                   AND EXISTS(
                       SELECT 1
                       FROM team_messages message
                       JOIN team_members member ON member.id=message.member_id
                                                AND member.team_id=message.team_id
                       JOIN team_member_runs run ON run.id=?1 AND run.team_id=?3
                                                AND run.member_id=?4 AND run.status='running'
                       WHERE message.id=?2 AND message.team_id=?3 AND message.member_id=?4
                         AND message.recipient_member_id=message.member_id
                         AND message.role='user' AND message.status='delivered'
                         AND member.role='member' AND member.status='active'
                   )",
                params![
                    run_id.to_string(),
                    message_id.to_string(),
                    team_id.to_string(),
                    member_id.to_string()
                ],
            )
            .map_err(storage_error)?;
        if changed != 1 {
            return Err(delivery_state_conflict("bind"));
        }
        Ok(())
    }

    /// Bind and record deliveries that entered one prepared request. Every id
    /// must still be eligible for this run and not yet injected; the changed
    /// count proves ownership at the write and duplicates are rejected up front.
    pub(crate) fn record_member_deliveries(
        tx: &Transaction<'_>,
        team_id: Uuid,
        member_id: Uuid,
        run_id: Uuid,
        ids: &[Uuid],
        injected_at: &str,
    ) -> std::result::Result<(), RpcError> {
        if ids.is_empty() {
            return Ok(());
        }
        if [team_id, member_id, run_id]
            .into_iter()
            .any(|id| id.is_nil())
        {
            return Err(RpcError::invalid_params(
                "member delivery identifiers must be non-nil",
            ));
        }
        if ids.len() > MAX_INBOX_MESSAGES_PER_STEP {
            return Err(RpcError::invalid_params(
                "too many member deliveries for one step",
            ));
        }
        if injected_at.len() > 64 || chrono::DateTime::parse_from_rfc3339(injected_at).is_err() {
            return Err(RpcError::invalid_params(
                "injected_at must be an RFC 3339 timestamp",
            ));
        }
        let mut seen = BTreeSet::new();
        for id in ids {
            if id.is_nil() || !seen.insert(*id) {
                return Err(RpcError::invalid_params(
                    "member delivery ids must be unique and non-nil",
                ));
            }
        }
        for id in ids {
            let changed = tx
                .execute(
                    "UPDATE team_member_deliveries SET injected_at=?1,run_id=?3
                     WHERE message_id=?2 AND injected_at IS NULL
                       AND (run_id IS NULL OR run_id=?3 OR EXISTS (
                           SELECT 1 FROM team_member_runs old WHERE old.id=team_member_deliveries.run_id
                             AND old.team_id=?4 AND old.member_id=?5
                             AND old.status<>'running' AND old.error_code IS NOT 'member_stopped'))
                       AND EXISTS(
                           SELECT 1
                           FROM team_messages message
                           JOIN team_members member ON member.id=message.member_id
                                                    AND member.team_id=message.team_id
                           WHERE message.id=?2 AND message.team_id=?4 AND message.member_id=?5
                             AND message.recipient_member_id=message.member_id
                             AND message.role='user' AND message.status='delivered'
                             AND member.role='member' AND member.status='active'
                       )
                       AND EXISTS(
                           SELECT 1 FROM team_member_runs run
                           WHERE run.id=?3 AND run.team_id=?4 AND run.member_id=?5
                       )",
                    params![
                        injected_at,
                        id.to_string(),
                        run_id.to_string(),
                        team_id.to_string(),
                        member_id.to_string()
                    ],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                return Err(delivery_state_conflict("record"));
            }
        }
        Ok(())
    }

    /// Clear only the prepared receipt that was proven unsent. Keep its run
    /// binding until fresh work arrives, including when the current run ends.
    pub(crate) fn release_unsent_member_deliveries(
        &mut self,
        run_id: Uuid,
        ids: &[Uuid],
        injected_at: &str,
    ) -> std::result::Result<(), RpcError> {
        self.check_healthy()?;
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            for id in ids {
                tx.execute(
                    "UPDATE team_member_deliveries SET injected_at=NULL
                     WHERE message_id=?1 AND run_id=?2 AND injected_at=?3",
                    params![id.to_string(), run_id.to_string(), injected_at],
                )
                .map_err(storage_error)?;
            }
            tx.commit().map_err(storage_error)
        })();
        self.business_result(result)
    }

    /// Multi-member snapshot for `team_wait` (including `timeout_ms = 0` live
    /// roster inspection). Returns each watched child's execution state, latest
    /// bounded untrusted output, error code, and active member quota.
    pub fn team_wait_snapshot(
        &self,
        session: Uuid,
        member_ids: Option<&[Uuid]>,
        max_members: usize,
    ) -> std::result::Result<Value, RpcError> {
        self.team_wait_snapshot_for(session, member_ids, max_members, None, true)
    }

    /// A scoped wait watches the leader's last delivery to each selected worker.
    /// Never substitute that worker's latest run for a queued or earlier delivery.
    pub(crate) fn team_wait_snapshot_for(
        &self,
        session: Uuid,
        member_ids: Option<&[Uuid]>,
        max_members: usize,
        current: Option<&HashMap<Uuid, Uuid>>,
        include_reports: bool,
    ) -> std::result::Result<Value, RpcError> {
        let limit = max_members.clamp(1, MAX_TEAM_MEMBERS);
        let Some(team) = self.team(session)? else {
            if member_ids.is_some() {
                return Err(RpcError::new(
                    NOT_FOUND,
                    "team is not created for this session",
                ));
            }
            return Ok(json!({
                "members": [],
                "quota": {"active": 0, "max": limit},
            }));
        };
        let workers: Vec<_> = self
            .members_for_team(team.id)?
            .into_iter()
            .filter(|m| m.role == MEMBER_ROLE_MEMBER)
            .collect();
        let active_workers = workers
            .iter()
            .filter(|m| m.status == MEMBER_STATUS_ACTIVE)
            .count();
        let watched: Vec<&TeamMember> = match member_ids {
            Some(ids) => {
                let mut selected = Vec::with_capacity(ids.len());
                let mut seen = BTreeSet::new();
                for id in ids {
                    if id.is_nil() {
                        return Err(RpcError::invalid_params("member_id must not be nil"));
                    }
                    if !seen.insert(*id) {
                        continue;
                    }
                    let Some(member) = workers.iter().find(|m| m.id == *id) else {
                        return Err(RpcError::new(NOT_FOUND, "team member not found"));
                    };
                    selected.push(member);
                }
                selected
            }
            None => workers
                .iter()
                .filter(|m| {
                    m.status == MEMBER_STATUS_ACTIVE
                        || (current.is_some() && m.status == MEMBER_STATUS_STOPPED)
                })
                .collect(),
        };
        let mut rows = Vec::with_capacity(watched.len());
        for member in watched {
            let mut row = if let Some(deliveries) = current {
                let Some(message_id) = deliveries.get(&member.id) else {
                    continue;
                };
                let row = self.wait_message_state(team.id, *message_id)?;
                // A new message queues before its stopped recipient reacquires a slot.
                if member_ids.is_none()
                    && member.status == MEMBER_STATUS_STOPPED
                    && row["status"] != "queued"
                {
                    continue;
                }
                if row["member_id"] != json!(member.id) {
                    return Err(RpcError::new(NOT_FOUND, "team member message not found"));
                }
                row
            } else {
                self.latest_wait_state(team.id, member.id)?
            };
            row["name"] = json!(member.name);
            row["member_status"] = json!(member.status);
            row["model_selection"] = json!(member.model_selection);
            row["thinking_level"] = json!(member.thinking_level);
            row["read_only"] = json!(member.read_only);
            rows.push(row);
        }
        let mut snapshot = json!({
            "members": rows,
            "quota": {"active": active_workers, "max": limit},
        });
        if include_reports {
            self.add_team_wait_reports(session, &mut snapshot)?;
        }
        Ok(snapshot)
    }

    fn latest_wait_state(
        &self,
        team_id: Uuid,
        member_id: Uuid,
    ) -> std::result::Result<Value, RpcError> {
        let queued: i64 = self
            .db
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM team_member_deliveries delivery
                     JOIN team_messages message ON message.id=delivery.message_id
                     WHERE message.team_id=?1 AND message.member_id=?2
                       AND message.recipient_member_id=message.member_id
                       AND message.role='user' AND message.status='delivered'
                       AND delivery.run_id IS NULL AND delivery.injected_at IS NULL
                 )",
                params![team_id.to_string(), member_id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        let latest_run = self
            .db
            .query_row(
                "SELECT run.id,run.status,run.error_code,
                        completion.status,
                        (SELECT MAX(delivery.injected_at)
                         FROM team_member_deliveries delivery
                         WHERE delivery.run_id=run.id)
                 FROM team_member_runs run
                 LEFT JOIN team_completions completion
                        ON completion.member_id=run.member_id
                       AND completion.run_id=run.id
                 WHERE run.team_id=?1 AND run.member_id=?2
                 ORDER BY run.created_at DESC, run.rowid DESC LIMIT 1",
                params![team_id.to_string(), member_id.to_string()],
                |row| {
                    Ok((
                        uuid_column(row, 0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(storage_error)?;
        let (status, run_id, injected_at, error_code) = match latest_run {
            Some((run_id, stored, error_code, completion, injected_at)) => {
                let st = if stored == "running" {
                    "running".to_owned()
                } else if queued != 0 {
                    "queued".to_owned()
                } else {
                    wait_status(&stored, completion.as_deref())
                };
                let err = if st == "queued" || st == "running" {
                    None
                } else {
                    error_code
                };
                (st, Some(run_id), injected_at, err)
            }
            None => (
                if queued != 0 {
                    "queued".to_owned()
                } else {
                    "idle".to_owned()
                },
                None,
                None,
                None,
            ),
        };
        Ok(json!({
            "member_id": member_id,
            "status": status,
            "run_id": run_id,
            "injected_at": injected_at,
            "error_code": error_code,
        }))
    }

    fn wait_message_state(
        &self,
        team_id: Uuid,
        message_id: Uuid,
    ) -> std::result::Result<Value, RpcError> {
        if message_id.is_nil() {
            return Err(RpcError::invalid_params("team message id must not be nil"));
        }
        let row = self
            .db
            .query_row(
                "SELECT message.id,message.member_id,message.status,delivery.run_id,
                        delivery.injected_at,run.status,completion.status,run.error_code
                 FROM team_messages message
                 JOIN team_members member ON member.id=message.member_id
                                          AND member.team_id=message.team_id
                 JOIN team_member_deliveries delivery ON delivery.message_id=message.id
                 LEFT JOIN team_member_runs run
                        ON run.id=delivery.run_id AND run.team_id=message.team_id AND run.member_id=message.member_id
                 LEFT JOIN team_completions completion
                        ON completion.member_id=run.member_id
                       AND completion.run_id=run.id
                 WHERE message.id=?1 AND message.team_id=?2
                   AND message.member_id IS NOT NULL
                   AND message.recipient_member_id=message.member_id
                   AND message.role='user'
                   AND member.role='member'",
                params![message_id.to_string(), team_id.to_string()],
                |row| {
                    Ok((
                        uuid_column(row, 0)?,
                        uuid_column(row, 1)?,
                        row.get::<_, String>(2)?,
                        optional_uuid_column(row, 3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                    ))
                },
            )
            .optional()
            .map_err(storage_error)?;
        let Some((
            message_id,
            member_id,
            message_status,
            run_id,
            injected_at,
            run_status,
            completion,
            error_code,
        )) = row
        else {
            return Err(RpcError::new(NOT_FOUND, "team member message not found"));
        };
        let status = match (run_id, run_status.as_deref()) {
            (None, _) if message_status == "failed" => "stopped".to_owned(),
            (None, _) => "queued".to_owned(),
            (Some(_), None) => {
                return Err(
                    RpcError::new(STORAGE_ERROR, "member delivery run is unavailable")
                        .with_data(json!({"code":"team_member_delivery_run_missing"})),
                );
            }
            (Some(_), Some("running")) => "running".to_owned(),
            (Some(_), Some(stored)) => completion.unwrap_or_else(|| stored.to_owned()),
        };
        Ok(json!({
            "status":status,
            "run_id":run_id,
            "message_id":message_id,
            "member_id":member_id,
            "injected_at":injected_at,
            "error_code":error_code.or_else(|| (message_status == "failed").then(|| "member_stopped".into())),
        }))
    }

    // Reports are immutable once complete. Always fetch by the run in the
    // snapshot, so checking progress never loads a report or switches tasks.
    fn wait_report(
        &self,
        session: Uuid,
        row: &Value,
    ) -> std::result::Result<Option<String>, RpcError> {
        if row["status"] != "completed" {
            return Ok(None);
        }
        self.db
            .prepare_cached(
                "SELECT run.output FROM team_member_runs run
             JOIN teams team ON team.id=run.team_id
             WHERE team.root_session_id=?1 AND run.member_id=?2 AND run.id=?3",
            )
            .map_err(storage_error)?
            .query_row(
                params![
                    session.to_string(),
                    row["member_id"].as_str(),
                    row["run_id"].as_str()
                ],
                |r| r.get(0),
            )
            .map_err(storage_error)
    }

    pub(crate) fn add_team_wait_reports(
        &self,
        session: Uuid,
        snapshot: &mut Value,
    ) -> std::result::Result<(), RpcError> {
        let rows = snapshot["members"]
            .as_array_mut()
            .ok_or_else(|| RpcError::new(STORAGE_ERROR, "team wait snapshot missing members"))?;
        let raw_texts: Vec<_> = rows
            .iter()
            .map(|row| self.wait_report(session, row))
            .collect::<std::result::Result<_, _>>()?;
        let encoded_lengths: Vec<Option<usize>> = raw_texts
            .iter()
            .map(|text| {
                text.as_deref().map(|s| {
                    crate::team::json_string_encoded_len(s).min(MAX_WAIT_SNAPSHOT_TEXT_BYTES)
                })
            })
            .collect();
        let caps = allocate_wait_snapshot_caps(&encoded_lengths);
        for ((row, output), cap) in rows.iter_mut().zip(raw_texts).zip(caps) {
            row["untrusted_text"] = Value::Null;
            if let Some(text) = output {
                let (excerpt, truncated) = bounded_wait_excerpt_with_limit(&text, cap);
                row["untrusted_text"] = json!(excerpt);
                if truncated {
                    row["untrusted_text_truncated"] = json!(true);
                }
            }
        }
        Ok(())
    }

    /// Storage half of a leader wait. The target is resolved inside this
    /// session's own team; an id owned by another team is reported as not found
    /// so the caller cannot infer cross-team state. Stored status is running
    /// until a terminal completion exists; a queued message has no bound run.
    pub fn member_wait_result(
        &self,
        session: Uuid,
        target: MemberWaitTarget,
    ) -> std::result::Result<Value, RpcError> {
        let Some(team) = self.team(session)? else {
            return Err(RpcError::new(
                NOT_FOUND,
                "team is not created for this session",
            ));
        };
        match target {
            MemberWaitTarget::Run(run_id) => {
                if run_id.is_nil() {
                    return Err(RpcError::invalid_params("member run id must not be nil"));
                }
                let row = self
                    .db
                    .query_row(
                        "SELECT run.id,run.member_id,run.status,run.output,run.error_code,
                                completion.status,
                                (SELECT MAX(delivery.injected_at)
                                 FROM team_member_deliveries delivery
                                 WHERE delivery.run_id=run.id)
                         FROM team_member_runs run
                         JOIN team_members member ON member.id=run.member_id
                                                  AND member.team_id=run.team_id
                         LEFT JOIN team_completions completion
                                ON completion.member_id=run.member_id
                               AND completion.run_id=run.id
                         WHERE run.id=?1 AND run.team_id=?2 AND member.role='member'",
                        params![run_id.to_string(), team.id.to_string()],
                        |row| {
                            Ok((
                                uuid_column(row, 0)?,
                                uuid_column(row, 1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, Option<String>>(3)?,
                                row.get::<_, Option<String>>(4)?,
                                row.get::<_, Option<String>>(5)?,
                                row.get::<_, Option<String>>(6)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(storage_error)?;
                let Some((run_id, member_id, stored, output, error_code, completion, injected_at)) =
                    row
                else {
                    return Err(RpcError::new(NOT_FOUND, "team member run not found"));
                };
                let status = wait_status(&stored, completion.as_deref());
                let text = if status == "completed" {
                    output.as_deref().map(bounded_wait_excerpt)
                } else {
                    None
                };
                Ok(json!({
                    "status":status,
                    "run_id":run_id,
                    "message_id":Value::Null,
                    "member_id":member_id,
                    "injected_at":injected_at,
                    "untrusted_text":text,
                    "error_code":error_code,
                }))
            }
            MemberWaitTarget::Message(message_id) => {
                let mut row = self.wait_message_state(team.id, message_id)?;
                let text = self.wait_report(session, &row)?;
                row["untrusted_text"] = json!(text.as_deref().map(bounded_wait_excerpt));
                Ok(row)
            }
            MemberWaitTarget::Task(task_id) => {
                if task_id.is_nil() {
                    return Err(RpcError::invalid_params("team task id must not be nil"));
                }
                let task = self
                    .task_in_team(team.id, task_id)?
                    .ok_or_else(|| RpcError::new(NOT_FOUND, "team task not found"))?;
                let latest = self
                    .db
                    .query_row(
                        "SELECT run.id,run.member_id,run.status,run.output,run.error_code,completion.status
                         FROM team_member_runs run
                         LEFT JOIN team_completions completion
                                ON completion.member_id=run.member_id AND completion.run_id=run.id
                         WHERE run.team_id=?1 AND run.task_id=?2
                         ORDER BY run.created_at DESC, run.rowid DESC LIMIT 1",
                        params![team.id.to_string(), task_id.to_string()],
                        |row| {
                            Ok((
                                uuid_column(row, 0)?,
                                uuid_column(row, 1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, Option<String>>(3)?,
                                row.get::<_, Option<String>>(4)?,
                                row.get::<_, Option<String>>(5)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(storage_error)?;
                let status = match task.status.as_str() {
                    "pending" => "queued".to_owned(),
                    "in_progress" => "running".to_owned(),
                    "completed" => "completed".to_owned(),
                    "cancelled" => "cancelled".to_owned(),
                    "blocked" => latest
                        .as_ref()
                        .and_then(|(_, _, run_status, _, _, comp)| {
                            comp.clone().or_else(|| Some(run_status.clone()))
                        })
                        .filter(|s| s != "running" && s != "completed")
                        .unwrap_or_else(|| "blocked".to_owned()),
                    other => other.to_owned(),
                };
                let (run_id, member_id, output, error_code) = match latest {
                    Some((rid, mid, _, out, err, _)) => (Some(rid), Some(mid), out, err),
                    None => (None, task.owner_member_id, None, None),
                };
                Ok(json!({
                    "status": status,
                    "task_id": task_id,
                    "task_status": task.status,
                    "run_id": run_id,
                    "message_id": Value::Null,
                    "member_id": member_id,
                    "injected_at": Value::Null,
                    "untrusted_text": if task.status == "completed" { output.as_deref().map(bounded_wait_excerpt) } else { None },
                    "error_code": error_code,
                }))
            }
        }
    }

    /// Called only in a fresh member-to-leader send transaction. A replay or
    /// a completion notice must not acquire authority to override a later Stop.
    pub(super) fn record_stopped_team_leader_wake(
        tx: &Transaction<'_>,
        session: Uuid,
        message: Uuid,
    ) -> std::result::Result<(), RpcError> {
        tx.execute(
            "INSERT INTO team_leader_message_wakes(message_id,stop_revision)
             SELECT ?2,revision FROM session_controls WHERE session_id=?1
               AND revision>0 AND user_stopped=1 AND budget_exhausted=0 AND needs_review=0",
            params![session.to_string(), message.to_string()],
        )
        .map_err(storage_error)?;
        Ok(())
    }

    pub(crate) fn stopped_team_leader_wake(
        &self,
        session: Uuid,
        stop_revision: u64,
    ) -> std::result::Result<Option<Uuid>, RpcError> {
        self.get_session(session)?;
        self.db.query_row(
            "SELECT w.message_id FROM team_leader_message_wakes w
             JOIN team_messages m ON m.id=w.message_id
             JOIN teams t ON t.id=m.team_id AND t.leader_member_id=m.recipient_member_id
             JOIN team_members sender ON sender.team_id=t.id AND sender.id=m.sender_member_id AND sender.role='member'
             JOIN inputs i ON i.id=m.id AND i.operation_id=m.id AND i.session_id=t.root_session_id
             JOIN session_metadata meta ON meta.session_id=i.session_id AND meta.lifecycle='active'
             JOIN session_controls c ON c.session_id=i.session_id AND c.revision=w.stop_revision
             WHERE i.session_id=?1 AND w.stop_revision=?2
               AND i.origin='team_message' AND i.consumed_by IS NULL
               AND m.role='assistant' AND m.status='delivered'
               AND c.user_stopped=1 AND c.budget_exhausted=0 AND c.needs_review=0
             ORDER BY i.rowid LIMIT 1",
            params![session.to_string(), i64::try_from(stop_revision).unwrap_or(0)],
            |row| uuid_column(row, 0),
        ).optional().map_err(storage_error)
    }

    pub(crate) fn stopped_team_leader_wake_sessions(
        &self,
    ) -> std::result::Result<Vec<Uuid>, RpcError> {
        let mut stmt = self.db.prepare(
            "SELECT DISTINCT i.session_id FROM team_leader_message_wakes w
             JOIN inputs i ON i.id=w.message_id AND i.origin='team_message' AND i.consumed_by IS NULL
             JOIN sessions s ON s.id=i.session_id AND s.workspace_id=?1
             JOIN session_controls c ON c.session_id=s.id AND c.revision=w.stop_revision
             JOIN session_metadata meta ON meta.session_id=s.id AND meta.lifecycle='active'
             WHERE c.user_stopped=1 AND c.budget_exhausted=0 AND c.needs_review=0",
        ).map_err(storage_error)?;
        stmt.query_map([self.workspace_id.to_string()], |row| uuid_column(row, 0))
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    /// Consumption evidence for one already team-validated message: an injected
    /// member delivery returns `(run_id, injected_at)`; a leader-directed input
    /// returns its `consumed_by` token as the second element. Read-only and
    /// workspace scoped; the caller's message fields are left untouched.
    pub fn message_receipt(
        &self,
        message_id: Uuid,
    ) -> std::result::Result<(Option<Uuid>, Option<String>), RpcError> {
        self.check_healthy()?;
        if message_id.is_nil() {
            return Err(RpcError::invalid_params("team message id must not be nil"));
        }
        let visible: i64 = self
            .db
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM team_messages message
                     JOIN teams team ON team.id=message.team_id
                     JOIN sessions session ON session.id=team.root_session_id
                     WHERE message.id=?1 AND session.workspace_id=?)",
                params![message_id.to_string(), self.workspace_id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        if visible == 0 {
            return Err(RpcError::new(NOT_FOUND, "team message not found"));
        }
        let delivery: Option<(Option<Uuid>, Option<String>)> = self
            .db
            .query_row(
                "SELECT run_id,injected_at FROM team_member_deliveries WHERE message_id=?1",
                [message_id.to_string()],
                |row| Ok((optional_uuid_column(row, 0)?, row.get(1)?)),
            )
            .optional()
            .map_err(storage_error)?;
        if let Some((run_id, Some(injected_at))) = delivery {
            return Ok((run_id, Some(injected_at)));
        }
        let consumed = self
            .db
            .query_row(
                "SELECT consumed_by FROM inputs WHERE id=?1",
                [message_id.to_string()],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(storage_error)?
            .flatten();
        Ok((None, consumed))
    }
}

/// Water-filling allocation across completed outputs measured in JSON-encoded
/// bytes so tiny sibling summaries keep their full text without shrinking large
/// reports AND escaped payloads (ANSI/quotes) never overflow the 1 MiB RPC frame.
fn allocate_wait_snapshot_caps(encoded_lengths: &[Option<usize>]) -> Vec<usize> {
    let mut caps = vec![MAX_WAIT_SNAPSHOT_TEXT_BYTES; encoded_lengths.len()];
    let mut sized: Vec<(usize, usize)> = encoded_lengths
        .iter()
        .enumerate()
        .filter_map(|(idx, len)| len.map(|n| (idx, n.min(MAX_WAIT_SNAPSHOT_TEXT_BYTES))))
        .collect();
    sized.sort_by_key(|&(_, len)| len);
    let mut remaining_budget = MAX_WAIT_SNAPSHOT_TEXT_BYTES;
    let mut remaining_count = sized.len();
    for (idx, need) in sized {
        let fair = (remaining_budget / remaining_count).clamp(1024, MAX_WAIT_SNAPSHOT_TEXT_BYTES);
        let grant = need.min(fair);
        caps[idx] = grant;
        remaining_budget = remaining_budget.saturating_sub(grant);
        remaining_count -= 1;
    }
    caps
}

#[cfg(test)]
mod snapshot_cap_tests {
    use super::*;

    #[test]
    fn water_filling_preserves_large_reports_and_bounds_escaped_json_below_frame_limit() {
        // 7 tiny 200B siblings + 1 large 200 KiB report: under naive division
        // the large report would drop to 32 KiB; water-filling keeps it full.
        let mut lengths = vec![Some(200); 7];
        lengths.push(Some(200 * 1024));
        let caps = allocate_wait_snapshot_caps(&lengths);
        assert_eq!(caps[0], 200);
        assert_eq!(caps[7], 200 * 1024);

        // 4 large 200 KiB reports share MAX_WAIT_SNAPSHOT_TEXT_BYTES evenly (128 KiB each).
        let big = allocate_wait_snapshot_caps(&[
            Some(200 * 1024),
            Some(200 * 1024),
            Some(200 * 1024),
            Some(200 * 1024),
        ]);
        assert_eq!(big, vec![MAX_WAIT_SNAPSHOT_TEXT_BYTES / 4; 4]);

        // Hostile ANSI / quote-heavy outputs stay strictly below 1 MiB when serialized.
        let ansi = "\x1b".repeat(250 * 1024);
        let quotes = "\"".repeat(250 * 1024);
        let enc_lens = vec![
            Some(crate::team::json_string_encoded_len(&ansi).min(MAX_WAIT_SNAPSHOT_TEXT_BYTES)),
            Some(crate::team::json_string_encoded_len(&quotes).min(MAX_WAIT_SNAPSHOT_TEXT_BYTES)),
        ];
        let esc_caps = allocate_wait_snapshot_caps(&enc_lens);
        let (a_out, a_trunc) = bounded_wait_excerpt_with_limit(&ansi, esc_caps[0]);
        let (q_out, q_trunc) = bounded_wait_excerpt_with_limit(&quotes, esc_caps[1]);
        assert!(a_trunc && q_trunc);
        let total_wire = serde_json::to_vec(&json!([a_out, q_out])).unwrap().len();
        assert!(
            total_wire <= MAX_WAIT_SNAPSHOT_TEXT_BYTES + 16,
            "escaped wait snapshot exceeded budget: {total_wire}"
        );
    }
}
