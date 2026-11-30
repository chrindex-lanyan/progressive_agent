//! Main-model workspace category discovery and new-item proposal entry point.
use super::*;
pub(crate) const CATEGORY_PAGE_LIMIT: u64 = 20;
impl KbService {
    pub(crate) fn model_category_list(
        &self,
        session: Uuid,
        params: Value,
    ) -> Result<Value, RpcError> {
        let _subject = model_subject(session);
        model_read::category(&*self.store()?, KbScope::Workspace, params)
    }
    pub(crate) fn model_proposal_create_new(
        &self,
        session: Uuid,
        operation_id: Uuid,
        params: Value,
    ) -> Result<Value, RpcError> {
        let prepared = model_proposal::new_item(KbScope::Workspace, session, operation_id, params)?;
        let mut store = self.store()?;
        store.require_workspace_active()?;
        model_proposal::save(
            &mut store,
            KbScope::Workspace,
            session,
            &self.limits,
            prepared,
        )
    }
}
