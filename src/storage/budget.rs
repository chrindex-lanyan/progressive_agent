//! Read pre-ledger member evidence once, before runtime activation.
use super::*;

impl Storage {
    pub(crate) fn legacy_member_usage(
        &self,
        session: Uuid,
        totals: &mut crate::budget::LegacyUsage,
    ) -> Result<(), RpcError> {
        // Tool runs own one usage per step; their final run usage repeats the
        // last step and must never be summed a second time. Legacy no-tool runs
        // represent one possible send even if they ended without a response.
        let mut statement = self
            .db
            .prepare(
                "SELECT step.usage_json FROM team_member_steps step
             JOIN team_member_runs run ON run.id=step.run_id
             JOIN teams team ON team.id=run.team_id WHERE team.root_session_id=?1
             UNION ALL
             SELECT run.usage_json FROM team_member_runs run
             JOIN teams team ON team.id=run.team_id WHERE team.root_session_id=?1 AND run.tools=0",
            )
            .map_err(storage_error)?;
        let rows = statement
            .query_map([session.to_string()], |row| row.get::<_, Option<String>>(0))
            .map_err(storage_error)?;
        for row in rows {
            let usage = row
                .map_err(storage_error)?
                .map(|s| serde_json::from_str::<Value>(&s))
                .transpose()
                .map_err(storage_error)?
                .unwrap_or(Value::Null);
            totals.observe(&usage);
        }
        Ok(())
    }
}
