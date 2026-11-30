//! Foreign source identities are resolved in the same DataDir without opening
//! their paths, creating scopes or changing the current Storage identity.
use super::*;
use crate::kb::SourceGrantBinding;

#[cfg(all(test, target_os = "linux"))]
#[path = "../../tests/unit/storage/kb_merge_workspace.rs"]
mod tests;

impl Storage {
    pub(crate) fn kb_merge_source_binding(&self, source: Uuid) -> KbResult<SourceGrantBinding> {
        self.check_healthy()?;
        if source.is_nil() || source == self.workspace_id {
            return Err(invalid(
                KbScope::Workspace,
                "source_workspace_id",
                "kb_merge_source_invalid",
                "source_workspace_id must identify another workspace",
            ));
        }
        let (scope,revision)=self.db.query_row(
            "SELECT k.scope_id,w.revision FROM workspaces w JOIN kb_scopes k ON k.workspace_id=w.id AND k.kind='workspace' WHERE w.id=?1",
            [source.to_string()],|r|Ok((uuid_column(r,0)?,r.get::<_,u64>(1)?)))
            .optional().map_err(storage_error)?.ok_or_else(||not_found(KbScope::Workspace,"source_workspace_id",
                "kb_merge_source_not_found","workspace KB source not found"))?;
        Ok(SourceGrantBinding {
            consumer_workspace_id: self.workspace_id,
            source_workspace_id: source,
            source_scope_id: scope,
            source_workspace_revision: revision,
        })
    }

    pub(super) fn kb_resolve_merge_source(
        &self,
        options: MergeSourceOptions,
    ) -> KbResult<(Uuid, Uuid)> {
        if options.scope != KbScope::Workspace {
            return Err(invalid(
                KbScope::Workspace,
                "source_scope",
                "kb_merge_scope_unsupported",
                "merge source must be a workspace",
            ));
        }
        match options.source_workspace_id {
            Some(source) => {
                let b = self.kb_merge_source_binding(source)?;
                Ok((b.source_workspace_id, b.source_scope_id))
            }
            None => Ok((self.workspace_id, self.kb_scope_id(KbScope::Workspace)?)),
        }
    }

    pub(crate) fn kb_merge_sources(&self, after: Option<Uuid>, limit: u64) -> KbResult<Value> {
        self.check_healthy()?;
        if !(1..=20).contains(&limit) || after.is_some_and(|id| id.is_nil()) {
            return Err(RpcError::invalid_params(
                "source catalog limit must be 1..20 and after a non-nil UUID",
            ));
        }
        let cursor = after.map(|id| id.to_string());
        let mut statement = self
            .db
            .prepare(
                "SELECT w.id,w.canonical_path,w.lifecycle,w.revision,k.scope_id,k.archived
            FROM workspaces w JOIN kb_scopes k ON k.workspace_id=w.id AND k.kind='workspace'
            WHERE w.id!=?1 AND (?2 IS NULL OR w.id>?2) ORDER BY w.id LIMIT ?3",
            )
            .map_err(storage_error)?;
        let mut rows = statement
            .query(params![self.workspace_id.to_string(), cursor, limit + 1])
            .map_err(storage_error)?;
        let mut values = Vec::new();
        while let Some(row) = rows.next().map_err(storage_error)? {
            let path: Vec<u8> = row.get(1).map_err(storage_error)?;
            let full = String::from_utf8_lossy(&path);
            let end = full.floor_char_boundary(full.len().min(1024));
            values.push(json!({"workspace_id":uuid_column(row,0).map_err(storage_error)?,
                "workspace_dir":&full[..end],"path_utf8":std::str::from_utf8(&path).is_ok(),"path_truncated":end<full.len(),
                "lifecycle":row.get::<_,String>(2).map_err(storage_error)?,"revision":row.get::<_,u64>(3).map_err(storage_error)?,
                "source_scope_id":uuid_column(row,4).map_err(storage_error)?,"kb_archived":row.get::<_,bool>(5).map_err(storage_error)?}));
        }
        let more = values.len() > limit as usize;
        values.truncate(limit as usize);
        let next = if more {
            values.last().map(|v| v["workspace_id"].clone())
        } else {
            None
        };
        Ok(
            json!({"current_workspace_id":self.workspace_id,"sources":values,"next_after":next,"limit":limit}),
        )
    }

