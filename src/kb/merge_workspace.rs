//! Manual cross-workspace KB reads; no model, history or filesystem authority.
use super::*;

pub const MERGE_SOURCES_CAPABILITY: &str = "kb.merge.sources";
pub const MERGE_SOURCE_ITEMS_CAPABILITY: &str = "kb.merge.source.items";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceGrantArgs {
    target: String,
    scopes: Vec<KbGrantScope>,
    source_workspace_id: Uuid,
    source_scope_id: Uuid,
    expected_source_revision: u64,
    operation_id: Uuid,
    confirm: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SourceCatalogArgs {
    #[serde(default)]
    pub(super) after: Option<Uuid>,
    #[serde(default = "default_limit")]
    pub(super) limit: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SourceItemsArgs {
    pub(super) source_workspace_id: Uuid,
    #[serde(default)]
    pub(super) offset: u64,
    #[serde(default = "default_limit")]
    pub(super) limit: u64,
}

impl KbService {
    /// Core performs this DB preflight before holding its client registry.
    pub(crate) fn prepare_source_grant(
        &self,
        params: Value,
    ) -> Result<(SourceGrantBinding, Uuid), RpcError> {
        let args: SourceGrantArgs = parse(params)?;
        if args.target != "workspace_kb"
            || args.scopes != [KbGrantScope::Read]
            || !args.confirm
            || args.operation_id.is_nil()
            || args.source_scope_id.is_nil()
        {
            return Err(RpcError::invalid_params(
                "workspace KB grants require read only, explicit source identity, confirmation and operation_id",
            ));
        }
        let binding = self
            .store()?
            .kb_merge_source_binding(args.source_workspace_id)?;
        if args.source_scope_id != binding.source_scope_id
            || args.expected_source_revision != binding.source_workspace_revision
        {
            return Err(conflict(
                KbScope::Workspace,
                "source_workspace_id",
                "kb_source_grant_stale",
                "source identity or revision changed; select and confirm again",
            ));
        }
        Ok((binding, args.operation_id))
    }

    /// Caller holds Core's live client registry; this operation does no DB I/O.
    pub(crate) fn issue_source_grant(
        &self,
        subject: &str,
        binding: SourceGrantBinding,
        operation: Uuid,
    ) -> Result<Value, RpcError> {
        let grant = self.grants.issue_source(subject, binding, operation)?;
        Ok(json!({"target":"workspace_kb","grants":[grant]}))
    }

    pub(super) fn with_merge_authorization<T>(
        &self,
        subject: &str,
        source: Option<Uuid>,
        global: Option<KbGrantScope>,
        work: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        self.with_merge_authorizations(subject, source, global.as_slice(), work)
    }

    pub(super) fn with_merge_authorizations<T>(
        &self,
        subject: &str,
        source: Option<Uuid>,
        global: &[KbGrantScope],
        work: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        // Only identity metadata is read before authority. Drop Storage before
        // taking Grants, preserving the established Grants -> Storage order.
        let binding = source
            .map(|id| self.store()?.kb_merge_source_binding(id))
            .transpose()?;
        self.grants
            .with_merge_authorizations(subject, binding.as_ref(), global, work)
    }
}
