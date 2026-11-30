use super::*;
use crate::workspace_gate::{WorkspaceChange, WorkspaceGate};
use std::sync::Arc;

pub(super) fn merge_source_busy(conn: &Connection, workspace_id: Uuid) -> KbResult<Value> {
    let mut value = json!({"busy":false,"authoritative":false});
    let workspace = workspace_id.to_string();
    let mut busy = false;
    for (field, sql) in [
        (
            "active_runs",
            "SELECT count(*) FROM runs r JOIN sessions s ON s.id=r.session_id WHERE s.workspace_id=?1 AND r.status IN ('active','waiting_approval')",
        ),
        (
            "unconsumed_inputs",
            "SELECT count(*) FROM inputs i JOIN sessions s ON s.id=i.session_id WHERE s.workspace_id=?1 AND i.consumed_by IS NULL",
        ),
        (
            "active_members",
            "SELECT count(*) FROM team_member_runs r JOIN teams t ON t.id=r.team_id JOIN sessions s ON s.id=t.root_session_id WHERE s.workspace_id=?1 AND r.status='running'",
        ),
        (
            "active_dispatches",
            "SELECT count(*) FROM team_task_dispatches d JOIN teams t ON t.id=d.team_id JOIN sessions s ON s.id=t.root_session_id WHERE s.workspace_id=?1 AND d.status IN ('dispatched','running')",
        ),
        (
            "active_jobs",
            "SELECT count(*) FROM background_jobs j JOIN sessions s ON s.id=j.session_id WHERE s.workspace_id=?1 AND j.status IN ('starting','running','cancelling')",
        ),
    ] {
        let count: u64 = conn
            .query_row(sql, [&workspace], |row| row.get(0))
            .map_err(storage_error)?;
        busy |= count > 0;
        value[field] = json!(count);
    }
    value["busy"] = json!(busy);
    Ok(value)
}

pub(super) fn merge_begin_source_maintenance(
    gate: Option<&Arc<WorkspaceGate>>,
    conn: &Connection,
    workspace: Uuid,
) -> KbResult<Option<WorkspaceChange>> {
    // A foreign workspace has no live execution owner in this Core: DataDir
    // ownership is exclusive and the current identity cannot switch online.
    // Its durable activity is still checked in the same write transaction.
    let Some(gate) = gate else { return Ok(None) };
    // Reuse lifecycle's exclusive admission guard without publishing a lifecycle
    // change. Dropping its uncommitted guard reopens admission. The caller must
    // retain it through SQLite commit, not merely through the transaction body.
    match gate.begin_change() {
        Ok(guard) => Ok(Some(guard)),
        Err(error) if error.code == wire::BUSY => {
            let mut busy = merge_source_busy(conn, workspace)?;
            busy["busy"] = json!(true);
            busy["admission_busy"] = json!(true);
            Err(merge_source_busy_error(&busy))
        }
        Err(error) => Err(error),
    }
}
