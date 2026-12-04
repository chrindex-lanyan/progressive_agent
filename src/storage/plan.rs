//! Persistent session-scoped personal plans and reminder settings.
use super::*;
use crate::plan::{
    MAX_PLAN_DEPENDENCIES, MAX_PLAN_ITEMS, Plan, PlanItem, PlanItemInput, plan_fields_actionable,
    valid_plan_status, valid_plan_title,
};
use std::collections::{BTreeMap, BTreeSet};

struct OldPlanItem {
    revision: u64,
    status: String,
    completed_at: Option<String>,
    blocked_reason: Option<String>,
    waiting_for: Option<String>,
    unblock_condition: Option<String>,
}

struct PreparedPlanItem {
    id: Uuid,
    title: String,
    detail: String,
    status: String,
    depends_on: Vec<Uuid>,
    blocked_reason: Option<String>,
    waiting_for: Option<String>,
    unblock_condition: Option<String>,
    completed_at: Option<String>,
}

fn plan_item_row(row: &Row<'_>) -> rusqlite::Result<PlanItem> {
    let depends: String = row.get(4)?;
    let depends_on = serde_json::from_str(&depends).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(PlanItem {
        id: uuid_column(row, 0)?,
        title: row.get(1)?,
        detail: row.get(2)?,
        status: row.get(3)?,
        depends_on,
        revision: row.get(5)?,
        order_index: row.get(6)?,
        blocked_reason: row.get(7)?,
        waiting_for: row.get(8)?,
        unblock_condition: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        completed_at: row.get(12)?,
    })
}

