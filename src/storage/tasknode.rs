//! Durable tasknode self-stop wake outbox (v6).
use super::*;

const WAKE_SELECT: &str = "SELECT id,session_id,source_turn_id,trigger,status,plan_revision,
    steps_used,requests_used,tools_used,active_ms,event_id,claimed_run_id,cancel_reason,
    created_at,claimed_at,lease_until,delivered_at FROM tasknode_wakes";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TasknodeWake {
    pub id: Uuid,
    pub session_id: Uuid,
    pub source_turn_id: Uuid,
    pub trigger: String,
    pub status: String,
    pub plan_revision: u64,
    pub steps_used: u64,
    pub requests_used: u64,
    pub tools_used: u64,
    pub active_ms: u64,
    pub event_id: Option<Uuid>,
    pub claimed_run_id: Option<Uuid>,
    pub cancel_reason: Option<String>,
    pub created_at: String,
    pub claimed_at: Option<String>,
    pub lease_until: Option<String>,
    pub delivered_at: Option<String>,
}

fn wake_row(row: &Row<'_>) -> rusqlite::Result<TasknodeWake> {
    Ok(TasknodeWake {
        id: uuid_column(row, 0)?,
        session_id: uuid_column(row, 1)?,
        source_turn_id: uuid_column(row, 2)?,
        trigger: row.get(3)?,
        status: row.get(4)?,
        plan_revision: row.get(5)?,
        steps_used: row.get(6)?,
        requests_used: row.get(7)?,
        tools_used: row.get(8)?,
        active_ms: row.get(9)?,
        event_id: row
            .get::<_, Option<String>>(10)?
            .as_deref()
            .map(parse_uuid)
            .transpose()?,
        claimed_run_id: row
            .get::<_, Option<String>>(11)?
            .as_deref()
            .map(parse_uuid)
            .transpose()?,
        cancel_reason: row.get(12)?,
        created_at: row.get(13)?,
        claimed_at: row.get(14)?,
        lease_until: row.get(15)?,
        delivered_at: row.get(16)?,
    })
}

