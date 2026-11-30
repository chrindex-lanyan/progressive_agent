//! Bounded archive retention: a logical expiry wheel over archived sessions.
//!
//! Expiry is deliberately *logical*: an expired archive moves to the existing
//! deleted lifecycle, so journal, audits and assets stay intact and the session
//! is still exportable and restorable. Physical release remains the explicit
//! offline `session_retention` / `session_retirement` path.
use super::*;
use std::time::Instant;

/// Product default: an archived session enters the recycle bin after 90 days.
pub const ARCHIVE_RETENTION_DAYS: u64 = 90;
/// The read model warns this many days before expiry.
pub const EXPIRING_SOON_DAYS: u64 = 7;
/// At most one sweep attempt per interval, whether it succeeded or not.
const SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// One background sweep converts at most this many expired archives per tick,
/// advancing a rotating cursor so failures or large backlogs never starve later
/// sessions.
const ARCHIVE_SWEEP_BATCH_LIMIT: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionState {
    WithinWindow,
    ExpiringSoon,
    Expired,
}

/// Whole retention status for one archived session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RetentionStatus {
    pub window_days: u64,
    pub expires_at: String,
    pub remaining_days: u64,
    pub state: RetentionState,
}

/// Bounded outcome of one sweep in storage-level tests.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub ran: bool,
    pub scanned: usize,
    pub expired: usize,
    pub converted: usize,
    pub failed: usize,
}