    /// Caller holds the selected source read Grant for the complete transaction.
    pub(crate) fn kb_merge_source_items(
        &self,
        source: Uuid,
        offset: u64,
        limit: u64,
    ) -> KbResult<Value> {
        if !(1..=20).contains(&limit) || offset > i64::MAX as u64 {
            return Err(RpcError::invalid_params(
                "source items require limit 1..20 and a bounded offset",
            ));
        }
        let binding = self.kb_merge_source_binding(source)?;
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let scope = binding.source_scope_id.to_string();
        let total: u64 = tx
            .query_row(
                "SELECT count(*) FROM kb_items WHERE scope_id=?1 AND status='active' AND archived=0",
                [&scope],
                |r| r.get(0),
            )
            .map_err(storage_error)?;
        let mut q=tx.prepare("SELECT id,title,revision FROM kb_items WHERE scope_id=?1 AND status='active' AND archived=0 ORDER BY id LIMIT ?2 OFFSET ?3").map_err(storage_error)?;
        let rows = q
            .query_map(params![&scope, limit, offset], |r| {
                Ok((
                    uuid_column(r, 0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, u64>(2)?,
                ))
            })
            .map_err(storage_error)?;
        let mut items = Vec::new();
        for row in rows {
            let (id, title, revision) = row.map_err(storage_error)?;
            items.push(json!({"id":id,"title":title,"revision":revision,"status":"active"}));
        }
        drop(q);
        let next = offset.saturating_add(items.len() as u64);
        let response = json!({"source_workspace_id":source,"source_scope_id":binding.source_scope_id,
            "items":items,"total":total,"offset":offset,"limit":limit,"next_offset":if next<total{Some(next)}else{None}});
        if serde_json::to_vec(&response).map_err(storage_error)?.len() > 512 * 1024 {
            return Err(capacity(
                KbScope::Workspace,
                "items",
                "kb_merge_response_limit",
                "source metadata response exceeds supported size",
            ));
        }
        tx.commit().map_err(storage_error)?;
        Ok(response)
    }

    /// Record control state after a grant was revoked without assembling any
    /// source-bearing job details. The caller returns a minimal error.
    pub(crate) fn kb_merge_interrupt(
        &mut self,
        source: MergeSourceOptions,
        job: Uuid,
        actor: &str,
        code: &str,
    ) -> KbResult<()> {
        self.check_healthy()?;
        let (_, scope) = self.kb_resolve_merge_source(source)?;
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage_error)?;
        let row = merge_job(&tx, &scope.to_string(), job)?;
        if matches!(row.status.as_str(), "applying" | "partial") {
            merge_mark_partial_control(&tx, job, row.target_scope_id, actor, code)?;
        }
        tx.commit().map_err(storage_error)?;
        Ok(())
    }
}

pub(super) fn merge_source_require_active(conn: &Connection, scope: Uuid) -> KbResult<()> {
    let archived:bool=conn.query_row("SELECT k.archived OR w.lifecycle!='active' FROM kb_scopes k JOIN workspaces w ON w.id=k.workspace_id WHERE k.scope_id=?1",
        [scope.to_string()],|r|r.get(0)).map_err(storage_error)?;
    if archived {
        return Err(conflict(
            KbScope::Workspace,
            "scope",
            "kb_scope_archived",
            "archived knowledge base is read-only",
        ));
    }
    Ok(())
}

pub(super) fn merge_source_usage(
    conn: &Connection,
    scope: &str,
    limits: &KbLimits,
) -> KbResult<KbUsage> {
    let used = u64::try_from(usage_bytes(conn, scope).map_err(storage_error)?).unwrap_or_default();
    let limit = limits.max_total_bytes;
    Ok(KbUsage {
        used_bytes: used,
        limit_bytes: limit,
        percent: if limit == 0 {
            0.0
        } else {
            used as f64 * 100.0 / limit as f64
        },
        warning: (used as u128) * 100 >= (limit as u128) * 90,
        full: used >= limit,
    })
}