fn parse_uuid(value: &str) -> rusqlite::Result<Uuid> {
    Uuid::parse_str(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

impl Storage {
    /// INSERT OR IGNORE by (session, source_turn, trigger). An existing delivered
    /// or cancelled row is returned unchanged; the caller must not reopen it.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_self_stop_wake(
        &mut self,
        session: Uuid,
        source_turn_id: Uuid,
        plan_revision: u64,
        steps_used: u64,
        requests_used: u64,
        tools_used: u64,
        active_ms: u64,
        event_id: Uuid,
    ) -> std::result::Result<TasknodeWake, RpcError> {
        self.require_active(session)?;
        if source_turn_id.is_nil() || event_id.is_nil() {
            return Err(RpcError::invalid_params("nil wake identity"));
        }
        let now = now_timestamp();
        let result = (|| {
            self.db
                .execute(
                    "INSERT INTO tasknode_wakes(
                        id,session_id,source_turn_id,trigger,status,plan_revision,
                        steps_used,requests_used,tools_used,active_ms,event_id,created_at)
                     VALUES (?1,?2,?3,'self_stop','pending',?4,?5,?6,?7,?8,?9,?10)
                     ON CONFLICT(session_id,source_turn_id,trigger) DO NOTHING",
                    params![
                        Uuid::new_v4().to_string(),
                        session.to_string(),
                        source_turn_id.to_string(),
                        i64::try_from(plan_revision).unwrap_or(i64::MAX),
                        i64::try_from(steps_used).unwrap_or(i64::MAX),
                        i64::try_from(requests_used).unwrap_or(i64::MAX),
                        i64::try_from(tools_used).unwrap_or(i64::MAX),
                        i64::try_from(active_ms).unwrap_or(i64::MAX),
                        event_id.to_string(),
                        now
                    ],
                )
                .map_err(storage_error)?;
            self.db
                .query_row(
                    &format!("{WAKE_SELECT} WHERE session_id=?1 AND source_turn_id=?2 AND trigger='self_stop'"),
                    params![session.to_string(), source_turn_id.to_string()],
                    wake_row,
                )
                .map_err(storage_error)
        })();
        self.business_result(result)
    }

    pub fn wake(&self, id: Uuid) -> std::result::Result<Option<TasknodeWake>, RpcError> {
        self.db
            .query_row(
                &format!("{WAKE_SELECT} WHERE id=?1"),
                [id.to_string()],
                wake_row,
            )
            .optional()
            .map_err(storage_error)
    }

    pub fn wake_for_source(
        &self,
        session: Uuid,
        source_turn_id: Uuid,
    ) -> std::result::Result<Option<TasknodeWake>, RpcError> {
        self.db
            .query_row(
                &format!("{WAKE_SELECT} WHERE session_id=?1 AND source_turn_id=?2 AND trigger='self_stop'"),
                params![session.to_string(), source_turn_id.to_string()],
                wake_row,
            )
            .optional()
            .map_err(storage_error)
    }

    pub fn list_wakes(&self, session: Uuid) -> std::result::Result<Vec<TasknodeWake>, RpcError> {
        self.get_session(session)?;
        let mut stmt = self
            .db
            .prepare(&format!(
                "{WAKE_SELECT} WHERE session_id=?1 ORDER BY created_at,id"
            ))
            .map_err(storage_error)?;
        let rows = stmt
            .query_map([session.to_string()], wake_row)
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    pub fn pending_wake(
        &self,
        session: Uuid,
    ) -> std::result::Result<Option<TasknodeWake>, RpcError> {
        self.db
            .query_row(
                &format!(
                    "{WAKE_SELECT} WHERE session_id=?1 AND status='pending'
                          AND (lease_until IS NULL OR lease_until <= ?2)
                          ORDER BY created_at,id LIMIT 1"
                ),
                params![session.to_string(), now_timestamp()],
                wake_row,
            )
            .optional()
            .map_err(storage_error)
    }

    /// Atomically claim the oldest pending wake with a lease.
    pub fn claim_pending_wake(
        &mut self,
        session: Uuid,
        lease_ms: u64,
    ) -> std::result::Result<Option<TasknodeWake>, RpcError> {
        self.require_active(session)?;
        let now = Utc::now();
        let claimed_at = now.to_rfc3339_opts(SecondsFormat::Micros, true);
        let lease_until = (now
            + chrono::Duration::milliseconds(i64::try_from(lease_ms).unwrap_or(i64::MAX)))
        .to_rfc3339_opts(SecondsFormat::Micros, true);
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            let id: Option<Uuid> = tx
                .query_row(
                    "SELECT id FROM tasknode_wakes
                     WHERE session_id=?1 AND status='pending'
                       AND (lease_until IS NULL OR lease_until <= ?2)
                     ORDER BY created_at,id LIMIT 1",
                    params![session.to_string(), claimed_at],
                    |row| uuid_column(row, 0),
                )
                .optional()
                .map_err(storage_error)?;
            let Some(id) = id else {
                tx.commit().map_err(storage_error)?;
                return Ok(None);
            };
            let changed = tx
                .execute(
                    "UPDATE tasknode_wakes SET status='claimed',claimed_at=?1,lease_until=?2
                     WHERE id=?3 AND status='pending'",
                    params![claimed_at, lease_until, id.to_string()],
                )
                .map_err(storage_error)?;
            if changed != 1 {
                tx.commit().map_err(storage_error)?;
                return Ok(None);
            }
            let wake = tx
                .query_row(
                    &format!("{WAKE_SELECT} WHERE id=?1"),
                    [id.to_string()],
                    wake_row,
                )
                .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(Some(wake))
        })();
        self.business_result(result)
    }

    pub fn attach_wake_run(&mut self, id: Uuid, run: Uuid) -> std::result::Result<(), RpcError> {
        if run.is_nil() {
            return Err(RpcError::invalid_params("nil wake run id"));
        }
        let result = self
            .db
            .execute(
                "UPDATE tasknode_wakes SET claimed_run_id=?1
                 WHERE id=?2 AND status='claimed' AND claimed_run_id IS NULL",
                params![run.to_string(), id.to_string()],
            )
            .map_err(storage_error)
            .and_then(|changed| {
                if changed == 1 {
                    Ok(())
                } else {
                    Err(RpcError::new(
                        CONFLICT,
                        "wake is not claimable for this run",
                    ))
                }
            });
        self.business_result(result)
    }

    pub fn mark_wake_delivered(&mut self, id: Uuid) -> std::result::Result<(), RpcError> {
        let result = (|| {
            let changed = self
                .db
                .execute(
                    "UPDATE tasknode_wakes SET status='delivered',delivered_at=?1
                     WHERE id=?2 AND status IN ('claimed','cancelled')",
                    params![now_timestamp(), id.to_string()],
                )
                .map_err(storage_error)?;
            if changed == 1 {
                return Ok(());
            }
            let status: Option<String> = self
                .db
                .query_row(
                    "SELECT status FROM tasknode_wakes WHERE id=?1",
                    [id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            if status.as_deref() == Some("delivered") {
                Ok(())
            } else {
                Err(RpcError::new(CONFLICT, "wake is not claimed"))
            }
        })();
        self.business_result(result)
    }

    pub fn cancel_wake(&mut self, id: Uuid, reason: &str) -> std::result::Result<(), RpcError> {
        let result = self
            .db
            .execute(
                "UPDATE tasknode_wakes SET status='cancelled',cancel_reason=?1
                 WHERE id=?2 AND status IN ('pending','claimed')",
                params![reason, id.to_string()],
            )
            .map_err(storage_error)
            .map(|_| ());
        self.business_result(result)
    }

    pub fn cancel_pending_wakes(
        &mut self,
        session: Uuid,
        reason: &str,
    ) -> std::result::Result<(), RpcError> {
        let result = self
            .db
            .execute(
                "UPDATE tasknode_wakes SET status='cancelled',cancel_reason=?1
                 WHERE session_id=?2 AND status='pending'",
                params![reason, session.to_string()],
            )
            .map_err(storage_error)
            .map(|_| ());
        self.business_result(result)
    }

    /// User controls cancel both queued and claimed-but-undelivered wakes.
    /// Delivered rows are immutable facts and are never touched.
    pub fn cancel_unsettled_wakes(
        &mut self,
        session: Uuid,
        reason: &str,
    ) -> std::result::Result<(), RpcError> {
        let result = self
            .db
            .execute(
                "UPDATE tasknode_wakes SET status='cancelled',cancel_reason=?1
                 WHERE session_id=?2 AND status IN ('pending','claimed')",
                params![reason, session.to_string()],
            )
            .map_err(storage_error)
            .map(|_| ());
        self.business_result(result)
    }

    /// Return a claim to pending only when no run was attached yet.
    pub fn release_wake(&mut self, id: Uuid) -> std::result::Result<(), RpcError> {
        let result = self
            .db
            .execute(
                "UPDATE tasknode_wakes SET status='pending',claimed_at=NULL,lease_until=NULL
                 WHERE id=?1 AND status='claimed' AND claimed_run_id IS NULL",
                [id.to_string()],
            )
            .map_err(storage_error)
            .map(|_| ());
        self.business_result(result)
    }

    pub fn release_expired_wakes(&mut self, session: Uuid) -> std::result::Result<(), RpcError> {
        let result = self
            .db
            .execute(
                "UPDATE tasknode_wakes SET status='pending',claimed_at=NULL,lease_until=NULL
                 WHERE session_id=?1 AND status='claimed' AND claimed_run_id IS NULL
                   AND lease_until IS NOT NULL AND lease_until <= ?2",
                params![session.to_string(), now_timestamp()],
            )
            .map_err(storage_error)
            .map(|_| ());
        self.business_result(result)
    }
}

pub const INTERVAL_RULE_ID: &str = "tasknode.interval";

const OCCURRENCE_SELECT: &str = "SELECT session_id,rule_id,occurrence_id,due_at,plan_revision,
    interval_sec,status,event_id,created_at,claimed_at,lease_until,delivered_at
    FROM tasknode_reminder_occurrences";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TasknodeOccurrence {
    pub session_id: Uuid,
    pub rule_id: String,
    pub occurrence_id: String,
    pub due_at: String,
    pub plan_revision: u64,
    pub interval_sec: u64,
    pub status: String,
    pub event_id: Option<Uuid>,
    pub created_at: String,
    pub claimed_at: Option<String>,
    pub lease_until: Option<String>,
    pub delivered_at: Option<String>,
}

