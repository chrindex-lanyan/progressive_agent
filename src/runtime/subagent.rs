//! Retired stateless text-only subagent slot.
//!
//! Multi-agent work now goes exclusively through session Team mode (team
//! members, the team task queue, and bidirectional team messages). The tool
//! name constant remains only so historical journal/budget records stay
//! readable; new requests never offer or execute `subagent.run`.
use super::*;

pub(super) const NAME: &str = "subagent.run";

pub(super) async fn call(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    _run: Uuid,
    _step: &Step,
    slot: &CallSlot,
    _snapshot: Option<Uuid>,
    _args: Value,
) -> Result<(), RpcError> {
    runtime
        .policy_rejection(session, slot, "subagent_not_offered")
        .await
}
