use super::*;

impl Storage {
    /// One SQL page, including unused categories, without collecting the tree.
    /// The cursor is a position in the selected scope, never an access credential.
    pub(crate) fn kb_model_category_page(
        &self,
        scope: KbScope,
        after: Option<Uuid>,
        limit: u64,
    ) -> KbResult<Value> {
        if limit == 0 || limit > crate::kb::model_new::CATEGORY_PAGE_LIMIT {
            return Err(invalid(
                scope,
                "limit",
                "kb_limit_invalid",
                "category limit must be between 1 and 20",
            ));
        }
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let mut statement = self
            .db
            .prepare(
                "SELECT id,parent_id,name,depth,revision,created_at,updated_at
             FROM kb_categories WHERE scope_id=?1 AND (?2 IS NULL OR id>?2)
             ORDER BY id LIMIT ?3",
            )
            .map_err(storage_error)?;
        let mut categories = statement
            .query_map(
                params![scope_id, after.map(|id| id.to_string()), limit + 1],
                category_row,
            )
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        let has_more = categories.len() > limit as usize;
        categories.truncate(limit as usize);
        let next_after = has_more.then(|| categories.last().expect("nonempty page").id);
        let rows: Vec<Value> = categories.into_iter().map(|row| json!({
            "id":row.id,"parent_id":row.parent_id,"name":row.name,"depth":row.depth,"revision":row.revision
        })).collect();
        Ok(
            json!({"scope":scope.as_str(),"read_only":true,"after":after,"limit":limit,
            "next_after":next_after,"categories":rows}),
        )
    }
}