fn normalize_delivery_time(value: &str) -> std::result::Result<String, RpcError> {
    let parsed = chrono::DateTime::parse_from_rfc3339(value)
        .map_err(|_| RpcError::invalid_params("delivery time must be RFC3339 UTC"))?
        .with_timezone(&Utc);
    Ok(parsed.to_rfc3339_opts(SecondsFormat::Micros, true))
}

fn occurrence_row(row: &Row<'_>) -> rusqlite::Result<TasknodeOccurrence> {
    Ok(TasknodeOccurrence {
        session_id: uuid_column(row, 0)?,
        rule_id: row.get(1)?,
        occurrence_id: row.get(2)?,
        due_at: row.get(3)?,
        plan_revision: row.get(4)?,
        interval_sec: row.get(5)?,
        status: row.get(6)?,
        event_id: row
            .get::<_, Option<String>>(7)?
            .as_deref()
            .map(parse_uuid)
            .transpose()?,
        created_at: row.get(8)?,
        claimed_at: row.get(9)?,
        lease_until: row.get(10)?,
        delivered_at: row.get(11)?,
    })
}

impl Storage {
    fn occurrence_has_committed_snapshot(
        &self,
        session: Uuid,
        occurrence_id: &str,
        event_id: Uuid,
    ) -> std::result::Result<bool, RpcError> {
        let mut after = 0u64;
        loop {
            let page = self.events(session, after, 1000)?;
            if page.is_empty() {
                return Ok(false);
            }
            after = page
                .last()
                .and_then(|event| event.seq.parse::<u64>().ok())
                .ok_or_else(|| storage_error("invalid occurrence journal sequence"))?;
            if page.iter().any(|event| {
                event.kind == "request.snapshot"
                    && event.payload["purpose"] == "main"
                    && event.payload["reminder"]["rule_id"] == INTERVAL_RULE_ID
                    && event.payload["reminder"]["occurrence_id"] == occurrence_id
                    && event.payload["reminder"]["event_id"] == event_id.to_string()
            }) {
                return Ok(true);
            }
        }
    }

