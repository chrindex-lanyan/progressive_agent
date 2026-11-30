//! Main-model deletion after Runtime human approval; global authorization lives in model_global.
//! No client scope, subject or approval token is accepted here.

use super::*;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DeleteArgs {
    id: Uuid,
    expected_revision: u64,
    reason: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ModelDeletePlan {
    pub(crate) arguments: Value,
    pub(crate) impact: Value,
}

fn arguments(scope: KbScope, params: Value) -> Result<DeleteArgs, RpcError> {
    reject_model_overrides(&params)?;
    let mut args: DeleteArgs = parse(params)?;
    if args.id.is_nil() {
        return Err(invalid(
            scope,
            "id",
            "kb_item_id_invalid",
            "item id must be a non-nil UUID",
        ));
    }
    if args.expected_revision == 0 || args.expected_revision > i64::MAX as u64 {
        return Err(invalid(
            scope,
            "expected_revision",
            "kb_revision_invalid",
            "revision must be a positive SQLite integer",
        ));
    }
    args.reason = normalize_proposal_reason(&args.reason, scope)?;
    Ok(args)
}

pub(super) fn prepare(
    store: &Storage,
    scope: KbScope,
    params: Value,
) -> Result<ModelDeletePlan, RpcError> {
    let args = arguments(scope, params)?;
    let impact = store.kb_model_delete_preview(scope, args.id, args.expected_revision)?;
    Ok(ModelDeletePlan {
        arguments: serde_json::to_value(args).map_err(|_| internal())?,
        impact,
    })
}

pub(super) fn execute(
    store: &mut Storage,
    scope: KbScope,
    session: Uuid,
    operation_id: Uuid,
    params: Value,
    limits: &KbLimits,
) -> Result<Value, RpcError> {
    let args = arguments(scope, params)?;
    if operation_id.is_nil() {
        return Err(invalid(
            scope,
            "operation_id",
            "kb_operation_invalid",
            "operation id must be a non-nil UUID",
        ));
    }
    let subject = model_subject(session);
    let method = if scope == KbScope::Global {
        "kb.global.item.delete"
    } else {
        "kb.model.item.delete"
    };
    // Keep the workspace operation's original digest bytes and type unchanged.
    let mut semantics = json!({"method":method,"subject":subject,"args":args});
    if scope == KbScope::Global {
        semantics["scope"] = json!("global");
    }
    let operation = KbOperation {
        id: operation_id,
        kind: method,
        digest: canonical_digest(&semantics)?,
    };
    store.kb_delete_model_item(
        scope,
        args.id,
        args.expected_revision,
        &subject,
        limits,
        &operation,
    )
}

impl KbService {
    /// Bounded workspace impact frozen into the human approval plan.
    pub(crate) fn model_item_delete_prepare(
        &self,
        _session: Uuid,
        params: Value,
    ) -> Result<ModelDeletePlan, RpcError> {
        let store = self.store()?;
        prepare(&store, KbScope::Workspace, params)
    }

    /// Called only after Runtime's hard-ask gate; global calls use model_global.
    pub(crate) fn model_item_delete(
        &self,
        session: Uuid,
        operation_id: Uuid,
        params: Value,
    ) -> Result<Value, RpcError> {
        let mut store = self.store()?;
        execute(
            &mut store,
            KbScope::Workspace,
            session,
            operation_id,
            params,
            &self.limits,
        )
    }
}
