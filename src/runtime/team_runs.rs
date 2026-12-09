//! In-flight member invocations and the terminal-write gate.
//!
//! The registry is deliberately small: it owns cancellation tokens and one
//! mutex that serializes terminal database writes with shutdown. Provider calls
//! never run under this lock.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::wire::{NOT_READY, RpcError};

struct ActiveRun {
    _workspace: Option<crate::workspace_gate::WorkspaceLease>,
    session: Uuid,
    member_id: Uuid,
    dispatch_id: Option<Uuid>,
    token: CancellationToken,
    /// One-shot member tool admissions. A durable started row alone is never
    /// sufficient to cross the actual ToolHost execution boundary.
    permits: HashMap<Uuid, String>,
}

/// Tracks every manual and automatic invocation from before its run row exists
/// until its terminal transaction (or late record) has finished.
#[derive(Default)]
pub struct ActiveRunRegistry {
    runs: Mutex<HashMap<Uuid, ActiveRun>>,
    accepting: Mutex<bool>,
    workspace: OnceLock<Arc<crate::workspace_gate::WorkspaceGate>>,
    changed: Notify,
}

impl ActiveRunRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            runs: Mutex::new(HashMap::new()),
            accepting: Mutex::new(true),
            workspace: OnceLock::new(),
            changed: Notify::new(),
        })
    }

    pub(crate) fn install_workspace(&self, gate: Arc<crate::workspace_gate::WorkspaceGate>) {
        let _ = self.workspace.set(gate);
    }

    /// Register before the storage transaction. False means shutdown already
    /// started; no run may be created in that state.
    pub fn register(
        &self,
        run_id: Uuid,
        session: Uuid,
        member_id: Uuid,
        dispatch_id: Option<Uuid>,
        token: CancellationToken,
    ) -> bool {
        let workspace = match self.workspace.get().map(|gate| gate.execute()).transpose() {
            Ok(lease) => lease,
            Err(_) => return false,
        };
        let accepting = self.accepting.lock().unwrap_or_else(|e| e.into_inner());
        if !*accepting {
            return false;
        }
        let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        runs.insert(
            run_id,
            ActiveRun {
                _workspace: workspace,
                session,
                member_id,
                dispatch_id,
                token,
                permits: HashMap::new(),
            },
        );
        true
    }

    pub fn unregister(&self, run_id: Uuid) {
        let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        if runs.remove(&run_id).is_some() {
            drop(runs);
            self.changed.notify_waiters();
        }
    }

    pub(super) fn changed(&self) -> &Notify {
        &self.changed
    }

    pub(crate) fn notify_changed(&self) {
        self.changed.notify_waiters();
    }

    pub fn cancel_member(&self, session: Uuid, member_id: Uuid) -> usize {
        let runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        let mut count = 0;
        for run in runs.values() {
            if run.session == session && run.member_id == member_id {
                run.token.cancel();
                count += 1;
            }
        }
        drop(runs);
        // An explicit stop can also terminate queued messages with no active run.
        self.changed.notify_waiters();
        count
    }

    pub fn cancel_all(&self) {
        let runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        for run in runs.values() {
            run.token.cancel();
        }
    }

    pub fn is_accepting(&self) -> bool {
        *self.accepting.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Serialize a terminal write with begin_shutdown. The closure must only do
    /// the bounded database transaction, never a provider await.
    pub fn with_terminal_gate<T>(
        &self,
        write: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let accepting = self.accepting.lock().unwrap_or_else(|e| e.into_inner());
        if !*accepting {
            return Err(RpcError::new(NOT_READY, "team runtime is stopping"));
        }
        write()
    }

    /// Wait for already accepted terminal writes, then reject all new ones.
    /// Returns the number of invocations still in flight.
    pub fn begin_shutdown(&self) -> usize {
        let mut accepting = self.accepting.lock().unwrap_or_else(|e| e.into_inner());
        *accepting = false;
        let runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        for run in runs.values() {
            run.token.cancel();
        }
        runs.len()
    }

    /// Issue a one-shot permit only after the matching durable tool.started
    /// transaction commits. Shutdown uses the same accepting/run lock order.
    pub fn issue_tool_permit(&self, run_id: Uuid, call_id: Uuid, plan_hash: String) -> bool {
        let accepting = self.accepting.lock().unwrap_or_else(|e| e.into_inner());
        if !*accepting {
            return false;
        }
        let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        let Some(run) = runs.get_mut(&run_id) else {
            return false;
        };
        if run.token.is_cancelled() {
            return false;
        }
        run.permits.insert(call_id, plan_hash);
        true
    }

    /// Consume at the actual ToolHost start boundary. Cancellation wins over a
    /// permit that has not yet been consumed; an already consumed admission is
    /// an in-flight factual operation whose result must still be collected.
    pub fn consume_tool_permit(&self, run_id: Uuid, call_id: Uuid, plan_hash: &str) -> bool {
        let accepting = self.accepting.lock().unwrap_or_else(|e| e.into_inner());
        if !*accepting {
            return false;
        }
        let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        let Some(run) = runs.get_mut(&run_id) else {
            return false;
        };
        !run.token.is_cancelled() && run.permits.remove(&call_id).as_deref() == Some(plan_hash)
    }

    pub fn active(&self, run_id: Uuid) -> Option<(Uuid, Uuid, Option<Uuid>)> {
        let runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        runs.get(&run_id)
            .map(|run| (run.session, run.member_id, run.dispatch_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_and_begin_shutdown_are_linearized() {
        let registry = ActiveRunRegistry::new();
        let session = Uuid::new_v4();
        let member = Uuid::new_v4();
        let run = Uuid::new_v4();
        assert!(registry.register(run, session, member, None, CancellationToken::new()));
        let call = Uuid::new_v4();
        assert!(registry.issue_tool_permit(run, call, "hash".into()));
        assert!(!registry.consume_tool_permit(run, call, "wrong"));
        assert!(!registry.consume_tool_permit(run, call, "hash"));
        assert!(registry.issue_tool_permit(run, call, "hash".into()));
        assert!(registry.consume_tool_permit(run, call, "hash"));
        assert!(registry.issue_tool_permit(run, call, "hash".into()));
        assert_eq!(registry.cancel_member(session, member), 1);
        assert!(!registry.consume_tool_permit(run, call, "hash"));
        assert_eq!(registry.begin_shutdown(), 1);
        assert!(!registry.is_accepting());
        assert!(!registry.register(
            Uuid::new_v4(),
            session,
            member,
            None,
            CancellationToken::new()
        ));
        let rejected = registry.with_terminal_gate(|| Ok::<_, RpcError>(()));
        assert!(rejected.is_err());
    }
}