    pub fn occurrence(
        &self,
        session: Uuid,
        occurrence_id: &str,
    ) -> std::result::Result<Option<TasknodeOccurrence>, RpcError> {
        self.get_session(session)?;
        self.db
            .query_row(
                &format!(
                    "{OCCURRENCE_SELECT} WHERE session_id=?1 AND rule_id=?2 AND occurrence_id=?3"
                ),
                params![session.to_string(), INTERVAL_RULE_ID, occurrence_id],
                occurrence_row,
            )
            .optional()
            .map_err(storage_error)
    }

    pub fn list_occurrences(
        &self,
        session: Uuid,
    ) -> std::result::Result<Vec<TasknodeOccurrence>, RpcError> {
        self.get_session(session)?;
        let mut stmt = self
            .db
            .prepare(&format!(
                "{OCCURRENCE_SELECT} WHERE session_id=?1 AND rule_id=?2 ORDER BY due_at,occurrence_id"
            ))
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(
                params![session.to_string(), INTERVAL_RULE_ID],
                occurrence_row,
            )
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn reserve_occurrence(
        &mut self,
        session: Uuid,
        occurrence_id: &str,
        due_at: &str,
        plan_revision: u64,
        interval_sec: u64,
        event_id: Uuid,
        created_at: &str,
    ) -> std::result::Result<TasknodeOccurrence, RpcError> {
        self.require_active(session)?;
        if event_id.is_nil() || occurrence_id.is_empty() {
            return Err(RpcError::invalid_params("nil occurrence identity"));
        }
        if !(crate::plan::MIN_PLAN_REMINDER_INTERVAL_SEC
            ..=crate::plan::MAX_PLAN_REMINDER_INTERVAL_SEC)
            .contains(&interval_sec)
        {
            return Err(RpcError::invalid_params(
                "occurrence interval must be 60..86400 seconds",
            ));
        }
        let result = (|| {
            let existing = self.occurrence(session, occurrence_id)?;
            if let Some(existing) = existing {
                if existing.status == "delivered" {
                    return Err(RpcError::new(CONFLICT, "occurrence is already delivered"));
                }
                if existing.status == "cancelled" {
                    // Storage itself proves the old event never committed an
                    // interval snapshot. This is checked under the same Store
                    // mutex as the rebuild, so a caller cannot reopen a bound
                    // occurrence or swap its event identity.
                    let old_event = existing.event_id.ok_or_else(|| {
                        storage_error("cancelled occurrence has no event identity")
                    })?;
                    if self.occurrence_has_committed_snapshot(
                        session,
                        &existing.occurrence_id,
                        old_event,
                    )? {
                        return Err(RpcError::new(
                            CONFLICT,
                            "cancelled occurrence has a committed snapshot",
                        ));
                    }
                    self.db
                        .execute(
                            "UPDATE tasknode_reminder_occurrences
                             SET status='pending',due_at=?1,plan_revision=?2,interval_sec=?3,
                                 event_id=?4,created_at=?5,claimed_at=NULL,lease_until=NULL,
                                 delivered_at=NULL
                             WHERE session_id=?6 AND rule_id=?7 AND occurrence_id=?8
                               AND status='cancelled'",
                            params![
                                due_at,
                                i64::try_from(plan_revision).unwrap_or(i64::MAX),
                                i64::try_from(interval_sec).unwrap_or(i64::MAX),
                                event_id.to_string(),
                                created_at,
                                session.to_string(),
                                INTERVAL_RULE_ID,
                                occurrence_id
                            ],
                        )
                        .map_err(storage_error)?;
                    return self
                        .occurrence(session, occurrence_id)?
                        .ok_or_else(|| storage_error("revived occurrence disappeared"));
                }
                if existing.event_id != Some(event_id)
                    || existing.due_at != due_at
                    || existing.plan_revision != plan_revision
                    || existing.interval_sec != interval_sec
                {
                    return Err(RpcError::new(
                        CONFLICT,
                        "occurrence identity differs from the reserved row",
                    ));
                }
                return Ok(existing);
            }
            self.db
                .execute(
                    "INSERT INTO tasknode_reminder_occurrences(
                        session_id,rule_id,occurrence_id,due_at,plan_revision,interval_sec,
                        status,event_id,created_at)
                     VALUES (?1,?2,?3,?4,?5,?6,'pending',?7,?8)",
                    params![
                        session.to_string(),
                        INTERVAL_RULE_ID,
                        occurrence_id,
                        due_at,
                        i64::try_from(plan_revision).unwrap_or(i64::MAX),
                        i64::try_from(interval_sec).unwrap_or(i64::MAX),
                        event_id.to_string(),
                        created_at
                    ],
                )
                .map_err(storage_error)?;
            self.occurrence(session, occurrence_id)?
                .ok_or_else(|| storage_error("reserved occurrence disappeared"))
        })();
        self.business_result(result)
    }

