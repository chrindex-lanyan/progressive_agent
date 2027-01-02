//! The durable tool intent/result ledger is the authority for per-run recall limits.
use super::*;
use crate::recall::{self, Request};

impl Storage {
    pub(crate) fn recall(
        &self,
        mut request: Request<'_>,
        call: Uuid,
        effective: Value,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<(Value, recall::Remaining), RpcError> {
        let (session, run, step, name) = (request.session, request.run, request.step, request.name);
        check()?;
        self.require_active(session)
            .map_err(|_| RpcError::new(CONFLICT, "recall_view_invalid"))?;
        if !self
            .find_run(run)
            .map_err(storage_error)?
            .is_some_and(|r| r.session_id == session && r.status == "active")
        {
            return Err(RpcError::new(CONFLICT, "recall_view_invalid"));
        }
        let guard = || check().map_err(|e| anyhow::anyhow!(e.message));
        let result = self.verified_journal_controlled(session, &guard);
        check()?;
        let history = result.map_err(storage_error)?;
        let intent = history
            .iter()
            .find(|e| {
                e.kind == "tool.intent"
                    && e.payload["call_id"] == json!(call)
                    && e.payload["run_id"] == json!(run)
                    && e.payload["step_id"] == json!(step)
                    && e.payload["plan"]["name"] == name
                    && e.payload["plan"]["arguments"] == request.args
            })
            .ok_or_else(|| RpcError::new(CONFLICT, "recall_admission_invalid"))?;
        let read = |reference: &AssetRef| {
            check()?;
            let result = self.read_asset_controlled(reference, &guard);
            check()?;
            result.map_err(storage_error)
        };
        let (calls, bytes, previous) = recall::previous(
            &read,
            &history,
            session,
            run,
            intent.seq.parse().map_err(storage_error)?,
        )?;
        if calls >= recall::MAX_CALLS || bytes >= recall::MAX_RUN_BYTES {
            return Err(RpcError::new(CONFLICT, "recall_budget_exceeded"));
        }
        // Leave room for bounded diagnostic outcomes in the remaining admitted
        // slots; quota refusal itself carries no historical evidence.
        let remaining =
            (recall::MAX_RUN_BYTES - bytes).saturating_sub((recall::MAX_CALLS - calls - 1) * 256);
        request.max_bytes = request.max_bytes.min(remaining).min(recall::MAX_RESULT);
        // Reserve and charge the same bytes. The serialized field replaces
        // the closing brace with a comma.
        let extra = if effective.is_null() {
            0
        } else {
            serde_json::to_vec(&json!({"effective":effective}))
                .map_err(storage_error)?
                .len()
                - 1
        };
        request.max_bytes = request.max_bytes.saturating_sub(extra);
        let (mut result, size) = recall::execute(&read, &history, request, &previous, check)?;
        if !effective.is_null() {
            result["effective"] = effective;
        }
        Ok((
            result,
            recall::Remaining {
                calls: recall::MAX_CALLS - calls - 1,
                bytes: recall::MAX_RUN_BYTES - bytes - size - extra,
            },
        ))
    }
}
