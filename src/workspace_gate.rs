//! Process-local workspace admission. Durable metadata never restores a lease.
use crate::wire::{BUSY, CONFLICT, RpcError, STORAGE_ERROR};
use std::sync::{Arc, Mutex};

struct State {
    archived: bool,
    changing: bool,
    leases: usize,
}

pub(crate) struct WorkspaceGate {
    state: Mutex<State>,
}

fn unavailable() -> RpcError {
    RpcError::new(
        STORAGE_ERROR,
        "workspace admission is unavailable; restart and recover",
    )
}

impl WorkspaceGate {
    pub(crate) fn new(archived: bool) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                archived,
                changing: false,
                leases: 0,
            }),
        })
    }

    pub(crate) fn is_active(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| !state.archived && !state.changing)
    }

    pub(crate) fn execute(self: &Arc<Self>) -> Result<WorkspaceLease, RpcError> {
        self.lease(true)
    }

    /// A bounded metadata operation may inspect an archived workspace, but its
    /// snapshot must finish publishing before a lifecycle change can start.
    pub(crate) fn observe(self: &Arc<Self>) -> Result<WorkspaceLease, RpcError> {
        self.lease(false)
    }

    fn lease(self: &Arc<Self>, execution: bool) -> Result<WorkspaceLease, RpcError> {
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        if state.changing {
            return Err(RpcError::new(BUSY, "workspace lifecycle change is pending"));
        }
        if execution && state.archived {
            return Err(RpcError::new(CONFLICT, "workspace is archived"));
        }
        state.leases = state.leases.checked_add(1).ok_or_else(unavailable)?;
        Ok(WorkspaceLease(self.clone()))
    }

    /// Release one lease without ever wrapping the counter. An imbalanced or
    /// duplicated release must not turn `leases` into `usize::MAX`, which would
    /// keep every later `begin_change` permanently BUSY until restart.
    fn release_lease(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.leases = state.leases.saturating_sub(1);
        }
    }

    pub(crate) fn begin_change(self: &Arc<Self>) -> Result<WorkspaceChange, RpcError> {
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        if state.changing || state.leases != 0 {
            return Err(RpcError::new(
                BUSY,
                "workspace has active execution or management",
            ));
        }
        state.changing = true;
        Ok(WorkspaceChange {
            gate: self.clone(),
            durable: false,
            finished: false,
        })
    }
}

pub(crate) struct WorkspaceLease(Arc<WorkspaceGate>);
impl Drop for WorkspaceLease {
    fn drop(&mut self) {
        self.0.release_lease();
    }
}

/// Owned by the blocking storage worker. Cancelling its async caller must not
/// reopen admission while a transaction or its cache invalidation is pending.
pub(crate) struct WorkspaceChange {
    gate: Arc<WorkspaceGate>,
    durable: bool,
    finished: bool,
}
impl WorkspaceChange {
    /// Call immediately after committing SQLite, before fallible publication.
    pub(crate) fn committed(&mut self, archived: bool) -> Result<(), RpcError> {
        self.durable = true;
        let mut state = self.gate.state.lock().map_err(|_| unavailable())?;
        state.archived = archived;
        Ok(())
    }

    /// Cache invalidation and grant revocation must finish before this call.
    pub(crate) fn finish(mut self) -> Result<(), RpcError> {
        if !self.durable {
            return Err(unavailable());
        }
        self.gate.state.lock().map_err(|_| unavailable())?.changing = false;
        self.finished = true;
        Ok(())
    }
}
impl Drop for WorkspaceChange {
    fn drop(&mut self) {
        if !self.durable
            && !self.finished
            && let Ok(mut state) = self.gate.state.lock()
        {
            state.changing = false;
        }
        // A committed transition whose publication failed stays closed until
        // a new process reloads the durable lifecycle and session controls.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stray_lease_release_saturates_and_never_blocks_lifecycle_changes() {
        let gate = WorkspaceGate::new(false);
        let lease = gate.execute().unwrap();
        assert!(gate.begin_change().is_err_and(|error| error.code == BUSY));
        drop(lease);
        // Duplicated/imbalanced release paths must stay at zero, never wrap.
        gate.release_lease();
        gate.release_lease();
        let change = gate
            .begin_change()
            .expect("a stray release must not wrap the lease counter");
        assert!(gate.execute().is_err_and(|error| error.code == BUSY));
        drop(change);
        gate.execute().unwrap();
    }

    #[test]
    fn archived_observe_and_release_keep_the_lease_counter_balanced() {
        let gate = WorkspaceGate::new(true);
        assert!(gate.execute().is_err_and(|error| error.code == CONFLICT));
        {
            let _observed = gate.observe().unwrap();
            assert!(!gate.is_active());
            assert!(gate.begin_change().is_err_and(|error| error.code == BUSY));
        }
        gate.release_lease();
        let change = gate
            .begin_change()
            .expect("observed lease release must return the counter to zero");
        drop(change);
        // Still archived: the uncommitted change only reopened admission.
        assert!(gate.execute().is_err_and(|error| error.code == CONFLICT));
        assert!(gate.begin_change().is_ok());
    }
}
