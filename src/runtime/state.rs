//! Process-local runtime state and owner lifetime; durable records never grant execution.
use super::{RuntimeService, RuntimeSettings, StopMode, problem};
use crate::journal::{SessionControls, SessionLifecycle, SessionMetadata};
use crate::permission::PermissionMode;
use crate::prompts::ResolvedPrompt;
use crate::providers::registry::ActiveModel;
use crate::storage::VersionedControls;
use crate::wire::RpcError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CallSlot {
    pub(super) index: usize,
    pub(super) provider_tool_id: String,
    pub(super) call_id: Uuid,
    pub(super) primary_result_event_id: Uuid,
    pub(super) name: String,
    pub(super) provider_tool_name: String,
    pub(super) raw_arguments: String,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AutoContinueStatus {
    #[default]
    Idle,
    Active,
    Paused,
    Completed,
    Blocked,
    Exhausted,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct AutoContinueState {
    pub(crate) status: AutoContinueStatus,
    pub(crate) rounds_used: u32,
    pub(crate) max_rounds: u32,
    pub(crate) no_progress_streak: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TurnOutcome {
    /// No pending input, continuation request or wake existed for this owner.
    NoWork,
    /// The model returned non-empty content without any tool slots.
    NaturalCompleted,
    /// Text from a truncated or otherwise non-natural provider stop.
    NonNaturalText,
}

/// Rebuilt from the actual main request, including after compaction.
#[derive(Clone, Default)]
pub(super) struct VisibleVersions {
    pub(super) files: HashMap<String, String>,
    pub(super) plan_revision: Option<u64>,
    pub(super) required_descriptions: HashSet<String>,
    pub(super) recall_refs: bool,
}

#[derive(Clone)]
pub(super) struct Step {
    pub(super) versions: VisibleVersions,
    pub(super) id: Uuid,
    pub(super) clock: Value,
    pub(super) model: ActiveModel,
    pub(super) prompt: ResolvedPrompt,
    /// Frozen at admission: a save during this step applies to the next one.
    pub(super) settings: RuntimeSettings,
    /// Keep the prompt and inherited summaries consistent while the model
    /// generates a new summary. File operations still check the live setting.
    pub(super) blackboard_enabled: bool,
    pub(super) help_reminder: Option<(u32, u32)>,
    /// Instructions and observed scopes frozen for this exact model request.
    pub(super) instructions: crate::instructions::InstructionLoad,
    /// Oldest-to-newest effective observations after deterministic budget pruning.
    pub(super) instruction_scope_dirs: Vec<std::path::PathBuf>,
    pub(super) skills: super::skills::StepSkills,
}
pub(super) struct Waiting {
    pub(super) id: Uuid,
    pub(super) run: Uuid,
    pub(super) decision: Option<bool>,
    pub(super) deadline: Instant,
    queued_at: Instant,
}

impl Waiting {
    pub(super) fn new(id: Uuid, run: Uuid, deadline: Instant) -> Self {
        Self {
            id,
            run,
            decision: None,
            deadline,
            queued_at: Instant::now(),
        }
    }
}

/// A member owns its own run. An approval never pauses or replaces the leader.
pub(super) struct MemberApproval {
    pub(super) waiting: Waiting,
    pub(super) token: CancellationToken,
    pub(super) mode: PermissionMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum QuestionWaitOutcome {
    Answered,
    Cancelled,
}

#[derive(Clone)]
pub(super) struct QuestionWaiting {
    pub(super) id: Uuid,
    pub(super) run: Uuid,
    pub(super) outcome: Option<QuestionWaitOutcome>,
    pub(super) deadline: Instant,
}
pub(super) struct Owner {
    pub(super) _workspace: crate::workspace_gate::WorkspaceLease,
    pub(super) run: Uuid,
    pub(super) generation: Uuid,
    pub(super) step: Option<Uuid>,
    /// Published under the same Store lock as live settings writes, before
    /// this model can produce new history. Kept until the next step or release.
    pub(super) frozen_model: Option<crate::providers::catalog::ResolvedModel>,
    pub(super) cancel: CancellationToken,
    pub(super) steps: u64,
    pub(super) requests: u64,
    pub(super) tools: u64,
    pub(super) paused: bool,
    pub(super) permits: HashMap<Uuid, String>,
    pub(super) waiting: Option<Waiting>,
    pub(super) question_waiting: Option<QuestionWaiting>,
    /// Inputs whose batch admission was attempted by this owner. Used only to
    /// distinguish a newly arrived input from a zero-request failed retry.
    pub(super) attempted_inputs: HashSet<Uuid>,
    /// This leader run's latest committed message per child. The durable
    /// delivery determines which child run (if any) received the message.
    pub(super) team_dispatches: HashMap<Uuid, Uuid>,
    /// Successful non-auto_continue tool settlements in this run (no-progress detector).
    pub(super) successful_work_tools: u32,
    /// True if this run called `auto_continue(action="start")`.
    pub(super) auto_continue_started_in_run: bool,
    /// True when this run was admitted specifically as an auto-continue round.
    pub(super) auto_continue_candidate: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ManualCompact {
    #[default]
    Idle,
    Queued,
    InStep,
    // An explicit maintenance request owns the session but never runs a turn.
    Standalone {
        wake: bool,
        // A context-paused session needs the submitted user input's identity
        // to authorize a retry after this maintenance owner releases the session.
        retry_input: Option<Uuid>,
    },
}

impl ManualCompact {
    pub(super) fn standalone(self) -> bool {
        matches!(self, Self::Standalone { .. })
    }
    pub(super) fn running(self) -> bool {
        self.standalone() || self == Self::InStep
    }
}
#[derive(Clone, Debug)]
pub(super) struct RepeatToolState {
    pub(super) tool: String,
    pub(super) arguments: String,
    pub(super) repeat_id: Uuid,
    pub(super) count: u32,
}
#[derive(Clone, Debug)]
pub(super) struct RepeatReminder {
    pub(super) tool: String,
    pub(super) repeat_id: Uuid,
    pub(super) count: u32,
}
/// Process-local session grant identity; never persisted across restarts and
/// cleared whenever session permission mode or lifecycle changes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct SessionGrantKey {
    pub(super) source_kind: String,
    pub(super) source_id: String,
    pub(super) tool_name: String,
}
#[derive(Default)]
pub(super) struct Session {
    pub(super) scratch: HashMap<Uuid, Arc<crate::tools::Scratch>>,
    pub(super) controls: SessionControls,
    pub(super) metadata: Option<SessionMetadata>,
    pub(super) management: Option<Uuid>,
    /// A narrow settings writer, never a revocation of the running step.
    pub(super) live_settings_write: Option<Uuid>,
    pub(super) hydrated: bool,
    pub(super) owner: Option<Owner>,
    pub(super) member_approvals: Vec<MemberApproval>,
    /// Carries revocation across the gap between a decision and process launch.
    pub(super) member_approval_epoch: u64,
    pub(super) stop: Option<StopMode>,
    pub(super) stop_after: Option<Uuid>,
    /// A live command whose receipt requires a new model decision before any
    /// further calls. Scoped to its unique call ID, never a session stop.
    pub(super) replan_after_command: Option<Uuid>,
    pub(super) revision: u64,
    pub(super) control_pending: bool,
    pub(super) stop_drains: usize,
    pub(super) previous_step: Option<Instant>,
    pub(super) previous_process: bool,
    pub(super) failures: u32,
    pub(super) help_reminded_failures: u32,
    pub(super) format_failures: u32,
    pub(super) force_manual: bool,
    pub(super) continue_requested: bool,
    /// Session/history-derived tool boundary; never an Owner-local grant.
    pub(super) team_read_only: bool,
    /// Monotonic history-derived latch: a direct user/operator batch was
    /// consumed. Later pure-team batches must not revoke this authority.
    pub(super) ever_direct: bool,
    /// Creation-time noninteractive sessions never wait for a human answer.
    pub(super) noninteractive: bool,
    /// Serializes question answer/cancel with stop fencing for this session only.
    pub(super) question_gate: Arc<tokio::sync::Mutex<()>>,
    /// Number of committed events last validated against history. Warm hydrate
    /// rescans only when the append-only event count changes.
    pub(super) history_len: Option<usize>,
    #[cfg(test)]
    pub(super) history_scans: u64,
    pub(super) manual_compact: ManualCompact,
    /// Process-local automatic continuation state (disarmed across restarts).
    pub(super) auto_continue: AutoContinueState,
    /// Observation only. Set when a continuation actually yielded to the team.
    pub(super) auto_continue_yielded_to_team: bool,
    /// Consecutive identical main-agent tool calls, advisory only.
    pub(super) repeat_tool: Option<RepeatToolState>,
    /// Reminders earned during the current tool batch, flushed before the next
    /// model request so protocol tool-result ordering is never interrupted.
    pub(super) pending_repeat_reminders: Vec<RepeatReminder>,
    /// Process-local remembered approvals for eligible low-risk tools in this session.
    pub(super) session_grants: HashSet<SessionGrantKey>,
    /// Serializes mid-run and run-end out-of-context title inference + commit so
    /// run completion waits for an in-flight mid-run AI title instead of clobbering it.
    pub(super) title_infer_lock: Arc<tokio::sync::Mutex<()>>,
}
impl Session {
    /// Revocation is final even if the operator switches back before
    /// the member wakes up and closes its pending approval record.
    pub(super) fn revoke_member_approvals(&mut self, changed: &tokio::sync::Notify) {
        // A decided request may have left the queue without consuming its permit.
        self.member_approval_epoch = self.member_approval_epoch.wrapping_add(1);
        if !self.member_approvals.is_empty() {
            self.member_approvals.clear();
            changed.notify_waiters();
        }
    }

    pub(super) fn can_approve_member(&self, mode: PermissionMode) -> bool {
        !self.noninteractive && !self.force_manual && self.member_workspace_mode() == Some(mode)
    }

    /// The UI shows one request at a time. A decision still targets its exact
    /// waiter if the leader starts waiting while a member is being inspected.
    pub(super) fn live_approvals(&self) -> impl Iterator<Item = &Waiting> {
        let leader = self.owner.as_ref().and_then(|owner| {
            owner
                .waiting
                .as_ref()
                .filter(|w| w.run == owner.run && !owner.cancel.is_cancelled())
        });
        let members = self
            .member_approvals
            .iter()
            .filter(|m| self.can_approve_member(m.mode) && !m.token.is_cancelled())
            .map(|m| &m.waiting);
        leader.into_iter().chain(members)
    }

    pub(super) fn pending_approvals(&self) -> impl Iterator<Item = &Waiting> {
        self.live_approvals()
            .filter(|w| w.decision.is_none() && w.deadline > Instant::now())
    }

    pub(super) fn pending_approval_id(&self) -> Option<Uuid> {
        // Keep the card being reviewed in place when another run asks.
        // Deadlines may differ across runs and are not queue positions.
        self.pending_approvals()
            .min_by_key(|w| w.queued_at)
            .map(|w| w.id)
    }

    pub(super) fn waiting_for_team(&self) -> bool {
        self.auto_continue_yielded_to_team
            && self.auto_continue.status == AutoContinueStatus::Active
            && self.owner.is_none()
            && self.is_active()
    }

    pub(super) fn is_active(&self) -> bool {
        self.metadata
            .as_ref()
            .is_some_and(|metadata| matches!(metadata.lifecycle, SessionLifecycle::Active))
    }
    // An explicit read-only mode can still authorize sandboxed commands.
    // Missing authority and team-only triage cannot.
    pub(super) fn workspace_mode(&self) -> Option<PermissionMode> {
        self.metadata
            .as_ref()
            .filter(|metadata| {
                self.hydrated
                    && !self.team_read_only
                    && metadata.lifecycle == SessionLifecycle::Active
            })
            .map(|metadata| metadata.permission_mode)
    }

    pub(super) fn permission_mode(&self) -> PermissionMode {
        self.workspace_mode().unwrap_or(PermissionMode::ReadOnly)
    }

    /// The leader may prepare its first user turn in an empty session. A
    /// member cannot inherit that authority until direct input was consumed.
    pub(super) fn member_workspace_mode(&self) -> Option<PermissionMode> {
        self.workspace_mode().filter(|_| self.ever_direct)
    }

    // Called only under coord, after changing the desired flags. Pending blocks
    // admission until this revision is durable; overflow also stays fail-closed.
    pub(super) fn control_snapshot(&mut self) -> Result<VersionedControls, RpcError> {
        self.control_pending = true;
        self.revision = self
            .revision
            .checked_add(1)
            .filter(|revision| *revision <= i64::MAX as u64)
            .ok_or_else(|| problem("control revision exhausted"))?;
        Ok(VersionedControls {
            revision: self.revision,
            controls: self.controls.clone(),
        })
    }

    pub(super) fn control_state(&self) -> ControlState {
        ControlState {
            revision: self.revision,
            controls: self.controls.clone(),
            control_pending: self.control_pending,
            stop: self.stop,
            stop_after: self.stop_after,
        }
    }

    /// Undo one reservation. The durable SQL control revision stays the ordering
    /// authority, so a failed write must not leave the process-local state ahead
    /// of it (and must always clear `control_pending`).
    pub(super) fn restore_control_state(&mut self, state: ControlState) {
        self.revision = state.revision;
        self.controls = state.controls;
        self.control_pending = state.control_pending;
        self.stop = state.stop;
        self.stop_after = state.stop_after;
    }
}

/// Process-local control fields captured immediately before an optimistic
/// `control_snapshot` reservation.
#[derive(Clone)]
pub(super) struct ControlState {
    revision: u64,
    controls: SessionControls,
    control_pending: bool,
    stop: Option<StopMode>,
    stop_after: Option<Uuid>,
}

/// Restores an unsettled control reservation when the writing future returns
/// early. `control_snapshot` only reserves an in-memory revision before the
/// journal append and SQL snapshot exist, so a pre-append failure (for example a
/// rejected journal append) must leave the coordinator exactly as it was.
/// `control_pending` must never outlive a failed write: it fences every later
/// management/settings write for the process lifetime.
///
/// The guard is armed only until the journal append commits. A later failure is
/// an indeterminate poison that requires restart/recovery; un-publishing a
/// possibly durable control would be less safe than keeping the fail-closed
/// fence.
pub(super) struct ControlRollback {
    runtime: Arc<RuntimeService>,
    session: Uuid,
    previous: ControlState,
    reserved: u64,
    armed: bool,
}
impl ControlRollback {
    /// Created only after the coordinator lock is released and the reservation
    /// succeeded: a guard must never be dropped while this thread still holds the
    /// coordinator lock, because its Drop re-acquires it.
    pub(super) fn new(
        runtime: &Arc<RuntimeService>,
        session: Uuid,
        previous: ControlState,
        reserved: u64,
    ) -> Self {
        Self {
            runtime: runtime.clone(),
            session,
            previous,
            reserved,
            armed: true,
        }
    }

    /// The journal append committed: from here the mutation is owned and any
    /// failure is an indeterminate poison instead of a rollback.
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}
impl Drop for ControlRollback {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let previous = self.previous.clone();
        let reserved = self.reserved;
        let session = self.session;
        {
            let mut coordinator = self.runtime.lock();
            if let Some(state) = coordinator.sessions.get_mut(&session) {
                // Only the reservation this guard created may be rolled back. A
                // newer control write owns the state and must win.
                let owns = state.revision == reserved || state.revision == previous.revision;
                if owns {
                    state.restore_control_state(previous);
                }
            }
        }
        self.runtime.changed.notify_waiters();
    }
}

impl RuntimeService {
    /// Execution authority comes from hydrated active session metadata, capped
    /// at read-only for team-origin-only work. Missing state never grants writes.
    pub(super) fn session_permission_mode(&self, session: Uuid) -> PermissionMode {
        self.lock()
            .sessions
            .get(&session)
            .map_or(PermissionMode::ReadOnly, Session::permission_mode)
    }

    /// A format-failure escalation applies to member mutations too; it is
    /// session-scoped and never grants additional authority.
    pub(super) fn session_force_manual(&self, session: Uuid) -> bool {
        self.lock()
            .sessions
            .get(&session)
            .is_some_and(|state| state.force_manual)
    }
}

#[derive(Default)]
pub(super) struct Coordinator {
    pub(super) sessions: HashMap<Uuid, Session>,
}

/// A panicking/cancelled runner must never leave a reusable owner behind.
pub(super) struct RunnerGuard {
    pub(super) service: Arc<RuntimeService>,
    pub(super) session: Uuid,
    pub(super) run: Uuid,
    pub(super) finished: bool,
}
impl Drop for RunnerGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.service.poison();
        }
        {
            let mut c = self.service.lock();
            if let Some(s) = c.sessions.get_mut(&self.session)
                && s.owner.as_ref().is_some_and(|o| o.run == self.run)
            {
                s.owner = None;
            }
        }
        self.service.leaders.fetch_sub(1, Ordering::SeqCst);
        self.service.changed.notify_waiters();
    }
}
