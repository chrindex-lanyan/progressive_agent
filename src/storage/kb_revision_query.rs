//! Explicit retained history. Metadata queries never load changed_json bodies.
use super::*;
use crate::kb::RevisionQueryArgs;

impl Storage {
    pub(crate) fn kb_revision_query(
        &self,
        args: RevisionQueryArgs,
        retention_limit: usize,
    ) -> KbResult<Value> {
        self.check_healthy()?;
        let scope = args.scope;
        let (offset, limit) = args.page()?;
        if args.item_id.is_nil() {
            return Err(invalid(
                scope,
                "item_id",
                "kb_item_id_invalid",
                "item id must not be nil",
            ));
        }
        if args
            .expected_item_revision
            .is_some_and(|revision| revision == 0 || revision > i64::MAX as u64)
            || (offset > 0 && args.expected_item_revision.is_none())
        {
            return Err(invalid(
                scope,
                "expected_item_revision",
                "kb_revision_query_invalid",
                "continuation requires a valid item revision",
            ));
        }
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let revision: u64 = tx
            .query_row(
                "SELECT revision FROM kb_items WHERE scope_id=?1 AND id=?2",
                params![scope_id, args.item_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?
            .ok_or_else(|| not_found(scope, "item_id", "kb_item_not_found", "item not found"))?;
        if args
            .expected_item_revision
            .is_some_and(|expected| expected != revision)
        {
            return Err(conflict(
                scope,
                "expected_item_revision",
                "kb_revision_query_changed",
                "item changed; restart the revision query",
            ));
        }
        let (total, oldest_seq, newest_seq): (u64, Option<u64>, Option<u64>) = tx.query_row(
            "SELECT COUNT(*),MIN(seq),MAX(seq) FROM kb_revisions WHERE scope_id=?1 AND item_id=?2",
            params![scope_id, args.item_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).map_err(storage_error)?;
        let revisions = {
            let mut stmt = tx.prepare(
                "SELECT id,item_id,seq,change_summary,confidence_before,confidence_after,actor,created_at
                 FROM kb_revisions WHERE scope_id=?1 AND item_id=?2 ORDER BY seq DESC,id DESC LIMIT ?3 OFFSET ?4"
            ).map_err(storage_error)?;
            stmt.query_map(params![scope_id, args.item_id.to_string(), limit as i64, offset as i64], |row| {
                Ok(json!({"id":uuid_column(row,0)?,"item_id":uuid_column(row,1)?,"seq":row.get::<_,u64>(2)?,
                    "change_summary":row.get::<_,String>(3)?,"confidence_before":row.get::<_,f64>(4)?,
                    "confidence_after":row.get::<_,f64>(5)?,"actor":row.get::<_,String>(6)?,
                    "created_at":row.get::<_,String>(7)?}))
            }).map_err(storage_error)?.collect::<rusqlite::Result<Vec<_>>>().map_err(storage_error)?
        };
        let complete_from_creation =
            total == revision && oldest_seq == Some(1) && newest_seq == Some(revision);
        tx.commit().map_err(storage_error)?;
        Ok(
            json!({"scope":scope.as_str(),"item_id":args.item_id,"item_revision":revision,
            "offset":offset,"limit":limit,"total":total,"revisions":revisions,
            "retention":{"configured_limit":retention_limit,"oldest_seq":oldest_seq,
                "newest_seq":newest_seq,"complete_from_creation":complete_from_creation},
            "projection":"revision_metadata","consistency":"item_revision"}),
        )
    }
}