/// Pure retention window. `window_days == 0` expires at the archive instant.
pub fn retention_status(
    archived_at: &str,
    window_days: u64,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<RetentionStatus> {
    let archived = chrono::DateTime::parse_from_rfc3339(archived_at)
        .context("invalid persisted archive timestamp")?
        .with_timezone(&chrono::Utc);
    let seconds = window_days
        .checked_mul(86_400)
        .and_then(|value| i64::try_from(value).ok())
        .context("archive retention window is too large")?;
    let expires = archived
        .checked_add_signed(chrono::Duration::seconds(seconds))
        .context("archive retention window overflow")?;
    let expires_at = expires.to_rfc3339_opts(SecondsFormat::Micros, true);
    if now >= expires || window_days == 0 {
        return Ok(RetentionStatus {
            window_days,
            expires_at,
            remaining_days: 0,
            state: RetentionState::Expired,
        });
    }
    // A clock behind the archive instant reports the whole window rather than
    // more days than the policy grants. Any remaining sub-second duration still
    // rounds up to at least 1 day while `now < expires`.
    let remaining_days = if now <= archived {
        window_days
    } else {
        let delta = expires - now;
        let whole_seconds = delta.num_seconds();
        let ceil_seconds = if delta.subsec_nanos() > 0 {
            whole_seconds
                .checked_add(1)
                .context("remaining days overflow")?
        } else {
            whole_seconds
        };
        u64::try_from((ceil_seconds + 86_399) / 86_400)
            .context("remaining days overflow")?
            .max(1)
            .min(window_days)
    };
    Ok(RetentionStatus {
        window_days,
        expires_at,
        remaining_days,
        state: if remaining_days <= EXPIRING_SOON_DAYS {
            RetentionState::ExpiringSoon
        } else {
            RetentionState::WithinWindow
        },
    })
}

impl Storage {
    /// Records one hourly sweep slot in memory (no DB write). Returns `true`
    /// when a background sweep is due for an active workspace.
    pub(crate) fn take_archive_sweep_slot(&mut self) -> bool {
        let now = Instant::now();
        if let Some(last) = self.archive_sweep
            && now.saturating_duration_since(last) < SWEEP_INTERVAL
        {
            return false;
        }
        self.archive_sweep = Some(now);
        true
    }

    /// Hourly throttled read-only candidate finder for the active-workspace
    /// background scheduler. Performs zero database writes.
    pub(crate) fn due_archive_retention_sessions(
        &mut self,
        now: chrono::DateTime<chrono::Utc>,
        after: Option<&(String, Uuid)>,
    ) -> std::result::Result<Vec<(String, Uuid)>, RpcError> {
        self.check_healthy()?;
        if !self.take_archive_sweep_slot() {
            return Ok(Vec::new());
        }
        self.expired_archived_sessions_after(now, after, ARCHIVE_SWEEP_BATCH_LIMIT)
    }

    /// Pure read-only candidate finder for expired archived sessions.
    pub fn expired_archived_sessions(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        limit: usize,
    ) -> std::result::Result<Vec<Uuid>, RpcError> {
        Ok(self
            .expired_archived_sessions_after(now, None, limit)?
            .into_iter()
            .map(|(_, id)| id)
            .collect())
    }

    /// Pure read-only candidate finder with a rotating composite `(sort_ts, id)`
    /// cursor. Archived sessions are ordered oldest-archived first and scanned
    /// past non-expired entries so session #257+ is never starved; rotating to
    /// the first key strictly greater than `after` advances cleanly even when
    /// the previously visited session was deleted, and prevents unconvertible
    /// expired sessions from blocking later ones.
    pub(crate) fn expired_archived_sessions_after(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        after: Option<&(String, Uuid)>,
        limit: usize,
    ) -> std::result::Result<Vec<(String, Uuid)>, RpcError> {
        self.check_healthy()?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut candidates = self.archived_session_ids().map_err(storage_error)?;
        if let Some(cursor) = after
            && let Some(pos) = candidates.iter().position(|key| key > cursor)
        {
            candidates.rotate_left(pos);
        }
        let mut expired = Vec::new();
        for (sort_ts, session) in candidates {
            let Ok(Some(archived_at)) = self.archived_at_for(session, SessionLifecycle::Archived)
            else {
                continue;
            };
            let Ok(status) = retention_status(&archived_at, ARCHIVE_RETENTION_DAYS, now) else {
                continue;
            };
            if status.state == RetentionState::Expired {
                expired.push((sort_ts, session));
                if expired.len() >= limit {
                    break;
                }
            }
        }
        Ok(expired)
    }

    fn archived_session_ids(&self) -> Result<Vec<(String, Uuid)>> {
        let mut statement = self.db.prepare(
            "SELECT COALESCE(
                 (SELECT json_extract(b.result_json,'$.created_at')
                  FROM business_audits b
                  WHERE b.session_id=s.id AND b.kind='session_action' AND json_valid(b.result_json)
                    AND json_extract(b.result_json,'$.action.type') IN ('archive','restore','delete')
                  ORDER BY b.rowid DESC LIMIT 1),
                 s.created_at
             ) AS sort_ts,
             s.id
             FROM sessions s
             JOIN session_metadata m ON m.session_id=s.id
             WHERE s.workspace_id=?1 AND m.lifecycle='archived'
             ORDER BY sort_ts, s.id",
        )?;
        let rows = statement.query_map([self.workspace_id.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        Ok(rows
            .filter_map(|row| row.ok())
            .filter_map(|(sort_ts, text)| Some((sort_ts, Uuid::parse_str(&text).ok()?)))
            .collect())
    }

    #[cfg(test)]
    pub(super) fn run_archive_sweep_for_test(
        &mut self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> SweepReport {
        let mut report = SweepReport {
            ran: true,
            ..SweepReport::default()
        };
        if self.check_healthy().is_err() {
            report.failed += 1;
            return report;
        }
        let Ok(candidates) = self.archived_session_ids() else {
            report.failed += 1;
            return report;
        };
        for (_, session) in candidates {
            report.scanned += 1;
            let archived_at = match self.archived_at_for(session, SessionLifecycle::Archived) {
                Ok(Some(value)) => value,
                _ => {
                    report.failed += 1;
                    continue;
                }
            };
            let Ok(status) = retention_status(&archived_at, ARCHIVE_RETENTION_DAYS, now) else {
                report.failed += 1;
                continue;
            };
            if status.state != RetentionState::Expired {
                continue;
            }
            report.expired += 1;
            if report.converted >= ARCHIVE_SWEEP_BATCH_LIMIT {
                continue;
            }
            match self.apply_session_action(session, Uuid::new_v4(), SessionAction::Delete) {
                Ok(_) => report.converted += 1,
                Err(_) => {
                    report.failed += 1;
                    if self.is_poisoned() {
                        break;
                    }
                }
            }
        }
        report
    }

    #[cfg(test)]
    pub(super) fn reset_archive_sweep_throttle(&mut self) {
        self.archive_sweep = None;
    }
}

#[cfg(test)]
#[path = "../../tests/unit/storage/archive_retention.rs"]
mod tests;