    pub fn claim_occurrence(
        &mut self,
        session: Uuid,
        occurrence_id: &str,
        lease_ms: u64,
    ) -> std::result::Result<TasknodeOccurrence, RpcError> {
        self.require_active(session)?;
        let now = Utc::now();
        let claimed_at = now.to_rfc3339_opts(SecondsFormat::Micros, true);
        let lease_until = (now
            + chrono::Duration::milliseconds(i64::try_from(lease_ms).unwrap_or(i64::MAX)))
        .to_rfc3339_opts(SecondsFormat::Micros, true);
        let result = (|| {
            let existing = self
                .occurrence(session, occurrence_id)?
                .ok_or_else(|| storage_error("missing occurrence"))?;
            match existing.status.as_str() {
                "claimed" => return Ok(existing),
                "pending" => {}
                _ => return Err(RpcError::new(CONFLICT, "occurrence is not claimable")),
            }
            self.db
                .execute(
                    "UPDATE tasknode_reminder_occurrences
                     SET status='claimed',claimed_at=?1,lease_until=?2
                     WHERE session_id=?3 AND rule_id=?4 AND occurrence_id=?5 AND status='pending'",
                    params![
                        claimed_at,
                        lease_until,
                        session.to_string(),
                        INTERVAL_RULE_ID,
                        occurrence_id
                    ],
                )
                .map_err(storage_error)?;
            self.occurrence(session, occurrence_id)?
                .ok_or_else(|| storage_error("claimed occurrence disappeared"))
        })();
        self.business_result(result)
    }

