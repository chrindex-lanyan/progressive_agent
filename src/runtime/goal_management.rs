//! Human controls share the journal with model goal tools, but only they arm runs.
use super::*;
use crate::goal::{Action, Phase, Update};
use crate::storage::GoalChange;

pub(crate) const CAPABILITIES: [&str; 3] = [
    "session.goal.get",
    "session.goal.create",
    "session.goal.update",
];

impl RuntimeService {
    pub(crate) async fn session_goal(&self, session: Uuid) -> Result<Value, RpcError> {
        let workspace = self.workspace_gate.observe()?;
        let goal = self
            .db(move |store| {
                let _workspace = workspace;
                store.session_goal(session)
            })
            .await?;
        Ok(self.goal_view(session, goal))
    }

    pub(super) async fn kick_idle_goal(self: &Arc<Self>, session: Uuid) {
        let id = self
            .lock()
            .sessions
            .get(&session)
            .and_then(|state| state.owner.is_none().then_some(state.goal_armed).flatten());
        if let Some(id) = id
            && let Ok(Some(goal)) = self.db(move |store| store.session_goal(session)).await
            && goal.id == id
            && goal.phase == Phase::Active
            && goal.rounds_started < goal.max_rounds
        {
            self.kick_with_goal(session, Some(goal));
        }
    }

    pub(crate) async fn manage_session_goal(
        self: &Arc<Self>,
        session: Uuid,
        change: GoalChange,
    ) -> Result<Value, RpcError> {
        let arm = match &change {
            GoalChange::Create(_)
            | GoalChange::Update(Update {
                action: Action::Resume,
                ..
            }) => true,
            GoalChange::Update(Update {
                action: Action::Edit | Action::Pause,
                ..
            }) => false,
            _ => {
                return Err(RpcError::invalid_params(
                    "use edit, pause, or resume in human goal controls",
                ));
            }
        };
        let workspace = self.workspace_gate.execute()?;
        self.hydrate(session).await?;
        let runtime = self.clone();
        let (goal, event, idle) = self
            .db(move |store| {
                let _workspace = workspace;
                let mut coord = runtime.lock();
                let state = coord
                    .sessions
                    .get_mut(&session)
                    .ok_or_else(|| problem("missing session"))?;
                if !state.hydrated
                    || !state.is_active()
                    || state.management.is_some()
                    || state.noninteractive
                    || state.team_read_only
                    || runtime.closing.load(Ordering::SeqCst)
                {
                    return Err(RpcError::new(
                        crate::wire::CONFLICT,
                        "goal controls require an active interactive session",
                    ));
                }
                if arm
                    && (state.controls.user_stopped
                        || state.control_pending
                        || state.controls.needs_review
                        || state.controls.budget_exhausted
                        || state
                            .owner
                            .as_ref()
                            .is_some_and(|owner| owner.cancel.is_cancelled()))
                {
                    return Err(RpcError::new(
                        crate::wire::CONFLICT,
                        "resolve the session stop, verification or budget before starting the goal",
                    ));
                }
                let (goal, event) = store
                    .change_goal(session, Uuid::new_v4(), change)?
                    .ok_or_else(|| problem("goal change not committed"))?;
                // Keep the journal CAS and in-memory authority in the same critical
                // section. A concurrent pause/stop cannot be overwritten by a late reply.
                if arm {
                    state.goal_armed = Some(goal.id);
                    if let Some(owner) = state.owner.as_mut() {
                        owner.goal_touched = true;
                    }
                } else if goal.phase != Phase::Active {
                    state.goal_armed = None;
                }
                let idle = state.owner.is_none();
                Ok((goal, event, idle))
            })
            .await?;
        self.emit("session.event", json!({"session_id":session,"event":event}));
        if arm && idle {
            self.kick_with_goal(session, Some(goal.clone()));
        }
        Ok(self.goal_view(session, Some(goal)))
    }
}
