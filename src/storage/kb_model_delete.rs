use super::*;

impl Storage {
    /// A single SQL statement gives a consistent bounded projection without
    /// loading the body, evidence excerpts, revisions or relation payloads.
    pub(crate) fn kb_model_delete_preview(
        &self,
        scope: KbScope,
        id: Uuid,
        expected_revision: u64,
    ) -> KbResult<Value> {
        self.check_healthy()?;
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let row = self
            .db
            .query_row(
            "SELECT substr(i.title,1,128),length(i.title)>128,i.revision,
                (SELECT COUNT(*) FROM kb_evidence e WHERE e.scope_id=i.scope_id AND e.item_id=i.id),
                (SELECT COUNT(*) FROM kb_relations r WHERE r.scope_id=i.scope_id AND (r.from_item_id=i.id OR r.to_item_id=i.id)),
                (SELECT COUNT(DISTINCT CASE WHEN r.from_item_id=i.id THEN r.to_item_id ELSE r.from_item_id END)
                 FROM kb_relations r WHERE r.scope_id=i.scope_id AND (r.from_item_id=i.id OR r.to_item_id=i.id))
             FROM kb_items i WHERE i.scope_id=?1 AND i.id=?2 AND i.status='active' AND i.archived=0",
                params![scope_id, id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, u64>(2)?,
                        row.get::<_, u64>(3)?,
                        row.get::<_, u64>(4)?,
                        row.get::<_, u64>(5)?,
                    ))
                },
            )
            .optional()
            .map_err(storage_error)?
            .ok_or_else(|| not_found(scope, "id", "kb_item_not_found", "item not found"))?;
        if row.2 != expected_revision {
            return Err(revision_mismatch(scope, row.2));
        }
        Ok(
            json!({"scope":scope.as_str(),"id":id,"revision":row.2,"title":row.0,"title_truncated":row.1,
            "evidence_count":row.3,"relation_count":row.4,"affected_endpoints":row.5}),
        )
    }

    pub(crate) fn kb_delete_model_item(
        &mut self,
        scope: KbScope,
        id: Uuid,
        expected_revision: u64,
        actor: &str,
        limits: &KbLimits,
        operation: &KbOperation,
    ) -> KbResult<Value> {
        self.kb_delete_item_with_policy(
            scope,
            id,
            expected_revision,
            actor,
            limits,
            Some(operation),
            true,
        )
    }
}
