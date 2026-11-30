use tokio::sync::Notify;
use uuid::Uuid;

// No production fault switch: tests pause the same persist path before SQL.
pub(super) struct ControlCommitGate {
    pub(super) session: Uuid,
    pub(super) revision: u64,
    pub(super) entered: Notify,
    pub(super) release: Notify,
}

// One-shot: forces the runtime append to take the real `RejectedBeforeWrite`
// branch without writing any journal, index or receipt state.
pub(super) struct AppendRejectionGate {
    pub(super) session: Uuid,
    pub(super) kind: &'static str,
}

// Tests pause only after durable model admission, before the final live check.
pub(super) struct ModelAdmissionGate {
    pub(super) entered: Notify,
    pub(super) release: Notify,
}

// Pause after one pending-input batch is recorded and before source rendering.
pub(super) struct InputBatchGate {
    pub(super) entered: Notify,
    pub(super) release: Notify,
}

// Tests pause after begin_step captured one configuration generation and
// before prompt/metadata freezing, so a save can be injected in that window.
pub(super) struct SnapshotGate {
    pub(super) entered: Notify,
    pub(super) release: Notify,
}

// Force the exact owner-admission window after wake claim/attach and before
// the single coordinated owner assignment.
pub(super) struct WakeAdmissionGate {
    pub(super) entered: Notify,
    pub(super) release: Notify,
}

// Force a continuation turn failure after reminder.injected but before the
// snapshot is committed.
pub(super) struct PostInjectionGate {
    pub(super) entered: Notify,
    pub(super) release: Notify,
    pub(super) fail: bool,
}

// Pause after a continuation snapshot+delivery, before the model request.
pub(super) struct PostSnapshotGate {
    pub(super) entered: Notify,
    pub(super) release: Notify,
}

// Pause after an interval occurrence is reserved/claimed and before its
// snapshot, so tests can inject stop/resume at that exact boundary.
pub(super) struct OccurrenceGate {
    pub(super) entered: Notify,
    pub(super) release: Notify,
}

// Pause immediately after the coordinated owner assignment and before the
// durable wake-status fence.
pub(super) struct WakeFinalGate {
    pub(super) entered: Notify,
    pub(super) release: Notify,
}

// Pause after snapshot commit and before reminder/delivery finalization.
pub(super) struct PreDeliveryGate {
    pub(super) entered: Notify,
    pub(super) release: Notify,
}

// Pause after the final pending-input fence and before spawning the runner.
pub(super) struct WakeSpawnGate {
    pub(super) entered: Notify,
    pub(super) release: Notify,
}
