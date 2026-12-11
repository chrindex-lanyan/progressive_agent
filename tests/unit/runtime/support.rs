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