    pub fn cancel_occurrence(
        &mut self,
        session: Uuid,
        occurrence_id: &str,
    ) -> std::result::Result<(), RpcError> {
        let result = self
            .db
            .execute(
                "UPDATE tasknode_reminder_occurrences SET status='cancelled',claimed_at=NULL,lease_until=NULL
                 WHERE session_id=?1 AND rule_id=?2 AND occurrence_id=?3
                   AND status IN ('pending','claimed')",
                params![session.to_string(), INTERVAL_RULE_ID, occurrence_id],
            )
            .map_err(storage_error)
            .map(|_| ());
        self.business_result(result)
    }

    /// Cancel a pending/claimed occurrence only after proving its event never
    /// committed an interval snapshot. This is the sole stale/mismatch cancel
    /// used by runtime; delivered rows and snapshot-bound rows are untouched.
    pub fn cancel_unbound_occurrence(
        &mut self,
        session: Uuid,
        occurrence_id: &str,
    ) -> std::result::Result<(), RpcError> {
        self.require_active(session)?;
        let Some(existing) = self.occurrence(session, occurrence_id)? else {
            return Ok(());
        };
        if !matches!(existing.status.as_str(), "pending" | "claimed") {
            return Ok(());
        }
        if let Some(event_id) = existing.event_id
            && self.occurrence_has_committed_snapshot(session, &existing.occurrence_id, event_id)?
        {
            return Err(RpcError::new(
                CONFLICT,
                "occurrence has a committed snapshot",
            ));
        }
        self.cancel_occurrence(session, occurrence_id)
    }

    /// Pause a claimed occurrence without making it terminal, so a later
    /// resume can reuse the same due/event exactly once. No snapshot exists at
    /// this point; callers must not use this for a snapshot-bound delivery.
    pub fn release_occurrence(
        &mut self,
        session: Uuid,
        occurrence_id: &str,
    ) -> std::result::Result<(), RpcError> {
        let result = self
            .db
            .execute(
                "UPDATE tasknode_reminder_occurrences
                 SET status='pending',claimed_at=NULL,lease_until=NULL
                 WHERE session_id=?1 AND rule_id=?2 AND occurrence_id=?3
                   AND status IN ('pending','claimed')",
                params![session.to_string(), INTERVAL_RULE_ID, occurrence_id],
            )
            .map_err(storage_error)
            .map(|_| ());
        self.business_result(result)
    }

    pub fn release_expired_occurrences(
        &mut self,
        session: Uuid,
    ) -> std::result::Result<(), RpcError> {
        let result = self
            .db
            .execute(
                "UPDATE tasknode_reminder_occurrences
                 SET status='pending',claimed_at=NULL,lease_until=NULL
                 WHERE session_id=?1 AND rule_id=?2 AND status='claimed'
                   AND lease_until IS NOT NULL AND lease_until <= ?3",
                params![session.to_string(), INTERVAL_RULE_ID, now_timestamp()],
            )
            .map_err(storage_error)
            .map(|_| ());
        self.business_result(result)
    }

