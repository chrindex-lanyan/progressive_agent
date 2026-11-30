//! The verified session journal is the only durable goal authority.
use super::*;
use crate::goal::{Create, Goal, Update};

pub(crate) enum GoalChange {
    Create(Create),
    Propose(Create),
    Update(Update),
    Round {
        expected: Goal,
        run: Uuid,
        step: Uuid,
    },
    Exhaust {
        expected: Goal,
    },
}

impl Storage {
    pub(crate) fn session_goal(&self, session: Uuid) -> Result<Option<Goal>, RpcError> {
        self.get_session(session)?;
        let events = self.verified_journal(session).map_err(storage_error)?;
        crate::goal::current_goal(&events)
    }

    pub(crate) fn direct_goal_input(&self, session: Uuid, input: Uuid) -> Result<bool, RpcError> {
        // Automation currently stores InputOrigin::User for compatibility; it is not human authority.
        self.db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM automation_runs WHERE session_id=?1 AND input_id=?2)",
            rusqlite::params![session.to_string(), input.to_string()], |row| row.get(0),
        ).map_err(storage_error)
    }

    pub(crate) fn change_goal(
        &mut self,
        session: Uuid,
        event_id: Uuid,
        change: GoalChange,
    ) -> Result<Option<(Goal, JournalEvent)>, RpcError> {
        self.require_active(session)?;
        let current = self.session_goal(session)?;
        let at = chrono::Utc::now().to_rfc3339();
        let (next, kind, extra) = match change {
            GoalChange::Create(input) => {
                (Goal::create(input, current.as_ref())?, "goal.changed", None)
            }
            GoalChange::Propose(input) => {
                let mut goal = Goal::create(input, current.as_ref())?;
                goal.phase = crate::goal::Phase::Paused;
                (goal, "goal.changed", None)
            }
            GoalChange::Update(input) => (
                current
                    .ok_or_else(|| RpcError::new(CONFLICT, "no current session goal"))?
                    .update(input)?,
                "goal.changed",
                None,
            ),
            GoalChange::Round {
                expected,
                run,
                step,
            } => {
                if current.as_ref() != Some(&expected) || !self.pending_inputs(session)?.is_empty()
                {
                    return Ok(None);
                }
                let next = expected.admit_round()?;
                let message = next.round_message(&at)?;
                (next, "goal.round", Some((run, step, message)))
            }
            GoalChange::Exhaust { expected } => {
                if current.as_ref() != Some(&expected) {
                    return Ok(None);
                }
                (expected.exhaust()?, "goal.changed", None)
            }
        };
        let mut payload = json!({"goal":next});
        if let Some((run, step, message)) = extra {
            payload["run_id"] = json!(run);
            payload["step_id"] = json!(step);
            payload["injected_at"] = json!(at);
            payload["message"] = message;
        }
        match self.append(EventDraft {
            session_id: session,
            event_id,
            kind: kind.into(),
            created_at: at,
            payload,
        }) {
            AppendOutcome::Committed(event) => Ok(Some((next, event))),
            AppendOutcome::RejectedBeforeWrite(error)
            | AppendOutcome::Indeterminate { error, .. } => Err(error),
        }
    }
}