impl Storage {
    pub fn plan(&self, session: Uuid) -> std::result::Result<Plan, RpcError> {
        self.get_session(session)?;
        let metadata = self
            .db
            .query_row(
                "SELECT revision,reminder_interval_sec,last_reminded_at,last_checked_turn_id
                 FROM session_plans WHERE session_id=?1",
                [session.to_string()],
                |row| {
                    Ok((
                        row.get::<_, u64>(0)?,
                        row.get::<_, u64>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(storage_error)?;
        let (revision, reminder_interval_sec, last_reminded_at, last_checked_turn_id) = metadata
            .unwrap_or((
                0,
                crate::plan::DEFAULT_PLAN_REMINDER_INTERVAL_SEC,
                None,
                None,
            ));
        let mut stmt = self
            .db
            .prepare(
                "SELECT id,title,detail,status,depends_on_json,revision,order_index,
                        blocked_reason,waiting_for,unblock_condition,created_at,updated_at,completed_at
                 FROM plan_items WHERE session_id=?1 ORDER BY order_index,rowid",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map([session.to_string()], plan_item_row)
            .map_err(storage_error)?;
        let items = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        Ok(Plan {
            session_id: session,
            revision,
            reminder_interval_sec,
            last_reminded_at,
            last_checked_turn_id,
            items,
        })
    }

    /// Replace the leader's personal plan. This table is intentionally disjoint
    /// from team tasks and never participates in team dispatch.
    pub fn set_plan(
        &mut self,
        session: Uuid,
        expected_revision: Option<u64>,
        items: &[PlanItemInput],
    ) -> std::result::Result<Plan, RpcError> {
        if items.len() > MAX_PLAN_ITEMS {
            return Err(RpcError::invalid_params("too many plan items"));
        }
        self.require_active(session)?;
        let now = now_timestamp();
        let mut old_revisions: BTreeMap<Uuid, u64> = BTreeMap::new();
        let mut old_items: BTreeMap<Uuid, OldPlanItem> = BTreeMap::new();
        {
            let mut stmt = self
                .db
                .prepare(
                    "SELECT id,revision,status,completed_at,
                            blocked_reason,waiting_for,unblock_condition
                     FROM plan_items WHERE session_id=?1",
                )
                .map_err(storage_error)?;
            let rows = stmt
                .query_map([session.to_string()], |row| {
                    Ok((
                        uuid_column(row, 0)?,
                        OldPlanItem {
                            revision: row.get(1)?,
                            status: row.get(2)?,
                            completed_at: row.get(3)?,
                            blocked_reason: row.get(4)?,
                            waiting_for: row.get(5)?,
                            unblock_condition: row.get(6)?,
                        },
                    ))
                })
                .map_err(storage_error)?;
            for row in rows {
                let (id, old) = row.map_err(storage_error)?;
                old_revisions.insert(id, old.revision);
                old_items.insert(id, old);
            }
        }
        let old_actionable = old_items.values().any(|item| {
            plan_fields_actionable(
                &item.status,
                item.blocked_reason.as_deref(),
                item.waiting_for.as_deref(),
                item.unblock_condition.as_deref(),
            )
        });
        let mut ids = BTreeSet::new();
        let mut prepared: Vec<PreparedPlanItem> = Vec::with_capacity(items.len());
        for item in items {
            if !valid_plan_title(&item.title) {
                return Err(RpcError::invalid_params(
                    "plan item title must be 1..512 trimmed printable bytes",
                ));
            }
            if !crate::plan::valid_plan_detail(&item.detail) {
                return Err(RpcError::invalid_params(
                    "plan item detail is too long or contains a control character",
                ));
            }
            let status = item.status.as_deref().unwrap_or("pending");
            if !valid_plan_status(status) {
                return Err(RpcError::invalid_params("unsupported plan item status"));
            }
            let id = item.id.unwrap_or_else(Uuid::new_v4);
            if id.is_nil() || !ids.insert(id) {
                return Err(RpcError::invalid_params(
                    "plan item ids must be non-nil and unique",
                ));
            }
            if item.depends_on.len() > MAX_PLAN_DEPENDENCIES {
                return Err(RpcError::invalid_params("too many plan dependencies"));
            }
            let (blocked_reason, waiting_for, unblock_condition) = if status == "blocked" {
                match (
                    item.blocked_reason.as_deref(),
                    item.waiting_for.as_deref(),
                    item.unblock_condition.as_deref(),
                ) {
                    (Some(reason), Some(waiting), Some(unblock))
                        if crate::plan::valid_plan_blocked_value(reason)
                            && crate::plan::valid_plan_blocked_value(waiting)
                            && crate::plan::valid_plan_blocked_value(unblock) =>
                    {
                        (
                            Some(reason.to_owned()),
                            Some(waiting.to_owned()),
                            Some(unblock.to_owned()),
                        )
                    }
                    _ => {
                        return Err(RpcError::invalid_params(
                            "blocked plan item requires nonempty blocked_reason, waiting_for and unblock_condition",
                        ));
                    }
                }
            } else {
                (None, None, None)
            };
            if let Some(other) = self
                .db
                .query_row(
                    "SELECT session_id FROM plan_items WHERE id=?1",
                    [id.to_string()],
                    |row| uuid_column(row, 0),
                )
                .optional()
                .map_err(storage_error)?
                && other != session
            {
                return Err(RpcError::new(
                    CONFLICT,
                    "plan item id belongs to another session",
                ));
            }
            let completed_at = if status == "done" {
                match old_items.get(&id) {
                    Some(old) if old.status == "done" => old.completed_at.clone(),
                    _ => Some(now.clone()),
                }
            } else {
                None
            };
            prepared.push(PreparedPlanItem {
                id,
                title: item.title.clone(),
                detail: item.detail.clone(),
                status: status.to_owned(),
                depends_on: item.depends_on.clone(),
                blocked_reason,
                waiting_for,
                unblock_condition,
                completed_at,
            });
        }
        let mut edges: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
        for item in &prepared {
            let mut seen = BTreeSet::new();
            for dependency in &item.depends_on {
                if !ids.contains(dependency) || *dependency == item.id || !seen.insert(*dependency)
                {
                    return Err(RpcError::invalid_params(
                        "plan dependencies must reference unique items in this plan",
                    ));
                }
            }
            edges.insert(item.id, item.depends_on.clone());
        }
        if !crate::task_validation::acyclic(&ids, &edges) {
            return Err(RpcError::invalid_params(
                "plan dependencies must be acyclic",
            ));
        }
        let current = self
            .db
            .query_row(
                "SELECT revision,last_reminded_at,last_checked_turn_id
                 FROM session_plans WHERE session_id=?1",
                [session.to_string()],
                |row| {
                    Ok((
                        row.get::<_, u64>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(storage_error)?;
        let current_revision = current.as_ref().map_or(0, |row| row.0);
        let old_last_reminded = current.as_ref().and_then(|row| row.1.clone());
        if let Some(expected) = expected_revision
            && expected != current_revision
        {
            return Err(
                RpcError::new(CONFLICT, "plan revision mismatch").with_data(json!({
                    "current_revision": current_revision,
                })),
            );
        }
        let next_revision = current_revision + 1;
        let new_actionable = prepared.iter().any(|item| {
            plan_fields_actionable(
                &item.status,
                item.blocked_reason.as_deref(),
                item.waiting_for.as_deref(),
                item.unblock_condition.as_deref(),
            )
        });
        // Entering actionable from a non-actionable plan (empty, all done, or
        // only fully explained blocked nodes) resets the baseline. Continuing
        // an already-actionable plan keeps the existing baseline. A
        // non-actionable plan preserves the old value for the next decision.
        let next_last_reminded = if new_actionable {
            if old_actionable {
                old_last_reminded.or_else(|| Some(now.clone()))
            } else {
                Some(now.clone())
            }
        } else {
            old_last_reminded
        };
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            tx.execute(
                "INSERT INTO session_plans(session_id,revision,reminder_interval_sec,last_reminded_at,last_checked_turn_id)
                 VALUES (?1,?2,600,?3,NULL)
                 ON CONFLICT(session_id) DO UPDATE SET
                    revision=excluded.revision,
                    last_reminded_at=excluded.last_reminded_at",
                params![
                    session.to_string(),
                    i64::try_from(next_revision).unwrap_or(0),
                    next_last_reminded
                ],
            )
            .map_err(storage_error)?;
            tx.execute(
                "DELETE FROM plan_items WHERE session_id=?1",
                [session.to_string()],
            )
            .map_err(storage_error)?;
            for (index, item) in prepared.iter().enumerate() {
                let revision = old_revisions
                    .get(&item.id)
                    .map(|revision| revision + 1)
                    .unwrap_or(1);
                let depends = serde_json::to_string(&item.depends_on).map_err(storage_error)?;
                tx.execute(
                    "INSERT INTO plan_items(id,session_id,title,detail,status,depends_on_json,revision,order_index,
                        blocked_reason,waiting_for,unblock_condition,created_at,updated_at,completed_at)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?12,?13)",
                    params![
                        item.id.to_string(),
                        session.to_string(),
                        item.title,
                        item.detail,
                        item.status,
                        depends,
                        i64::try_from(revision).unwrap_or(0),
                        i64::try_from(index).unwrap_or(0),
                        item.blocked_reason.as_deref(),
                        item.waiting_for.as_deref(),
                        item.unblock_condition.as_deref(),
                        now,
                        item.completed_at.as_deref()
                    ],
                )
                .map_err(storage_error)?;
            }
            tx.commit().map_err(storage_error)?;
            self.plan(session)
        })();
        self.business_result(result)
    }

    /// Independent reminder interval CAS. Only the interval and (when entering
    /// actionable with no baseline) the baseline time may change; plan revision,
    /// nodes and tasknode audit events are untouched.
    pub fn configure_plan_reminder(
        &mut self,
        session: Uuid,
        interval_sec: u64,
        expected_interval_sec: u64,
    ) -> std::result::Result<crate::plan::Plan, RpcError> {
        self.require_active(session)?;
        if !(crate::plan::MIN_PLAN_REMINDER_INTERVAL_SEC
            ..=crate::plan::MAX_PLAN_REMINDER_INTERVAL_SEC)
            .contains(&interval_sec)
            || !(crate::plan::MIN_PLAN_REMINDER_INTERVAL_SEC
                ..=crate::plan::MAX_PLAN_REMINDER_INTERVAL_SEC)
                .contains(&expected_interval_sec)
        {
            return Err(RpcError::invalid_params(
                "reminder interval must be 60..86400 seconds",
            ));
        }
        let plan = self.plan(session)?;
        if plan.reminder_interval_sec != expected_interval_sec {
            return Err(
                RpcError::new(CONFLICT, "reminder interval mismatch").with_data(json!({
                    "current_interval_sec": plan.reminder_interval_sec,
                })),
            );
        }
        let actionable = crate::plan::plan_actionable(&plan.items);
        let baseline = if actionable && plan.last_reminded_at.is_none() {
            Some(now_timestamp())
        } else {
            None
        };
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            let exists: bool = tx
                .query_row(
                    "SELECT 1 FROM session_plans WHERE session_id=?1",
                    [session.to_string()],
                    |_| Ok(true),
                )
                .optional()
                .map_err(storage_error)?
                .unwrap_or(false);
            if exists {
                tx.execute(
                    "UPDATE session_plans
                     SET reminder_interval_sec=?1,
                         last_reminded_at=COALESCE(last_reminded_at,?2)
                     WHERE session_id=?3",
                    params![
                        i64::try_from(interval_sec).unwrap_or(i64::MAX),
                        baseline.as_deref(),
                        session.to_string()
                    ],
                )
                .map_err(storage_error)?;
            } else {
                tx.execute(
                    "INSERT INTO session_plans(session_id,revision,reminder_interval_sec,last_reminded_at,last_checked_turn_id)
                     VALUES (?1,0,?2,?3,NULL)",
                    params![
                        session.to_string(),
                        i64::try_from(interval_sec).unwrap_or(i64::MAX),
                        baseline.as_deref()
                    ],
                )
                .map_err(storage_error)?;
            }
            tx.commit().map_err(storage_error)?;
            Ok(())
        })();
        self.business_result(result)?;
        self.plan(session)
    }
}

#[cfg(test)]
impl Storage {
    pub fn set_plan_last_reminded_for_test(
        &mut self,
        session: Uuid,
        value: Option<&str>,
    ) -> std::result::Result<(), RpcError> {
        self.db
            .execute(
                "INSERT INTO session_plans(session_id,revision,reminder_interval_sec,last_reminded_at,last_checked_turn_id)
                 VALUES (?1,0,600,?2,NULL)
                 ON CONFLICT(session_id) DO UPDATE SET last_reminded_at=excluded.last_reminded_at",
                params![session.to_string(), value],
            )
            .map_err(storage_error)
            .map(|_| ())
    }
}