    /// Atomically mark the occurrence delivered and move the shared progress
    /// baseline to the actual delivery time/step. No plan revision/node change.
    pub fn mark_occurrence_delivered(
        &mut self,
        session: Uuid,
        occurrence_id: &str,
        delivered_at: &str,
        step_id: Uuid,
    ) -> std::result::Result<(), RpcError> {
        self.require_active(session)?;
        if step_id.is_nil() {
            return Err(RpcError::invalid_params("nil delivery step"));
        }
        let delivered_at = normalize_delivery_time(delivered_at)?;
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            let changed = tx
                .execute(
                    "UPDATE tasknode_reminder_occurrences
                     SET status='delivered',delivered_at=?1
                     WHERE session_id=?2 AND rule_id=?3 AND occurrence_id=?4
                       AND status IN ('pending','claimed','cancelled')",
                    params![
                        delivered_at,
                        session.to_string(),
                        INTERVAL_RULE_ID,
                        occurrence_id
                    ],
                )
                .map_err(storage_error)?;
            if changed == 0 {
                let status: Option<String> = tx
                    .query_row(
                        "SELECT status FROM tasknode_reminder_occurrences
                         WHERE session_id=?1 AND rule_id=?2 AND occurrence_id=?3",
                        params![session.to_string(), INTERVAL_RULE_ID, occurrence_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(storage_error)?;
                if status.as_deref() != Some("delivered") {
                    return Err(RpcError::new(CONFLICT, "occurrence is not deliverable"));
                }
            }
            tx.execute(
                "INSERT INTO session_plans(session_id,revision,reminder_interval_sec,last_reminded_at,last_checked_turn_id)
                 VALUES (?1,0,600,?2,?3)
                 ON CONFLICT(session_id) DO UPDATE SET
                    last_reminded_at=CASE
                        WHEN session_plans.last_reminded_at IS NULL
                          OR excluded.last_reminded_at >= session_plans.last_reminded_at
                        THEN excluded.last_reminded_at
                        ELSE session_plans.last_reminded_at END,
                    last_checked_turn_id=CASE
                        WHEN session_plans.last_reminded_at IS NULL
                          OR excluded.last_reminded_at >= session_plans.last_reminded_at
                        THEN excluded.last_checked_turn_id
                        ELSE session_plans.last_checked_turn_id END",
                params![session.to_string(), delivered_at, step_id.to_string()],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(())
        })();
        self.business_result(result)
    }

    /// Self-stop delivery uses the same shared progress baseline. The wake
    /// transition and plan metadata are one terminal SQL transaction.
    pub fn mark_wake_delivered_with_baseline(
        &mut self,
        id: Uuid,
        session: Uuid,
        delivered_at: &str,
        step_id: Uuid,
    ) -> std::result::Result<(), RpcError> {
        self.require_active(session)?;
        if step_id.is_nil() {
            return Err(RpcError::invalid_params("nil delivery step"));
        }
        let delivered_at = normalize_delivery_time(delivered_at)?;
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            let changed = tx
                .execute(
                    "UPDATE tasknode_wakes SET status='delivered',delivered_at=?1
                     WHERE id=?2 AND session_id=?3 AND status IN ('claimed','cancelled')",
                    params![delivered_at, id.to_string(), session.to_string()],
                )
                .map_err(storage_error)?;
            if changed == 0 {
                let status: Option<String> = tx
                    .query_row(
                        "SELECT status FROM tasknode_wakes WHERE id=?1 AND session_id=?2",
                        params![id.to_string(), session.to_string()],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(storage_error)?;
                if status.as_deref() != Some("delivered") {
                    return Err(RpcError::new(CONFLICT, "wake is not deliverable"));
                }
            }
            tx.execute(
                "INSERT INTO session_plans(session_id,revision,reminder_interval_sec,last_reminded_at,last_checked_turn_id)
                 VALUES (?1,0,600,?2,?3)
                 ON CONFLICT(session_id) DO UPDATE SET
                    last_reminded_at=CASE
                        WHEN session_plans.last_reminded_at IS NULL
                          OR excluded.last_reminded_at >= session_plans.last_reminded_at
                        THEN excluded.last_reminded_at
                        ELSE session_plans.last_reminded_at END,
                    last_checked_turn_id=CASE
                        WHEN session_plans.last_reminded_at IS NULL
                          OR excluded.last_reminded_at >= session_plans.last_reminded_at
                        THEN excluded.last_checked_turn_id
                        ELSE session_plans.last_checked_turn_id END",
                params![session.to_string(), delivered_at, step_id.to_string()],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(())
        })();
        self.business_result(result)
    }
}
