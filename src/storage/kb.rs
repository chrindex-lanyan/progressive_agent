//! KB SQL persistence.
//!
//! Every method resolves the immutable scope_id first and filters all reads and
//! writes by it. Writes run in one SQLite transaction and check capacity from
//! the final logical payload, so a failed insert cannot leave a partial item.
//! Derived FTS rows are maintained in the same transaction; the index metadata
//! lets startup rebuild the index without touching business rows.
//!
//! Logical capacity (see design 13.1, appendix D of the R4 study):
//! item title/body/process/structure/relation_summary + related labels + that
//! item's evidence locator/excerpt + retained revision summaries/payloads, plus
//! relation notes, tag names and category names. Physical SQLite pages/WAL/FTS
//! frames are deliberately excluded. Byte counts use CAST(... AS BLOB) so
//! multi-byte UTF-8 text is charged by encoded size, not character count.

use super::*;
use crate::kb::{
    ItemCreateArgs, ItemUpdateArgs, KB_INDEX_SCHEMA_VERSION, KbAudit, KbAuditDetail, KbCategory,
    KbChangeProposal, KbCounts, KbDirection, KbEvidence, KbEvidenceKind, KbGraphNode, KbItemDetail,
    KbItemStatus, KbItemSummary, KbLimits, KbModelItem, KbOperation, KbProposalCandidate,
    KbProposalStatus, KbRelation, KbRelationGraph, KbRelationType, KbRevision, KbScope,
    KbSearchHit, KbSearchPage, KbSummary, KbTag, KbThreeElementsSummary, KbUsage,
    MAX_MERGE_JOBS_PER_SOURCE, MAX_MERGE_PLAN_ITEMS, MAX_MERGE_PLAN_MAPPINGS, MAX_MERGE_PLAN_UNITS,
    MAX_TEXT_BYTES, MAX_TITLE_BYTES, MAX_TRAVERSAL_EDGES, MAX_TRAVERSAL_NODES, MergeSourceOptions,
    MergeUpdateOptions, NewEvidence, RelationCreateArgs, canonical_digest, capacity,
    check_active_elements, check_confidence, check_text, conflict, internal, invalid,
    merge_schema_sql, name_key, normalize_candidate, normalize_labels, normalize_name,
    normalize_tag_ids, not_found, proposal_base_mismatch, proposal_conflict, proposal_not_pending,
    schema_sql,
};
use crate::kb_export::KbExportSnapshot;
use crate::wire;
use rusqlite::{Transaction, params_from_iter, types::Value as SqlValue};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

type KbResult<T> = std::result::Result<T, RpcError>;
#[path = "kb_evidence_links.rs"]
mod evidence_links;
#[path = "kb_model_collections.rs"]
mod model_collections;
#[cfg(test)]
#[path = "kb_model_delete.rs"]
mod model_delete;
#[path = "kb_model_new.rs"]
mod model_new;
#[path = "kb_organization.rs"]
mod organization;

#[path = "kb_merge_candidate_apply.rs"]
mod merge_candidate_apply;
#[path = "kb_merge_candidate_edits.rs"]
mod merge_candidate_edits;
#[path = "kb_merge_candidate_plan.rs"]
mod merge_candidate_plan;
#[path = "kb_merge_candidate_review.rs"]
mod merge_candidate_review;
#[path = "kb_merge_candidates.rs"]
mod merge_candidates;

#[path = "kb_read_summary.rs"]
mod read_summary;
#[path = "kb_relation_graph.rs"]
mod relation_graph;
#[path = "kb_relation_query.rs"]
mod relation_query;
#[path = "kb_revision_detail.rs"]
mod revision_detail;
#[path = "kb_revision_query.rs"]
mod revision_query;

#[path = "kb_ledger.rs"]
mod ledger;
#[path = "kb_quota.rs"]
pub(super) mod quota;

impl Storage {
    /// Applies the complete KB schema. Idempotent; the Lead calls the same SQL
    /// from the v5 migration (with v6 as the current database schema), while
    /// KbService::new keeps old stores usable.
    pub(crate) fn kb_ensure_schema(&mut self) -> KbResult<()> {
        self.check_healthy()?;
        let result = (|| -> KbResult<()> {
            let tx = self.db.transaction().map_err(storage_error)?;
            tx.execute_batch(schema_sql()).map_err(storage_error)?;
            tx.execute_batch(merge_schema_sql())
                .map_err(storage_error)?;
            quota::install(&tx).map_err(storage_error)?;
            tx.execute(
                "INSERT INTO kb_index_meta(k,v) VALUES ('tokenizer','trigram')
                 ON CONFLICT(k) DO NOTHING",
                [],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(())
        })();
        self.business_result(result)
    }

    /// Ensures the current workspace scope row exists and returns its id.
    pub(crate) fn kb_ensure_scope(&mut self, scope: KbScope) -> KbResult<Uuid> {
        self.check_healthy()?;
        if let Some(existing) = self.kb_scope_id_optional(scope)? {
            return Ok(existing);
        }
        let id = Uuid::new_v4();
        let workspace_id = match scope {
            KbScope::Workspace => Some(self.workspace_id.to_string()),
            KbScope::Global => None,
        };
        let result =
            (|| -> KbResult<()> {
                let tx = self.db.transaction().map_err(storage_error)?;
                tx.execute(
                "INSERT INTO kb_scopes(scope_id,kind,workspace_id,created_at) VALUES (?1,?2,?3,?4)",
                params![id.to_string(), scope.as_str(), workspace_id, now_timestamp()],
            )
            .map_err(storage_error)?;
                tx.commit().map_err(storage_error)?;
                Ok(())
            })();
        self.business_result(result)?;
        Ok(id)
    }

    /// Apply the same retention as a normal write to the two scopes opened by the service.
    pub(crate) fn kb_prune_open_ledgers(&mut self, scopes: [Uuid; 2]) -> KbResult<()> {
        self.check_healthy()?;
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            for scope in scopes {
                let id = scope.to_string();
                if !scope_readonly(&tx, &id)? {
                    ledger::prune_audits(&tx, &id)?;
                    ledger::prune_operations(&tx, &id)?;
                }
            }
            tx.commit().map_err(storage_error)
        })();
        self.business_result(result)
    }

    pub(crate) fn kb_scope_id(&self, scope: KbScope) -> KbResult<Uuid> {
        self.kb_scope_id_optional(scope)?.ok_or_else(internal)
    }

    fn kb_scope_id_optional(&self, scope: KbScope) -> KbResult<Option<Uuid>> {
        let row = match scope {
            KbScope::Workspace => self.db.query_row(
                "SELECT scope_id FROM kb_scopes WHERE kind='workspace' AND workspace_id=?1",
                [self.workspace_id.to_string()],
                |row| uuid_column(row, 0),
            ),
            KbScope::Global => self.db.query_row(
                "SELECT scope_id FROM kb_scopes WHERE kind='global'",
                [],
                |row| uuid_column(row, 0),
            ),
        }
        .optional()
        .map_err(storage_error)?;
        Ok(row)
    }

    fn kb_scope_archived(&self, scope: KbScope) -> KbResult<bool> {
        let scope_id = self.kb_scope_id(scope)?;
        scope_readonly(&self.db, &scope_id.to_string())
    }

    fn kb_require_writable(&self, scope: KbScope) -> KbResult<()> {
        if self.kb_scope_archived(scope)? {
            return Err(conflict(
                scope,
                "scope",
                "kb_scope_archived",
                "archived knowledge base is read-only",
            ));
        }
        Ok(())
    }

    /// Rebuilds the derived FTS table when its per-scope schema version changed.
    pub(crate) fn kb_refresh_index(&mut self, scope: KbScope) -> KbResult<()> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let key = format!("scope:{scope_id}");
        let expected = KB_INDEX_SCHEMA_VERSION.to_string();
        let current: Option<String> = self
            .db
            .query_row("SELECT v FROM kb_index_meta WHERE k=?1", [&key], |row| {
                row.get(0)
            })
            .optional()
            .map_err(storage_error)?;
        let tokenizer: Option<String> = self
            .db
            .query_row(
                "SELECT v FROM kb_index_meta WHERE k='tokenizer'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        if current.as_deref() == Some(expected.as_str()) && tokenizer.as_deref() == Some("trigram")
        {
            return Ok(());
        }
        let result = (|| -> KbResult<()> {
            let tx = self.db.transaction().map_err(storage_error)?;
            let rows: Vec<(String, String, String, String, String, String)> = {
                let mut statement = tx
                    .prepare(
                        "SELECT id,title,body,process,structure,relation_summary
                         FROM kb_items WHERE scope_id=?1 AND status='active'",
                    )
                    .map_err(storage_error)?;
                statement
                    .query_map([scope_id.clone()], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, String>(5)?,
                        ))
                    })
                    .map_err(storage_error)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(storage_error)?
            };
            tx.execute(
                "DELETE FROM kb_fts WHERE item_id IN (SELECT id FROM kb_items WHERE scope_id=?1)",
                [scope_id.clone()],
            )
            .map_err(storage_error)?;
            for (id, title, body, process, structure, relation_summary) in &rows {
                tx.execute(
                    "INSERT INTO kb_fts(item_id,title,body,process,structure,relation_summary)
                     VALUES (?1,?2,?3,?4,?5,?6)",
                    params![id, title, body, process, structure, relation_summary],
                )
                .map_err(storage_error)?;
            }
            tx.execute(
                "INSERT INTO kb_index_meta(k,v) VALUES (?1,?2)
                 ON CONFLICT(k) DO UPDATE SET v=excluded.v",
                params![key, expected],
            )
            .map_err(storage_error)?;
            tx.execute(
                "INSERT INTO kb_index_meta(k,v) VALUES ('tokenizer','trigram')
                 ON CONFLICT(k) DO UPDATE SET v=excluded.v",
                [],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(())
        })();
        self.business_result(result)
    }

    /// Explicit index rebuild (tests/diagnostics). Never exposed as a fake UI
    /// button; startup uses kb_refresh_index automatically.
    #[cfg(test)]
    pub(crate) fn kb_rebuild_index(&mut self, scope: KbScope) -> KbResult<()> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let result = (|| -> KbResult<()> {
            let tx = self.db.transaction().map_err(storage_error)?;
            tx.execute(
                "DELETE FROM kb_index_meta WHERE k=?1",
                [format!("scope:{scope_id}")],
            )
            .map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(())
        })();
        self.business_result(result)?;
        self.kb_refresh_index(scope)
    }

    pub(crate) fn kb_summary(&self, scope: KbScope, limits: &KbLimits) -> KbResult<KbSummary> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let usage = merge_source_usage(&self.db, &scope_id, limits)?;
        let counts = counts(&self.db, &scope_id).map_err(storage_error)?;
        let archived = self.kb_scope_archived(scope)?;
        Ok(KbSummary {
            counts,
            usage,
            archived,
        })
    }

    /// Archive the workspace KB. The operation replay, current state, busy
    /// admission, state update, audit and recorded response all run in one
    /// IMMEDIATE transaction. Global scope never reaches this method through
    /// the RPC layer, but is rejected here too as defense in depth.
    pub(crate) fn kb_archive_scope(
        &mut self,
        scope: KbScope,
        actor: &str,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        self.kb_set_scope_archived(scope, true, actor, operation)
    }

    pub(crate) fn kb_restore_scope(
        &mut self,
        scope: KbScope,
        actor: &str,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        self.kb_set_scope_archived(scope, false, actor, operation)
    }

    fn kb_set_scope_archived(
        &mut self,
        scope: KbScope,
        archived: bool,
        actor: &str,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        self.require_workspace_active()?;
        if scope != KbScope::Workspace {
            return Err(conflict(
                scope,
                "scope",
                "kb_scope_denied",
                "archive is limited to workspace scope",
            ));
        }
        let scope_id = self.kb_scope_id(scope)?;
        let scope_text = scope_id.to_string();
        let workspace_id = self.workspace_id;
        // Restore must also work when an archived library is already over its
        // quota; otherwise its existing read-only restriction prevents repair.
        self.kb_write_repair(|tx| {
            // Replay is always first: a recorded operation returns its exact
            // response even when the workspace is now busy or already changed.
            if let Some(stored) = operation_check(tx, scope, &scope_text, operation)? {
                return Ok(stored);
            }
            let currently_archived = scope_archived_tx(tx, &scope_text)?;
            let changed = currently_archived != archived;
            let response = json!({
                "scope": "workspace",
                "archived": archived,
                "changed": changed,
                "operation_id": operation.map(|operation| operation.id.to_string()),
            });
            if changed {
                let busy = kb_scope_busy(tx, workspace_id, &scope_text)?;
                if busy.get("busy").and_then(Value::as_bool).unwrap_or(true) {
                    return Err(kb_scope_busy_error(&busy));
                }
                tx.execute(
                    "UPDATE kb_scopes SET archived=?1 WHERE scope_id=?2",
                    params![if archived { 1 } else { 0 }, &scope_text],
                )
                .map_err(storage_error)?;
                audit(
                    tx,
                    scope,
                    operation,
                    &scope_text,
                    None,
                    if archived {
                        "scope.archive"
                    } else {
                        "scope.restore"
                    },
                    actor,
                    &json!({"archived": archived, "changed": changed}),
                )?;
            }
            record_operation(tx, operation, &scope_text, &response)?;
            Ok(response)
        })
    }

    // ------------------------------------------------------------------
    // Categories
    // ------------------------------------------------------------------

    pub(crate) fn kb_list_categories(&self, scope: KbScope) -> KbResult<Vec<KbCategory>> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let mut statement = self
            .db
            .prepare(
                "SELECT id,parent_id,name,depth,revision,created_at,updated_at
                 FROM kb_categories WHERE scope_id=?1
                 ORDER BY depth, name_key, id",
            )
            .map_err(storage_error)?;
        let rows = statement
            .query_map([scope_id], category_row)
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        Ok(rows)
    }

    pub(crate) fn kb_create_category(
        &mut self,
        scope: KbScope,
        parent_id: Option<Uuid>,
        name: &str,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let name = normalize_name(name, scope, "name")?;
        let key = name_key(&name);
        let scope_id_for_closure = scope_id.clone();
        self.kb_write(move |tx| {
            if let Some(stored) = operation_check(tx, scope, &scope_id_for_closure, operation)? {
                return Ok(stored);
            }
            let before = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            let depth = match parent_id {
                Some(parent_id) => {
                    let parent = require_category(tx, &scope_id_for_closure, parent_id, scope)?;
                    if parent.depth >= 3 {
                        return Err(invalid(
                            scope,
                            "parent_id",
                            "kb_category_depth",
                            "category tree depth is limited to 3",
                        ));
                    }
                    parent.depth + 1
                }
                None => 1,
            };
            let duplicate: Option<String> = tx
                .query_row(
                    "SELECT id FROM kb_categories
                     WHERE scope_id=?1 AND name_key=?2 AND parent_id IS ?3",
                    params![
                        scope_id_for_closure,
                        key,
                        parent_id.map(|value| value.to_string())
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            if duplicate.is_some() {
                return Err(conflict(
                    scope,
                    "name",
                    "kb_category_exists",
                    "category name already exists under this parent",
                ));
            }
            let id = Uuid::new_v4();
            let now = now_timestamp();
            tx.execute(
                "INSERT INTO kb_categories(id,scope_id,parent_id,name,name_key,depth,revision,created_at,updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,1,?7,?7)",
                params![
                    id.to_string(),
                    scope_id_for_closure,
                    parent_id.map(|value| value.to_string()),
                    name,
                    key,
                    i64::from(depth),
                    now
                ],
            )
            .map_err(storage_error)?;
            let category = require_category(tx, &scope_id_for_closure, id, scope)?;
            let after = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            enforce_total_growth(before, after, limits, scope)?;
            let response = json!({"scope": scope.as_str(), "category": category});
            audit(
                tx,
                scope,
                operation,
                &scope_id_for_closure,
                None,
                "category.create",
                actor,
                &json!({"category_id": id, "revision": category.revision}),
            )?;
            record_operation(tx, operation, &scope_id_for_closure, &response)?;
            Ok(response)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kb_rename_category(
        &mut self,
        scope: KbScope,
        id: Uuid,
        name: &str,
        expected_revision: u64,
        actor: &str,
        limits: &KbLimits,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let name = normalize_name(name, scope, "name")?;
        let key = name_key(&name);
        self.kb_write(move |tx| {
            let current = require_category(tx, &scope_id, id, scope)?;
            if current.revision != expected_revision {
                return Err(revision_mismatch(scope, current.revision));
            }
            let before = usage_bytes(tx, &scope_id).map_err(storage_error)?;
            let duplicate: Option<String> = tx
                .query_row(
                    "SELECT id FROM kb_categories
                     WHERE scope_id=?1 AND name_key=?2 AND parent_id IS ?3 AND id<>?4",
                    params![
                        scope_id,
                        key,
                        current.parent_id.map(|value| value.to_string()),
                        id.to_string()
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            if duplicate.is_some() {
                return Err(conflict(
                    scope,
                    "name",
                    "kb_category_exists",
                    "category name already exists under this parent",
                ));
            }
            tx.execute(
                "UPDATE kb_categories SET name=?1,name_key=?2,revision=revision+1,updated_at=?3
                 WHERE id=?4 AND scope_id=?5 AND revision=?6",
                params![
                    name,
                    key,
                    now_timestamp(),
                    id.to_string(),
                    scope_id,
                    expected_revision as i64
                ],
            )
            .map_err(storage_error)?;
            let category = require_category(tx, &scope_id, id, scope)?;
            let after = usage_bytes(tx, &scope_id).map_err(storage_error)?;
            enforce_total_growth(before, after, limits, scope)?;
            audit(
                tx,
                scope,
                None,
                &scope_id,
                None,
                "category.rename",
                actor,
                &json!({"category_id": id, "revision": category.revision}),
            )?;
            Ok(json!({"scope": scope.as_str(), "category": category}))
        })
    }

    pub(crate) fn kb_move_category(
        &mut self,
        scope: KbScope,
        id: Uuid,
        parent_id: Option<Uuid>,
        expected_revision: u64,
        actor: &str,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        self.kb_write(move |tx| {
            let current = require_category(tx, &scope_id, id, scope)?;
            if current.revision != expected_revision {
                return Err(revision_mismatch(scope, current.revision));
            }
            if parent_id == Some(id) {
                return Err(invalid(
                    scope,
                    "parent_id",
                    "kb_category_cycle",
                    "a category cannot be its own parent",
                ));
            }
            let new_depth = match parent_id {
                Some(parent_id) => {
                    let parent = require_category(tx, &scope_id, parent_id, scope)?;
                    let is_descendant: i64 = tx
                        .query_row(
                            "WITH RECURSIVE subtree(id) AS (
                                SELECT id FROM kb_categories WHERE id=?1 AND scope_id=?2
                                UNION
                                SELECT c.id FROM kb_categories c
                                  JOIN subtree s ON c.parent_id=s.id
                                 WHERE c.scope_id=?2
                             )
                             SELECT EXISTS(SELECT 1 FROM subtree WHERE id=?3)",
                            params![id.to_string(), scope_id, parent_id.to_string()],
                            |row| row.get(0),
                        )
                        .map_err(storage_error)?;
                    if is_descendant != 0 {
                        return Err(conflict(
                            scope,
                            "parent_id",
                            "kb_category_cycle",
                            "moving a category below its own subtree would create a cycle",
                        ));
                    }
                    parent.depth + 1
                }
                None => 1,
            };
            let max_depth: i64 = tx
                .query_row(
                    "WITH RECURSIVE subtree(id,depth) AS (
                        SELECT id,depth FROM kb_categories WHERE id=?1 AND scope_id=?2
                        UNION
                        SELECT c.id,c.depth FROM kb_categories c
                          JOIN subtree s ON c.parent_id=s.id
                         WHERE c.scope_id=?2
                     )
                     SELECT COALESCE(MAX(depth),0) FROM subtree",
                    params![id.to_string(), scope_id],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            let delta = i64::from(new_depth) - i64::from(current.depth);
            if max_depth + delta > 3 {
                return Err(invalid(
                    scope,
                    "parent_id",
                    "kb_category_depth",
                    "moving the category would exceed the depth limit",
                ));
            }
            let duplicate: Option<String> = tx
                .query_row(
                    "SELECT id FROM kb_categories
                     WHERE scope_id=?1 AND name_key=?2 AND parent_id IS ?3 AND id<>?4",
                    params![
                        scope_id,
                        name_key(&current.name),
                        parent_id.map(|value| value.to_string()),
                        id.to_string()
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            if duplicate.is_some() {
                return Err(conflict(
                    scope,
                    "name",
                    "kb_category_exists",
                    "category name already exists under this parent",
                ));
            }
            let now = now_timestamp();
            tx.execute(
                "UPDATE kb_categories SET parent_id=?1,depth=?2,revision=revision+1,updated_at=?3
                 WHERE id=?4 AND scope_id=?5 AND revision=?6",
                params![
                    parent_id.map(|value| value.to_string()),
                    i64::from(new_depth),
                    now,
                    id.to_string(),
                    scope_id,
                    expected_revision as i64
                ],
            )
            .map_err(storage_error)?;
            tx.execute(
                "WITH RECURSIVE subtree(id) AS (
                    SELECT id FROM kb_categories WHERE id=?1 AND scope_id=?2
                    UNION
                    SELECT c.id FROM kb_categories c
                      JOIN subtree s ON c.parent_id=s.id
                     WHERE c.scope_id=?2
                 )
                 UPDATE kb_categories
                    SET depth = depth + ?3, revision = revision + 1, updated_at = ?4
                  WHERE scope_id=?2 AND id IN (SELECT id FROM subtree) AND id<>?1",
                params![id.to_string(), scope_id, delta, now],
            )
            .map_err(storage_error)?;
            let category = require_category(tx, &scope_id, id, scope)?;
            audit(
                tx,
                scope,
                None,
                &scope_id,
                None,
                "category.move",
                actor,
                &json!({"category_id": id, "revision": category.revision}),
            )?;
            Ok(json!({"scope": scope.as_str(), "category": category}))
        })
    }

    // ------------------------------------------------------------------
    // Tags
    // ------------------------------------------------------------------

    pub(crate) fn kb_list_tags(&self, scope: KbScope) -> KbResult<Vec<KbTag>> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let mut statement = self
            .db
            .prepare(
                "SELECT id,name,revision,created_at FROM kb_tags
                 WHERE scope_id=?1 ORDER BY name_key,id",
            )
            .map_err(storage_error)?;
        let rows = statement
            .query_map([scope_id], tag_row)
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        Ok(rows)
    }

    pub(crate) fn kb_create_tag(
        &mut self,
        scope: KbScope,
        name: &str,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let name = normalize_name(name, scope, "name")?;
        let key = name_key(&name);
        let scope_id_for_closure = scope_id.clone();
        self.kb_write(move |tx| {
            if let Some(stored) = operation_check(tx, scope, &scope_id_for_closure, operation)? {
                return Ok(stored);
            }
            let before = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            let duplicate: Option<String> = tx
                .query_row(
                    "SELECT id FROM kb_tags WHERE scope_id=?1 AND name_key=?2",
                    params![scope_id_for_closure, key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            if duplicate.is_some() {
                return Err(conflict(
                    scope,
                    "name",
                    "kb_tag_exists",
                    "tag name already exists in this scope",
                ));
            }
            let id = Uuid::new_v4();
            tx.execute(
                "INSERT INTO kb_tags(id,scope_id,name,name_key,revision,created_at)
                 VALUES (?1,?2,?3,?4,1,?5)",
                params![
                    id.to_string(),
                    scope_id_for_closure,
                    name,
                    key,
                    now_timestamp()
                ],
            )
            .map_err(storage_error)?;
            let tag = require_tag(tx, &scope_id_for_closure, id, scope)?;
            let after = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            enforce_total_growth(before, after, limits, scope)?;
            let response = json!({"scope": scope.as_str(), "tag": tag});
            audit(
                tx,
                scope,
                operation,
                &scope_id_for_closure,
                None,
                "tag.create",
                actor,
                &json!({"tag_id": id, "revision": tag.revision}),
            )?;
            record_operation(tx, operation, &scope_id_for_closure, &response)?;
            Ok(response)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kb_rename_tag(
        &mut self,
        scope: KbScope,
        id: Uuid,
        name: &str,
        expected_revision: u64,
        actor: &str,
        limits: &KbLimits,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let name = normalize_name(name, scope, "name")?;
        let key = name_key(&name);
        let scope_id_for_closure = scope_id.clone();
        self.kb_write(move |tx| {
            let current = require_tag(tx, &scope_id_for_closure, id, scope)?;
            if current.revision != expected_revision {
                return Err(revision_mismatch(scope, current.revision));
            }
            let before = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            let duplicate: Option<String> = tx
                .query_row(
                    "SELECT id FROM kb_tags WHERE scope_id=?1 AND name_key=?2 AND id<>?3",
                    params![scope_id_for_closure, key, id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            if duplicate.is_some() {
                return Err(conflict(
                    scope,
                    "name",
                    "kb_tag_exists",
                    "tag name already exists in this scope",
                ));
            }
            tx.execute(
                "UPDATE kb_tags SET name=?1,name_key=?2,revision=revision+1
                 WHERE id=?3 AND scope_id=?4 AND revision=?5",
                params![
                    name,
                    key,
                    id.to_string(),
                    scope_id_for_closure,
                    expected_revision as i64
                ],
            )
            .map_err(storage_error)?;
            let tag = require_tag(tx, &scope_id_for_closure, id, scope)?;
            let after = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            enforce_total_growth(before, after, limits, scope)?;
            audit(
                tx,
                scope,
                None,
                &scope_id_for_closure,
                None,
                "tag.rename",
                actor,
                &json!({"tag_id": id, "revision": tag.revision}),
            )?;
            Ok(json!({"scope": scope.as_str(), "tag": tag}))
        })
    }

    pub(crate) fn kb_delete_tag(
        &mut self,
        scope: KbScope,
        id: Uuid,
        expected_revision: u64,
        actor: &str,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let scope_id_for_closure = scope_id.clone();
        self.kb_write_repair(move |tx| {
            let tag = require_tag(tx, &scope_id_for_closure, id, scope)?;
            if tag.revision != expected_revision {
                return Err(revision_mismatch(scope, tag.revision));
            }
            tx.execute("DELETE FROM kb_item_tags WHERE tag_id=?1", [id.to_string()])
                .map_err(storage_error)?;
            tx.execute(
                "DELETE FROM kb_tags WHERE id=?1 AND scope_id=?2",
                params![id.to_string(), scope_id_for_closure],
            )
            .map_err(storage_error)?;
            audit(
                tx,
                scope,
                None,
                &scope_id_for_closure,
                None,
                "tag.delete",
                actor,
                &json!({"tag_id": id, "revision": tag.revision}),
            )?;
            Ok(json!({"scope": scope.as_str(), "deleted": true, "id": id}))
        })
    }

    // ------------------------------------------------------------------
    // Items
    // ------------------------------------------------------------------

    pub(crate) fn kb_archive_record(
        &mut self,
        scope: KbScope,
        id: Uuid,
        expected_revision: u64,
        proposal: bool,
        actor: &str,
        revision_retention: usize,
    ) -> KbResult<Value> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        self.kb_write_repair(|tx| {
            if scope_archived_tx(tx, &scope_id)? {
                return Err(conflict(scope, "scope", "kb_scope_archived", "archived knowledge base is read-only"));
            }
            let (table, action, confidence, revision, archived) = if proposal {
                let row = get_proposal_row(tx, &scope_id, id, scope)?;
                ("kb_change_proposals", "proposal.archive", None, row.revision, row.archived)
            } else {
                let row = get_item_row_any(tx, &scope_id, id)?
                    .ok_or_else(|| not_found(scope, "id", "kb_item_not_found", "item not found"))?;
                ("kb_items", "item.archive", Some(row.confidence), row.revision as u64, row.archived)
            };
            if revision != expected_revision { return Err(revision_mismatch(scope, revision)); }
            if !archived {
                if !proposal && has_pending_proposal(tx, &scope_id, id)? {
                    return Err(conflict(
                        scope, "id", "kb_proposal_pending",
                        "review or archive the pending proposal before archiving the item",
                    ));
                }
                tx.execute(
                    &format!("UPDATE {table} SET archived=1, revision=revision+1 WHERE scope_id=?1 AND id=?2"),
                    params![scope_id, id.to_string()],
                ).map_err(storage_error)?;
                let id_text = id.to_string();
                if let Some(confidence) = confidence {
                    insert_revision(tx, &scope_id, &id_text, revision + 1, action,
                        &json!({"archived": true}), confidence, confidence, actor, revision_retention)?;
                }
                audit(tx, scope, None, &scope_id, confidence.map(|_| id_text.as_str()), action, actor,
                    &json!({"id": id, "revision": revision + 1}))?;
            }
            Ok(json!({"scope":scope.as_str(), "id":id, "archived":true,
                "revision":revision + u64::from(!archived)}))
        })
    }

    // The filter set is the storage query's flat public shape; every caller
    // passes the same positional dimensions, so a one-use filter struct would
    // only relocate the argument list.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kb_list_items(
        &self,
        scope: KbScope,
        category_id: Option<Uuid>,
        tags: &[Uuid],
        status: Option<KbItemStatus>,
        archived: Option<bool>,
        offset: usize,
        limit: usize,
    ) -> KbResult<(Vec<KbItemSummary>, u64)> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let mut filters = String::from("scope_id=?");
        let mut values: Vec<SqlValue> = vec![SqlValue::Text(scope_id.clone())];
        if let Some(archived) = archived {
            filters.push_str(if archived {
                " AND archived=1"
            } else {
                " AND archived=0"
            });
        }
        if let Some(category_id) = category_id {
            filters.push_str(" AND category_id=?");
            values.push(SqlValue::Text(category_id.to_string()));
        }
        if let Some(status) = status {
            filters.push_str(" AND status=?");
            values.push(SqlValue::Text(status.as_str().to_owned()));
        }
        if !tags.is_empty() {
            let marks = vec!["?"; tags.len()].join(",");
            filters.push_str(&format!(
                " AND id IN (SELECT item_id FROM kb_item_tags WHERE tag_id IN ({marks}))"
            ));
            for tag in tags {
                values.push(SqlValue::Text(tag.to_string()));
            }
        }
        let count_sql = format!("SELECT COUNT(*) FROM kb_items WHERE {filters}");
        let total: i64 = self
            .db
            .query_row(&count_sql, params_from_iter(values.iter()), |row| {
                row.get(0)
            })
            .map_err(storage_error)?;
        let mut list_values = values;
        list_values.push(SqlValue::Integer(limit as i64));
        list_values.push(SqlValue::Integer(offset as i64));
        let sql = format!(
            "SELECT id,category_id,title,body,process,structure,relation_summary,
                    confidence,status,revision,created_at,updated_at,archived
             FROM kb_items WHERE {filters}
             ORDER BY updated_at DESC, id LIMIT ? OFFSET ?"
        );
        let rows: Vec<ItemRow> = {
            let mut statement = self.db.prepare(&sql).map_err(storage_error)?;
            statement
                .query_map(params_from_iter(list_values.iter()), item_row)
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?
        };
        let items = rows
            .iter()
            .map(|row| item_summary(&self.db, &scope_id, row))
            .collect::<KbResult<Vec<_>>>()?;
        Ok((items, u64::try_from(total).unwrap_or_default()))
    }

    pub(crate) fn kb_get_item(
        &self,
        scope: KbScope,
        id: Uuid,
        include_archived: bool,
    ) -> KbResult<KbItemDetail> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let row = get_item_row_any(&self.db, &scope_id, id)?
            .filter(|row| include_archived || !row.archived)
            .ok_or_else(|| not_found(scope, "id", "kb_item_not_found", "item not found"))?;
        item_detail(&self.db, &scope_id, &row)
    }

    /// Bounded, active-only projection source for the workspace-only model API.
    /// It deliberately does not read revisions, returns at most five evidence
    /// rows and nine relations, with at most sixteen evidence IDs per relation.
    /// Exact omission counts accompany the final text/count/32 KiB projection.
    pub(crate) fn kb_model_get_item(&self, scope: KbScope, id: Uuid) -> KbResult<KbModelItem> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let row = get_item_row(&self.db, &scope_id, id)?
            .filter(|row| row.status == "active")
            .ok_or_else(|| not_found(scope, "id", "kb_item_not_found", "item not found"))?;
        let evidence_total: i64 = self
            .db
            .query_row(
                "SELECT COUNT(*) FROM kb_evidence WHERE scope_id=?1 AND item_id=?2",
                params![scope_id, id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        let evidence = {
            let mut statement = self
                .db
                .prepare(
                    "SELECT id,item_id,kind,locator,excerpt,captured_at,created_at
                     FROM kb_evidence WHERE scope_id=?1 AND item_id=?2
                     ORDER BY created_at, id LIMIT ?3",
                )
                .map_err(storage_error)?;
            statement
                .query_map(
                    params![
                        scope_id,
                        id.to_string(),
                        (crate::kb::MODEL_ITEM_EVIDENCE_MAX as i64) + 1
                    ],
                    |row| {
                        Ok(KbEvidence {
                            id: uuid_value(row, 0)?,
                            item_id: uuid_value(row, 1)?,
                            kind: evidence_kind(&row.get::<_, String>(2)?),
                            locator: row.get(3)?,
                            excerpt: row.get(4)?,
                            captured_at: row.get(5)?,
                            created_at: row.get(6)?,
                        })
                    },
                )
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?
        };
        let relations_total: i64 = self
            .db
            .query_row(
                "SELECT COUNT(*) FROM kb_relations
                 WHERE scope_id=?1 AND (from_item_id=?2 OR to_item_id=?2)",
                params![scope_id, id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        let mut relations = {
            let mut statement = self
                .db
                .prepare(
                    "SELECT id,from_item_id,to_item_id,relation_type,direction,process_note,
                            structure_note,confidence,created_at,updated_at
                     FROM kb_relations WHERE scope_id=?1 AND (from_item_id=?2 OR to_item_id=?2)
                     ORDER BY created_at, id LIMIT ?3",
                )
                .map_err(storage_error)?;
            statement
                .query_map(
                    params![
                        scope_id,
                        id.to_string(),
                        (crate::kb::MODEL_ITEM_RELATIONS_MAX as i64) + 1
                    ],
                    relation_row,
                )
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?
        };
        let mut relation_evidence_totals = BTreeMap::new();
        for relation in &mut relations {
            let total: i64 = self
                .db
                .query_row(
                    "SELECT COUNT(*) FROM kb_relation_evidence WHERE relation_id=?1",
                    [relation.id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            relation_evidence_totals.insert(relation.id, u64::try_from(total).unwrap_or_default());
            let mut statement=self.db.prepare("SELECT evidence_id FROM kb_relation_evidence WHERE relation_id=?1 ORDER BY evidence_id LIMIT 16").map_err(storage_error)?;
            relation.evidence_ids = statement
                .query_map([relation.id.to_string()], |row| uuid_value(row, 0))
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?;
        }
        let tags_total: i64 = self
            .db
            .query_row(
                "SELECT COUNT(*) FROM kb_item_tags WHERE item_id=?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        let tags = {
            let mut statement = self
                .db
                .prepare(
                    "SELECT t.name FROM kb_item_tags it JOIN kb_tags t ON t.id=it.tag_id
                     WHERE it.item_id=?1 ORDER BY t.name_key, t.id LIMIT ?2",
                )
                .map_err(storage_error)?;
            statement
                .query_map(
                    params![id.to_string(), (crate::kb::MODEL_ITEM_TAGS_MAX as i64) + 1],
                    |row| row.get(0),
                )
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<String>>>()
                .map_err(storage_error)?
        };
        let labels_total: i64 = self
            .db
            .query_row(
                "SELECT COUNT(*) FROM kb_item_related_labels WHERE item_id=?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        let labels = {
            let mut statement = self
                .db
                .prepare(
                    "SELECT label FROM kb_item_related_labels WHERE item_id=?1
                     ORDER BY label_key, label LIMIT ?2",
                )
                .map_err(storage_error)?;
            statement
                .query_map(
                    params![
                        id.to_string(),
                        (crate::kb::MODEL_ITEM_LABELS_MAX as i64) + 1
                    ],
                    |row| row.get(0),
                )
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<String>>>()
                .map_err(storage_error)?
        };
        Ok(KbModelItem {
            id: row.id,
            category_id: row.category_id,
            title: row.title,
            body: row.body,
            process: row.process,
            structure: row.structure,
            relation_summary: row.relation_summary,
            confidence: row.confidence,
            revision: u64::try_from(row.revision).unwrap_or_default(),
            created_at: row.created_at,
            updated_at: row.updated_at,
            evidence,
            evidence_total: u64::try_from(evidence_total).unwrap_or_default(),
            relations,
            relations_total: u64::try_from(relations_total).unwrap_or_default(),
            relation_evidence_totals,
            tags,
            tags_total: u64::try_from(tags_total).unwrap_or_default(),
            labels,
            labels_total: u64::try_from(labels_total).unwrap_or_default(),
        })
    }

    pub(crate) fn kb_create_item(
        &mut self,
        scope: KbScope,
        args: &ItemCreateArgs,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let title = checked_title(&args.title, scope)?;
        check_text(
            &args.body,
            MAX_TEXT_BYTES,
            scope,
            "body",
            "kb_text_too_long",
        )?;
        for (field, value) in [
            ("process", &args.process),
            ("structure", &args.structure),
            ("relation_summary", &args.relation_summary),
        ] {
            check_text(value, MAX_TEXT_BYTES, scope, field, "kb_text_too_long")?;
        }
        check_confidence(args.confidence, scope)?;
        if args.status == KbItemStatus::Active {
            check_active_elements(
                scope,
                &args.process,
                &args.structure,
                &args.relation_summary,
            )?;
        }
        let tags = normalize_tag_ids(&args.tags, scope)?;
        let labels = normalize_labels(&args.related_labels, scope)?;
        let scope_id_for_closure = scope_id.clone();
        self.kb_write(move |tx| {
            if let Some(stored) = operation_check(tx, scope, &scope_id_for_closure, operation)? {
                return Ok(stored);
            }
            let before = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            let id = insert_item(
                tx,
                scope,
                &scope_id_for_closure,
                &NewItem {
                    category_id: args.category_id,
                    title: &title,
                    body: &args.body,
                    process: &args.process,
                    structure: &args.structure,
                    relation_summary: &args.relation_summary,
                    confidence: args.confidence,
                    status: args.status,
                    tags: &tags,
                    labels: &labels,
                    actor,
                    change_summary: "item.created",
                    evidence: Vec::new(),
                    record_evidence_change: false,
                },
                limits,
            )?;
            let after = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            enforce_total_growth(before, after, limits, scope)?;
            let row = require_item(tx, &scope_id_for_closure, id, scope)?;
            let detail = item_detail(tx, &scope_id_for_closure, &row)?;
            let response = json!({"scope": scope.as_str(), "item": detail});
            audit(
                tx,
                scope,
                operation,
                &scope_id_for_closure,
                Some(&id.to_string()),
                "item.create",
                actor,
                &json!({"item_id": id, "revision": row.revision}),
            )?;
            record_operation(tx, operation, &scope_id_for_closure, &response)?;
            Ok(response)
        })
    }

    pub(crate) fn kb_update_item(
        &mut self,
        scope: KbScope,
        args: &ItemUpdateArgs,
        tags: Option<&[Uuid]>,
        labels: Option<&[String]>,
        actor: &str,
        limits: &KbLimits,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let scope_id_for_closure = scope_id.clone();
        self.kb_write(move |tx| {
            let current = require_item(tx, &scope_id_for_closure, args.id, scope)?;
            if current.revision as u64 != args.expected_revision {
                return Err(revision_mismatch(
                    scope,
                    u64::try_from(current.revision).unwrap_or_default(),
                ));
            }
            let title = match args.title.as_deref() {
                Some(value) => checked_title(value, scope)?,
                None => current.title.clone(),
            };
            let body = args.body.clone().unwrap_or_else(|| current.body.clone());
            let process = args
                .process
                .clone()
                .unwrap_or_else(|| current.process.clone());
            let structure = args
                .structure
                .clone()
                .unwrap_or_else(|| current.structure.clone());
            let relation_summary = args
                .relation_summary
                .clone()
                .unwrap_or_else(|| current.relation_summary.clone());
            let confidence = args.confidence.unwrap_or(current.confidence);
            let status = args.status.unwrap_or_else(|| item_status(&current.status));
            let category_id = args.category_id.unwrap_or(current.category_id);
            check_text(&body, MAX_TEXT_BYTES, scope, "body", "kb_text_too_long")?;
            for (field, value) in [
                ("process", &process),
                ("structure", &structure),
                ("relation_summary", &relation_summary),
            ] {
                check_text(value, MAX_TEXT_BYTES, scope, field, "kb_text_too_long")?;
            }
            check_confidence(confidence, scope)?;
            if status == KbItemStatus::Active {
                check_active_elements(scope, &process, &structure, &relation_summary)?;
            }
            let tags = match tags {
                Some(tags) => normalize_tag_ids(tags, scope)?,
                None => load_tag_ids(tx, &current.id.to_string()).map_err(storage_error)?,
            };
            let labels = match labels {
                Some(labels) => normalize_labels(labels, scope)?,
                None => load_labels(tx, &current.id.to_string()).map_err(storage_error)?,
            };
            require_category(tx, &scope_id_for_closure, category_id, scope)?;
            require_tags(tx, &scope_id_for_closure, &tags, scope)?;
            let mut changed = serde_json::Map::new();
            if current.title != title {
                changed.insert(
                    "title".to_owned(),
                    json!({"before": current.title, "after": title}),
                );
            }
            if current.body != body {
                changed.insert(
                    "body".to_owned(),
                    json!({"before": current.body, "after": body}),
                );
            }
            if current.process != process {
                changed.insert(
                    "process".to_owned(),
                    json!({"before": current.process, "after": process}),
                );
            }
            if current.structure != structure {
                changed.insert(
                    "structure".to_owned(),
                    json!({"before": current.structure, "after": structure}),
                );
            }
            if current.relation_summary != relation_summary {
                changed.insert(
                    "relation_summary".to_owned(),
                    json!({"before": current.relation_summary, "after": relation_summary}),
                );
            }
            if (current.confidence - confidence).abs() > f64::EPSILON {
                changed.insert(
                    "confidence".to_owned(),
                    json!({"before": current.confidence, "after": confidence}),
                );
            }
            if item_status(&current.status) != status {
                changed.insert(
                    "status".to_owned(),
                    json!({"before": current.status, "after": status.as_str()}),
                );
            }
            if current.category_id != category_id {
                changed.insert(
                    "category_id".to_owned(),
                    json!({"before": current.category_id, "after": category_id}),
                );
            }
            let current_tags = load_tag_ids(tx, &current.id.to_string()).map_err(storage_error)?;
            if current_tags != tags {
                changed.insert(
                    "tags".to_owned(),
                    json!({"before": current_tags, "after": tags}),
                );
            }
            let current_labels = load_labels(tx, &current.id.to_string()).map_err(storage_error)?;
            if current_labels != labels {
                changed.insert(
                    "related_labels".to_owned(),
                    json!({"before": current_labels, "after": labels}),
                );
            }
            if changed.is_empty() {
                let row = require_item(tx, &scope_id_for_closure, args.id, scope)?;
                let detail = item_detail(tx, &scope_id_for_closure, &row)?;
                return Ok(json!({"scope": scope.as_str(), "item": detail}));
            }
            let before = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            let revision = current.revision + 1;
            tx.execute(
                "UPDATE kb_items SET title=?1,body=?2,process=?3,structure=?4,relation_summary=?5,
                        confidence=?6,status=?7,category_id=?8,revision=?9,updated_at=?10
                 WHERE id=?11 AND scope_id=?12 AND revision=?13",
                params![
                    title,
                    body,
                    process,
                    structure,
                    relation_summary,
                    confidence,
                    status.as_str(),
                    category_id.to_string(),
                    revision,
                    now_timestamp(),
                    args.id.to_string(),
                    scope_id_for_closure,
                    args.expected_revision as i64
                ],
            )
            .map_err(storage_error)?;
            tx.execute(
                "DELETE FROM kb_item_tags WHERE item_id=?1",
                [args.id.to_string()],
            )
            .map_err(storage_error)?;
            for tag in &tags {
                tx.execute(
                    "INSERT INTO kb_item_tags(item_id,tag_id) VALUES (?1,?2)",
                    params![args.id.to_string(), tag.to_string()],
                )
                .map_err(storage_error)?;
            }
            tx.execute(
                "DELETE FROM kb_item_related_labels WHERE item_id=?1",
                [args.id.to_string()],
            )
            .map_err(storage_error)?;
            for label in &labels {
                tx.execute(
                    "INSERT INTO kb_item_related_labels(item_id,label,label_key) VALUES (?1,?2,?3)",
                    params![args.id.to_string(), label, name_key(label)],
                )
                .map_err(storage_error)?;
            }
            let summary = format!(
                "item.updated: {}",
                changed.keys().cloned().collect::<Vec<_>>().join(",")
            );
            let row = require_item(tx, &scope_id_for_closure, args.id, scope)?;
            fts_upsert(tx, &row)?;
            insert_revision(
                tx,
                &scope_id_for_closure,
                &args.id.to_string(),
                u64::try_from(revision).unwrap_or_default(),
                &summary,
                &Value::Object(changed),
                current.confidence,
                confidence,
                actor,
                limits.revision_retention,
            )?;
            enforce_item_size(
                tx,
                &scope_id_for_closure,
                &args.id.to_string(),
                limits,
                scope,
            )?;
            let after = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            enforce_total_growth(before, after, limits, scope)?;
            let detail = item_detail(tx, &scope_id_for_closure, &row)?;
            audit(
                tx,
                scope,
                None,
                &scope_id_for_closure,
                Some(&args.id.to_string()),
                "item.update",
                actor,
                &json!({"item_id": args.id, "revision": row.revision}),
            )?;
            Ok(json!({"scope": scope.as_str(), "item": detail}))
        })
    }

    pub(crate) fn kb_delete_item(
        &mut self,
        scope: KbScope,
        id: Uuid,
        expected_revision: u64,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        self.kb_delete_item_with_policy(
            scope,
            id,
            expected_revision,
            actor,
            limits,
            operation,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn kb_delete_item_with_policy(
        &mut self,
        scope: KbScope,
        id: Uuid,
        expected_revision: u64,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
        model_policy: bool,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let scope_id_for_closure = scope_id.clone();
        self.kb_write_repair(move |tx| {
            if let Some(stored) = operation_check(tx, scope, &scope_id_for_closure, operation)? {
                return Ok(stored);
            }
            if scope_archived_tx(tx, &scope_id_for_closure)? {
                return Err(conflict(
                    scope,
                    "scope",
                    "kb_scope_archived",
                    "archived knowledge base is read-only",
                ));
            }
            let current = require_item(tx, &scope_id_for_closure, id, scope)?;
            if model_policy && current.status != "active" {
                return Err(not_found(scope,"id","kb_item_not_found","item not found"));
            }
            if current.revision as u64 != expected_revision {
                return Err(revision_mismatch(
                    scope,
                    u64::try_from(current.revision).unwrap_or_default(),
                ));
            }
            let item_text = id.to_string();
            // Every incident edge disappears. Stream the distinct other
            // endpoints before deletion and invalidate each baseline once;
            // directions and multiple relation types do not duplicate bumps.
            let affected_endpoints = {
                let mut statement = tx
                    .prepare(
                    "SELECT CASE WHEN from_item_id=?2 THEN to_item_id ELSE from_item_id END AS endpoint,
                            COUNT(*) FROM kb_relations
                     WHERE scope_id=?1 AND (from_item_id=?2 OR to_item_id=?2)
                     GROUP BY endpoint HAVING endpoint<>?2 ORDER BY endpoint",
                    )
                    .map_err(storage_error)?;
                let rows = statement
                    .query_map(params![scope_id_for_closure, item_text], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
                    })
                    .map_err(storage_error)?;
                let mut affected = 0u64;
                for row in rows {
                    let (endpoint, count) = row.map_err(storage_error)?;
                    bump_item_revision(
                        tx,
                        &scope_id_for_closure,
                        &endpoint,
                        "relation.removed",
                        &json!({"deleted_item_id":id,"removed_relations":count}),
                        actor,
                        limits.revision_retention,
                        None,
                    )?;
                    affected += 1;
                }
                affected
            };

            tx.execute(
                "DELETE FROM kb_relation_evidence
                 WHERE relation_id IN (SELECT id FROM kb_relations
                                       WHERE scope_id=?1 AND (from_item_id=?2 OR to_item_id=?2))
                    OR evidence_id IN (SELECT id FROM kb_evidence
                                       WHERE scope_id=?1 AND item_id=?2)",
                params![scope_id_for_closure, item_text],
            )
            .map_err(storage_error)?;
            tx.execute(
                "DELETE FROM kb_relations WHERE scope_id=?1 AND (from_item_id=?2 OR to_item_id=?2)",
                params![scope_id_for_closure, item_text],
            )
            .map_err(storage_error)?;
            tx.execute(
                "DELETE FROM kb_revisions WHERE scope_id=?1 AND item_id=?2",
                params![scope_id_for_closure, item_text],
            )
            .map_err(storage_error)?;
            tx.execute(
                "DELETE FROM kb_evidence WHERE scope_id=?1 AND item_id=?2",
                params![scope_id_for_closure, item_text],
            )
            .map_err(storage_error)?;
            tx.execute("DELETE FROM kb_item_tags WHERE item_id=?1", [&item_text])
                .map_err(storage_error)?;
            tx.execute(
                "DELETE FROM kb_item_related_labels WHERE item_id=?1",
                [&item_text],
            )
            .map_err(storage_error)?;
            tx.execute("DELETE FROM kb_fts WHERE item_id=?1", [&item_text])
                .map_err(storage_error)?;
            tx.execute(
                "DELETE FROM kb_items WHERE id=?1 AND scope_id=?2",
                params![item_text, scope_id_for_closure],
            )
            .map_err(storage_error)?;
            let response = json!({
                "scope": scope.as_str(), "deleted": true, "id": id,
                "revision": expected_revision,
            });
            audit(
                tx,
                scope,
                operation,
                &scope_id_for_closure,
                Some(&item_text),
                "item.delete",
                actor,
                &json!({"item_id": id, "revision": expected_revision,"affected_endpoints":affected_endpoints}),
            )?;
            record_operation(tx, operation, &scope_id_for_closure, &response)?;
            Ok(response)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kb_import_item(
        &mut self,
        scope: KbScope,
        category_id: Uuid,
        title: &str,
        body: &str,
        locator: &str,
        excerpt: &str,
        captured_at: &str,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let title = checked_title(title, scope)?;
        if excerpt.len() > usize::try_from(limits.evidence_max_bytes).unwrap_or(usize::MAX) {
            return Err(capacity(
                scope,
                "excerpt",
                "kb_evidence_too_large",
                "evidence excerpt exceeds the configured limit",
            ));
        }
        let scope_id_for_closure = scope_id.clone();
        self.kb_write(move |tx| {
            if let Some(stored) = operation_check(tx, scope, &scope_id_for_closure, operation)? {
                return Ok(stored);
            }
            let before = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            let id = insert_item(
                tx,
                scope,
                &scope_id_for_closure,
                &NewItem {
                    category_id,
                    title: &title,
                    body,
                    process: "",
                    structure: "",
                    relation_summary: "",
                    confidence: crate::kb::DEFAULT_CONFIDENCE,
                    status: KbItemStatus::Draft,
                    tags: &[],
                    labels: &[],
                    actor,
                    change_summary: "item.imported",
                    evidence: vec![NewEvidence {
                        kind: KbEvidenceKind::File,
                        locator: locator.to_owned(),
                        excerpt: excerpt.to_owned(),
                        captured_at: captured_at.to_owned(),
                    }],
                    record_evidence_change: false,
                },
                limits,
            )?;
            let after = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            enforce_total_growth(before, after, limits, scope)?;
            let row = require_item(tx, &scope_id_for_closure, id, scope)?;
            let detail = item_detail(tx, &scope_id_for_closure, &row)?;
            let response = json!({"scope": scope.as_str(), "item": detail});
            audit(
                tx,
                scope,
                operation,
                &scope_id_for_closure,
                Some(&id.to_string()),
                "item.import",
                actor,
                &json!({"item_id": id, "revision": row.revision}),
            )?;
            record_operation(tx, operation, &scope_id_for_closure, &response)?;
            Ok(response)
        })
    }

    // ------------------------------------------------------------------
    // Evidence
    // ------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kb_add_evidence(
        &mut self,
        scope: KbScope,
        item_id: Uuid,
        evidence: NewEvidence,
        confidence: Option<f64>,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        if evidence.locator.is_empty() {
            return Err(invalid(
                scope,
                "locator",
                "kb_locator_required",
                "evidence locator must not be blank",
            ));
        }
        check_text(
            &evidence.locator,
            crate::kb::MAX_LOCATOR_BYTES,
            scope,
            "locator",
            "kb_locator_too_long",
        )?;
        check_text(
            &evidence.excerpt,
            MAX_TEXT_BYTES,
            scope,
            "excerpt",
            "kb_excerpt_too_long",
        )?;
        if evidence.excerpt.len() > usize::try_from(limits.evidence_max_bytes).unwrap_or(usize::MAX)
        {
            return Err(capacity(
                scope,
                "excerpt",
                "kb_evidence_too_large",
                "evidence excerpt exceeds the configured limit",
            ));
        }
        if let Some(confidence) = confidence {
            check_confidence(confidence, scope)?;
        }
        let locator = evidence.locator.to_owned();
        let excerpt = evidence.excerpt.to_owned();
        let captured_at = evidence.captured_at.to_owned();
        let kind = evidence.kind;
        let scope_id_for_closure = scope_id.clone();
        self.kb_write(move |tx| {
            if let Some(stored) = operation_check(tx, scope, &scope_id_for_closure, operation)? {
                return Ok(stored);
            }
            require_item(tx, &scope_id_for_closure, item_id, scope)?;
            let before = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            let evidence_id = Uuid::new_v4();
            tx.execute(
                "INSERT INTO kb_evidence(id,scope_id,item_id,kind,locator,excerpt,captured_at,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    evidence_id.to_string(),
                    scope_id_for_closure,
                    item_id.to_string(),
                    kind.as_str(),
                    locator,
                    excerpt,
                    captured_at,
                    now_timestamp()
                ],
            )
            .map_err(storage_error)?;
            let (revision, confidence_after) = bump_item_revision(
                tx,
                &scope_id_for_closure,
                &item_id.to_string(),
                "evidence.added",
                &json!({"evidence_id": evidence_id, "kind": kind.as_str()}),
                actor,
                limits.revision_retention,
                confidence,
            )?;
            enforce_item_size(tx, &scope_id_for_closure, &item_id.to_string(), limits, scope)?;
            let after = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            enforce_total_growth(before, after, limits, scope)?;
            let evidence = require_evidence(tx, &scope_id_for_closure, evidence_id, scope)?;
            let response = json!({
                "scope": scope.as_str(), "evidence": evidence,
                "revision": revision, "confidence": confidence_after,
            });
            audit(
                tx,
                scope,
                operation,
                &scope_id_for_closure,
                Some(&item_id.to_string()),
                "evidence.add",
                actor,
                &json!({"item_id": item_id, "evidence_id": evidence_id, "revision": revision}),
            )?;
            record_operation(tx, operation, &scope_id_for_closure, &response)?;
            Ok(response)
        })
    }

    pub(crate) fn kb_remove_evidence(
        &mut self,
        scope: KbScope,
        evidence_id: Uuid,
        expected_revision: Option<u64>,
        actor: &str,
        limits: &KbLimits,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let scope_id_for_closure = scope_id.clone();
        self.kb_write_repair(move |tx| {
            let evidence = require_evidence(tx, &scope_id_for_closure, evidence_id, scope)?;
            let current = require_item(tx, &scope_id_for_closure, evidence.item_id, scope)?;
            if let Some(expected) = expected_revision
                && current.revision as u64 != expected
            {
                return Err(revision_mismatch(
                    scope,
                    u64::try_from(current.revision).unwrap_or_default(),
                ));
            }
            let affected = evidence_links::removed_endpoints(
                tx,
                &scope_id_for_closure,
                evidence.item_id,
                &BTreeSet::from([evidence_id]),
            )?;
            tx.execute(
                "DELETE FROM kb_relation_evidence WHERE evidence_id=?1",
                [evidence_id.to_string()],
            )
            .map_err(storage_error)?;
            tx.execute(
                "DELETE FROM kb_evidence WHERE id=?1 AND scope_id=?2",
                params![evidence_id.to_string(), scope_id_for_closure],
            )
            .map_err(storage_error)?;
            let (revision, _) = bump_item_revision(
                tx,
                &scope_id_for_closure,
                &evidence.item_id.to_string(),
                "evidence.removed",
                &json!({"evidence_id": evidence_id, "kind": evidence.kind.as_str()}),
                actor,
                limits.revision_retention,
                None,
            )?;
            for (endpoint, references) in &affected {
                bump_item_revision(
                    tx,
                    &scope_id_for_closure,
                    &endpoint.to_string(),
                    "relation.evidence_removed",
                    &evidence_links::change(evidence.item_id, *references),
                    actor,
                    limits.revision_retention,
                    None,
                )?;
            }
            let response = json!({
                "scope": scope.as_str(), "deleted": true,
                "evidence_id": evidence_id, "revision": revision,
            });
            audit(
                tx,
                scope,
                None,
                &scope_id_for_closure,
                Some(&evidence.item_id.to_string()),
                "evidence.remove",
                actor,
                &json!({
                    "item_id": evidence.item_id, "evidence_id": evidence_id,
                    "revision": revision, "affected_endpoints": affected.len(),
                }),
            )?;
            Ok(response)
        })
    }

    // ------------------------------------------------------------------
    // Relations
    // ------------------------------------------------------------------

    pub(crate) fn kb_relation_graph(
        &self,
        scope: KbScope,
        item_id: Uuid,
        depth: u8,
    ) -> KbResult<KbRelationGraph> {
        self.check_healthy()?;
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let start = require_item(&tx, &scope_id, item_id, scope)?;
        let mut nodes = vec![KbGraphNode {
            item: item_summary(&tx, &scope_id, &start)?,
            three_elements: read_summary::three_elements(&tx, &scope_id, item_id)?,
        }];
        let mut edges: Vec<KbRelation> = Vec::new();
        let mut edge_ids = HashSet::new();
        let mut visited = HashSet::new();
        visited.insert(item_id);
        let mut frontier = VecDeque::new();
        frontier.push_back((item_id, 0_u8));
        while let Some((current, current_depth)) = frontier.pop_front() {
            if current_depth >= depth {
                continue;
            }
            let relations = relations_for_item_filtered(&tx, &scope_id, current, true)?;
            for relation in relations {
                if edges.len() >= MAX_TRAVERSAL_EDGES {
                    break;
                }
                let neighbor = logical_neighbor(&relation, current);
                let Some(neighbor) = neighbor else {
                    continue;
                };
                if !visited.contains(&neighbor) {
                    if nodes.len() >= MAX_TRAVERSAL_NODES {
                        continue;
                    }
                    let Some(row) =
                        get_item_row(&tx, &scope_id, neighbor).map_err(storage_error)?
                    else {
                        continue;
                    };
                    nodes.push(KbGraphNode {
                        item: item_summary(&tx, &scope_id, &row)?,
                        three_elements: read_summary::three_elements(&tx, &scope_id, neighbor)?,
                    });
                    visited.insert(neighbor);
                    frontier.push_back((neighbor, current_depth + 1));
                }
                if edge_ids.insert(relation.id) {
                    edges.push(relation);
                }
            }
        }
        tx.commit().map_err(storage_error)?;
        Ok(KbRelationGraph { nodes, edges })
    }

    /// Paged, storage-direct incident relations for one item. This deliberately
    /// does not use `relations_for_item` (which caps at 200 and has no count).
    /// Evidence is loaded once for the page, not once per row.
    pub(crate) fn kb_relation_incidents(
        &self,
        scope: KbScope,
        item_id: Uuid,
        offset: usize,
        limit: usize,
    ) -> KbResult<(Vec<KbRelation>, u64)> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let item_text = item_id.to_string();
        require_item(&self.db, &scope_id, item_id, scope)?;
        let total: i64 = self
            .db
            .query_row(
                "SELECT COUNT(*) FROM kb_relations
                 WHERE scope_id=?1 AND (from_item_id=?2 OR to_item_id=?2)",
                params![scope_id.as_str(), item_text.as_str()],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        let mut statement = self
            .db
            .prepare(
                "SELECT id,from_item_id,to_item_id,relation_type,direction,process_note,
                        structure_note,confidence,created_at,updated_at
                 FROM kb_relations
                 WHERE scope_id=?1 AND (from_item_id=?2 OR to_item_id=?2)
                 ORDER BY created_at,id LIMIT ?3 OFFSET ?4",
            )
            .map_err(storage_error)?;
        let mut relations = statement
            .query_map(
                params![
                    scope_id.as_str(),
                    item_text.as_str(),
                    i64::try_from(limit).unwrap_or(i64::MAX),
                    i64::try_from(offset).unwrap_or(i64::MAX)
                ],
                relation_row,
            )
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        let ids = relations
            .iter()
            .map(|relation| relation.id)
            .collect::<Vec<_>>();
        let evidence = relation_evidence_batch(&self.db, &ids)?;
        for relation in &mut relations {
            relation.evidence_ids = evidence.get(&relation.id).cloned().unwrap_or_default();
        }
        Ok((relations, u64::try_from(total).unwrap_or_default()))
    }

    pub(crate) fn kb_create_relation(
        &mut self,
        scope: KbScope,
        args: &RelationCreateArgs,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        if args.from_item_id == args.to_item_id {
            return Err(invalid(
                scope,
                "to_item_id",
                "kb_relation_self",
                "a relation cannot target the same item",
            ));
        }
        if args.process_note.trim().is_empty() || args.structure_note.trim().is_empty() {
            return Err(invalid(
                scope,
                "process_note",
                "kb_relation_notes_required",
                "relations require process and structure notes",
            ));
        }
        check_confidence(args.confidence, scope)?;
        let evidence_ids = {
            let mut seen = BTreeSet::new();
            let mut output = Vec::new();
            for id in &args.evidence_ids {
                if id.is_nil() {
                    return Err(invalid(
                        scope,
                        "evidence_ids",
                        "kb_evidence_invalid",
                        "evidence id must be a non-nil UUID",
                    ));
                }
                if seen.insert(*id) {
                    output.push(*id);
                }
            }
            output
        };
        let scope_id_for_closure = scope_id.clone();
        self.kb_write(move |tx| {
            if let Some(stored) = operation_check(tx, scope, &scope_id_for_closure, operation)? {
                return Ok(stored);
            }
            require_item(tx, &scope_id_for_closure, args.from_item_id, scope)?;
            require_item(tx, &scope_id_for_closure, args.to_item_id, scope)?;
            for evidence_id in &evidence_ids {
                let evidence = require_evidence(tx, &scope_id_for_closure, *evidence_id, scope)?;
                if evidence.item_id != args.from_item_id && evidence.item_id != args.to_item_id {
                    return Err(invalid(
                        scope,
                        "evidence_ids",
                        "kb_relation_evidence_scope",
                        "relation evidence must belong to one of the relation endpoints",
                    ));
                }
            }
            if args.relation_type.is_acyclic()
                && acyclic_path_exists(
                    tx,
                    &scope_id_for_closure,
                    &args.to_item_id.to_string(),
                    &args.from_item_id.to_string(),
                )?
            {
                return Err(conflict(
                    scope,
                    "to_item_id",
                    "kb_relation_cycle",
                    "this relation would create a cycle",
                ));
            }
            let duplicate: Option<String> = tx
                .query_row(
                    "SELECT id FROM kb_relations
                     WHERE scope_id=?1 AND from_item_id=?2 AND to_item_id=?3
                       AND relation_type=?4 AND direction=?5",
                    params![
                        scope_id_for_closure,
                        args.from_item_id.to_string(),
                        args.to_item_id.to_string(),
                        args.relation_type.as_str(),
                        args.direction.as_str()
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            if duplicate.is_some() {
                return Err(conflict(
                    scope,
                    "relation_type",
                    "kb_relation_exists",
                    "the same relation already exists",
                ));
            }
            let before = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            let id = Uuid::new_v4();
            let now = now_timestamp();
            tx.execute(
                "INSERT INTO kb_relations(id,scope_id,from_item_id,to_item_id,relation_type,direction,
                        process_note,structure_note,confidence,created_at,updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10)",
                params![
                    id.to_string(),
                    scope_id_for_closure,
                    args.from_item_id.to_string(),
                    args.to_item_id.to_string(),
                    args.relation_type.as_str(),
                    args.direction.as_str(),
                    args.process_note,
                    args.structure_note,
                    args.confidence,
                    now
                ],
            )
            .map_err(storage_error)?;
            for evidence_id in &evidence_ids {
                tx.execute(
                    "INSERT INTO kb_relation_evidence(relation_id,evidence_id) VALUES (?1,?2)",
                    params![id.to_string(), evidence_id.to_string()],
                )
                .map_err(storage_error)?;
            }
            let changed = json!({
                "relation_id": id,
                "relation_type": args.relation_type.as_str(),
                "direction": args.direction.as_str(),
                "from": args.from_item_id,
                "to": args.to_item_id,
            });
            bump_item_revision(
                tx,
                &scope_id_for_closure,
                &args.from_item_id.to_string(),
                "relation.added",
                &changed,
                actor,
                limits.revision_retention,
                None,
            )?;
            bump_item_revision(
                tx,
                &scope_id_for_closure,
                &args.to_item_id.to_string(),
                "relation.added",
                &changed,
                actor,
                limits.revision_retention,
                None,
            )?;
            enforce_item_size(tx, &scope_id_for_closure, &args.from_item_id.to_string(), limits, scope)?;
            enforce_item_size(tx, &scope_id_for_closure, &args.to_item_id.to_string(), limits, scope)?;
            let after = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            enforce_total_growth(before, after, limits, scope)?;
            let relation = require_relation(tx, &scope_id_for_closure, id, scope)?;
            let response = json!({"scope": scope.as_str(), "relation": relation});
            audit(
                tx,
                scope,
                operation,
                &scope_id_for_closure,
                Some(&args.from_item_id.to_string()),
                "relation.create",
                actor,
                &json!({"relation_id": id, "from": args.from_item_id, "to": args.to_item_id}),
            )?;
            record_operation(tx, operation, &scope_id_for_closure, &response)?;
            Ok(response)
        })
    }

    pub(crate) fn kb_delete_relation(
        &mut self,
        scope: KbScope,
        relation_id: Uuid,
        actor: &str,
        limits: &KbLimits,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        self.kb_write_repair(move |tx| {
            let relation = require_relation(tx, &scope_id, relation_id, scope)?;
            tx.execute(
                "DELETE FROM kb_relation_evidence WHERE relation_id=?1",
                [relation_id.to_string()],
            )
            .map_err(storage_error)?;
            tx.execute(
                "DELETE FROM kb_relations WHERE id=?1 AND scope_id=?2",
                params![relation_id.to_string(), scope_id],
            )
            .map_err(storage_error)?;
            let changed = json!({
                "relation_id": relation_id,
                "relation_type": relation.relation_type.as_str(),
                "direction": relation.direction.as_str(),
                "from": relation.from_item_id,
                "to": relation.to_item_id,
            });
            if get_item_row(tx, &scope_id, relation.from_item_id)
                .map_err(storage_error)?
                .is_some()
            {
                bump_item_revision(
                    tx,
                    &scope_id,
                    &relation.from_item_id.to_string(),
                    "relation.removed",
                    &changed,
                    actor,
                    limits.revision_retention,
                    None,
                )?;
            }
            if get_item_row(tx, &scope_id, relation.to_item_id)
                .map_err(storage_error)?
                .is_some()
            {
                bump_item_revision(
                    tx,
                    &scope_id,
                    &relation.to_item_id.to_string(),
                    "relation.removed",
                    &changed,
                    actor,
                    limits.revision_retention,
                    None,
                )?;
            }
            audit(
                tx,
                scope,
                None,
                &scope_id,
                Some(&relation.from_item_id.to_string()),
                "relation.delete",
                actor,
                &json!({"relation_id": relation_id}),
            )?;
            Ok(json!({
                "scope": scope.as_str(), "deleted": true, "relation_id": relation_id,
            }))
        })
    }

    // ------------------------------------------------------------------
    // Revisions
    // ------------------------------------------------------------------

    pub(crate) fn kb_list_revisions(
        &self,
        scope: KbScope,
        item_id: Uuid,
        offset: usize,
        limit: usize,
    ) -> KbResult<(Vec<KbRevision>, u64)> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        require_item(&self.db, &scope_id, item_id, scope)?;
        let total: i64 = self
            .db
            .query_row(
                "SELECT COUNT(*) FROM kb_revisions WHERE scope_id=?1 AND item_id=?2",
                params![scope_id, item_id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        let revisions = revisions_for_item(&self.db, &scope_id, item_id, offset, limit)?;
        Ok((revisions, u64::try_from(total).unwrap_or_default()))
    }

    // ------------------------------------------------------------------
    // Search
    // ------------------------------------------------------------------

    // Same flat query shape as `kb_list_items`; a filter struct would be a
    // broader API change with no clarity gain.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kb_search(
        &self,
        scope: KbScope,
        query: &str,
        category_id: Option<Uuid>,
        tags: &[Uuid],
        archived: Option<bool>,
        offset: usize,
        limit: usize,
    ) -> KbResult<KbSearchPage> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        self.check_healthy()?;
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let tokens: Vec<&str> = query.split_whitespace().collect();
        let use_fts = !tokens.is_empty() && tokens.iter().all(|token| token.chars().count() >= 3);
        let result = search_once(
            &tx,
            &scope_id,
            &tokens,
            use_fts,
            category_id,
            tags,
            offset,
            limit,
            true,
            archived,
        );
        let page = match result {
            Ok(page) => Ok(page),
            Err(error) if use_fts && error.code == wire::STORAGE_ERROR => {
                // A malformed FTS expression must not turn into a 500. Retry with
                // the parameterized LIKE fallback, which is always safe.
                search_once(
                    &tx,
                    &scope_id,
                    &tokens,
                    false,
                    category_id,
                    tags,
                    offset,
                    limit,
                    true,
                    archived,
                )
            }
            Err(error) => Err(error),
        }?;
        tx.commit().map_err(storage_error)?;
        Ok(page)
    }

    /// Active, unarchived model results. Tag IDs filter the current scope;
    /// individual search hits omit the tag list to keep responses bounded.
    pub(crate) fn kb_model_search(
        &self,
        scope: KbScope,
        query: &str,
        category_id: Option<Uuid>,
        tags: &[Uuid],
        offset: usize,
        limit: usize,
    ) -> KbResult<KbSearchPage> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        self.check_healthy()?;
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let tokens: Vec<&str> = query.split_whitespace().collect();
        let use_fts = !tokens.is_empty() && tokens.iter().all(|token| token.chars().count() >= 3);
        let result = search_once(
            &tx,
            &scope_id,
            &tokens,
            use_fts,
            category_id,
            tags,
            offset,
            limit,
            false,
            Some(false),
        );
        let page = match result {
            Ok(page) => Ok(page),
            Err(error) if use_fts && error.code == wire::STORAGE_ERROR => search_once(
                &tx,
                &scope_id,
                &tokens,
                false,
                category_id,
                tags,
                offset,
                limit,
                false,
                Some(false),
            ),
            Err(error) => Err(error),
        }?;
        tx.commit().map_err(storage_error)?;
        Ok(page)
    }

    #[cfg(test)]
    #[cfg(test)]
    pub(crate) fn kb_test_set_relation_process_note(
        &mut self,
        scope: KbScope,
        relation_id: Uuid,
        process_note: &str,
    ) -> KbResult<()> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let updated = self
            .db
            .execute(
                "UPDATE kb_relations SET process_note=?1,updated_at=?2
                 WHERE id=?3 AND scope_id=?4",
                params![
                    process_note,
                    now_timestamp(),
                    relation_id.to_string(),
                    scope_id
                ],
            )
            .map_err(storage_error)?;
        if updated != 1 {
            return Err(not_found(
                scope,
                "relation",
                "kb_relation_not_found",
                "relation not found",
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn kb_test_set_archived(&mut self, scope: KbScope, archived: bool) -> KbResult<()> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        self.db
            .execute(
                "UPDATE kb_scopes SET archived=?1 WHERE scope_id=?2",
                params![i64::from(archived), scope_id],
            )
            .map_err(storage_error)?;
        Ok(())
    }

    /// Force a merge job into `status` without touching its units so tests can
    /// reproduce a pre-fix (or v10) database that has more than one in-flight
    /// merge job on the same source scope.
    #[cfg(test)]
    pub(crate) fn kb_test_set_merge_job_status(
        &mut self,
        job_id: Uuid,
        status: &str,
    ) -> KbResult<()> {
        let updated = self
            .db
            .execute(
                "UPDATE kb_merge_jobs SET status=?1,updated_at=?2,revision=revision+1
                 WHERE id=?3",
                params![status, now_timestamp(), job_id.to_string()],
            )
            .map_err(storage_error)?;
        if updated != 1 {
            return Err(not_found(
                KbScope::Workspace,
                "job",
                "kb_merge_job_not_found",
                "merge job not found",
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn kb_test_rename_category(
        &mut self,
        scope: KbScope,
        id: Uuid,
        name: &str,
        parent_id: Option<Uuid>,
    ) -> KbResult<()> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let depth: i64 = match parent_id {
            Some(parent) => self
                .db
                .query_row(
                    "SELECT depth + 1 FROM kb_categories WHERE id=?1 AND scope_id=?2",
                    params![parent.to_string(), scope_id.clone()],
                    |row| row.get(0),
                )
                .map_err(storage_error)?,
            None => 1,
        };
        self.db
            .execute(
                "UPDATE kb_categories SET name=?1,name_key=?2,parent_id=?3,depth=?4,
                    revision=revision+1,updated_at=?5 WHERE id=?6 AND scope_id=?7",
                params![
                    name,
                    crate::kb::name_key(name),
                    parent_id.map(|parent| parent.to_string()),
                    depth,
                    now_timestamp(),
                    id.to_string(),
                    scope_id
                ],
            )
            .map_err(storage_error)?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn kb_test_rename_tag(
        &mut self,
        scope: KbScope,
        id: Uuid,
        name: &str,
    ) -> KbResult<()> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        self.db
            .execute(
                "UPDATE kb_tags SET name=?1,name_key=?2,revision=revision+1
                 WHERE id=?3 AND scope_id=?4",
                params![name, crate::kb::name_key(name), id.to_string(), scope_id],
            )
            .map_err(storage_error)?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn kb_test_tamper_candidate(&mut self, scope: KbScope, id: Uuid) -> KbResult<()> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let raw: String = self
            .db
            .query_row(
                "SELECT candidate_json FROM kb_change_proposals WHERE id=?1 AND scope_id=?2",
                params![id.to_string(), scope_id.clone()],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        let mut candidate: Value = serde_json::from_str(&raw).map_err(storage_error)?;
        candidate["title"] = json!("tampered candidate");
        let serialized = serde_json::to_string(&candidate).map_err(storage_error)?;
        self.db
            .execute(
                "UPDATE kb_change_proposals SET candidate_json=?1 WHERE id=?2 AND scope_id=?3",
                params![serialized, id.to_string(), scope_id],
            )
            .map_err(storage_error)?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Audits
    // ------------------------------------------------------------------

    /// Sanitized, read-only audit metadata page. Only the six public columns
    /// are selected; `result_json`, `digest` and `scope_id` never leave
    /// storage. `item_id` and `action` are optional exact filters; a missing
    /// or deleted item remains a valid filter value because this query never
    /// requires the item row to exist.
    pub(crate) fn kb_list_audits(
        &self,
        scope: KbScope,
        item_id: Option<Uuid>,
        action: Option<&str>,
        actor: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> KbResult<(Vec<KbAudit>, u64)> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let mut filter = String::from("scope_id=?");
        let mut values = vec![SqlValue::Text(scope_id)];
        if let Some(item_id) = item_id {
            filter.push_str(" AND item_id=?");
            values.push(SqlValue::Text(item_id.to_string()));
        }
        if let Some(action) = action {
            filter.push_str(" AND action=?");
            values.push(SqlValue::Text(action.to_owned()));
        }
        if let Some(actor) = actor {
            // Parameter binding, BINARY equality; never LIKE or interpolation.
            filter.push_str(" AND actor=?");
            values.push(SqlValue::Text(actor.to_owned()));
        }
        let total: i64 = self
            .db
            .query_row(
                &format!("SELECT COUNT(*) FROM kb_audits WHERE {filter}"),
                params_from_iter(values.iter()),
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        let mut page_values = values;
        page_values.push(SqlValue::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
        page_values.push(SqlValue::Integer(i64::try_from(offset).unwrap_or(i64::MAX)));
        let mut statement = self
            .db
            .prepare(&format!(
                "SELECT id,operation_id,item_id,action,actor,created_at
                 FROM kb_audits WHERE {filter}
                 ORDER BY created_at DESC,id DESC LIMIT ? OFFSET ?"
            ))
            .map_err(storage_error)?;
        let audits = statement
            .query_map(params_from_iter(page_values.iter()), audit_row)
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        Ok((audits, u64::try_from(total).unwrap_or_default()))
    }

    /// One narrow audit row: exact action result whitelist, canonical legacy
    /// digest over the stored raw text shapes, and no result/digest echo on any
    /// failure. The caller has already authorized the same scope Read Grant.
    pub(crate) fn kb_get_audit(&self, scope: KbScope, id: Uuid) -> KbResult<KbAuditDetail> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        #[allow(clippy::type_complexity)]
        let row: Option<(
            String,
            Option<String>,
            Option<String>,
            String,
            String,
            String,
            String,
            String,
            String,
        )> = self
            .db
            .query_row(
                "SELECT id,operation_id,item_id,action,actor,created_at,result_json,digest,scope_id
                     FROM kb_audits WHERE scope_id=?1 AND id=?2",
                params![scope_id, id.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                    ))
                },
            )
            .optional()
            .map_err(storage_error)?;
        let Some((
            id_raw,
            operation_raw,
            item_raw,
            action,
            actor,
            created_at,
            result_json,
            digest,
            stored_scope_id,
        )) = row
        else {
            return Err(not_found(
                scope,
                "id",
                "kb_audit_not_found",
                "audit row not found",
            ));
        };
        if !matches!(
            action.as_str(),
            "proposal.create"
                | "proposal.approve"
                | "proposal.reject"
                | "scope.archive"
                | "scope.restore"
        ) {
            return Err(conflict(
                scope,
                "action",
                "kb_audit_detail_unsupported",
                "audit action detail is unsupported",
            ));
        }
        let audit_id = Uuid::parse_str(&id_raw)
            .ok()
            .filter(|value| !value.is_nil())
            .ok_or_else(|| audit_result_invalid(scope))?;
        let operation_id = operation_raw
            .as_deref()
            .map(|value| {
                Uuid::parse_str(value)
                    .ok()
                    .filter(|value| !value.is_nil())
                    .ok_or_else(|| audit_result_invalid(scope))
            })
            .transpose()?;
        let item_id = item_raw
            .as_deref()
            .map(|value| {
                Uuid::parse_str(value)
                    .ok()
                    .filter(|value| !value.is_nil())
                    .ok_or_else(|| audit_result_invalid(scope))
            })
            .transpose()?;
        if result_json.len() > 65_536 {
            return Err(audit_result_invalid(scope));
        }
        let parsed: Value =
            serde_json::from_str(&result_json).map_err(|_| audit_result_invalid(scope))?;
        let result = audit_result_whitelist(scope, &action, parsed)?;
        // The legacy digest covers exactly the six legacy inputs. Use the
        // original stored text for scope_id/item_id, including null.
        let recomputed = value_digest(&json!({
            "action": &action,
            "scope_id": stored_scope_id,
            "item_id": item_raw,
            "actor": &actor,
            "result": &result,
            "scope": scope.as_str(),
        }))
        .map_err(storage_error)?;
        if !is_lower_hex_64(&digest) || digest != recomputed {
            return Err(conflict(
                scope,
                "digest",
                "kb_audit_digest_mismatch",
                "audit digest does not match the covered fields",
            ));
        }
        Ok(KbAuditDetail {
            audit: KbAudit {
                id: audit_id,
                operation_id,
                item_id,
                action,
                actor,
                created_at,
            },
            result,
            digest,
        })
    }

    /// Test-only direct INSERT so unit tests can prove that secret payload
    /// columns never reach the sanitized projection and that same-timestamp
    /// rows tie-break by id descending.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kb_test_insert_audit(
        &mut self,
        scope: KbScope,
        id: Uuid,
        operation_id: Option<Uuid>,
        item_id: Option<Uuid>,
        action: &str,
        actor: &str,
        result_json: &str,
        digest: &str,
        created_at: &str,
    ) -> KbResult<()> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        self.db
            .execute(
                "INSERT INTO kb_audits(id,operation_id,scope_id,item_id,action,actor,result_json,digest,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![
                    id.to_string(),
                    operation_id.map(|value| value.to_string()),
                    scope_id,
                    item_id.map(|value| value.to_string()),
                    action,
                    actor,
                    result_json,
                    digest,
                    created_at,
                ],
            )
            .map_err(storage_error)?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn kb_test_set_audit_metadata(
        &mut self,
        scope: KbScope,
        id: Uuid,
        operation_id: Option<Uuid>,
        created_at: &str,
    ) -> KbResult<()> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        self.db
            .execute(
                "UPDATE kb_audits SET operation_id=?1,created_at=?2
                 WHERE scope_id=?3 AND id=?4",
                params![
                    operation_id.map(|value| value.to_string()),
                    created_at,
                    scope_id,
                    id.to_string()
                ],
            )
            .map_err(storage_error)?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn kb_test_ops_count(&self) -> KbResult<usize> {
        let count: i64 = self
            .db
            .query_row("SELECT COUNT(*) FROM kb_ops", [], |row| row.get(0))
            .map_err(storage_error)?;
        Ok(usize::try_from(count).unwrap_or_default())
    }

    #[cfg(test)]
    pub(crate) fn kb_test_audits(&self, scope: KbScope) -> KbResult<Vec<(String, Value)>> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let mut statement = self
            .db
            .prepare(
                "SELECT action,result_json FROM kb_audits WHERE scope_id=?1 ORDER BY created_at,id",
            )
            .map_err(storage_error)?;
        let rows = statement
            .query_map([scope_id], |row| {
                let action: String = row.get(0)?;
                let raw: String = row.get(1)?;
                let value = serde_json::from_str(&raw).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?;
                Ok((action, value))
            })
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        Ok(rows)
    }

    // ------------------------------------------------------------------
    // Internals
    // ------------------------------------------------------------------

    fn kb_write<T>(&mut self, f: impl FnOnce(&Transaction<'_>) -> KbResult<T>) -> KbResult<T> {
        self.kb_write_immediate(f)
    }

    // BEGIN IMMEDIATE serializes the quota baseline, revision checks and write.
    fn kb_write_immediate<T>(
        &mut self,
        f: impl FnOnce(&Transaction<'_>) -> KbResult<T>,
    ) -> KbResult<T> {
        self.check_healthy()?;
        let result = (|| -> KbResult<T> {
            let tx = quota::begin(&mut self.db)?;
            let value = f(&tx)?;
            tx.commit()?;
            Ok(value)
        })();
        self.business_result(result)
    }

    // Archive/delete and the KB export ledger must remain possible at capacity
    // even if bounded audit or operation bookkeeping makes the transaction
    // slightly larger. An export is the documented offline inventory/recovery
    // route for a library that is already at or over its content quota, so its
    // audit must not be rejected by quota admission. The ledger row still
    // counts toward reported usage; only admission is skipped. A separate
    // retention bound and ledger quota for kb_audits/kb_ops is tracked by
    // audit finding KB-004.
    fn kb_write_repair<T>(
        &mut self,
        f: impl FnOnce(&Transaction<'_>) -> KbResult<T>,
    ) -> KbResult<T> {
        self.check_healthy()?;
        let result = (|| -> KbResult<T> {
            let tx = self
                .db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(storage_error)?;
            let value = f(&tx)?;
            tx.commit().map_err(storage_error)?;
            Ok(value)
        })();
        self.business_result(result)
    }

    pub(crate) fn kb_storage_usage(&self, scope: KbScope) -> KbResult<crate::kb::KbStorageUsage> {
        let id = self.kb_scope_id(scope)?.to_string();
        quota::status(&self.db, &id)
    }

    pub(crate) fn kb_set_storage_limit(&mut self, scope: KbScope, bytes: i64) -> KbResult<()> {
        self.check_healthy()?;
        let id = self.kb_scope_id(scope)?.to_string();
        let result = quota::set_limit(&self.db, &id, bytes);
        self.business_result(result)
    }
}

// ----------------------------------------------------------------------
// Item-level change proposals and review
// ----------------------------------------------------------------------

const PROPOSAL_SELECT: &str = "SELECT id,target_item_id,base_revision,candidate_json,
    candidate_digest,reason,status,revision,created_by,created_at,reviewed_by,reviewed_at,
    review_note,applied_revision,result_json,error_json,operation_id,archived
    FROM kb_change_proposals";

fn proposal_status(value: &str) -> rusqlite::Result<KbProposalStatus> {
    match value {
        "pending_review" => Ok(KbProposalStatus::PendingReview),
        "approved" => Ok(KbProposalStatus::Approved),
        "rejected" => Ok(KbProposalStatus::Rejected),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            6,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid proposal status {other}"),
            )),
        )),
    }
}

fn optional_json(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<Value>> {
    let raw: Option<String> = row.get(index)?;
    raw.map(|raw| {
        serde_json::from_str(&raw).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                index,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })
    })
    .transpose()
}

fn optional_timestamp_u64(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    let value: Option<i64> = row.get(index)?;
    value
        .map(|value| {
            u64::try_from(value).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Integer,
                    Box::new(error),
                )
            })
        })
        .transpose()
}

fn proposal_row(row: &Row<'_>, scope: KbScope) -> rusqlite::Result<KbChangeProposal> {
    let raw_candidate: String = row.get(3)?;
    let candidate: KbProposalCandidate = serde_json::from_str(&raw_candidate).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(KbChangeProposal {
        scope,
        id: uuid_column(row, 0)?,
        target_item_id: uuid_column(row, 1)?,
        base_revision: optional_timestamp_u64(row, 2)?,
        candidate,
        candidate_digest: row.get(4)?,
        reason: row.get(5)?,
        status: proposal_status(&row.get::<_, String>(6)?)?,
        revision: u64::try_from(row.get::<_, i64>(7)?).unwrap_or(1),
        created_by: row.get(8)?,
        created_at: row.get(9)?,
        reviewed_by: row.get(10)?,
        reviewed_at: row.get(11)?,
        review_note: row.get(12)?,
        applied_revision: optional_timestamp_u64(row, 13)?,
        result: optional_json(row, 14)?,
        error: optional_json(row, 15)?,
        operation_id: optional_uuid(row, 16)?,
        archived: row.get(17)?,
    })
}

fn has_pending_proposal(
    tx: &Transaction<'_>,
    scope_id: &str,
    target_item_id: Uuid,
) -> KbResult<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM kb_change_proposals
         WHERE scope_id=?1 AND target_item_id=?2 AND status='pending_review' AND archived=0)",
        params![scope_id, target_item_id.to_string()],
        |row| row.get(0),
    )
    .map_err(storage_error)
}

fn get_proposal_row(
    conn: &Connection,
    scope_id: &str,
    id: Uuid,
    scope: KbScope,
) -> KbResult<KbChangeProposal> {
    conn.query_row(
        &format!("{PROPOSAL_SELECT} WHERE id=?1 AND scope_id=?2"),
        params![id.to_string(), scope_id],
        |row| proposal_row(row, scope),
    )
    .optional()
    .map_err(storage_error)?
    .ok_or_else(|| {
        not_found(
            scope,
            "proposal_id",
            "kb_proposal_not_found",
            "proposal not found",
        )
    })
}

fn proposal_response(scope: KbScope, proposal: &KbChangeProposal) -> Value {
    json!({"scope": scope.as_str(), "proposal": proposal})
}

fn proposal_with_item(
    tx: &Transaction<'_>,
    scope: KbScope,
    scope_id: &str,
    proposal: &KbChangeProposal,
) -> KbResult<Value> {
    let mut response = proposal_response(scope, proposal);
    if let Some(row) = get_item_row(tx, scope_id, proposal.target_item_id)?
        && proposal.applied_revision == Some(u64::try_from(row.revision).unwrap_or(0))
    {
        response["item"] = json!(item_detail(tx, scope_id, &row)?);
    }
    Ok(response)
}

#[derive(Clone, Debug)]
struct EvidenceReplacement {
    before: Vec<KbEvidence>,
    desired: Vec<KbEvidence>,
    new_ids: BTreeSet<Uuid>,
    removed_ids: BTreeSet<Uuid>,
    changed: bool,
}

fn evidence_content(evidence: &KbEvidence) -> (KbEvidenceKind, String, String, String) {
    (
        evidence.kind,
        evidence.locator.clone(),
        evidence.excerpt.clone(),
        evidence.captured_at.clone(),
    )
}

fn validate_candidate_evidence_references(
    tx: &Transaction<'_>,
    scope_id: &str,
    target: Option<Uuid>,
    candidate: &KbProposalCandidate,
    scope: KbScope,
) -> KbResult<()> {
    let Some(items) = candidate.evidence.as_deref() else {
        return Ok(());
    };
    let mut seen = BTreeSet::new();
    for item in items {
        let Some(id) = item.id else {
            continue;
        };
        if id.is_nil() {
            return Err(invalid(
                scope,
                "evidence",
                "kb_evidence_id_invalid",
                "evidence id must be a non-nil UUID",
            ));
        }
        if !seen.insert(id) {
            return Err(invalid(
                scope,
                "evidence",
                "kb_evidence_id_duplicate",
                "evidence ids must be unique",
            ));
        }
        let Some(target) = target else {
            return Err(invalid(
                scope,
                "evidence",
                "kb_evidence_id_invalid",
                "new target evidence must not carry an id",
            ));
        };
        let exists: i64 = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM kb_evidence
                 WHERE id=?1 AND scope_id=?2 AND item_id=?3)",
                params![id.to_string(), scope_id, target.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        if exists == 0 {
            return Err(not_found(
                scope,
                "evidence",
                "kb_evidence_not_found",
                "evidence does not belong to the target item",
            ));
        }
    }
    Ok(())
}

fn plan_evidence_replacement(
    tx: &Transaction<'_>,
    scope_id: &str,
    target: Uuid,
    candidate: &KbProposalCandidate,
    scope: KbScope,
) -> KbResult<Option<EvidenceReplacement>> {
    let Some(items) = candidate.evidence.as_deref() else {
        return Ok(None);
    };
    let before = evidence_for_item(tx, scope_id, target)?;
    let mut current: BTreeMap<Uuid, KbEvidence> = before
        .iter()
        .cloned()
        .map(|evidence| (evidence.id, evidence))
        .collect();
    let mut seen = BTreeSet::new();
    let mut desired = Vec::with_capacity(items.len());
    let mut new_ids = BTreeSet::new();
    let now = now_timestamp();
    for item in items {
        let locator = item.locator.trim().to_owned();
        if locator.is_empty() {
            return Err(invalid(
                scope,
                "locator",
                "kb_locator_required",
                "evidence locator must not be blank",
            ));
        }
        let excerpt = item.excerpt.clone().unwrap_or_default();
        if let Some(id) = item.id {
            if !seen.insert(id) {
                return Err(invalid(
                    scope,
                    "evidence",
                    "kb_evidence_id_duplicate",
                    "evidence ids must be unique",
                ));
            }
            let current = current.remove(&id).ok_or_else(|| {
                not_found(
                    scope,
                    "evidence",
                    "kb_evidence_not_found",
                    "evidence does not belong to the target item",
                )
            })?;
            desired.push(KbEvidence {
                id,
                item_id: target,
                kind: item.kind,
                locator,
                excerpt,
                captured_at: item.captured_at.clone().unwrap_or(current.captured_at),
                created_at: current.created_at,
            });
        } else {
            let id = Uuid::new_v4();
            new_ids.insert(id);
            desired.push(KbEvidence {
                id,
                item_id: target,
                kind: item.kind,
                locator,
                excerpt,
                captured_at: item.captured_at.clone().unwrap_or_else(|| now.clone()),
                created_at: now.clone(),
            });
        }
    }
    let removed_ids = current.keys().copied().collect::<BTreeSet<_>>();
    let before_map: BTreeMap<Uuid, (KbEvidenceKind, String, String, String)> = before
        .iter()
        .filter(|evidence| !removed_ids.contains(&evidence.id))
        .map(|evidence| (evidence.id, evidence_content(evidence)))
        .collect();
    let desired_map: BTreeMap<Uuid, (KbEvidenceKind, String, String, String)> = desired
        .iter()
        .filter(|evidence| !new_ids.contains(&evidence.id))
        .map(|evidence| (evidence.id, evidence_content(evidence)))
        .collect();
    let changed = !new_ids.is_empty()
        || !removed_ids.is_empty()
        || before_map != desired_map
        || before.len() != desired.len();
    Ok(Some(EvidenceReplacement {
        before,
        desired,
        new_ids,
        removed_ids,
        changed,
    }))
}

fn apply_evidence_replacement(
    tx: &Transaction<'_>,
    scope_id: &str,
    target: Uuid,
    plan: &EvidenceReplacement,
) -> KbResult<()> {
    for id in &plan.removed_ids {
        tx.execute(
            "DELETE FROM kb_relation_evidence WHERE evidence_id=?1",
            [id.to_string()],
        )
        .map_err(storage_error)?;
        tx.execute(
            "DELETE FROM kb_evidence WHERE id=?1 AND scope_id=?2 AND item_id=?3",
            params![id.to_string(), scope_id, target.to_string()],
        )
        .map_err(storage_error)?;
    }
    for evidence in &plan.desired {
        if plan.new_ids.contains(&evidence.id) {
            tx.execute(
                "INSERT INTO kb_evidence(id,scope_id,item_id,kind,locator,excerpt,captured_at,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    evidence.id.to_string(),
                    scope_id,
                    target.to_string(),
                    evidence.kind.as_str(),
                    evidence.locator,
                    evidence.excerpt,
                    evidence.captured_at,
                    evidence.created_at
                ],
            )
            .map_err(storage_error)?;
        } else {
            tx.execute(
                "UPDATE kb_evidence SET kind=?1,locator=?2,excerpt=?3,captured_at=?4
                 WHERE id=?5 AND scope_id=?6 AND item_id=?7",
                params![
                    evidence.kind.as_str(),
                    evidence.locator,
                    evidence.excerpt,
                    evidence.captured_at,
                    evidence.id.to_string(),
                    scope_id,
                    target.to_string()
                ],
            )
            .map_err(storage_error)?;
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct RelationReplacement {
    before: Vec<KbRelation>,
    desired: Vec<KbRelation>,
    new_ids: BTreeSet<Uuid>,
    removed_ids: BTreeSet<Uuid>,
    modified_ids: BTreeSet<Uuid>,
    changed_ids: BTreeSet<Uuid>,
    affected: BTreeSet<Uuid>,
    changed: bool,
}

fn outgoing_relations(
    conn: &Connection,
    scope_id: &str,
    item_id: Uuid,
) -> KbResult<Vec<KbRelation>> {
    let mut statement = conn
        .prepare(
            "SELECT id,from_item_id,to_item_id,relation_type,direction,process_note,
                    structure_note,confidence,created_at,updated_at
             FROM kb_relations WHERE scope_id=?1 AND from_item_id=?2
             ORDER BY created_at, id",
        )
        .map_err(storage_error)?;
    let mut relations = statement
        .query_map(params![scope_id, item_id.to_string()], relation_row)
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    for relation in &mut relations {
        relation.evidence_ids = relation_evidence(conn, relation.id)?;
    }
    Ok(relations)
}

fn same_relation_content(left: &KbRelation, right: &KbRelation) -> bool {
    left.to_item_id == right.to_item_id
        && left.relation_type == right.relation_type
        && left.direction == right.direction
        && left.process_note == right.process_note
        && left.structure_note == right.structure_note
        && (left.confidence - right.confidence).abs() <= f64::EPSILON
        && left.evidence_ids == right.evidence_ids
}

fn relation_endpoint_conflict(scope: KbScope, current_revision: Option<u64>) -> RpcError {
    proposal_conflict(
        scope,
        "relation_endpoint_revisions",
        "kb_proposal_endpoint_conflict",
        "relation endpoint revisions no longer match",
        current_revision,
    )
}

fn validate_candidate_relation_endpoints(
    tx: &Transaction<'_>,
    scope_id: &str,
    target: Option<Uuid>,
    candidate: &KbProposalCandidate,
    scope: KbScope,
    approving: bool,
) -> KbResult<()> {
    let Some(relations) = candidate.relations.as_deref() else {
        return Ok(());
    };
    let Some(target) = target else {
        return Ok(());
    };
    let entries = candidate
        .relation_endpoint_revisions
        .as_deref()
        .ok_or_else(internal)?;
    let outgoing = outgoing_relations(tx, scope_id, target)?;
    let mut required: BTreeSet<Uuid> = outgoing
        .iter()
        .map(|relation| relation.to_item_id)
        .collect();
    required.extend(relations.iter().map(|relation| relation.to_item_id));
    required.remove(&target);
    let mut seen = BTreeSet::new();
    for entry in entries {
        if entry.item_id.is_nil() {
            return Err(invalid(
                scope,
                "relation_endpoint_revisions",
                "kb_relation_endpoint_id_invalid",
                "relation endpoint id must be a non-nil UUID",
            ));
        }
        if entry.item_id == target {
            return Err(invalid(
                scope,
                "relation_endpoint_revisions",
                "kb_relation_endpoint_target",
                "the target item must not appear in endpoint revisions",
            ));
        }
        if !seen.insert(entry.item_id) {
            return Err(invalid(
                scope,
                "relation_endpoint_revisions",
                "kb_relation_endpoint_duplicate",
                "relation endpoint ids must be unique",
            ));
        }
        if !required.contains(&entry.item_id) {
            if approving {
                return Err(relation_endpoint_conflict(scope, None));
            }
            return Err(invalid(
                scope,
                "relation_endpoint_revisions",
                "kb_relation_endpoint_set_mismatch",
                "endpoint revisions contain an unexpected item",
            ));
        }
    }
    if required.iter().any(|item_id| !seen.contains(item_id)) {
        if approving {
            return Err(relation_endpoint_conflict(scope, None));
        }
        return Err(invalid(
            scope,
            "relation_endpoint_revisions",
            "kb_relation_endpoint_set_mismatch",
            "endpoint revisions must cover every target outgoing and candidate endpoint",
        ));
    }
    for entry in entries {
        let endpoint = require_item(tx, scope_id, entry.item_id, scope)?;
        let current = u64::try_from(endpoint.revision).unwrap_or_default();
        if current != entry.revision {
            return Err(relation_endpoint_conflict(scope, Some(current)));
        }
    }
    Ok(())
}

fn validate_candidate_relation_refs(
    tx: &Transaction<'_>,
    scope_id: &str,
    target: Option<Uuid>,
    candidate: &KbProposalCandidate,
    scope: KbScope,
    include_evidence: bool,
    approving: bool,
) -> KbResult<()> {
    let Some(relations) = candidate.relations.as_deref() else {
        return Ok(());
    };
    let Some(target) = target else {
        return Err(invalid(
            scope,
            "relations",
            "kb_relation_new_target_unsupported",
            "new target proposals must not contain relations",
        ));
    };
    let outgoing = outgoing_relations(tx, scope_id, target)?;
    let outgoing_ids: BTreeSet<Uuid> = outgoing.iter().map(|relation| relation.id).collect();
    let mut seen_ids = BTreeSet::new();
    let mut identities = BTreeSet::new();
    for relation in relations {
        if relation.to_item_id == target {
            return Err(invalid(
                scope,
                "to_item_id",
                "kb_relation_self",
                "a relation cannot target the same item",
            ));
        }
        if let Some(id) = relation.id {
            if id.is_nil() {
                return Err(invalid(
                    scope,
                    "relations",
                    "kb_relation_id_invalid",
                    "relation id must be a non-nil UUID",
                ));
            }
            if !seen_ids.insert(id) {
                return Err(invalid(
                    scope,
                    "relations",
                    "kb_relation_id_duplicate",
                    "relation ids must be unique",
                ));
            }
            if !outgoing_ids.contains(&id) {
                return Err(invalid(
                    scope,
                    "relations",
                    "kb_relation_not_outgoing",
                    "relation id must belong to the target outgoing edges",
                ));
            }
        }
        if relation.process_note.trim().is_empty() || relation.structure_note.trim().is_empty() {
            return Err(invalid(
                scope,
                "process_note",
                "kb_relation_notes_required",
                "relations require process and structure notes",
            ));
        }
        check_text(
            &relation.process_note,
            MAX_TEXT_BYTES,
            scope,
            "process_note",
            "kb_text_too_long",
        )?;
        check_text(
            &relation.structure_note,
            MAX_TEXT_BYTES,
            scope,
            "structure_note",
            "kb_text_too_long",
        )?;
        check_confidence(relation.confidence, scope)?;
        let identity = (
            relation.to_item_id.to_string(),
            relation.relation_type.as_str().to_owned(),
            relation.direction.as_str().to_owned(),
        );
        if !identities.insert(identity) {
            return Err(conflict(
                scope,
                "relations",
                "kb_relation_exists",
                "the same relation already exists in the candidate",
            ));
        }
        require_item(tx, scope_id, relation.to_item_id, scope)?;
        if include_evidence {
            for evidence_id in &relation.evidence_ids {
                let evidence = require_evidence(tx, scope_id, *evidence_id, scope)?;
                if evidence.item_id != target && evidence.item_id != relation.to_item_id {
                    return Err(invalid(
                        scope,
                        "evidence_ids",
                        "kb_relation_evidence_scope",
                        "relation evidence must belong to one of the relation endpoints",
                    ));
                }
            }
        }
    }
    validate_candidate_relation_endpoints(tx, scope_id, Some(target), candidate, scope, approving)?;
    for relation in relations {
        if relation.relation_type.is_acyclic()
            && acyclic_path_exists_excluding_source(
                tx,
                scope_id,
                &relation.to_item_id.to_string(),
                &target.to_string(),
                &target.to_string(),
            )?
        {
            return Err(conflict(
                scope,
                "to_item_id",
                "kb_relation_cycle",
                "this relation would create a cycle",
            ));
        }
    }
    Ok(())
}

fn validate_candidate_relation_evidence(
    tx: &Transaction<'_>,
    scope_id: &str,
    target: Uuid,
    candidate: &KbProposalCandidate,
    scope: KbScope,
) -> KbResult<()> {
    let Some(relations) = candidate.relations.as_deref() else {
        return Ok(());
    };
    for relation in relations {
        for evidence_id in &relation.evidence_ids {
            let evidence = require_evidence(tx, scope_id, *evidence_id, scope)?;
            if evidence.item_id != target && evidence.item_id != relation.to_item_id {
                return Err(invalid(
                    scope,
                    "evidence_ids",
                    "kb_relation_evidence_scope",
                    "relation evidence must belong to one of the relation endpoints",
                ));
            }
        }
    }
    Ok(())
}

fn plan_relation_replacement(
    conn: &Connection,
    scope_id: &str,
    target: Uuid,
    candidate: &KbProposalCandidate,
    scope: KbScope,
) -> KbResult<Option<RelationReplacement>> {
    let Some(relations) = candidate.relations.as_deref() else {
        return Ok(None);
    };
    let before = outgoing_relations(conn, scope_id, target)?;
    let before_by_id: BTreeMap<Uuid, KbRelation> = before
        .iter()
        .cloned()
        .map(|relation| (relation.id, relation))
        .collect();
    let now = now_timestamp();
    let mut desired = Vec::with_capacity(relations.len());
    let mut new_ids = BTreeSet::new();
    let mut desired_ids = BTreeSet::new();
    for relation in relations {
        let id = match relation.id {
            Some(id) => id,
            None => {
                let id = Uuid::new_v4();
                new_ids.insert(id);
                id
            }
        };
        if !desired_ids.insert(id) {
            return Err(invalid(
                scope,
                "relations",
                "kb_relation_id_duplicate",
                "relation ids must be unique",
            ));
        }
        let created_at = match relation.id {
            Some(id) => before_by_id
                .get(&id)
                .map(|relation| relation.created_at.clone())
                .ok_or_else(internal)?,
            None => now.clone(),
        };
        desired.push(KbRelation {
            id,
            from_item_id: target,
            to_item_id: relation.to_item_id,
            relation_type: relation.relation_type,
            direction: relation.direction,
            process_note: relation.process_note.clone(),
            structure_note: relation.structure_note.clone(),
            confidence: relation.confidence,
            evidence_ids: relation.evidence_ids.clone(),
            created_at,
            updated_at: now.clone(),
        });
    }
    let removed_ids: BTreeSet<Uuid> = before_by_id
        .keys()
        .copied()
        .filter(|id| !desired_ids.contains(id))
        .collect();
    let mut modified_ids = BTreeSet::new();
    for relation in &desired {
        if new_ids.contains(&relation.id) {
            continue;
        }
        let Some(previous) = before_by_id.get(&relation.id) else {
            return Err(internal());
        };
        if !same_relation_content(previous, relation) {
            modified_ids.insert(relation.id);
        }
    }
    let mut changed_ids = removed_ids.clone();
    changed_ids.extend(new_ids.iter().copied());
    changed_ids.extend(modified_ids.iter().copied());
    let mut affected = BTreeSet::new();
    for relation in &before {
        if changed_ids.contains(&relation.id) && relation.to_item_id != target {
            affected.insert(relation.to_item_id);
        }
    }
    for relation in &desired {
        if changed_ids.contains(&relation.id) && relation.to_item_id != target {
            affected.insert(relation.to_item_id);
        }
    }
    Ok(Some(RelationReplacement {
        before,
        desired,
        new_ids,
        removed_ids,
        modified_ids,
        changed: !changed_ids.is_empty(),
        changed_ids,
        affected,
    }))
}

fn apply_relation_replacement(
    tx: &Transaction<'_>,
    scope_id: &str,
    target: Uuid,
    plan: &RelationReplacement,
) -> KbResult<()> {
    for id in plan.removed_ids.iter().chain(plan.modified_ids.iter()) {
        tx.execute(
            "DELETE FROM kb_relation_evidence WHERE relation_id=?1",
            [id.to_string()],
        )
        .map_err(storage_error)?;
        tx.execute(
            "DELETE FROM kb_relations WHERE id=?1 AND scope_id=?2 AND from_item_id=?3",
            params![id.to_string(), scope_id, target.to_string()],
        )
        .map_err(storage_error)?;
    }
    for relation in &plan.desired {
        if !plan.new_ids.contains(&relation.id) && !plan.modified_ids.contains(&relation.id) {
            continue;
        }
        tx.execute(
            "INSERT INTO kb_relations(id,scope_id,from_item_id,to_item_id,relation_type,direction,
                    process_note,structure_note,confidence,created_at,updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                relation.id.to_string(),
                scope_id,
                target.to_string(),
                relation.to_item_id.to_string(),
                relation.relation_type.as_str(),
                relation.direction.as_str(),
                relation.process_note,
                relation.structure_note,
                relation.confidence,
                relation.created_at,
                relation.updated_at
            ],
        )
        .map_err(storage_error)?;
        for evidence_id in &relation.evidence_ids {
            tx.execute(
                "INSERT INTO kb_relation_evidence(relation_id,evidence_id) VALUES (?1,?2)",
                params![relation.id.to_string(), evidence_id.to_string()],
            )
            .map_err(storage_error)?;
        }
    }
    Ok(())
}

fn acyclic_path_exists_excluding_source(
    tx: &Transaction<'_>,
    scope_id: &str,
    start: &str,
    target: &str,
    source: &str,
) -> KbResult<bool> {
    let exists: i64 = tx
        .query_row(
            "WITH RECURSIVE reach(id) AS (
                SELECT to_item_id FROM kb_relations
                 WHERE scope_id=?1 AND from_item_id=?2 AND from_item_id<>?4
                   AND relation_type IN ('causal','composition','dependency')
                UNION
                SELECT r.to_item_id FROM kb_relations r
                  JOIN reach ON r.from_item_id=reach.id
                 WHERE r.scope_id=?1 AND r.from_item_id<>?4
                   AND r.relation_type IN ('causal','composition','dependency')
             )
             SELECT EXISTS(SELECT 1 FROM reach WHERE id=?3)",
            params![scope_id, start, target, source],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    Ok(exists != 0)
}

impl Storage {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kb_create_proposal(
        &mut self,
        scope: KbScope,
        target_item_id: Option<Uuid>,
        base_revision: Option<u64>,
        candidate: &Value,
        candidate_digest: &str,
        reason: &str,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        self.kb_create_proposal_with_policy(
            scope,
            target_item_id,
            base_revision,
            candidate,
            candidate_digest,
            reason,
            actor,
            limits,
            operation,
            false,
            None,
        )
    }

    /// Model-originated proposals share the review/CAS/capacity/idempotency
    /// machinery. Existing targets must be active; new targets must name an
    /// existing category. Both are checked inside the IMMEDIATE transaction.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kb_create_model_proposal(
        &mut self,
        scope: KbScope,
        target_item_id: Option<Uuid>,
        base_revision: Option<u64>,
        candidate: &Value,
        candidate_digest: &str,
        reason: &str,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        self.kb_create_proposal_with_policy(
            scope,
            target_item_id,
            base_revision,
            candidate,
            candidate_digest,
            reason,
            actor,
            limits,
            operation,
            true,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kb_create_model_collection_proposal(
        &mut self,
        scope: KbScope,
        target: Uuid,
        base: u64,
        candidate: &Value,
        candidate_digest: &str,
        reason: &str,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
        collections: &crate::kb::ModelCollectionPatch,
    ) -> KbResult<Value> {
        self.kb_create_proposal_with_policy(
            scope,
            Some(target),
            Some(base),
            candidate,
            candidate_digest,
            reason,
            actor,
            limits,
            operation,
            true,
            Some(collections),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn kb_create_proposal_with_policy(
        &mut self,
        scope: KbScope,
        target_item_id: Option<Uuid>,
        base_revision: Option<u64>,
        candidate: &Value,
        candidate_digest: &str,
        reason: &str,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
        model_policy: bool,
        collections: Option<&crate::kb::ModelCollectionPatch>,
    ) -> KbResult<Value> {
        if collections.is_none()
            && candidate
                .as_object()
                .is_none_or(|candidate| candidate.is_empty())
        {
            return Err(invalid(
                scope,
                "candidate",
                "kb_proposal_candidate_empty",
                "proposal candidate must contain at least one field",
            ));
        }
        if target_item_id.is_none()
            && candidate
                .get("title")
                .and_then(Value::as_str)
                .is_none_or(|title| title.trim().is_empty())
        {
            return Err(invalid(
                scope,
                "title",
                "kb_proposal_title_required",
                "a new proposal target requires a title",
            ));
        }
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let scope_id_for_closure = scope_id.clone();
        let candidate_for_digest = candidate.clone();
        let candidate_for_validation = candidate.clone();
        self.kb_write_immediate(move |tx| {
            if let Some(stored) = operation_check(tx, scope, &scope_id_for_closure, operation)? {
                return Ok(stored);
            }
            if scope_archived_tx(tx, &scope_id_for_closure)? {
                return Err(conflict(
                    scope,
                    "scope",
                    "kb_scope_archived",
                    "archived knowledge base is read-only",
                ));
            }
            let computed = value_digest(&candidate_for_digest).map_err(storage_error)?;
            if computed != candidate_digest {
                return Err(invalid(
                    scope,
                    "candidate",
                    "kb_proposal_digest_invalid",
                    "candidate digest is invalid",
                ));
            }
            let target_is_new = target_item_id.is_none();
            let target_item_id = match target_item_id {
                Some(id) => {
                    let Some(current) = get_item_row(tx, &scope_id_for_closure, id)? else {
                        return Err(not_found(
                            scope,
                            "target_item_id",
                            "kb_item_not_found",
                            "target item not found",
                        ));
                    };
                    if model_policy && current.status != "active" {
                        // A draft target is reported exactly like a missing one so
                        // the model path cannot enumerate hidden drafts.
                        return Err(not_found(
                            scope,
                            "target_item_id",
                            "kb_item_not_found",
                            "target item not found",
                        ));
                    }
                    let Some(base) = base_revision else {
                        return Err(invalid(
                            scope,
                            "base_revision",
                            "kb_proposal_base_required",
                            "updating an existing item requires base_revision",
                        ));
                    };
                    let current_revision = u64::try_from(current.revision).unwrap_or_default();
                    if base != current_revision {
                        return Err(proposal_base_mismatch(scope, current_revision));
                    }
                    id
                }
                None => {
                    if base_revision.is_some() {
                        return Err(invalid(
                            scope,
                            "base_revision",
                            "kb_proposal_base_invalid",
                            "a new target must not have a base revision",
                        ));
                    }
                    Uuid::new_v4()
                }
            };
            let mut candidate_typed: KbProposalCandidate = serde_json::from_value(candidate_for_validation)
                .map_err(|_| internal())?;
            if let Some(collections)=collections {
                if !model_policy || target_is_new {return Err(internal());}
                candidate_typed=model_collections::materialize(tx,&scope_id_for_closure,target_item_id,scope,candidate_typed,collections,limits)?;
            }
            let candidate_value=if collections.is_some(){serde_json::to_value(&candidate_typed).map_err(storage_error)?}else{candidate_for_digest};
            let candidate_json=serde_json::to_string(&candidate_value).map_err(storage_error)?;
            let candidate_digest=if collections.is_some(){canonical_digest(&candidate_value)?}else{candidate_digest.to_owned()};
            if model_policy && target_is_new {
                let category_id = candidate_typed.category_id.ok_or_else(|| invalid(
                    scope, "category_id", "kb_proposal_incomplete", "new proposal requires a category"
                ))?;
                require_category(tx, &scope_id_for_closure, category_id, scope)?;
            }
            validate_candidate_evidence_references(
                tx,
                &scope_id_for_closure,
                if target_is_new { None } else { Some(target_item_id) },
                &candidate_typed,
                scope,
            )?;
            validate_candidate_relation_refs(
                tx,
                &scope_id_for_closure,
                if target_is_new { None } else { Some(target_item_id) },
                &candidate_typed,
                scope,
                true,
                false,
            )?;
            if has_pending_proposal(tx, &scope_id_for_closure, target_item_id)? {
                return Err(proposal_conflict(
                    scope,
                    "target_item_id",
                    "kb_proposal_pending",
                    "target already has a pending proposal",
                    None,
                ));
            }
            let before = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            let id = Uuid::new_v4();
            let created_at = now_timestamp();
            let base_revision = base_revision
                .map(|value| {
                    i64::try_from(value).map_err(|_| {
                        invalid(
                            scope,
                            "base_revision",
                            "kb_proposal_base_invalid",
                            "base revision is out of range",
                        )
                    })
                })
                .transpose()?;
            tx.execute(
                "INSERT INTO kb_change_proposals(id,scope_id,target_item_id,base_revision,
                    candidate_json,candidate_digest,reason,status,revision,created_by,created_at,operation_id)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,'pending_review',1,?8,?9,?10)",
                params![
                    id.to_string(),
                    scope_id_for_closure,
                    target_item_id.to_string(),
                    base_revision,
                    candidate_json,
                    candidate_digest,
                    reason,
                    actor,
                    created_at,
                    operation.map(|operation| operation.id.to_string())
                ],
            )
            .map_err(storage_error)?;
            let proposal = get_proposal_row(tx, &scope_id_for_closure, id, scope)?;
            if proposal.archived { return Err(proposal_not_pending(scope)); }
            let response = proposal_response(scope, &proposal);
            let after = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            enforce_total_growth(before, after, limits, scope)?;
            audit(
                tx,
                scope,
                operation,
                &scope_id_for_closure,
                Some(&target_item_id.to_string()),
                "proposal.create",
                actor,
                &json!({
                    "proposal_id": proposal.id,
                    "target_item_id": proposal.target_item_id,
                    "base_revision": proposal.base_revision,
                    "candidate_digest": proposal.candidate_digest,
                    "status": proposal.status.as_str(),
                }),
            )?;
            record_operation(tx, operation, &scope_id_for_closure, &response)?;
            Ok(response)
        })
    }

    pub(crate) fn kb_list_proposals(
        &self,
        scope: KbScope,
        status: Option<KbProposalStatus>,
        tags: &[Uuid],
        archived: Option<bool>,
        offset: usize,
        limit: usize,
    ) -> KbResult<(Vec<KbChangeProposal>, u64)> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let mut filter = String::from("scope_id=?1");
        let mut values: Vec<SqlValue> = if let Some(status) = status {
            filter.push_str(" AND status=?2");
            vec![
                SqlValue::Text(scope_id.clone()),
                SqlValue::Text(status.as_str().to_owned()),
            ]
        } else {
            vec![SqlValue::Text(scope_id.clone())]
        };
        if let Some(archived) = archived {
            filter.push_str(if archived {
                " AND archived=1"
            } else {
                " AND archived=0"
            });
        }
        if !tags.is_empty() {
            let marks = vec!["?"; tags.len()].join(",");
            filter.push_str(&format!(" AND (EXISTS(SELECT 1 FROM json_each(candidate_json,'$.tags') WHERE value IN ({marks}))
                OR (json_type(candidate_json,'$.tags') IS NULL AND target_item_id IN
                    (SELECT item_id FROM kb_item_tags WHERE tag_id IN ({marks}))))"));
            values.extend(
                tags.iter()
                    .chain(tags.iter())
                    .map(|tag| SqlValue::Text(tag.to_string())),
            );
        }
        let total: i64 = self
            .db
            .query_row(
                &format!("SELECT COUNT(*) FROM kb_change_proposals WHERE {filter}"),
                params_from_iter(values.iter()),
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        values.push(SqlValue::Integer(limit as i64));
        values.push(SqlValue::Integer(offset as i64));
        let mut statement = self
            .db
            .prepare(&format!(
                "{PROPOSAL_SELECT} WHERE {filter} ORDER BY created_at DESC, id LIMIT ? OFFSET ?"
            ))
            .map_err(storage_error)?;
        let rows = statement
            .query_map(params_from_iter(values.iter()), |row| {
                proposal_row(row, scope)
            })
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        Ok((rows, u64::try_from(total).unwrap_or_default()))
    }

    pub(crate) fn kb_get_proposal(
        &self,
        scope: KbScope,
        id: Uuid,
        include_archived: bool,
    ) -> KbResult<KbChangeProposal> {
        let proposal =
            get_proposal_row(&self.db, &self.kb_scope_id(scope)?.to_string(), id, scope)?;
        if !include_archived && proposal.archived {
            return Err(not_found(
                scope,
                "proposal_id",
                "kb_proposal_not_found",
                "proposal not found",
            ));
        }
        Ok(proposal)
    }

    pub(crate) fn kb_approve_proposal(
        &mut self,
        scope: KbScope,
        id: Uuid,
        expected_revision: u64,
        actor: &str,
        limits: &KbLimits,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let scope_id_for_closure = scope_id.clone();
        self.kb_write_immediate(move |tx| {
            if scope_archived_tx(tx, &scope_id_for_closure)? {
                return Err(conflict(
                    scope,
                    "scope",
                    "kb_scope_archived",
                    "archived knowledge base is read-only",
                ));
            }
            let proposal = get_proposal_row(tx, &scope_id_for_closure, id, scope)?;
            if proposal.archived { return Err(proposal_not_pending(scope)); }
            let candidate_value =
                serde_json::to_value(&proposal.candidate).map_err(storage_error)?;
            if value_digest(&candidate_value).map_err(storage_error)?
                != proposal.candidate_digest
            {
                return Err(proposal_conflict(
                    scope,
                    "candidate",
                    "kb_proposal_digest_mismatch",
                    "proposal candidate digest changed",
                    None,
                ));
            }
            if proposal.status == KbProposalStatus::Approved {
                return proposal_with_item(tx, scope, &scope_id_for_closure, &proposal);
            }
            if proposal.status == KbProposalStatus::Rejected {
                return Err(proposal_not_pending(scope));
            }
            if proposal.revision != expected_revision {
                return Err(proposal_conflict(
                    scope,
                    "expected_revision",
                    "kb_proposal_conflict",
                    "proposal revision conflict",
                    Some(proposal.revision),
                ));
            }
            let candidate = normalize_candidate(proposal.candidate.clone(), scope, limits)?;
            let target = proposal.target_item_id;
            let current = get_item_row_any(tx, &scope_id_for_closure, target)?;
            if current.as_ref().is_some_and(|row| row.archived) {
                return Err(conflict(
                    scope,
                    "target_item_id",
                    "kb_item_archived",
                    "target item is archived; reject or archive the proposal",
                ));
            }
            let before = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            let applied_revision;
            if let Some(current) = current {
                let base = proposal.base_revision.ok_or_else(|| {
                    proposal_base_mismatch(scope, u64::try_from(current.revision).unwrap_or(0))
                })?;
                let current_revision = u64::try_from(current.revision).unwrap_or_default();
                if base != current_revision {
                    return Err(proposal_base_mismatch(scope, current_revision));
                }
                let title = match candidate.title.as_deref() {
                    Some(value) => checked_title(value, scope)?,
                    None => current.title.clone(),
                };
                let body = candidate.body.clone().unwrap_or_else(|| current.body.clone());
                let process = candidate
                    .process
                    .clone()
                    .unwrap_or_else(|| current.process.clone());
                let structure = candidate
                    .structure
                    .clone()
                    .unwrap_or_else(|| current.structure.clone());
                let relation_summary = candidate
                    .relation_summary
                    .clone()
                    .unwrap_or_else(|| current.relation_summary.clone());
                let confidence = candidate.confidence.unwrap_or(current.confidence);
                let category_id = candidate.category_id.unwrap_or(current.category_id);
                check_text(&body, MAX_TEXT_BYTES, scope, "body", "kb_text_too_long")?;
                for (field, value) in [
                    ("process", &process),
                    ("structure", &structure),
                    ("relation_summary", &relation_summary),
                ] {
                    check_text(value, MAX_TEXT_BYTES, scope, field, "kb_text_too_long")?;
                }
                check_confidence(confidence, scope)?;
                check_active_elements(scope, &process, &structure, &relation_summary)?;
                require_category(tx, &scope_id_for_closure, category_id, scope)?;
                let tags = match candidate.tags.as_ref() {
                    Some(tags) => normalize_tag_ids(tags, scope)?,
                    None => load_tag_ids(tx, &target.to_string()).map_err(storage_error)?,
                };
                let labels = match candidate.related_labels.as_ref() {
                    Some(labels) => normalize_labels(labels, scope)?,
                    None => load_labels(tx, &target.to_string()).map_err(storage_error)?,
                };
                require_tags(tx, &scope_id_for_closure, &tags, scope)?;
                validate_candidate_evidence_references(
                    tx,
                    &scope_id_for_closure,
                    Some(target),
                    &candidate,
                    scope,
                )?;
                let evidence_plan = plan_evidence_replacement(
                    tx,
                    &scope_id_for_closure,
                    target,
                    &candidate,
                    scope,
                )?;
                validate_candidate_relation_refs(
                    tx,
                    &scope_id_for_closure,
                    Some(target),
                    &candidate,
                    scope,
                    false,
                    true,
                )?;
                let evidence_endpoint_changes = if let Some(plan) = &evidence_plan {
                    evidence_links::removed_endpoints(
                        tx, &scope_id_for_closure, target, &plan.removed_ids,
                    )?
                } else {
                    BTreeMap::new()
                };
                let relation_plan = plan_relation_replacement(
                    tx,
                    &scope_id_for_closure,
                    target,
                    &candidate,
                    scope,
                )?;
                let mut changed = serde_json::Map::new();
                if current.title != title {
                    changed.insert("title".into(), json!({"before": current.title, "after": title}));
                }
                if current.body != body {
                    changed.insert("body".into(), json!({"before": current.body, "after": body}));
                }
                if current.process != process {
                    changed.insert(
                        "process".into(),
                        json!({"before": current.process, "after": process}),
                    );
                }
                if current.structure != structure {
                    changed.insert(
                        "structure".into(),
                        json!({"before": current.structure, "after": structure}),
                    );
                }
                if current.relation_summary != relation_summary {
                    changed.insert(
                        "relation_summary".into(),
                        json!({"before": current.relation_summary, "after": relation_summary}),
                    );
                }
                if (current.confidence - confidence).abs() > f64::EPSILON {
                    changed.insert(
                        "confidence".into(),
                        json!({"before": current.confidence, "after": confidence}),
                    );
                }
                if current.category_id != category_id {
                    changed.insert(
                        "category_id".into(),
                        json!({"before": current.category_id, "after": category_id}),
                    );
                }
                let current_tags = load_tag_ids(tx, &target.to_string()).map_err(storage_error)?;
                if current_tags != tags {
                    changed.insert("tags".into(), json!({"before": current_tags, "after": tags}));
                }
                let current_labels = load_labels(tx, &target.to_string()).map_err(storage_error)?;
                if current_labels != labels {
                    changed.insert(
                        "related_labels".into(),
                        json!({"before": current_labels, "after": labels}),
                    );
                }
                if current.status != "active" {
                    changed.insert(
                        "status".into(),
                        json!({"before": current.status, "after": "active"}),
                    );
                }
                if let Some(plan) = &evidence_plan
                    && plan.changed
                {
                    apply_evidence_replacement(tx, &scope_id_for_closure, target, plan)?;
                    let after_evidence = evidence_for_item(tx, &scope_id_for_closure, target)?;
                    changed.insert(
                        "evidence".into(),
                        json!({"before": plan.before, "after": after_evidence}),
                    );
                }
                validate_candidate_relation_evidence(
                    tx,
                    &scope_id_for_closure,
                    target,
                    &candidate,
                    scope,
                )?;
                let relation_after = if let Some(plan) = &relation_plan
                    && plan.changed
                {
                    apply_relation_replacement(tx, &scope_id_for_closure, target, plan)?;
                    let after = outgoing_relations(tx, &scope_id_for_closure, target)?;
                    changed.insert(
                        "relations".into(),
                        json!({"before": &plan.before, "after": &after}),
                    );
                    Some(after)
                } else {
                    None
                };
                let updated_at = now_timestamp();
                if changed.is_empty() {
                    applied_revision = current_revision;
                } else {
                    let next = current_revision + 1;
                    let updated = tx
                        .execute(
                            "UPDATE kb_items SET title=?1,body=?2,process=?3,structure=?4,
                                    relation_summary=?5,confidence=?6,status='active',category_id=?7,
                                    revision=?8,updated_at=?9
                             WHERE id=?10 AND scope_id=?11 AND revision=?12",
                            params![
                                title,
                                body,
                                process,
                                structure,
                                relation_summary,
                                confidence,
                                category_id.to_string(),
                                next as i64,
                                updated_at,
                                target.to_string(),
                                scope_id_for_closure,
                                current.revision
                            ],
                        )
                        .map_err(storage_error)?;
                    if updated != 1 {
                        return Err(proposal_conflict(
                            scope,
                            "base_revision",
                            "kb_proposal_base_mismatch",
                            "item changed while applying the proposal",
                            Some(current_revision),
                        ));
                    }
                    tx.execute(
                        "DELETE FROM kb_item_tags WHERE item_id=?1",
                        [target.to_string()],
                    )
                    .map_err(storage_error)?;
                    for tag in &tags {
                        tx.execute(
                            "INSERT INTO kb_item_tags(item_id,tag_id) VALUES (?1,?2)",
                            params![target.to_string(), tag.to_string()],
                        )
                        .map_err(storage_error)?;
                    }
                    tx.execute(
                        "DELETE FROM kb_item_related_labels WHERE item_id=?1",
                        [target.to_string()],
                    )
                    .map_err(storage_error)?;
                    for label in &labels {
                        tx.execute(
                            "INSERT INTO kb_item_related_labels(item_id,label,label_key) VALUES (?1,?2,?3)",
                            params![target.to_string(), label, name_key(label)],
                        )
                        .map_err(storage_error)?;
                    }
                    let row = require_item(tx, &scope_id_for_closure, target, scope)?;
                    fts_upsert(tx, &row)?;
                    insert_revision(
                        tx,
                        &scope_id_for_closure,
                        &target.to_string(),
                        next,
                        "proposal.approved",
                        &Value::Object(changed),
                        current.confidence,
                        confidence,
                        actor,
                        limits.revision_retention,
                    )?;
                    enforce_item_size(
                        tx,
                        &scope_id_for_closure,
                        &target.to_string(),
                        limits,
                        scope,
                    )?;
                    let mut affected = evidence_endpoint_changes
                        .keys().copied().collect::<BTreeSet<_>>();
                    if let Some(plan) = &relation_plan {
                        affected.extend(plan.affected.iter().copied());
                    }
                    for endpoint in &affected {
                        let mut endpoint_changed = serde_json::Map::new();
                        if let (Some(plan), Some(after_relations)) = (&relation_plan, &relation_after)
                            && plan.affected.contains(endpoint)
                        {
                            let before = plan.before.iter()
                                .filter(|r| plan.changed_ids.contains(&r.id) && r.to_item_id == *endpoint)
                                .cloned().collect::<Vec<_>>();
                            let after = after_relations.iter()
                                .filter(|r| plan.changed_ids.contains(&r.id) && r.to_item_id == *endpoint)
                                .cloned().collect::<Vec<_>>();
                            endpoint_changed.insert(
                                "relations".into(), json!({"before": before, "after": after}),
                            );
                        }
                        if let Some(references) = evidence_endpoint_changes.get(endpoint) {
                            endpoint_changed.insert(
                                "relation_evidence_removed".into(),
                                evidence_links::change(target, *references),
                            );
                        }
                        bump_item_revision(
                            tx, &scope_id_for_closure, &endpoint.to_string(),
                            "proposal.approved", &Value::Object(endpoint_changed),
                            actor, limits.revision_retention, None,
                        )?;
                        enforce_item_size(
                            tx, &scope_id_for_closure, &endpoint.to_string(), limits, scope,
                        )?;
                    }
                    applied_revision = next;
                }
            } else {
                if proposal.base_revision.is_some() {
                    return Err(proposal_base_mismatch(scope, 0));
                }
                validate_candidate_relation_refs(
                    tx,
                    &scope_id_for_closure,
                    None,
                    &candidate,
                    scope,
                    false,
                    true,
                )?;
                validate_candidate_evidence_references(
                    tx,
                    &scope_id_for_closure,
                    None,
                    &candidate,
                    scope,
                )?;
                let title = candidate.title.as_deref().ok_or_else(|| {
                    invalid(
                        scope,
                        "title",
                        "kb_proposal_incomplete",
                        "new proposal requires a title",
                    )
                })?;
                let title = checked_title(title, scope)?;
                let category_id = candidate.category_id.ok_or_else(|| {
                    invalid(
                        scope,
                        "category_id",
                        "kb_proposal_incomplete",
                        "new proposal requires a category",
                    )
                })?;
                let body = candidate.body.clone().unwrap_or_default();
                let process = candidate.process.clone().unwrap_or_default();
                let structure = candidate.structure.clone().unwrap_or_default();
                let relation_summary = candidate.relation_summary.clone().unwrap_or_default();
                let confidence = candidate.confidence.unwrap_or(crate::kb::DEFAULT_CONFIDENCE);
                let tags = candidate
                    .tags
                    .as_deref()
                    .map(|tags| normalize_tag_ids(tags, scope))
                    .transpose()?
                    .unwrap_or_default();
                let labels = candidate
                    .related_labels
                    .as_deref()
                    .map(|labels| normalize_labels(labels, scope))
                    .transpose()?
                    .unwrap_or_default();
                check_text(&body, MAX_TEXT_BYTES, scope, "body", "kb_text_too_long")?;
                for (field, value) in [
                    ("process", &process),
                    ("structure", &structure),
                    ("relation_summary", &relation_summary),
                ] {
                    check_text(value, MAX_TEXT_BYTES, scope, field, "kb_text_too_long")?;
                }
                check_confidence(confidence, scope)?;
                check_active_elements(scope, &process, &structure, &relation_summary)?;
                let generated_captured_at = now_timestamp();
                let evidence_items = candidate
                    .evidence
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .map(|evidence| NewEvidence {
                        kind: evidence.kind,
                        locator: evidence.locator.trim().to_owned(),
                        excerpt: evidence.excerpt.clone().unwrap_or_default(),
                        captured_at: evidence
                            .captured_at
                            .clone()
                            .unwrap_or_else(|| generated_captured_at.clone()),
                    })
                    .collect::<Vec<_>>();
                insert_item_with_id(
                    tx,
                    scope,
                    &scope_id_for_closure,
                    &NewItem {
                        category_id,
                        title: &title,
                        body: &body,
                        process: &process,
                        structure: &structure,
                        relation_summary: &relation_summary,
                        confidence,
                        status: KbItemStatus::Active,
                        tags: &tags,
                        labels: &labels,
                        actor,
                        change_summary: "proposal.approved",
                        evidence: evidence_items,
                        record_evidence_change: candidate.evidence.is_some(),
                    },
                    limits,
                    target,
                )?;
                applied_revision = 1;
            }
            let after = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            enforce_total_growth(before, after, limits, scope)?;
            let proposal_revision = proposal.revision + 1;
            let result = json!({"item_id": target, "revision": applied_revision});
            let reviewed_at = now_timestamp();
            let updated = tx
                .execute(
                    "UPDATE kb_change_proposals
                     SET status='approved',revision=?1,reviewed_by=?2,reviewed_at=?3,
                         applied_revision=?4,result_json=?5,error_json=NULL
                     WHERE id=?6 AND scope_id=?7 AND status='pending_review' AND revision=?8",
                    params![
                        proposal_revision as i64,
                        actor,
                        reviewed_at,
                        applied_revision as i64,
                        serde_json::to_string(&result).map_err(storage_error)?,
                        id.to_string(),
                        scope_id_for_closure,
                        proposal.revision as i64
                    ],
                )
                .map_err(storage_error)?;
            if updated != 1 {
                return Err(proposal_conflict(
                    scope,
                    "proposal_id",
                    "kb_proposal_conflict",
                    "proposal changed while applying",
                    Some(proposal.revision),
                ));
            }
            let approved = get_proposal_row(tx, &scope_id_for_closure, id, scope)?;
            audit(
                tx,
                scope,
                None,
                &scope_id_for_closure,
                Some(&target.to_string()),
                "proposal.approve",
                actor,
                &json!({
                    "proposal_id": id,
                    "target_item_id": target,
                    "proposal_revision": approved.revision,
                    "applied_revision": applied_revision,
                }),
            )?;
            proposal_with_item(tx, scope, &scope_id_for_closure, &approved)
        })
    }

    pub(crate) fn kb_reject_proposal(
        &mut self,
        scope: KbScope,
        id: Uuid,
        expected_revision: u64,
        reason: &str,
        actor: &str,
        limits: &KbLimits,
    ) -> KbResult<Value> {
        self.kb_require_writable(scope)?;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let scope_id_for_closure = scope_id.clone();
        self.kb_write_repair(move |tx| {
            if scope_archived_tx(tx, &scope_id_for_closure)? {
                return Err(conflict(
                    scope,
                    "scope",
                    "kb_scope_archived",
                    "archived knowledge base is read-only",
                ));
            }
            let proposal = get_proposal_row(tx, &scope_id_for_closure, id, scope)?;
            if proposal.archived {
                return Err(proposal_not_pending(scope));
            }
            if proposal.status == KbProposalStatus::Rejected {
                return Ok(proposal_response(scope, &proposal));
            }
            if proposal.status == KbProposalStatus::Approved {
                return Err(proposal_not_pending(scope));
            }
            if proposal.revision != expected_revision {
                return Err(proposal_conflict(
                    scope,
                    "expected_revision",
                    "kb_proposal_conflict",
                    "proposal revision conflict",
                    Some(proposal.revision),
                ));
            }
            let before = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            let reviewed_at = now_timestamp();
            let updated = tx
                .execute(
                    "UPDATE kb_change_proposals
                     SET status='rejected',revision=revision+1,reviewed_by=?1,reviewed_at=?2,
                         review_note=?3,result_json=NULL,error_json=NULL
                     WHERE id=?4 AND scope_id=?5 AND status='pending_review' AND revision=?6",
                    params![
                        actor,
                        reviewed_at,
                        reason,
                        id.to_string(),
                        scope_id_for_closure,
                        proposal.revision as i64
                    ],
                )
                .map_err(storage_error)?;
            if updated != 1 {
                return Err(proposal_conflict(
                    scope,
                    "proposal_id",
                    "kb_proposal_conflict",
                    "proposal changed while rejecting",
                    Some(proposal.revision),
                ));
            }
            let after = usage_bytes(tx, &scope_id_for_closure).map_err(storage_error)?;
            enforce_total_growth(before, after, limits, scope)?;
            let rejected = get_proposal_row(tx, &scope_id_for_closure, id, scope)?;
            audit(
                tx,
                scope,
                None,
                &scope_id_for_closure,
                Some(&rejected.target_item_id.to_string()),
                "proposal.reject",
                actor,
                &json!({
                    "proposal_id": id,
                    "target_item_id": rejected.target_item_id,
                    "revision": rejected.revision,
                }),
            )?;
            Ok(proposal_response(scope, &rejected))
        })
    }
}

// ----------------------------------------------------------------------
// Workspace -> global merge with frozen create/update mappings
// ----------------------------------------------------------------------

fn merge_selection_item_ids(job: &MergeJobRow) -> KbResult<Option<Vec<Uuid>>> {
    let selection: Value = serde_json::from_str(&job.selection_json).map_err(|_| internal())?;
    let ids = selection
        .get("item_ids")
        .and_then(Value::as_array)
        .map(|ids| {
            ids.iter()
                .filter_map(Value::as_str)
                .filter_map(|id| Uuid::parse_str(id).ok())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(if ids.is_empty() { None } else { Some(ids) })
}

fn merge_current_source_snapshot(
    conn: &Connection,
    job: &MergeJobRow,
    workspace_id: Uuid,
) -> KbResult<MergeSourceSnapshot> {
    let selection = merge_selection_item_ids(job)?;
    let mut snapshot = merge_source_snapshot(
        conn,
        KbScope::Workspace,
        &job.source_scope_id.to_string(),
        workspace_id,
        selection.as_deref(),
    )?;
    if let Some(update) = merge_job_update(job) {
        snapshot.selection["update"] = update;
    }
    merge_bind_saved_source_policy(conn, &mut snapshot, job)?;
    Ok(snapshot)
}

fn merge_current_source_digest(
    conn: &Connection,
    job: &MergeJobRow,
    workspace_id: Uuid,
) -> KbResult<String> {
    Ok(merge_current_source_snapshot(conn, job, workspace_id)?.digest)
}

fn merge_job_revision_conflict(current: u64) -> RpcError {
    RpcError::new(wire::CONFLICT, "merge job revision conflict").with_data(json!({
        "section":"kb","scope":"workspace","field":"expected_revision",
        "code":"kb_merge_revision_mismatch","current_revision":current,
    }))
}

fn merge_update_job_state(
    conn: &Connection,
    job_id: Uuid,
    status: &str,
    error: Option<&str>,
    completed: bool,
) -> KbResult<()> {
    conn.execute(
        "UPDATE kb_merge_jobs SET status=?1,error_json=?2,completed_at=
            CASE WHEN ?3 THEN ?4 ELSE completed_at END,
            updated_at=?4,revision=revision+1
         WHERE id=?5",
        params![
            status,
            error.map(|code| json!({"code":code}).to_string()),
            completed,
            now_timestamp(),
            job_id.to_string()
        ],
    )
    .map_err(storage_error)?;
    Ok(())
}

fn merge_finalize_status(
    conn: &Connection,
    job: &MergeJobRow,
) -> KbResult<(&'static str, Option<String>)> {
    let pending: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM kb_merge_units WHERE job_id=?1 AND status IN ('pending')",
            [job.id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    if pending > 0 {
        return Ok(("partial", Some("kb_merge_partial".into())));
    }
    let failed: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM kb_merge_units
             WHERE job_id=?1 AND (status IN ('failed','conflict')
                OR (status='skipped' AND error_code IS NOT NULL))",
            [job.id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    if failed > 0 {
        return Ok(("partial", Some("kb_merge_partial".into())));
    }
    Ok(("completed", None))
}

#[path = "kb_merge_workspace.rs"]
mod merge_workspace;
use merge_workspace::{merge_source_require_active, merge_source_usage};

#[path = "kb_merge_source.rs"]
mod merge_source;
use merge_source::{
    merge_allows_archived_source, merge_bind_saved_source_policy, merge_bind_source_policy,
};

#[path = "kb_merge_admission.rs"]
mod merge_admission;
use merge_admission::{merge_begin_source_maintenance, merge_source_busy};

#[path = "kb_merge_collections.rs"]
mod merge_collections;
use merge_collections::{merge_collection_changes, merge_union_labels};

#[path = "kb_merge_groups.rs"]
mod merge_groups;

#[path = "kb_merge_mapping.rs"]
mod merge_mapping;
use merge_mapping::{
    merge_explicit_changes, merge_explicit_item_target, merge_explicit_mapping_history,
    merge_explicit_response_limit, merge_has_item_source,
};

impl Storage {
    pub(crate) fn kb_merge_preview(
        &self,
        scope: impl Into<MergeSourceOptions>,
        item_ids: Option<&[Uuid]>,
        update: Option<&MergeUpdateOptions>,
        limits: &KbLimits,
    ) -> KbResult<Value> {
        let source_options = scope.into();
        let scope = source_options.scope;
        if scope != KbScope::Workspace {
            return Err(invalid(
                KbScope::Workspace,
                "source_scope",
                "kb_merge_scope_unsupported",
                "merge source must be the current workspace",
            ));
        }
        self.check_healthy().map_err(storage_error)?;
        let (workspace_id, source_id) = self.kb_resolve_merge_source(source_options)?;
        let scope_id = source_id.to_string();
        // Source digests, target conflicts and capacity belong to one snapshot.
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let mut snapshot = merge_source_snapshot(&tx, scope, &scope_id, workspace_id, item_ids)?;
        merge_bind_source_policy(
            &tx,
            &mut snapshot,
            source_options.allow_archived_source,
            source_options.source_workspace_id.is_some(),
        )?;
        let update_source_items = merge_apply_update_selection(&mut snapshot, update, scope)?;
        let target_scope_id = self.kb_scope_id(KbScope::Global)?;
        let mut target_changes = None;
        let update_output = if update.is_some() {
            let busy = merge_other_job_busy(&tx, &scope_id, None)?;
            let target_scope = target_scope_id.to_string();
            let (mut actions, mut conflicts) = match build_merge_plan(
                &tx,
                snapshot.clone(),
                target_scope_id,
                update,
                update_source_items.as_ref(),
            ) {
                Ok(plan) => {
                    target_changes =
                        merge_explicit_changes(&tx, &plan)?.map(|details| details.summary);
                    (
                        merge_plan_actions(&plan.units, &plan.conflicts),
                        plan.conflicts,
                    )
                }
                Err(error) => {
                    if update.is_some_and(MergeUpdateOptions::is_explicit) {
                        return Err(error);
                    }
                    let code = merge_error_code(&error);
                    let (actions, conflicts) = merge_preview_update_actions(
                        &tx,
                        &snapshot,
                        &target_scope,
                        update_source_items.as_ref(),
                        false,
                    )?;
                    let mut conflicts = conflicts.as_array().cloned().unwrap_or_default();
                    conflicts.push(json!({
                        "kind":"merge","source_ref":null,"target_ref":null,"code":code
                    }));
                    (actions, conflicts)
                }
            };
            if busy {
                conflicts.push(json!({
                    "kind":"job","source_ref":null,"target_ref":null,
                    "code":"kb_merge_history_busy"
                }));
            }
            actions["conflict"] = json!(conflicts.len());
            Some((actions, Value::Array(conflicts)))
        } else {
            None
        };
        let capacity = merge_source_usage(&tx, &scope_id, limits)?;
        let mut response = json!({
            "scope":"workspace",
            "source_scope":"workspace",
            "target_scope":"global",
            "source_scope_id":scope_id,
            "target_scope_id":target_scope_id,
            "source_digest":snapshot.digest,
            "source_snapshot":merge_source_snapshot_value(&snapshot),
            "counts":snapshot.counts,
            "excluded":snapshot.excluded,
            "selection":snapshot.selection,
            "busy":snapshot.busy,
            "capacity":capacity,
        });
        if let Some((actions, conflicts)) = update_output {
            response["actions"] = actions;
            response["conflicts"] = conflicts;
        }
        if let Some(changes) = target_changes {
            response["target_changes"] = changes;
        }
        merge_explicit_response_limit(&response, update)?;
        tx.commit().map_err(storage_error)?;
        Ok(response)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn kb_merge_plan(
        &mut self,
        source_scope: impl Into<MergeSourceOptions>,
        target_scope: KbScope,
        item_ids: Option<Vec<Uuid>>,
        expected_source_digest: Option<String>,
        update: Option<MergeUpdateOptions>,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        self.kb_merge_plan_inner(
            source_scope,
            target_scope,
            item_ids,
            expected_source_digest,
            update,
            actor,
            limits,
            operation,
            None,
            None,
        )
    }

    pub(crate) fn kb_merge_candidate_plan(
        &mut self,
        args: &crate::kb::MergeCandidatePlanArgs,
        update: Option<MergeUpdateOptions>,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
    ) -> KbResult<Value> {
        args.validate()?;
        self.kb_merge_plan_inner(
            MergeSourceOptions {
                scope: KbScope::Workspace,
                source_workspace_id: args.source_workspace_id,
                allow_archived_source: args.allow_archived_source,
            },
            KbScope::Global,
            None,
            None,
            update,
            actor,
            limits,
            operation,
            Some(args),
            None,
        )
    }

    pub(crate) fn kb_merge_organization_plan(
        &mut self,
        args: &crate::kb::MergeCandidatePlanArgs,
        parent: &crate::kb::OrganizationArgs,
        update: Option<MergeUpdateOptions>,
        actor: &str,
        limits: &KbLimits,
        operation: &KbOperation,
    ) -> KbResult<Value> {
        args.validate()?;
        self.kb_merge_plan_inner(
            MergeSourceOptions {
                scope: KbScope::Workspace,
                source_workspace_id: args.source_workspace_id,
                allow_archived_source: args.allow_archived_source,
            },
            KbScope::Global,
            None,
            None,
            update,
            actor,
            limits,
            Some(operation),
            Some(args),
            Some(parent),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn kb_merge_plan_inner(
        &mut self,
        source_scope: impl Into<MergeSourceOptions>,
        target_scope: KbScope,
        item_ids: Option<Vec<Uuid>>,
        expected_source_digest: Option<String>,
        update: Option<MergeUpdateOptions>,
        actor: &str,
        limits: &KbLimits,
        operation: Option<&KbOperation>,
        candidate_args: Option<&crate::kb::MergeCandidatePlanArgs>,
        organization_parent: Option<&crate::kb::OrganizationArgs>,
    ) -> KbResult<Value> {
        let source_options = source_scope.into();
        let source_scope = source_options.scope;
        if source_scope != KbScope::Workspace || target_scope != KbScope::Global {
            return Err(invalid(
                KbScope::Workspace,
                "scope",
                "kb_merge_scope_unsupported",
                "merge is limited to the current workspace and global scope",
            ));
        }
        let (workspace_id, source_id) = self.kb_resolve_merge_source(source_options)?;
        if !source_options.allow_archived_source {
            merge_source_require_active(&self.db, source_id)?;
        }
        self.kb_require_writable(KbScope::Global)?;
        let target_id = self.kb_scope_id(target_scope)?;
        let source_id_string = source_id.to_string();
        let target_id_string = target_id.to_string();
        let actor = actor.to_owned();
        let gate = (workspace_id == self.workspace_id).then(|| self.workspace_gate());
        let mut source_maintenance = None;
        let result = self.kb_write_immediate(|tx| {
            if let Some(stored) = operation_check(tx, source_scope, &source_id_string, operation)? {
                return Ok(stored);
            }
            source_maintenance = merge_begin_source_maintenance(gate.as_ref(), tx, workspace_id)?;
            if !source_options.allow_archived_source {
                merge_source_require_active(tx, source_id)?;
            }
            let candidate_source = candidate_args
                .map(|args| merge_candidate_plan::source(tx, workspace_id, source_id, args, limits))
                .transpose()?;
            let (mut source, candidate_review, candidate_conflicts, candidate_content_edits) =
                if let Some(candidate) = candidate_source {
                    (
                        candidate.source,
                        Some(candidate.review),
                        candidate.conflicts,
                        candidate.content_edits,
                    )
                } else {
                    let mut source = merge_source_snapshot(
                        tx,
                        source_scope,
                        &source_id_string,
                        workspace_id,
                        item_ids.as_deref(),
                    )?;
                    merge_bind_source_policy(
                        tx,
                        &mut source,
                        source_options.allow_archived_source,
                        source_options.source_workspace_id.is_some(),
                    )?;
                    (source, None, Vec::new(), None)
                };
            let update_source_items =
                merge_apply_update_selection(&mut source, update.as_ref(), source_scope)?;
            // Create and update jobs both write the global target, so no
            // direction may plan while another job is still active on this
            // source scope.
            if let Some(parent)=organization_parent {
                let saved=merge_job(tx,&source_id_string,parent.job_id)?;
                if saved.status!="planned" || saved.cancel_requested!=0 || saved.revision!=parent.expected_revision || saved.plan_digest!=parent.plan_digest
                    || candidate_args.is_none() {
                    return Err(merge_history_busy());
                }
                merge_candidate_review::checked_plan(tx,workspace_id,&saved,limits)?;
            }
            if merge_other_job_busy(tx, &source_id_string, organization_parent.map(|parent|parent.job_id))? {
                return Err(merge_history_busy());
            }
            if merge_snapshot_busy(&source.busy) {
                return Err(merge_source_busy_error(&source.busy));
            }
            if let Some(expected) = expected_source_digest.as_deref()
                && expected != source.digest
            {
                return Err(merge_stale(&source.digest));
            }
            let jobs: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM kb_merge_jobs WHERE source_scope_id=?1",
                    [&source_id_string],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            if jobs >= MAX_MERGE_JOBS_PER_SOURCE {
                return Err(capacity(
                    KbScope::Workspace,
                    "jobs",
                    "kb_merge_quota",
                    "merge job quota is full",
                ));
            }
            let mut plan = build_merge_plan(
                tx,
                source,
                target_id,
                update.as_ref(),
                update_source_items.as_ref(),
            )?;
            plan.conflicts.extend(candidate_conflicts);
            let target_changes = merge_explicit_changes(tx, &plan)?;
            let plan_actions = plan
                .update
                .as_ref()
                .map(|_| merge_plan_actions(&plan.units, &plan.conflicts));
            let plan_digest = merge_plan_digest(&plan)?;
            let job_id = Uuid::new_v4();
            let now = now_timestamp();
            let conflicts = Value::Array(plan.conflicts.clone());
            let mut summary = json!({
                "excluded": plan.source.excluded,
                "conflicts": conflicts,
                "target_state": plan.target_state.clone(),
            });
            if let Some(review) = candidate_review {
                summary["candidate_review"] = review;
                summary["candidate_target_digests"] = merge_candidate_review::freeze(tx, &plan)?;
            }
            if let Some(edits) = candidate_content_edits {
                summary["candidate_content_edits"] = edits;
            }
            if let Some(changes) = &target_changes {
                summary["target_changes"] = changes.summary.clone();
                summary["collection_details"] = merge_collections::saved_details(
                    changes.collections.clone(),
                    job_id,
                    &plan_digest,
                    workspace_id,
                    source_id,
                    target_id,
                )?;
            }
            if let Some(actions) = &plan_actions {
                summary["actions"] = actions.clone();
            }
            tx.execute(
                "INSERT INTO kb_merge_jobs(id,source_scope_id,target_scope_id,status,
                    plan_digest,source_digest,target_digest,selection_json,summary_json,
                    created_by,created_at,updated_at,cancel_requested,revision)
                 VALUES (?1,?2,?3,'planned',?4,?5,?6,?7,?8,?9,?10,?10,0,1)",
                params![
                    job_id.to_string(),
                    source_id_string,
                    target_id_string,
                    plan_digest,
                    plan.source.digest,
                    plan.target_digest,
                    serde_json::to_string(&plan.source.selection).map_err(storage_error)?,
                    serde_json::to_string(&summary).map_err(storage_error)?,
                    actor,
                    now
                ],
            )
            .map_err(storage_error)?;
            for unit in &plan.units {
                tx.execute(
                    "INSERT INTO kb_merge_units(id,job_id,ordinal,kind,action,source_ref,
                        source_digest,target_id,base_target_revision,unit_digest,status,error_code)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                    params![
                        unit.id.to_string(),
                        job_id.to_string(),
                        unit.ordinal as i64,
                        unit.kind,
                        unit.action,
                        unit.source_ref.to_string(),
                        unit.source_digest,
                        unit.target_id.to_string(),
                        unit.base_target_revision.map(|value| value as i64),
                        unit.unit_digest,
                        unit.status,
                        unit.error_code
                    ],
                )
                .map_err(storage_error)?;
            }
            for mapping in &plan.mappings {
                tx.execute(
                    "INSERT INTO kb_merge_mappings(job_id,kind,source_ref,source_key,
                        target_id,target_key,digest,status,error_code)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![
                        job_id.to_string(),
                        mapping.kind,
                        mapping.source_ref.to_string(),
                        mapping.source_key,
                        mapping.target_id.to_string(),
                        mapping.target_key,
                        mapping.digest,
                        mapping.status,
                        mapping.error_code
                    ],
                )
                .map_err(storage_error)?;
            }
            let job = merge_job(tx, &source_id_string, job_id)?;
            let units = merge_units_for_job(tx, job_id)?
                .iter()
                .map(merge_unit_value)
                .collect::<Vec<_>>();
            let mappings = merge_mappings_for_job(tx, job_id)?
                .iter()
                .map(merge_mapping_value)
                .collect::<Vec<_>>();
            let source_snapshot = merge_source_snapshot_value(&plan.source);
            let target_counts = counts(tx, &target_id_string).map_err(storage_error)?;
            let target_used =
                u64::try_from(usage_bytes(tx, &target_id_string).map_err(storage_error)?)
                    .unwrap_or_default();
            let mut plan_counts = plan.source.counts.clone();
            if let Some(counts) = plan_counts.as_object_mut() {
                counts.insert("units".into(), json!(units.len()));
                counts.insert("mappings".into(), json!(mappings.len()));
            }
            let mut response = json!({
                "scope":"workspace",
                "source_scope":"workspace",
                "target_scope":"global",
                "source_scope_id":source_id_string,
                "target_scope_id":target_id,
                "job":merge_job_with_details(tx, &job)?,
                "plan_digest":plan_digest,
                "source_digest":plan.source.digest,
                "target_digest":plan.target_digest,
                "source_snapshot":source_snapshot,
                "target_snapshot":{
                    "scope_id":target_id,
                    "digest":plan.target_digest,
                    "counts":target_counts,
                    "capacity":{
                        "used_bytes":target_used,
                        "limit_bytes":limits.max_total_bytes,
                    },
                },
                "counts":plan_counts,
                "selection":plan.source.selection,
                "excluded":plan.source.excluded,
                "busy":plan.source.busy,
                "conflicts":plan.conflicts,
                "units":units,
                "mappings":mappings,
            });
            if let Some(actions) = plan_actions {
                response["actions"] = actions;
            }
            if let Some(changes) = target_changes {
                response["target_changes"] = changes.summary;
            }
            merge_explicit_response_limit(&response, update.as_ref())?;
            if candidate_args.is_some() {
                merge_candidates::check_response(&response)?;
            }
            record_operation(tx, operation, &source_id_string, &response)?;
            if let Some(parent)=organization_parent {
                tx.execute("UPDATE kb_merge_units SET status='skipped',error_code=NULL,applied_at=?1 WHERE job_id=?2 AND status='pending'",
                    params![now,parent.job_id.to_string()]).map_err(storage_error)?;
                tx.execute("UPDATE kb_merge_jobs SET status='cancelled',cancel_requested=1,error_json=NULL,completed_at=?1,updated_at=?1,revision=revision+1 WHERE id=?2",
                    params![now,parent.job_id.to_string()]).map_err(storage_error)?;
                audit(tx,KbScope::Global,None,&target_id_string,None,"merge.organize",&actor,
                    &json!({"organization_id":parent.operation_id,"parent_job_id":parent.job_id,"candidate_job_id":job_id,"requires_review":true,"source_unchanged":true}))?;
            }
            Ok(response)
        });
        drop(source_maintenance);
        result
    }

    pub(crate) fn kb_merge_list(
        &self,
        source_scope: impl Into<MergeSourceOptions>,
    ) -> KbResult<Value> {
        let source_options = source_scope.into();
        let source_scope = source_options.scope;
        if source_scope != KbScope::Workspace {
            return Err(invalid(
                KbScope::Workspace,
                "source_scope",
                "kb_merge_scope_unsupported",
                "merge jobs are scoped to the current workspace",
            ));
        }
        let (_, source_id) = self.kb_resolve_merge_source(source_options)?;
        let source_id = source_id.to_string();
        let mut statement = self
            .db
            .prepare(&format!(
                "{MERGE_JOB_SELECT} WHERE source_scope_id=?1 ORDER BY created_at DESC,id"
            ))
            .map_err(storage_error)?;
        // Each saved job may hold a bounded private collection record. Stream
        // jobs so listing never accumulates all of those records in memory.
        let jobs = statement
            .query_map([&source_id], merge_job_row)
            .map_err(storage_error)?;
        let mut values = Vec::new();
        for job in jobs {
            values.push(merge_job_value(&self.db, &job.map_err(storage_error)?)?);
        }
        Ok(json!({
            "scope":"workspace",
            "source_scope":"workspace",
            "target_scope":"global",
            "jobs":values,
            "total":values.len(),
        }))
    }

    pub(crate) fn kb_merge_get(
        &self,
        source_scope: impl Into<MergeSourceOptions>,
        job_id: Uuid,
    ) -> KbResult<Value> {
        let source_options = source_scope.into();
        let source_scope = source_options.scope;
        if source_scope != KbScope::Workspace {
            return Err(invalid(
                KbScope::Workspace,
                "source_scope",
                "kb_merge_scope_unsupported",
                "merge jobs are scoped to the current workspace",
            ));
        }
        let (_, source_id) = self.kb_resolve_merge_source(source_options)?;
        let source_id = source_id.to_string();
        let job = merge_job(&self.db, &source_id, job_id)?;
        Ok(json!({
            "scope":"workspace",
            "source_scope":"workspace",
            "target_scope":"global",
            "job":merge_job_with_details(&self.db, &job)?,
        }))
    }
}

impl Storage {
    pub(crate) fn kb_merge_apply_start(
        &mut self,
        source_scope: impl Into<MergeSourceOptions>,
        job_id: Uuid,
        plan_digest: &str,
        _actor: &str,
        _limits: &KbLimits,
    ) -> KbResult<Value> {
        let source_options = source_scope.into();
        let source_scope = source_options.scope;
        self.check_healthy()?;
        if source_scope != KbScope::Workspace {
            return Err(invalid(
                KbScope::Workspace,
                "source_scope",
                "kb_merge_scope_unsupported",
                "merge jobs are scoped to the current workspace",
            ));
        }
        let (workspace_id, source_id) = self.kb_resolve_merge_source(source_options)?;
        let source_id = source_id.to_string();
        let gate = (workspace_id == self.workspace_id).then(|| self.workspace_gate());
        let tx = quota::begin(&mut self.db)?;
        let job = merge_job(&tx, &source_id, job_id)?;
        merge_candidate_plan::require_active_job(&job)?;
        if job.plan_digest != plan_digest {
            return Err(
                RpcError::new(wire::CONFLICT, "merge plan digest mismatch").with_data(json!({
                    "section":"kb","scope":"workspace","field":"plan_digest",
                    "code":"kb_merge_digest_mismatch",
                })),
            );
        }
        if matches!(
            job.status.as_str(),
            "completed" | "cancelled" | "conflict" | "failed"
        ) {
            let value = merge_apply_response(&tx, &job)?;
            tx.commit()?;
            return Ok(value);
        }
        let _source_maintenance = merge_begin_source_maintenance(gate.as_ref(), &tx, workspace_id)?;
        // Terminal jobs replay above, so this only gates jobs that are about
        // to write. Excluding the job itself keeps a v10 create-only job that
        // is already in flight resumable after the upgrade.
        if merge_other_job_busy(&tx, &source_id, Some(job.id))? {
            return Err(merge_history_busy());
        }
        let source_archived = scope_archived_tx(&tx, &source_id)?;
        let target_archived = scope_archived_tx(&tx, &job.target_scope_id.to_string())?;
        if (source_archived && !merge_allows_archived_source(&job)?) || target_archived {
            return Err(conflict(
                KbScope::Global,
                "scope",
                "kb_scope_archived",
                "archived knowledge base is read-only",
            ));
        }
        let source = match merge_current_source_snapshot(&tx, &job, workspace_id) {
            Ok(source) => source,
            Err(error)
                if error
                    .data
                    .as_ref()
                    .and_then(|data| data.get("code"))
                    .and_then(Value::as_str)
                    == Some("kb_merge_item_not_active") =>
            {
                merge_update_job_state(&tx, job.id, "conflict", Some("kb_merge_plan_stale"), true)?;
                tx.commit()?;
                return Err(merge_stale(&job.source_digest));
            }
            Err(error) if merge_error_code(&error) == "kb_merge_source_policy_stale" => {
                merge_update_job_state(
                    &tx,
                    job.id,
                    "conflict",
                    Some("kb_merge_source_policy_stale"),
                    true,
                )?;
                tx.commit()?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if merge_snapshot_busy(&source.busy) {
            return Err(merge_source_busy_error(&source.busy));
        }
        if source.digest != job.source_digest {
            merge_update_job_state(&tx, job.id, "conflict", Some("kb_merge_plan_stale"), true)?;
            tx.commit()?;
            return Err(merge_stale(&source.digest));
        }
        let units = merge_units_for_job(&tx, job.id)?;
        let mappings = merge_mappings_for_job(&tx, job.id)?;
        if job.status == "planned" {
            let Some(plan_state) = merge_plan_target_state(&job) else {
                merge_update_job_state(
                    &tx,
                    job.id,
                    "conflict",
                    Some("kb_merge_target_stale"),
                    true,
                )?;
                tx.commit()?;
                return Err(merge_target_stale("target_digest"));
            };
            let current_target_state = merge_current_target_state(&tx, &job, &units, &mappings)?;
            if current_target_state != plan_state {
                merge_update_job_state(
                    &tx,
                    job.id,
                    "conflict",
                    Some("kb_merge_target_stale"),
                    true,
                )?;
                tx.commit()?;
                return Err(merge_target_stale("target_digest"));
            }
            let current_target_digest = canonical_digest(&current_target_state)?;
            if current_target_digest != job.target_digest {
                merge_update_job_state(
                    &tx,
                    job.id,
                    "conflict",
                    Some("kb_merge_target_stale"),
                    true,
                )?;
                tx.commit()?;
                return Err(merge_target_stale("target_digest"));
            }
            let conflicts = merge_plan_conflicts(&job);
            let current_plan_digest = merge_job_plan_digest(
                &source,
                &job,
                &units,
                &mappings,
                &conflicts,
                &current_target_digest,
            )?;
            if current_plan_digest != job.plan_digest {
                merge_update_job_state(&tx, job.id, "conflict", Some("kb_merge_plan_stale"), true)?;
                tx.commit()?;
                return Err(merge_stale(&source.digest));
            }
        }
        if let Err(error) =
            merge_validate_target_for_job(&tx, &job, &units, &mappings, Some(&source))
        {
            let code = merge_error_code(&error);
            merge_update_job_state(&tx, job.id, "conflict", Some(&code), true)?;
            tx.commit()?;
            return Err(error);
        }
        tx.execute(
            "UPDATE kb_merge_jobs SET status='applying',
                confirmed_at=COALESCE(confirmed_at,?1),updated_at=?1,revision=revision+1
             WHERE id=?2",
            params![now_timestamp(), job.id.to_string()],
        )
        .map_err(storage_error)?;
        let job = merge_job(&tx, &source_id, job_id)?;
        let value = merge_apply_response(&tx, &job)?;
        tx.commit()?;
        Ok(value)
    }

    pub(crate) fn kb_merge_apply_step(
        &mut self,
        source_scope: impl Into<MergeSourceOptions>,
        job_id: Uuid,
        actor: &str,
        limits: &KbLimits,
    ) -> KbResult<Value> {
        let source_options = source_scope.into();
        let source_scope = source_options.scope;
        self.check_healthy()?;
        if source_scope != KbScope::Workspace {
            return Err(invalid(
                KbScope::Workspace,
                "source_scope",
                "kb_merge_scope_unsupported",
                "merge jobs are scoped to the current workspace",
            ));
        }
        let (workspace_id, source_id) = self.kb_resolve_merge_source(source_options)?;
        let source_id = source_id.to_string();
        let gate = (workspace_id == self.workspace_id).then(|| self.workspace_gate());
        let actor = actor.to_owned();
        // Only the unit writes content. Control updates to an existing job
        // must remain writable even when its source has no quota headroom.
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage_error)?;
        let job = merge_job(&tx, &source_id, job_id)?;
        merge_candidate_plan::require_active_job(&job)?;
        if job.status != "applying" && job.status != "partial" {
            let value = merge_apply_response(&tx, &job)?;
            tx.commit().map_err(storage_error)?;
            return Ok(value);
        }
        let _source_maintenance =
            match merge_begin_source_maintenance(gate.as_ref(), &tx, workspace_id) {
                Ok(guard) => guard,
                Err(error) if merge_error_code(&error) == "kb_merge_source_busy" => {
                    merge_mark_partial_control(
                        &tx,
                        job.id,
                        job.target_scope_id,
                        &actor,
                        "kb_merge_source_busy",
                    )?;
                    let job = merge_job(&tx, &source_id, job_id)?;
                    let value = merge_apply_response(&tx, &job)?;
                    tx.commit().map_err(storage_error)?;
                    return Ok(value);
                }
                Err(error) => return Err(error),
            };
        let source_archived = scope_archived_tx(&tx, &source_id)?;
        let target_archived = scope_archived_tx(&tx, &job.target_scope_id.to_string())?;
        if (source_archived && !merge_allows_archived_source(&job)?) || target_archived {
            merge_mark_partial_control(
                &tx,
                job.id,
                job.target_scope_id,
                &actor,
                "kb_scope_archived",
            )?;
            let job = merge_job(&tx, &source_id, job_id)?;
            let value = merge_apply_response(&tx, &job)?;
            tx.commit().map_err(storage_error)?;
            return Ok(value);
        }
        if job.cancel_requested != 0 {
            tx.execute(
                "UPDATE kb_merge_units SET status='skipped',error_code=NULL,applied_at=?1
                 WHERE job_id=?2 AND status='pending'",
                params![now_timestamp(), job_id.to_string()],
            )
            .map_err(storage_error)?;
            merge_update_job_state(&tx, job_id, "cancelled", None, true)?;
            let job = merge_job(&tx, &source_id, job_id)?;
            let value = merge_apply_response(&tx, &job)?;
            tx.commit().map_err(storage_error)?;
            return Ok(value);
        }
        let units = merge_units_for_job(&tx, job_id)?;
        let mappings = merge_mappings_for_job(&tx, job_id)?;
        let source = match merge_current_source_snapshot(&tx, &job, workspace_id) {
            Ok(source) => source,
            Err(error)
                if error
                    .data
                    .as_ref()
                    .and_then(|data| data.get("code"))
                    .and_then(Value::as_str)
                    == Some("kb_merge_item_not_active") =>
            {
                merge_mark_partial_control(
                    &tx,
                    job_id,
                    job.target_scope_id,
                    &actor,
                    "kb_merge_plan_stale",
                )?;
                let job = merge_job(&tx, &source_id, job_id)?;
                let value = merge_apply_response(&tx, &job)?;
                tx.commit().map_err(storage_error)?;
                return Ok(value);
            }
            Err(error) if merge_error_code(&error) == "kb_merge_source_policy_stale" => {
                merge_mark_partial_control(
                    &tx,
                    job.id,
                    job.target_scope_id,
                    &actor,
                    "kb_merge_source_policy_stale",
                )?;
                let job = merge_job(&tx, &source_id, job_id)?;
                let value = merge_apply_response(&tx, &job)?;
                tx.commit().map_err(storage_error)?;
                return Ok(value);
            }
            Err(error) => return Err(error),
        };
        let validation_source = (source.digest == job.source_digest).then_some(&source);
        if let Err(error) =
            merge_validate_target_for_job(&tx, &job, &units, &mappings, validation_source)
        {
            let code = merge_error_code(&error);
            merge_update_job_state(&tx, job_id, "conflict", Some(&code), true)?;
            tx.commit().map_err(storage_error)?;
            return Err(error);
        }
        let unit = tx
            .query_row(
                &format!("{MERGE_UNIT_SELECT} WHERE job_id=?1 AND status='pending' ORDER BY ordinal LIMIT 1"),
                [job_id.to_string()],
                merge_unit_row,
            )
            .optional()
            .map_err(storage_error)?;
        if let Some(pending) = &unit {
            let busy = merge_source_busy(&tx, workspace_id)?;
            if merge_snapshot_busy(&busy) {
                merge_update_job_state(
                    &tx,
                    job_id,
                    "partial",
                    Some("kb_merge_source_busy"),
                    false,
                )?;
                audit(
                    &tx,
                    KbScope::Global,
                    None,
                    &job.target_scope_id.to_string(),
                    None,
                    "merge.partial",
                    &actor,
                    &json!({
                        "job_id":job_id,
                        "status":"partial",
                        "error":"kb_merge_source_busy",
                        "pending_unit_id":pending.id,
                    }),
                )?;
                let job = merge_job(&tx, &source_id, job_id)?;
                let value = merge_apply_response(&tx, &job)?;
                tx.commit().map_err(storage_error)?;
                return Ok(value);
            }
        }
        let Some(unit) = unit else {
            let existing_error = job
                .error_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|value| value.get("code").and_then(Value::as_str).map(str::to_owned));
            let (status, error) = match merge_finalize_status(&tx, &job)? {
                ("completed", None) => match merge_current_source_digest(&tx, &job, workspace_id) {
                    Ok(current) if current == job.source_digest => ("completed", None),
                    _ => ("partial", Some("kb_merge_source_changed".to_owned())),
                },
                ("partial", _) => (
                    "partial",
                    existing_error.or_else(|| Some("kb_merge_partial".to_owned())),
                ),
                (status, error) => (status, error),
            };
            merge_update_job_state(&tx, job_id, status, error.as_deref(), true)?;
            audit(
                &tx,
                KbScope::Global,
                None,
                &job.target_scope_id.to_string(),
                None,
                if status == "completed" {
                    "merge.complete"
                } else {
                    "merge.partial"
                },
                &actor,
                &json!({"job_id":job_id,"status":status}),
            )?;
            let job = merge_job(&tx, &source_id, job_id)?;
            let value = merge_apply_response(&tx, &job)?;
            tx.commit().map_err(storage_error)?;
            return Ok(value);
        };

        let group = if unit.kind == "item" {
            merge_groups::saved_group(&job, unit.source_ref)?
        } else {
            None
        };
        let before = usage_bytes(&tx, &job.target_scope_id.to_string()).map_err(storage_error)?;
        let quota_before = quota::usage(&tx).map_err(storage_error)?;
        tx.execute_batch("SAVEPOINT merge_unit")
            .map_err(storage_error)?;
        let target_scope_id = job.target_scope_id.to_string();
        let result = match unit.kind.as_str() {
            "item" if group.is_some() => merge_groups::apply_group(
                &tx,
                &job,
                &source,
                group.as_ref().ok_or_else(internal)?,
                &target_scope_id,
                &actor,
                limits,
            ),
            "item" => merge_apply_item(
                &tx,
                &job,
                &unit,
                &source_id,
                workspace_id,
                &target_scope_id,
                None,
                &actor,
                limits,
            ),
            "relation" => merge_apply_relation(
                &tx,
                &job,
                &unit,
                &source_id,
                &target_scope_id,
                workspace_id,
                None,
                &actor,
                limits,
            ),
            _ => Err(internal()),
        };
        let failure = match result {
            Ok(()) => {
                let after = usage_bytes(&tx, &target_scope_id).map_err(storage_error)?;
                match enforce_total_growth(before, after, limits, KbScope::Global) {
                    Ok(()) => quota::growth_error(&tx, &quota_before).map_err(storage_error)?,
                    Err(error) => Some(error),
                }
            }
            Err(error) => Some(error),
        };
        if let Some(error) = failure {
            tx.execute_batch("ROLLBACK TO merge_unit; RELEASE merge_unit")
                .map_err(storage_error)?;
            let code = merge_error_code(&error);
            let status = merge_failure_status(&code);
            if let Some(group) = &group {
                for member in units.iter().filter(|member| {
                    member.kind == "item" && group.source_item_ids.contains(&member.source_ref)
                }) {
                    merge_update_unit(&tx, member.id, status, None, Some(&code))?;
                }
            } else {
                merge_update_unit(&tx, unit.id, status, None, Some(&code))?;
            }
            merge_update_job_state(&tx, job_id, "partial", Some(&code), false)?;
        } else {
            tx.execute_batch("RELEASE merge_unit")
                .map_err(storage_error)?;
        }
        let job = merge_job(&tx, &source_id, job_id)?;
        let value = merge_apply_response(&tx, &job)?;
        tx.commit().map_err(storage_error)?;
        Ok(value)
    }

    pub(crate) fn kb_merge_cancel(
        &mut self,
        source_scope: impl Into<MergeSourceOptions>,
        job_id: Uuid,
        expected_revision: u64,
        actor: &str,
    ) -> KbResult<Value> {
        let source_options = source_scope.into();
        let source_scope = source_options.scope;
        self.check_healthy()?;
        if source_scope != KbScope::Workspace {
            return Err(invalid(
                KbScope::Workspace,
                "source_scope",
                "kb_merge_scope_unsupported",
                "merge jobs are scoped to the current workspace",
            ));
        }
        let (_, source_id) = self.kb_resolve_merge_source(source_options)?;
        let source_id = source_id.to_string();
        let actor = actor.to_owned();
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage_error)?;
        let job = merge_job(&tx, &source_id, job_id)?;
        if expected_revision != job.revision {
            return Err(merge_job_revision_conflict(job.revision));
        }
        if matches!(
            job.status.as_str(),
            "completed" | "cancelled" | "conflict" | "failed"
        ) {
            let value = merge_apply_response(&tx, &job)?;
            tx.commit().map_err(storage_error)?;
            return Ok(value);
        }
        tx.execute(
            "UPDATE kb_merge_units SET status='skipped',error_code=NULL,applied_at=?1
             WHERE job_id=?2 AND status='pending'",
            params![now_timestamp(), job_id.to_string()],
        )
        .map_err(storage_error)?;
        tx.execute(
            "UPDATE kb_merge_jobs SET status='cancelled',cancel_requested=1,
                error_json=NULL,completed_at=?1,updated_at=?1,revision=revision+1
             WHERE id=?2",
            params![now_timestamp(), job_id.to_string()],
        )
        .map_err(storage_error)?;
        audit(
            &tx,
            KbScope::Global,
            None,
            &job.target_scope_id.to_string(),
            None,
            "merge.cancel",
            &actor,
            &json!({"job_id":job_id,"applied_units":merge_counts(&tx, job_id)?["applied"]}),
        )?;
        let job = merge_job(&tx, &source_id, job_id)?;
        let value = merge_apply_response(&tx, &job)?;
        tx.commit().map_err(storage_error)?;
        Ok(value)
    }
}

#[derive(Clone, Debug)]
struct MergeCategory {
    id: Uuid,
    parent_id: Option<Uuid>,
    name: String,
    name_key: String,
    depth: u8,
}

#[derive(Clone, Debug)]
struct MergeTag {
    id: Uuid,
    name: String,
    name_key: String,
}

#[derive(Clone, Debug)]
struct MergeEvidence {
    id: Uuid,
    kind: String,
    locator: String,
    excerpt: String,
    captured_at: String,
    digest: String,
}

#[derive(Clone, Debug)]
struct MergeSourceItem {
    id: Uuid,
    revision: u64,
    category_id: Uuid,
    category_path: Vec<String>,
    title: String,
    body: String,
    process: String,
    structure: String,
    relation_summary: String,
    confidence: f64,
    tags: Vec<MergeTag>,
    labels: Vec<String>,
    evidence: Vec<MergeEvidence>,
    digest: String,
}

#[derive(Clone, Debug)]
struct MergeSourceRelation {
    id: Uuid,
    from_item_id: Uuid,
    to_item_id: Uuid,
    relation_type: String,
    direction: String,
    process_note: String,
    structure_note: String,
    confidence: f64,
    evidence_ids: Vec<Uuid>,
    digest: String,
}

#[derive(Clone, Debug)]
struct MergeSourceSnapshot {
    scope_id: Uuid,
    workspace_id: Uuid,
    items: Vec<MergeSourceItem>,
    categories: Vec<(Uuid, Vec<String>)>,
    tags: Vec<MergeTag>,
    relations: Vec<MergeSourceRelation>,
    digest: String,
    counts: Value,
    excluded: Value,
    selection: Value,
    busy: Value,
}

fn merge_stale(current_digest: &str) -> RpcError {
    RpcError::new(wire::CONFLICT, "merge plan is stale").with_data(json!({
        "section":"kb", "scope":"workspace", "field":"source_digest",
        "code":"kb_merge_plan_stale", "current_source_digest": current_digest,
    }))
}

fn merge_snapshot_busy(busy: &Value) -> bool {
    busy.get("busy").and_then(Value::as_bool).unwrap_or(false)
}

fn merge_source_busy_error(busy: &Value) -> RpcError {
    RpcError::new(wire::CONFLICT, "merge source is busy").with_data(json!({
        "section":"kb","scope":"workspace","field":"busy",
        "code":"kb_merge_source_busy","busy":busy,"authoritative":false,
    }))
}

fn merge_target_stale(field: &'static str) -> RpcError {
    RpcError::new(wire::CONFLICT, "merge target is stale").with_data(json!({
        "section":"kb","scope":"global","field":field,
        "code":"kb_merge_target_stale",
    }))
}

fn merge_category_map(conn: &Connection, scope_id: &str) -> KbResult<HashMap<Uuid, MergeCategory>> {
    let mut statement = conn
        .prepare(
            "SELECT id,parent_id,name,name_key,depth FROM kb_categories
             WHERE scope_id=?1 ORDER BY id",
        )
        .map_err(storage_error)?;
    let rows = statement
        .query_map([scope_id], |row| {
            Ok(MergeCategory {
                id: uuid_value(row, 0)?,
                parent_id: optional_uuid(row, 1)?,
                name: row.get(2)?,
                name_key: row.get(3)?,
                depth: u8::try_from(row.get::<_, i64>(4)?).unwrap_or_default(),
            })
        })
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    Ok(rows.into_iter().map(|row| (row.id, row)).collect())
}

fn merge_category_path(
    categories: &HashMap<Uuid, MergeCategory>,
    id: Uuid,
    cache: &mut HashMap<Uuid, Vec<String>>,
) -> KbResult<Vec<String>> {
    if let Some(path) = cache.get(&id) {
        return Ok(path.clone());
    }
    let node = categories.get(&id).ok_or_else(internal)?;
    let mut path = match node.parent_id {
        Some(parent) => merge_category_path(categories, parent, cache)?,
        None => Vec::new(),
    };
    path.push(node.name_key.clone());
    cache.insert(id, path.clone());
    Ok(path)
}

fn merge_tag_map(conn: &Connection, scope_id: &str) -> KbResult<HashMap<Uuid, MergeTag>> {
    let mut statement = conn
        .prepare("SELECT id,name,name_key FROM kb_tags WHERE scope_id=?1 ORDER BY id")
        .map_err(storage_error)?;
    let rows = statement
        .query_map([scope_id], |row| {
            Ok(MergeTag {
                id: uuid_value(row, 0)?,
                name: row.get(1)?,
                name_key: row.get(2)?,
            })
        })
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    Ok(rows.into_iter().map(|row| (row.id, row)).collect())
}

fn merge_evidence_map(
    conn: &Connection,
    scope_id: &str,
    item_ids: &[Uuid],
) -> KbResult<HashMap<Uuid, Vec<MergeEvidence>>> {
    let mut result: HashMap<Uuid, Vec<MergeEvidence>> = HashMap::new();
    for item_id in item_ids {
        let mut statement = conn
            .prepare(
                "SELECT id,kind,locator,excerpt,captured_at FROM kb_evidence
                 WHERE scope_id=?1 AND item_id=?2 ORDER BY created_at,id",
            )
            .map_err(storage_error)?;
        let rows = statement
            .query_map(params![scope_id, item_id.to_string()], |row| {
                let kind: String = row.get(1)?;
                let locator: String = row.get(2)?;
                let excerpt: String = row.get(3)?;
                let captured_at: String = row.get(4)?;
                let digest = canonical_digest(&json!({
                    "kind": kind, "locator": locator, "excerpt": excerpt,
                    "captured_at": captured_at,
                }))
                .map_err(|_| internal_error())?;
                Ok(MergeEvidence {
                    id: uuid_value(row, 0)?,
                    kind,
                    locator,
                    excerpt,
                    captured_at,
                    digest,
                })
            })
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        result.insert(*item_id, rows);
    }
    Ok(result)
}

fn internal_error() -> rusqlite::Error {
    rusqlite::Error::InvalidQuery
}

fn merge_item_tags(conn: &Connection, item_id: Uuid) -> KbResult<Vec<MergeTag>> {
    let mut statement = conn
        .prepare(
            "SELECT t.id,t.name,t.name_key FROM kb_item_tags it
             JOIN kb_tags t ON t.id=it.tag_id
             WHERE it.item_id=?1 ORDER BY t.name_key,t.id",
        )
        .map_err(storage_error)?;
    let rows = statement
        .query_map([item_id.to_string()], |row| {
            Ok(MergeTag {
                id: uuid_value(row, 0)?,
                name: row.get(1)?,
                name_key: row.get(2)?,
            })
        })
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    Ok(rows)
}

fn merge_item_labels(conn: &Connection, item_id: Uuid) -> KbResult<Vec<String>> {
    let mut statement = conn
        .prepare(
            "SELECT label FROM kb_item_related_labels WHERE item_id=?1 ORDER BY label_key,label",
        )
        .map_err(storage_error)?;
    let rows = statement
        .query_map([item_id.to_string()], |row| row.get(0))
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    Ok(rows)
}

fn merge_source_item_digest(item: &MergeSourceItem) -> KbResult<String> {
    canonical_digest(&json!({
        "contract":"kb.merge.source.item.v1",
        "id":item.id,
        "revision":item.revision,
        "category_path":item.category_path,
        "title":item.title,
        "body":item.body,
        "process":item.process,
        "structure":item.structure,
        "relation_summary":item.relation_summary,
        "confidence":item.confidence,
        "tags":item.tags.iter().map(|tag| &tag.name_key).collect::<Vec<_>>(),
        "labels":item.labels,
        "evidence":item.evidence.iter().map(|evidence| json!({
            "id":evidence.id,"kind":evidence.kind,"locator":evidence.locator,
            "excerpt":evidence.excerpt,"captured_at":evidence.captured_at,
        })).collect::<Vec<_>>(),
    }))
}

fn merge_relation_digest(relation: &MergeSourceRelation) -> KbResult<String> {
    canonical_digest(&json!({
        "contract":"kb.merge.source.relation.v1",
        "id":relation.id,
        "from":relation.from_item_id,
        "to":relation.to_item_id,
        "type":relation.relation_type,
        "direction":relation.direction,
        "process_note":relation.process_note,
        "structure_note":relation.structure_note,
        "confidence":relation.confidence,
        "evidence_ids":relation.evidence_ids,
    }))
}

fn scope_readonly(conn: &Connection, scope_id: &str) -> KbResult<bool> {
    let readonly: i64 = conn
        .query_row(
            "SELECT archived OR EXISTS(SELECT 1 FROM workspaces w WHERE w.id=kb_scopes.workspace_id AND w.lifecycle!='active') FROM kb_scopes WHERE scope_id=?1",
            [scope_id],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    Ok(readonly != 0)
}

fn scope_archived_tx(tx: &Transaction<'_>, scope_id: &str) -> KbResult<bool> {
    scope_readonly(tx, scope_id)
}

fn kb_scope_busy(conn: &Connection, workspace_id: Uuid, scope_id: &str) -> KbResult<Value> {
    let mut base = merge_source_busy(conn, workspace_id)?;
    let active_merge_jobs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM kb_merge_jobs
             WHERE status IN ('planned','applying','partial')
               AND (source_scope_id=?1 OR target_scope_id=?1)",
            [scope_id],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    base["busy"] = json!(merge_snapshot_busy(&base) || active_merge_jobs > 0);
    base["active_merge_jobs"] = json!(active_merge_jobs);
    Ok(base)
}

fn kb_scope_busy_error(busy: &Value) -> RpcError {
    RpcError::new(wire::CONFLICT, "workspace is busy").with_data(json!({
        "section":"kb","scope":"workspace","field":"busy","code":"workspace_busy",
        "active_runs":busy.get("active_runs").cloned().unwrap_or(json!(0)),
        "unconsumed_inputs":busy.get("unconsumed_inputs").cloned().unwrap_or(json!(0)),
        "active_merge_jobs":busy.get("active_merge_jobs").cloned().unwrap_or(json!(0)),
        "authoritative":false,
    }))
}

fn merge_source_snapshot(
    conn: &Connection,
    scope: KbScope,
    scope_id: &str,
    workspace_id: Uuid,
    item_ids: Option<&[Uuid]>,
) -> KbResult<MergeSourceSnapshot> {
    let categories = merge_category_map(conn, scope_id)?;
    let tag_map = merge_tag_map(conn, scope_id)?;

    let mut all_items: Vec<MergeSourceItem> = Vec::new();
    let mut statement = conn
        .prepare(
            "SELECT id,revision,category_id,title,body,process,structure,
                    relation_summary,confidence
             FROM kb_items WHERE scope_id=?1 AND status='active' AND archived=0 ORDER BY id",
        )
        .map_err(storage_error)?;
    let rows = statement
        .query_map([scope_id], |row| {
            Ok((
                uuid_value(row, 0)?,
                u64::try_from(row.get::<_, i64>(1)?).unwrap_or_default(),
                uuid_value(row, 2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, f64>(8)?,
            ))
        })
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;

    let selected: Option<HashSet<Uuid>> = item_ids.map(|ids| ids.iter().copied().collect());
    for (
        id,
        revision,
        category_id,
        title,
        body,
        process,
        structure,
        relation_summary,
        confidence,
    ) in rows
    {
        if selected
            .as_ref()
            .is_some_and(|selected| !selected.contains(&id))
        {
            continue;
        }
        let mut path_cache = HashMap::new();
        let category_path = merge_category_path(&categories, category_id, &mut path_cache)?;
        let tags = merge_item_tags(conn, id)?;
        let labels = merge_item_labels(conn, id)?;
        let evidence = merge_evidence_map(conn, scope_id, &[id])?
            .remove(&id)
            .unwrap_or_default();
        let mut item = MergeSourceItem {
            id,
            revision,
            category_id,
            category_path,
            title,
            body,
            process,
            structure,
            relation_summary,
            confidence,
            tags,
            labels,
            evidence,
            digest: String::new(),
        };
        item.digest = merge_source_item_digest(&item)?;
        all_items.push(item);
    }
    if let Some(wanted) = item_ids {
        for id in wanted {
            if !all_items.iter().any(|item| item.id == *id) {
                return Err(invalid(
                    scope,
                    "item_ids",
                    "kb_merge_item_not_active",
                    "merge selection contains a missing or non-active item",
                ));
            }
        }
    }

    if all_items.len() > MAX_MERGE_PLAN_ITEMS {
        return Err(invalid(
            scope,
            "item_ids",
            "kb_merge_quota",
            "merge selection exceeds the item limit",
        ));
    }

    let selected_ids: HashSet<Uuid> = all_items.iter().map(|item| item.id).collect();
    let mut tags_used = BTreeSet::new();
    let mut categories_used = BTreeSet::new();
    for item in &all_items {
        for tag in &item.tags {
            tags_used.insert(tag.id);
        }
        let mut current = Some(item.category_id);
        let mut guard = 0;
        while let Some(id) = current {
            categories_used.insert(id);
            current = categories.get(&id).and_then(|node| node.parent_id);
            guard += 1;
            if guard > 8 {
                return Err(internal());
            }
        }
    }
    let mut path_cache = HashMap::new();
    let mut used_categories = Vec::new();
    for id in categories_used {
        used_categories.push((id, merge_category_path(&categories, id, &mut path_cache)?));
    }
    used_categories.sort_by(|left, right| left.1.cmp(&right.1).then(left.0.cmp(&right.0)));
    let mut used_tags = Vec::new();
    for id in tags_used {
        let tag = tag_map.get(&id).ok_or_else(internal)?;
        used_tags.push(tag.clone());
    }
    used_tags.sort_by(|left, right| {
        left.name_key
            .cmp(&right.name_key)
            .then(left.id.cmp(&right.id))
    });

    let mut relations = Vec::new();
    let mut relation_statement = conn
        .prepare(
            "SELECT id,from_item_id,to_item_id,relation_type,direction,
                    process_note,structure_note,confidence
             FROM kb_relations WHERE scope_id=?1 ORDER BY id",
        )
        .map_err(storage_error)?;
    let relation_rows = relation_statement
        .query_map([scope_id], |row| {
            Ok((
                uuid_value(row, 0)?,
                uuid_value(row, 1)?,
                uuid_value(row, 2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, f64>(7)?,
            ))
        })
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    for (
        id,
        from_item_id,
        to_item_id,
        relation_type,
        direction,
        process_note,
        structure_note,
        confidence,
    ) in relation_rows
    {
        if !selected_ids.contains(&from_item_id) || !selected_ids.contains(&to_item_id) {
            continue;
        }
        let mut evidence_statement = conn
            .prepare(
                "SELECT evidence_id FROM kb_relation_evidence
                 WHERE relation_id=?1 ORDER BY evidence_id",
            )
            .map_err(storage_error)?;
        let evidence_ids = evidence_statement
            .query_map([id.to_string()], |row| uuid_value(row, 0))
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        let mut relation = MergeSourceRelation {
            id,
            from_item_id,
            to_item_id,
            relation_type,
            direction,
            process_note,
            structure_note,
            confidence,
            evidence_ids,
            digest: String::new(),
        };
        relation.digest = merge_relation_digest(&relation)?;
        relations.push(relation);
    }

    let drafts: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM kb_items WHERE scope_id=?1 AND status='draft' AND archived=0",
            [scope_id],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    let pending_proposals: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM kb_change_proposals
             WHERE scope_id=?1 AND status='pending_review' AND archived=0",
            [scope_id],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    let evidence_count: usize = all_items.iter().map(|item| item.evidence.len()).sum();
    let counts = json!({
        "items": all_items.len(),
        "categories": used_categories.len(),
        "tags": used_tags.len(),
        "evidence": evidence_count,
        "relations": relations.len(),
    });
    let excluded = json!({
        "drafts": drafts,
        "pending_proposals": pending_proposals,
    });
    let selection = json!({
        "active_only": true,
        "item_ids": item_ids.map(|ids| ids.to_vec()).unwrap_or_default(),
    });
    let digest = canonical_digest(&json!({
        "contract":"kb.merge.source.v1",
        "scope_id":scope_id,
        "workspace_id":workspace_id,
        "items":all_items.iter().map(|item| json!({
            "id":item.id,"revision":item.revision,"digest":item.digest
        })).collect::<Vec<_>>(),
        "categories":used_categories.iter().map(|(id,path)| json!({
            "id":id,"path":path
        })).collect::<Vec<_>>(),
        "tags":used_tags.iter().map(|tag| json!({
            "id":tag.id,"name_key":tag.name_key
        })).collect::<Vec<_>>(),
        "relations":relations.iter().map(|relation| json!({
            "id":relation.id,"digest":relation.digest
        })).collect::<Vec<_>>(),
    }))?;
    let busy = merge_source_busy(conn, workspace_id)?;
    Ok(MergeSourceSnapshot {
        scope_id: Uuid::parse_str(scope_id).unwrap_or_default(),
        workspace_id,
        items: all_items,
        categories: used_categories,
        tags: used_tags,
        relations,
        digest,
        counts,
        excluded,
        selection,
        busy,
    })
}

fn merge_apply_update_selection(
    snapshot: &mut MergeSourceSnapshot,
    update: Option<&MergeUpdateOptions>,
    scope: KbScope,
) -> KbResult<Option<std::collections::BTreeSet<Uuid>>> {
    let Some(update) = update else {
        return Ok(None);
    };
    let selected: std::collections::BTreeSet<Uuid> =
        snapshot.items.iter().map(|item| item.id).collect();
    let explicit_ids = update
        .item_groups
        .as_ref()
        .map(|groups| {
            groups
                .iter()
                .flat_map(|group| group.source_item_ids.iter().copied())
                .collect::<Vec<_>>()
        })
        .or_else(|| {
            update.item_mappings.as_ref().map(|mappings| {
                mappings
                    .iter()
                    .map(|mapping| mapping.source_item_id)
                    .collect::<Vec<_>>()
            })
        });
    let effective: std::collections::BTreeSet<Uuid> = match explicit_ids
        .as_deref()
        .or(update.source_item_ids.as_deref())
    {
        Some(ids) => {
            let mut output = std::collections::BTreeSet::new();
            for id in ids {
                if !selected.contains(id) {
                    return Err(invalid(
                        scope,
                        "update",
                        "kb_merge_update_item_invalid",
                        "update.source_item_ids must be a subset of the selected source items",
                    ));
                }
                output.insert(*id);
            }
            output
        }
        None => selected.clone(),
    };
    if update.item_groups.is_some() && selected != effective {
        return Err(invalid(
            scope,
            "item_groups",
            "kb_merge_group_invalid",
            "grouped selection must match all selected source items exactly",
        ));
    }
    let request = serde_json::to_value(update).map_err(storage_error)?;
    snapshot.selection["update"] = request;
    Ok(Some(effective))
}

fn merge_preview_update_actions(
    conn: &Connection,
    snapshot: &MergeSourceSnapshot,
    target_scope_id: &str,
    update_items: Option<&BTreeSet<Uuid>>,
    busy: bool,
) -> KbResult<(Value, Value)> {
    let mut create = 0_usize;
    let mut update = 0_usize;
    let mut conflicts = Vec::new();
    if busy {
        conflicts.push(json!({
            "kind":"job","source_ref":null,"target_ref":null,
            "code":"kb_merge_history_busy"
        }));
    }
    let source_scope = snapshot.scope_id.to_string();
    for item in &snapshot.items {
        if update_items.is_some_and(|selected| selected.contains(&item.id)) {
            match merge_item_history_rows(conn, &source_scope, target_scope_id, item.id)? {
                rows if rows.is_empty() => create += 1,
                rows if rows
                    .iter()
                    .map(|row| row.target_id)
                    .collect::<BTreeSet<_>>()
                    .len()
                    > 1 =>
                {
                    conflicts.push(json!({
                        "kind":"item","source_ref":item.id,"target_ref":null,
                        "code":"kb_merge_history_ambiguous"
                    }));
                }
                rows => {
                    let target = &rows[0];
                    match get_item_row(conn, target_scope_id, target.target_id)? {
                        Some(item) if item.status == "active" => update += 1,
                        _ => conflicts.push(json!({
                            "kind":"item","source_ref":item.id,
                            "target_ref":target.target_id,
                            "code":"kb_merge_history_target_missing"
                        })),
                    }
                }
            }
        } else {
            create += 1;
        }
    }
    for relation in &snapshot.relations {
        let endpoints_updating = update_items.is_some_and(|selected| {
            selected.contains(&relation.from_item_id) && selected.contains(&relation.to_item_id)
        });
        let rows = if endpoints_updating {
            merge_mapping_history_rows(
                conn,
                &source_scope,
                target_scope_id,
                "relation",
                relation.id,
            )?
        } else {
            Vec::new()
        };
        let distinct: BTreeSet<Uuid> = rows.iter().map(|entry| entry.target_id).collect();
        if distinct.len() > 1 {
            conflicts.push(json!({
                "kind":"relation","source_ref":relation.id,"target_ref":null,
                "code":"kb_merge_history_ambiguous"
            }));
        } else if distinct.len() == 1 {
            update += 1;
        } else {
            create += 1;
        }
    }
    Ok((
        json!({"create":create,"update":update,"conflict":conflicts.len()}),
        Value::Array(conflicts),
    ))
}

fn merge_source_snapshot_value(snapshot: &MergeSourceSnapshot) -> Value {
    json!({
        "scope_id": snapshot.scope_id,
        "workspace_id": snapshot.workspace_id,
        "digest": snapshot.digest,
        "items": snapshot.items.iter().map(|item| json!({
            "id":item.id, "revision":item.revision, "category_path":item.category_path,
            "tags":item.tags.iter().map(|tag| &tag.name).collect::<Vec<_>>(),
            "labels":item.labels,
            "evidence_count":item.evidence.len(),
            "digest":item.digest,
        })).collect::<Vec<_>>(),
        "categories": snapshot.categories.iter().map(|(id,path)| json!({
            "id":id, "path":path
        })).collect::<Vec<_>>(),
        "tags": snapshot.tags.iter().map(|tag| json!({
            "id":tag.id, "name":tag.name, "name_key":tag.name_key
        })).collect::<Vec<_>>(),
        "relations": snapshot.relations.iter().map(|relation| json!({
            "id":relation.id, "from_item_id":relation.from_item_id,
            "to_item_id":relation.to_item_id,
            "relation_type":relation.relation_type,
            "direction":relation.direction,
            "digest":relation.digest,
        })).collect::<Vec<_>>(),
        "counts": snapshot.counts,
        "excluded": snapshot.excluded,
        "selection": snapshot.selection,
        "busy": snapshot.busy,
    })
}

#[derive(Clone, Debug)]
struct MergePlanCategory {
    source_id: Uuid,
    source_path: Vec<String>,
    target_id: Uuid,
    target_path: Vec<String>,
    exists: bool,
}

#[derive(Clone, Debug)]
struct MergePlanTag {
    source_id: Uuid,
    name_key: String,
    target_id: Uuid,
    exists: bool,
}

#[derive(Clone, Debug)]
struct MergePlanEvidence {
    source_id: Uuid,
    target_id: Uuid,
    digest: String,
    exists: bool,
    target_digest: Option<String>,
}

#[derive(Clone, Debug)]
struct MergePlanUnit {
    id: Uuid,
    ordinal: usize,
    kind: &'static str,
    action: &'static str,
    source_ref: Uuid,
    source_digest: String,
    target_id: Uuid,
    base_target_revision: Option<u64>,
    unit_digest: String,
    status: &'static str,
    error_code: Option<&'static str>,
}

#[derive(Clone, Debug)]
struct MergePlanMapping {
    kind: &'static str,
    source_ref: Uuid,
    source_key: String,
    target_id: Uuid,
    target_key: String,
    digest: String,
    status: &'static str,
    error_code: Option<&'static str>,
}

#[derive(Clone, Debug)]
struct MergePlan {
    source: MergeSourceSnapshot,
    target_scope_id: Uuid,
    update: Option<MergeUpdateOptions>,
    target_state: Value,
    target_digest: String,
    units: Vec<MergePlanUnit>,
    mappings: Vec<MergePlanMapping>,
    conflicts: Vec<Value>,
}

fn merge_target_category_paths(
    conn: &Connection,
    scope_id: &str,
) -> KbResult<HashMap<Vec<String>, Uuid>> {
    let categories = merge_category_map(conn, scope_id)?;
    let mut cache = HashMap::new();
    let mut paths = HashMap::new();
    for id in categories.keys() {
        paths.insert(merge_category_path(&categories, *id, &mut cache)?, *id);
    }
    Ok(paths)
}

fn merge_target_tag_map(conn: &Connection, scope_id: &str) -> KbResult<HashMap<String, MergeTag>> {
    let tags = merge_tag_map(conn, scope_id)?;
    Ok(tags
        .into_values()
        .map(|tag| (tag.name_key.clone(), tag))
        .collect())
}

fn merge_alloc_id(
    conn: &Connection,
    table: &'static str,
    identity: &Value,
    used: &mut HashSet<Uuid>,
) -> KbResult<Uuid> {
    let base = canonical_digest(identity)?;
    let sql = format!("SELECT 1 FROM {table} WHERE id=?1");
    for attempt in 0..1_024_u32 {
        let seed = if attempt == 0 {
            base.clone()
        } else {
            format!("{base}:{attempt}")
        };
        let digest: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(seed.as_bytes()).into();
        let mut raw = [0_u8; 16];
        raw.copy_from_slice(&digest[..16]);
        let id = Uuid::from_bytes(raw);
        if used.contains(&id) {
            continue;
        }
        let exists = conn
            .query_row(&sql, [id.to_string()], |_| Ok(()))
            .optional()
            .map_err(storage_error)?;
        if exists.is_none() {
            used.insert(id);
            return Ok(id);
        }
    }
    Err(internal())
}

#[derive(Clone, Debug)]
struct MergeHistoryItem {
    target_id: Uuid,
}

#[derive(Clone, Debug)]
struct MergeHistoryMapping {
    target_id: Uuid,
    target_key: String,
}

/// True when the source scope has a merge job in an active status
/// (`planned`/`applying`/`partial`) other than `exclude`.
///
/// Create and update jobs write the same target scope, so every direction
/// serializes against every other one; `exclude` keeps a job from being
/// mistaken for a competing job when it is applied or resumed.
fn merge_other_job_busy(
    conn: &Connection,
    source_scope_id: &str,
    exclude: Option<Uuid>,
) -> KbResult<bool> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM kb_merge_jobs
             WHERE source_scope_id=?1 AND id<>?2
               AND status IN ('planned','applying','partial')
             LIMIT 1",
            params![
                source_scope_id,
                exclude.map(|id| id.to_string()).unwrap_or_default()
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage_error)?;
    Ok(exists.is_some())
}

fn merge_history_busy() -> RpcError {
    RpcError::new(wire::CONFLICT, "merge requires an idle source scope").with_data(json!({
        "section":"kb","scope":"workspace","code":"kb_merge_history_busy",
    }))
}

fn merge_applied_target_owner(
    conn: &Connection,
    source_scope_id: &str,
    target_scope_id: &str,
    kind: &str,
    target_id: Uuid,
    source_ref: Uuid,
) -> KbResult<Option<Uuid>> {
    let owner = if kind == "item" {
        conn.query_row(
            "SELECT u.source_ref
             FROM kb_merge_units u JOIN kb_merge_jobs j ON j.id=u.job_id
             WHERE j.source_scope_id=?1 AND j.target_scope_id=?2
               AND u.kind='item' AND u.target_id=?3 AND u.source_ref<>?4
               AND u.status='applied'
               AND j.status IN ('completed','partial','cancelled','conflict','failed')
             LIMIT 1",
            params![
                source_scope_id,
                target_scope_id,
                target_id.to_string(),
                source_ref.to_string()
            ],
            |row| uuid_column(row, 0),
        )
    } else {
        conn.query_row(
            "SELECT m.source_ref
             FROM kb_merge_mappings m JOIN kb_merge_jobs j ON j.id=m.job_id
             WHERE j.source_scope_id=?1 AND j.target_scope_id=?2
               AND m.kind=?3 AND m.target_id=?4 AND m.source_ref<>?5
               AND m.status='applied'
               AND j.status IN ('completed','partial','cancelled','conflict','failed')
             LIMIT 1",
            params![
                source_scope_id,
                target_scope_id,
                kind,
                target_id.to_string(),
                source_ref.to_string()
            ],
            |row| uuid_column(row, 0),
        )
    }
    .optional()
    .map_err(storage_error)?;
    Ok(owner)
}

fn merge_history_ambiguous(kind: &str, source_ref: Uuid) -> RpcError {
    conflict(
        KbScope::Global,
        "history",
        "kb_merge_history_ambiguous",
        "merge history has multiple possible targets",
    )
    .with_data(json!({
        "section":"kb","scope":"global","field":"history",
        "code":"kb_merge_history_ambiguous",
        "source_ref":source_ref.to_string(),"kind":kind
    }))
}

fn merge_item_history_rows(
    conn: &Connection,
    source_scope_id: &str,
    target_scope_id: &str,
    source_ref: Uuid,
) -> KbResult<Vec<MergeHistoryItem>> {
    let mut statement = conn
        .prepare(
            "SELECT u.target_id
             FROM kb_merge_units u
             JOIN kb_merge_jobs j ON j.id=u.job_id
             WHERE j.source_scope_id=?1 AND j.target_scope_id=?2
               AND u.kind='item' AND u.source_ref=?3 AND u.status='applied'
               AND j.status IN ('completed','partial','cancelled','conflict','failed')
             ORDER BY u.applied_at DESC, j.created_at DESC, j.id DESC",
        )
        .map_err(storage_error)?;
    let rows = statement
        .query_map(
            params![source_scope_id, target_scope_id, source_ref.to_string()],
            |row| uuid_column(row, 0),
        )
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    Ok(rows
        .into_iter()
        .map(|target_id| MergeHistoryItem { target_id })
        .collect())
}

fn merge_item_history(
    conn: &Connection,
    source_scope_id: &str,
    target_scope_id: &str,
    source_ref: Uuid,
) -> KbResult<Option<MergeHistoryItem>> {
    let rows = merge_item_history_rows(conn, source_scope_id, target_scope_id, source_ref)?;
    let distinct: BTreeSet<Uuid> = rows.iter().map(|entry| entry.target_id).collect();
    if distinct.len() > 1 {
        return Err(merge_history_ambiguous("item", source_ref));
    }
    Ok(rows.into_iter().next())
}

fn merge_mapping_history_rows(
    conn: &Connection,
    source_scope_id: &str,
    target_scope_id: &str,
    kind: &str,
    source_ref: Uuid,
) -> KbResult<Vec<MergeHistoryMapping>> {
    let mut statement = conn
        .prepare(
            "SELECT m.target_id,m.target_key
             FROM kb_merge_mappings m
             JOIN kb_merge_jobs j ON j.id=m.job_id
             WHERE j.source_scope_id=?1 AND j.target_scope_id=?2
               AND m.kind=?3 AND m.source_ref=?4 AND m.status='applied'
               AND j.status IN ('completed','partial','cancelled','conflict','failed')
             ORDER BY m.applied_at DESC, j.created_at DESC, j.id DESC",
        )
        .map_err(storage_error)?;
    let rows = statement
        .query_map(
            params![
                source_scope_id,
                target_scope_id,
                kind,
                source_ref.to_string()
            ],
            |row| Ok((uuid_column(row, 0)?, row.get::<_, String>(1)?)),
        )
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    Ok(rows
        .into_iter()
        .map(|(target_id, target_key)| MergeHistoryMapping {
            target_id,
            target_key,
        })
        .collect())
}

fn merge_mapping_history(
    conn: &Connection,
    source_scope_id: &str,
    target_scope_id: &str,
    kind: &str,
    source_ref: Uuid,
) -> KbResult<Option<MergeHistoryMapping>> {
    let rows =
        merge_mapping_history_rows(conn, source_scope_id, target_scope_id, kind, source_ref)?;
    let distinct: BTreeSet<Uuid> = rows.iter().map(|entry| entry.target_id).collect();
    if distinct.len() > 1 {
        return Err(merge_history_ambiguous(kind, source_ref));
    }
    Ok(rows.into_iter().next())
}

fn merge_target_evidence_state(
    conn: &Connection,
    scope_id: &str,
    id: Uuid,
) -> KbResult<Option<(Uuid, String)>> {
    let row = conn
        .query_row(
            "SELECT item_id,kind,locator,excerpt,captured_at
             FROM kb_evidence WHERE id=?1 AND scope_id=?2",
            params![id.to_string(), scope_id],
            |row| {
                Ok((
                    uuid_value(row, 0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()
        .map_err(storage_error)?;
    let Some((item_id, kind, locator, excerpt, captured_at)) = row else {
        return Ok(None);
    };
    let digest = canonical_digest(&json!({
        "kind":kind,"locator":locator,"excerpt":excerpt,"captured_at":captured_at,
    }))?;
    Ok(Some((item_id, digest)))
}

fn merge_target_modified(kind: &'static str, source_ref: Uuid, target_id: Uuid) -> RpcError {
    conflict(
        KbScope::Global,
        "target",
        "kb_merge_target_modified",
        "merge target was changed independently",
    )
    .with_data(json!({
        "section":"kb","scope":"global","field":"target",
        "code":"kb_merge_target_modified",
        "kind":kind,"source_ref":source_ref.to_string(),"target_id":target_id.to_string()
    }))
}

type MergeTargetRelationState = (Uuid, String, serde_json::Map<String, Value>);

fn merge_target_relation(
    conn: &Connection,
    scope_id: &str,
    from_item_id: Uuid,
    to_item_id: Uuid,
    relation_type: &str,
    direction: &str,
) -> KbResult<Option<MergeTargetRelationState>> {
    let row = conn
        .query_row(
            "SELECT id,process_note,structure_note,confidence FROM kb_relations
             WHERE scope_id=?1 AND from_item_id=?2 AND to_item_id=?3
               AND relation_type=?4 AND direction=?5",
            params![
                scope_id,
                from_item_id.to_string(),
                to_item_id.to_string(),
                relation_type,
                direction
            ],
            |row| {
                Ok((
                    uuid_value(row, 0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, f64>(3)?,
                ))
            },
        )
        .optional()
        .map_err(storage_error)?;
    let Some((id, process_note, structure_note, confidence)) = row else {
        return Ok(None);
    };
    let mut evidence_statement = conn
        .prepare(
            "SELECT evidence_id FROM kb_relation_evidence
             WHERE relation_id=?1 ORDER BY evidence_id",
        )
        .map_err(storage_error)?;
    let evidence_ids = evidence_statement
        .query_map([id.to_string()], |row| uuid_value(row, 0))
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    let mut map = serde_json::Map::new();
    map.insert("from_item_id".into(), json!(from_item_id));
    map.insert("to_item_id".into(), json!(to_item_id));
    map.insert("relation_type".into(), json!(relation_type));
    map.insert("direction".into(), json!(direction));
    map.insert("process_note".into(), json!(process_note));
    map.insert("structure_note".into(), json!(structure_note));
    map.insert("confidence".into(), json!(confidence));
    map.insert("evidence_ids".into(), json!(evidence_ids));
    let digest = canonical_digest(&Value::Object(map.clone()))?;
    Ok(Some((id, digest, map)))
}

fn merge_source_relation_by_id(
    conn: &Connection,
    scope_id: &str,
    relation_id: Uuid,
) -> KbResult<Option<MergeSourceRelation>> {
    let row = conn
        .query_row(
            "SELECT id,from_item_id,to_item_id,relation_type,direction,
                    process_note,structure_note,confidence
             FROM kb_relations WHERE id=?1 AND scope_id=?2",
            params![relation_id.to_string(), scope_id],
            |row| {
                Ok((
                    uuid_value(row, 0)?,
                    uuid_value(row, 1)?,
                    uuid_value(row, 2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, f64>(7)?,
                ))
            },
        )
        .optional()
        .map_err(storage_error)?;
    let Some((
        id,
        from_item_id,
        to_item_id,
        relation_type,
        direction,
        process_note,
        structure_note,
        confidence,
    )) = row
    else {
        return Ok(None);
    };
    let mut statement = conn
        .prepare(
            "SELECT evidence_id FROM kb_relation_evidence
             WHERE relation_id=?1 ORDER BY evidence_id",
        )
        .map_err(storage_error)?;
    let evidence_ids = statement
        .query_map([relation_id.to_string()], |row| uuid_value(row, 0))
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    let mut relation = MergeSourceRelation {
        id,
        from_item_id,
        to_item_id,
        relation_type,
        direction,
        process_note,
        structure_note,
        confidence,
        evidence_ids,
        digest: String::new(),
    };
    relation.digest = merge_relation_digest(&relation)?;
    Ok(Some(relation))
}

fn merge_mapping_target(
    conn: &Connection,
    job_id: Uuid,
    kind: &str,
    source_ref: Uuid,
) -> KbResult<Option<Uuid>> {
    conn.query_row(
        "SELECT target_id FROM kb_merge_mappings
         WHERE job_id=?1 AND kind=?2 AND source_ref=?3",
        params![job_id.to_string(), kind, source_ref.to_string()],
        |row| uuid_column(row, 0),
    )
    .optional()
    .map_err(storage_error)
}

fn merge_update_mapping(
    conn: &Connection,
    job_id: Uuid,
    kind: &str,
    source_ref: Uuid,
    status: &str,
    error_code: Option<&str>,
) -> KbResult<()> {
    conn.execute(
        "UPDATE kb_merge_mappings SET status=?1,error_code=?2,applied_at=?3
         WHERE job_id=?4 AND kind=?5 AND source_ref=?6",
        params![
            status,
            error_code,
            now_timestamp(),
            job_id.to_string(),
            kind,
            source_ref.to_string()
        ],
    )
    .map_err(storage_error)?;
    Ok(())
}

fn merge_update_unit(
    conn: &Connection,
    unit_id: Uuid,
    status: &str,
    applied_revision: Option<u64>,
    error_code: Option<&str>,
) -> KbResult<()> {
    conn.execute(
        "UPDATE kb_merge_units SET status=?1,applied_revision=?2,error_code=?3,applied_at=?4
         WHERE id=?5",
        params![
            status,
            applied_revision.map(|revision| revision as i64),
            error_code,
            now_timestamp(),
            unit_id.to_string()
        ],
    )
    .map_err(storage_error)?;
    Ok(())
}

fn merge_ensure_category(
    tx: &Transaction<'_>,
    job_id: Uuid,
    source_scope_id: &str,
    target_scope_id: &str,
    source_category_id: Uuid,
    target_category_id: Uuid,
) -> KbResult<()> {
    let exists: Option<()> = tx
        .query_row(
            "SELECT 1 FROM kb_categories WHERE id=?1 AND scope_id=?2",
            params![target_category_id.to_string(), target_scope_id],
            |_| Ok(()),
        )
        .optional()
        .map_err(storage_error)?;
    if exists.is_some() {
        merge_update_mapping(tx, job_id, "category", source_category_id, "applied", None)?;
        return Ok(());
    }
    let source_categories = merge_category_map(tx, source_scope_id)?;
    let node = source_categories
        .get(&source_category_id)
        .ok_or_else(internal)?;
    let parent_target = match node.parent_id {
        Some(parent_source) => {
            let parent_target = merge_mapping_target(tx, job_id, "category", parent_source)?
                .ok_or_else(|| {
                    conflict(
                        KbScope::Global,
                        "category",
                        "kb_merge_mapping_missing",
                        "merge category parent mapping is missing",
                    )
                })?;
            merge_ensure_category(
                tx,
                job_id,
                source_scope_id,
                target_scope_id,
                parent_source,
                parent_target,
            )?;
            Some(parent_target)
        }
        None => None,
    };
    let now = now_timestamp();
    tx.execute(
        "INSERT INTO kb_categories(id,scope_id,parent_id,name,name_key,depth,revision,
            created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,1,?7,?7)",
        params![
            target_category_id.to_string(),
            target_scope_id,
            parent_target.map(|id| id.to_string()),
            node.name,
            node.name_key,
            i64::from(node.depth),
            now
        ],
    )
    .map_err(storage_error)?;
    merge_update_mapping(tx, job_id, "category", source_category_id, "applied", None)?;
    Ok(())
}

fn merge_ensure_tag(
    tx: &Transaction<'_>,
    source_scope_id: &str,
    target_scope_id: &str,
    source_tag_id: Uuid,
    target_tag_id: Uuid,
) -> KbResult<()> {
    let exists: Option<()> = tx
        .query_row(
            "SELECT 1 FROM kb_tags WHERE id=?1 AND scope_id=?2",
            params![target_tag_id.to_string(), target_scope_id],
            |_| Ok(()),
        )
        .optional()
        .map_err(storage_error)?;
    if exists.is_some() {
        return Ok(());
    }
    let tag = tx
        .query_row(
            "SELECT name,name_key FROM kb_tags WHERE id=?1 AND scope_id=?2",
            params![source_tag_id.to_string(), source_scope_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(storage_error)?
        .ok_or_else(internal)?;
    let now = now_timestamp();
    tx.execute(
        "INSERT INTO kb_tags(id,scope_id,name,name_key,revision,created_at)
         VALUES (?1,?2,?3,?4,1,?5)",
        params![
            target_tag_id.to_string(),
            target_scope_id,
            tag.0,
            tag.1,
            now
        ],
    )
    .map_err(storage_error)?;
    Ok(())
}

fn merge_ensure_evidence(
    tx: &Transaction<'_>,
    target_scope_id: &str,
    target_item_id: Uuid,
    target_evidence_id: Uuid,
    source: &MergeEvidence,
) -> KbResult<()> {
    let existing: Option<Uuid> = tx
        .query_row(
            "SELECT item_id FROM kb_evidence WHERE id=?1 AND scope_id=?2",
            params![target_evidence_id.to_string(), target_scope_id],
            |row| uuid_column(row, 0),
        )
        .optional()
        .map_err(storage_error)?;
    if existing == Some(target_item_id) {
        return Ok(());
    }
    if existing.is_some() {
        return Err(conflict(
            KbScope::Global,
            "evidence",
            "kb_merge_conflict",
            "target evidence id is already present",
        ));
    }
    tx.execute(
        "INSERT INTO kb_evidence(id,scope_id,item_id,kind,locator,excerpt,captured_at,created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            target_evidence_id.to_string(),
            target_scope_id,
            target_item_id.to_string(),
            source.kind,
            source.locator,
            source.excerpt,
            source.captured_at,
            now_timestamp()
        ],
    )
    .map_err(storage_error)?;
    Ok(())
}

fn merge_plan_expected_target_digest(
    plan_state: Option<&Value>,
    kind: &str,
    source_ref: Uuid,
) -> Option<String> {
    plan_state?
        .get(kind)?
        .get(source_ref.to_string())?
        .get("target_digest")?
        .as_str()
        .map(str::to_owned)
}

fn merge_plan_expected_item_revision(plan_state: Option<&Value>, source_ref: Uuid) -> Option<u64> {
    plan_state?
        .get("items")?
        .get(source_ref.to_string())?
        .get("revision")?
        .as_u64()
}

fn merge_bump_relation_endpoint(
    tx: &Transaction<'_>,
    target_scope_id: &str,
    item_id: Uuid,
    job_id: Uuid,
    relation_id: Uuid,
    actor: &str,
    limits: &KbLimits,
) -> KbResult<()> {
    let summary = format!("merge.relation:{job_id}");
    let already: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM kb_revisions
             WHERE scope_id=?1 AND item_id=?2 AND change_summary=?3 LIMIT 1",
            params![target_scope_id, item_id.to_string(), summary],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage_error)?;
    if already.is_some() {
        return Ok(());
    }
    let row = get_item_row(tx, target_scope_id, item_id)?
        .ok_or_else(|| merge_target_stale("relation_endpoint"))?;
    if row.status != "active" {
        return Err(merge_target_stale("relation_endpoint"));
    }
    let next = u64::try_from(row.revision).map_err(|_| internal())? + 1;
    let changed = json!({
        "merge": {
            "job_id":job_id,
            "relation_id":relation_id,
            "endpoint_item_id":item_id,
        }
    });
    let updated = tx
        .execute(
            "UPDATE kb_items SET revision=?1,updated_at=?2
             WHERE id=?3 AND scope_id=?4 AND revision=?5",
            params![
                next as i64,
                now_timestamp(),
                item_id.to_string(),
                target_scope_id,
                row.revision
            ],
        )
        .map_err(storage_error)?;
    if updated != 1 {
        return Err(merge_target_stale("relation_endpoint"));
    }
    insert_revision(
        tx,
        target_scope_id,
        &item_id.to_string(),
        next,
        &summary,
        &changed,
        row.confidence,
        row.confidence,
        actor,
        limits.revision_retention,
    )?;
    Ok(())
}

fn acyclic_path_exists_excluding_relation(
    tx: &Connection,
    scope_id: &str,
    start: &str,
    target: &str,
    relation_id: &str,
) -> KbResult<bool> {
    let exists: i64 = tx
        .query_row(
            "WITH RECURSIVE reach(id) AS (
                SELECT to_item_id FROM kb_relations
                 WHERE scope_id=?1 AND from_item_id=?2 AND id<>?4
                   AND relation_type IN ('causal','composition','dependency')
                UNION
                SELECT r.to_item_id FROM kb_relations r
                  JOIN reach ON r.from_item_id=reach.id
                 WHERE r.scope_id=?1 AND r.id<>?4
                   AND r.relation_type IN ('causal','composition','dependency')
             )
             SELECT EXISTS(SELECT 1 FROM reach WHERE id=?3)",
            params![scope_id, start, target, relation_id],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    Ok(exists != 0)
}

#[allow(clippy::too_many_arguments)]
fn merge_apply_item(
    tx: &Transaction<'_>,
    job: &MergeJobRow,
    unit: &MergeUnitRow,
    source_scope_id: &str,
    workspace_id: Uuid,
    target_scope_id: &str,
    materialized: Option<&MergeSourceSnapshot>,
    actor: &str,
    limits: &KbLimits,
) -> KbResult<()> {
    let loaded;
    let source = match materialized {
        Some(source) => source,
        None => {
            loaded = merge_source_snapshot(
                tx,
                KbScope::Workspace,
                source_scope_id,
                workspace_id,
                Some(&[unit.source_ref]),
            )?;
            &loaded
        }
    };
    let source_digest = source.digest.clone();
    let item = source
        .items
        .iter()
        .find(|item| item.id == unit.source_ref)
        .ok_or_else(|| merge_stale(&job.source_digest))?;
    if item.digest != unit.source_digest {
        return Err(merge_stale(&source_digest));
    }
    if unit.action == "update" {
        return merge_apply_item_update(tx, job, unit, item, target_scope_id, actor, limits);
    }
    let existing_target = tx
        .query_row(
            "SELECT scope_id FROM kb_items WHERE id=?1",
            [unit.target_id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(storage_error)?;
    if existing_target.is_some() {
        return Err(conflict(
            KbScope::Global,
            "target_id",
            "kb_merge_conflict",
            "target item already exists",
        ));
    }
    let category_target = merge_mapping_target(tx, job.id, "category", item.category_id)?
        .ok_or_else(|| {
            conflict(
                KbScope::Global,
                "category",
                "kb_merge_mapping_missing",
                "merge category mapping is missing",
            )
        })?;
    merge_ensure_category(
        tx,
        job.id,
        source_scope_id,
        target_scope_id,
        item.category_id,
        category_target,
    )?;
    merge_update_mapping(tx, job.id, "category", item.category_id, "applied", None)?;

    let mut target_tags = Vec::with_capacity(item.tags.len());
    for tag in &item.tags {
        let target_tag = merge_mapping_target(tx, job.id, "tag", tag.id)?.ok_or_else(|| {
            conflict(
                KbScope::Global,
                "tag",
                "kb_merge_mapping_missing",
                "merge tag mapping is missing",
            )
        })?;
        merge_ensure_tag(tx, source_scope_id, target_scope_id, tag.id, target_tag)?;
        merge_update_mapping(tx, job.id, "tag", tag.id, "applied", None)?;
        target_tags.push(target_tag);
    }

    let mut target_evidence = Vec::with_capacity(item.evidence.len());
    for evidence in &item.evidence {
        let target_id =
            merge_mapping_target(tx, job.id, "evidence", evidence.id)?.ok_or_else(|| {
                conflict(
                    KbScope::Global,
                    "evidence",
                    "kb_merge_mapping_missing",
                    "merge evidence mapping is missing",
                )
            })?;
        target_evidence.push((evidence, target_id));
    }

    insert_item_with_id(
        tx,
        KbScope::Global,
        target_scope_id,
        &NewItem {
            category_id: category_target,
            title: &item.title,
            body: &item.body,
            process: &item.process,
            structure: &item.structure,
            relation_summary: &item.relation_summary,
            confidence: item.confidence,
            status: KbItemStatus::Active,
            tags: &target_tags,
            labels: &item.labels,
            actor,
            change_summary: "merge.create",
            evidence: Vec::new(),
            record_evidence_change: false,
        },
        limits,
        unit.target_id,
    )?;
    // Evidence is copied as text only; target IDs were allocated at plan time.
    for (source_evidence, target_id) in target_evidence {
        merge_ensure_evidence(
            tx,
            target_scope_id,
            unit.target_id,
            target_id,
            source_evidence,
        )?;
        merge_update_mapping(tx, job.id, "evidence", source_evidence.id, "applied", None)?;
    }
    enforce_item_size(
        tx,
        target_scope_id,
        &unit.target_id.to_string(),
        limits,
        KbScope::Global,
    )?;
    merge_update_unit(tx, unit.id, "applied", Some(1), None)?;
    audit(
        tx,
        KbScope::Global,
        None,
        target_scope_id,
        Some(&unit.target_id.to_string()),
        "merge.item",
        actor,
        &json!({
            "job_id":job.id,"unit_id":unit.id,"source_ref":unit.source_ref,
            "target_id":unit.target_id,"applied_revision":1,
        }),
    )?;
    Ok(())
}

fn merge_apply_item_update(
    tx: &Transaction<'_>,
    job: &MergeJobRow,
    unit: &MergeUnitRow,
    item: &MergeSourceItem,
    target_scope_id: &str,
    actor: &str,
    limits: &KbLimits,
) -> KbResult<()> {
    let base = unit
        .base_target_revision
        .ok_or_else(|| merge_target_stale("item_revision"))?;
    let target = get_item_row(tx, target_scope_id, unit.target_id)?
        .ok_or_else(|| merge_target_stale("item_revision"))?;
    if target.status != "active" || u64::try_from(target.revision).ok() != Some(base) {
        return Err(merge_target_stale("item_revision"));
    }
    if merge_plan_expected_item_revision(merge_plan_target_state(job).as_ref(), unit.source_ref)
        != Some(base)
    {
        return Err(merge_target_stale("item_revision"));
    }
    let category_target = merge_mapping_target(tx, job.id, "category", item.category_id)?
        .ok_or_else(|| {
            conflict(
                KbScope::Global,
                "category",
                "kb_merge_mapping_missing",
                "merge category mapping is missing",
            )
        })?;
    merge_ensure_category(
        tx,
        job.id,
        &job.source_scope_id.to_string(),
        target_scope_id,
        item.category_id,
        category_target,
    )?;
    merge_update_mapping(tx, job.id, "category", item.category_id, "applied", None)?;

    let current_tags = merge_item_tags(tx, unit.target_id)?;
    let mut target_tags: Vec<Uuid> = current_tags.iter().map(|tag| tag.id).collect();
    for tag in &item.tags {
        let target_tag = merge_mapping_target(tx, job.id, "tag", tag.id)?.ok_or_else(|| {
            conflict(
                KbScope::Global,
                "tag",
                "kb_merge_mapping_missing",
                "merge tag mapping is missing",
            )
        })?;
        merge_ensure_tag(
            tx,
            &job.source_scope_id.to_string(),
            target_scope_id,
            tag.id,
            target_tag,
        )?;
        merge_update_mapping(tx, job.id, "tag", tag.id, "applied", None)?;
        target_tags.push(target_tag);
    }
    target_tags.sort_unstable();
    target_tags.dedup();

    let current_labels = load_labels(tx, &unit.target_id.to_string()).map_err(storage_error)?;
    let labels = merge_union_labels(&current_labels, &item.labels);

    let plan_state = merge_plan_target_state(job);
    let mut evidence_work = Vec::new();
    let mut evidence_changed = false;
    for evidence in &item.evidence {
        let target_id =
            merge_mapping_target(tx, job.id, "evidence", evidence.id)?.ok_or_else(|| {
                conflict(
                    KbScope::Global,
                    "evidence",
                    "kb_merge_mapping_missing",
                    "merge evidence mapping is missing",
                )
            })?;
        match merge_target_evidence_state(tx, target_scope_id, target_id)? {
            Some((owner, digest)) => {
                if owner != unit.target_id {
                    return Err(merge_target_modified("evidence", evidence.id, target_id));
                }
                let expected =
                    merge_plan_expected_target_digest(plan_state.as_ref(), "evidence", evidence.id);
                if expected.as_deref() != Some(digest.as_str()) {
                    return Err(merge_target_modified("evidence", evidence.id, target_id));
                }
                let changed = tx
                    .query_row(
                        "SELECT kind,locator,excerpt,captured_at FROM kb_evidence
                         WHERE id=?1 AND scope_id=?2",
                        params![target_id.to_string(), target_scope_id],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                            ))
                        },
                    )
                    .map_err(storage_error)?;
                if changed.0 != evidence.kind
                    || changed.1 != evidence.locator
                    || changed.2 != evidence.excerpt
                    || changed.3 != evidence.captured_at
                {
                    evidence_changed = true;
                }
                evidence_work.push((evidence, target_id, true));
            }
            None => {
                if merge_id_exists_any_scope(tx, "kb_evidence", target_id)? {
                    return Err(conflict(
                        KbScope::Global,
                        "evidence",
                        "kb_merge_conflict",
                        "target evidence id is already present",
                    ));
                }
                evidence_changed = true;
                evidence_work.push((evidence, target_id, false));
            }
        }
    }

    let mut fields = Vec::new();
    if target.category_id != category_target {
        fields.push("category");
    }
    if target.title != item.title {
        fields.push("title");
    }
    if target.body != item.body {
        fields.push("body");
    }
    if target.process != item.process {
        fields.push("process");
    }
    if target.structure != item.structure {
        fields.push("structure");
    }
    if target.relation_summary != item.relation_summary {
        fields.push("relation_summary");
    }
    if target.confidence != item.confidence {
        fields.push("confidence");
    }
    let mut current_tag_ids: Vec<Uuid> = current_tags.iter().map(|tag| tag.id).collect();
    current_tag_ids.sort_unstable();
    let mut expected_tag_ids = target_tags.clone();
    expected_tag_ids.sort_unstable();
    if current_tag_ids != expected_tag_ids {
        fields.push("tags");
    }
    if current_labels != labels {
        fields.push("labels");
    }
    if evidence_changed {
        fields.push("evidence");
    }
    // A first explicit source is itself a durable change, even if all values match.
    // Applied job units retain each origin independently of revision retention.
    if merge_groups::append_source(tx, job, item.id, unit.target_id)? {
        fields.push("source");
    }
    fields.sort_unstable();
    fields.dedup();
    if fields.is_empty() {
        for (evidence, _, _) in &evidence_work {
            merge_update_mapping(tx, job.id, "evidence", evidence.id, "applied", None)?;
        }
        merge_update_unit(tx, unit.id, "skipped", Some(base), None)?;
        return Ok(());
    }

    let next = base + 1;
    let updated = tx
        .execute(
            "UPDATE kb_items SET category_id=?1,title=?2,body=?3,process=?4,
                structure=?5,relation_summary=?6,confidence=?7,revision=?8,updated_at=?9
             WHERE id=?10 AND scope_id=?11 AND revision=?12 AND status='active' AND archived=0",
            params![
                category_target.to_string(),
                item.title,
                item.body,
                item.process,
                item.structure,
                item.relation_summary,
                item.confidence,
                next as i64,
                now_timestamp(),
                unit.target_id.to_string(),
                target_scope_id,
                base as i64
            ],
        )
        .map_err(storage_error)?;
    if updated != 1 {
        return Err(merge_target_stale("item_revision"));
    }
    tx.execute(
        "DELETE FROM kb_item_tags WHERE item_id=?1",
        [unit.target_id.to_string()],
    )
    .map_err(storage_error)?;
    for tag_id in &target_tags {
        tx.execute(
            "INSERT INTO kb_item_tags(item_id,tag_id) VALUES (?1,?2)",
            params![unit.target_id.to_string(), tag_id.to_string()],
        )
        .map_err(storage_error)?;
    }
    tx.execute(
        "DELETE FROM kb_item_related_labels WHERE item_id=?1",
        [unit.target_id.to_string()],
    )
    .map_err(storage_error)?;
    for label in &labels {
        tx.execute(
            "INSERT INTO kb_item_related_labels(item_id,label,label_key) VALUES (?1,?2,?3)",
            params![unit.target_id.to_string(), label, name_key(label)],
        )
        .map_err(storage_error)?;
    }
    for (evidence, target_id, exists) in &evidence_work {
        if *exists {
            tx.execute(
                "UPDATE kb_evidence SET kind=?1,locator=?2,excerpt=?3,captured_at=?4
                 WHERE id=?5 AND scope_id=?6 AND item_id=?7",
                params![
                    evidence.kind,
                    evidence.locator,
                    evidence.excerpt,
                    evidence.captured_at,
                    target_id.to_string(),
                    target_scope_id,
                    unit.target_id.to_string()
                ],
            )
            .map_err(storage_error)?;
        } else {
            tx.execute(
                "INSERT INTO kb_evidence(id,scope_id,item_id,kind,locator,excerpt,captured_at,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    target_id.to_string(),
                    target_scope_id,
                    unit.target_id.to_string(),
                    evidence.kind,
                    evidence.locator,
                    evidence.excerpt,
                    evidence.captured_at,
                    now_timestamp()
                ],
            )
            .map_err(storage_error)?;
        }
        merge_update_mapping(tx, job.id, "evidence", evidence.id, "applied", None)?;
    }
    enforce_item_size(
        tx,
        target_scope_id,
        &unit.target_id.to_string(),
        limits,
        KbScope::Global,
    )?;
    let current = get_item_row(tx, target_scope_id, unit.target_id)?
        .ok_or_else(|| merge_target_stale("item_revision"))?;
    fts_upsert(tx, &current)?;
    let mut changed = json!({
        "merge": {
            "job_id":job.id,
            "unit_id":unit.id,
            "source_ref":unit.source_ref,
            "fields":fields,
        }
    });
    if let Some(group) = merge_groups::saved_group(job, unit.source_ref)? {
        changed["merge"]["primary_source_ref"] = json!(group.primary_source_item_id);
        changed["merge"]["source_refs"] = json!(group.source_item_ids);
    }
    insert_revision(
        tx,
        target_scope_id,
        &unit.target_id.to_string(),
        next,
        "merge.update",
        &changed,
        target.confidence,
        item.confidence,
        actor,
        limits.revision_retention,
    )?;
    merge_update_unit(tx, unit.id, "applied", Some(next), None)?;
    let mut audit_data = json!({
        "job_id":job.id,"unit_id":unit.id,"source_ref":unit.source_ref,
        "target_id":unit.target_id,"base_target_revision":base,"applied_revision":next,
    });
    if let Some(group) = merge_groups::saved_group(job, unit.source_ref)? {
        audit_data["primary_source_ref"] = json!(group.primary_source_item_id);
        audit_data["source_refs"] = json!(group.source_item_ids);
    }
    audit(
        tx,
        KbScope::Global,
        None,
        target_scope_id,
        Some(&unit.target_id.to_string()),
        "merge.item",
        actor,
        &audit_data,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn merge_apply_relation(
    tx: &Transaction<'_>,
    job: &MergeJobRow,
    unit: &MergeUnitRow,
    source_scope_id: &str,
    target_scope_id: &str,
    workspace_id: Uuid,
    materialized: Option<&MergeSourceSnapshot>,
    actor: &str,
    limits: &KbLimits,
) -> KbResult<()> {
    let relation = match materialized {
        Some(source) => source
            .relations
            .iter()
            .find(|r| r.id == unit.source_ref)
            .cloned(),
        None => merge_source_relation_by_id(tx, source_scope_id, unit.source_ref)?,
    }
    .ok_or_else(|| merge_stale(&job.source_digest))?;
    if relation.digest != unit.source_digest {
        return Err(merge_stale(&job.source_digest));
    }
    if unit.action == "update" {
        return merge_apply_relation_update(
            tx,
            job,
            unit,
            &relation,
            source_scope_id,
            target_scope_id,
            workspace_id,
            materialized,
            actor,
            limits,
        );
    }
    let endpoints = [relation.from_item_id, relation.to_item_id];
    let loaded;
    let endpoint_snapshot = match materialized {
        Some(source) => source,
        None => {
            loaded = merge_source_snapshot(
                tx,
                KbScope::Workspace,
                source_scope_id,
                workspace_id,
                Some(&endpoints),
            )?;
            &loaded
        }
    };
    let mut item_units = Vec::with_capacity(2);
    for source_endpoint in endpoints {
        let item_unit = merge_item_unit_for_source(tx, job.id, source_endpoint)?
            .ok_or_else(|| merge_stale(&job.source_digest))?;
        if item_unit.status != "applied"
            && !(item_unit.action == "update"
                && item_unit.status == "skipped"
                && item_unit.applied_revision.is_some())
        {
            return Err(merge_stale(&job.source_digest));
        }
        let current = endpoint_snapshot
            .items
            .iter()
            .find(|item| item.id == source_endpoint)
            .ok_or_else(|| merge_stale(&job.source_digest))?;
        if current.digest != item_unit.source_digest {
            return Err(merge_stale(&job.source_digest));
        }
        item_units.push(item_unit);
    }
    let from_unit = &item_units[0];
    let to_unit = &item_units[1];
    for (source_endpoint, target_unit) in endpoints.iter().zip(item_units.iter()) {
        let row = get_item_row(tx, target_scope_id, target_unit.target_id)?
            .ok_or_else(|| merge_stale(&job.source_digest))?;
        let source_item = endpoint_snapshot
            .items
            .iter()
            .find(|item| item.id == *source_endpoint)
            .ok_or_else(|| merge_stale(&job.source_digest))?;
        // Existing-target updates are validated by their saved applied revision
        // under this transaction's target preflight. A secondary group member
        // contributes collections, not its scalar fields.
        if row.status != "active"
            || (target_unit.action != "update" && !merge_item_content_matches(&row, source_item))
        {
            return Err(merge_stale(&job.source_digest));
        }
    }
    let mut mapped_evidence = Vec::new();
    for evidence_id in &relation.evidence_ids {
        let target_id =
            merge_mapping_target(tx, job.id, "evidence", *evidence_id)?.ok_or_else(|| {
                conflict(
                    KbScope::Global,
                    "relation",
                    "kb_merge_relation_conflict",
                    "merge relation evidence is unmapped",
                )
            })?;
        mapped_evidence.push(target_id);
    }
    mapped_evidence.sort();
    let desired = json!({
        "from_item_id":from_unit.target_id,
        "to_item_id":to_unit.target_id,
        "relation_type":relation.relation_type,
        "direction":relation.direction,
        "process_note":relation.process_note,
        "structure_note":relation.structure_note,
        "confidence":relation.confidence,
        "evidence_ids":&mapped_evidence,
    });
    if let Some((existing_id, _, existing)) = merge_target_relation(
        tx,
        target_scope_id,
        from_unit.target_id,
        to_unit.target_id,
        &relation.relation_type,
        &relation.direction,
    )? {
        if Value::Object(existing) == desired {
            merge_update_mapping(tx, job.id, "relation", relation.id, "skipped", None)?;
            merge_update_unit(tx, unit.id, "skipped", None, None)?;
            let _ = existing_id;
            return Ok(());
        }
        return Err(conflict(
            KbScope::Global,
            "relation",
            "kb_merge_relation_conflict",
            "target relation already exists with different content",
        ));
    }
    // Earlier relation units or concurrent independent target paths can close a
    // cycle after planning. Check again inside this unit's write transaction.
    if matches!(
        relation.relation_type.as_str(),
        "causal" | "composition" | "dependency"
    ) && acyclic_path_exists_excluding_relation(
        tx,
        target_scope_id,
        &to_unit.target_id.to_string(),
        &from_unit.target_id.to_string(),
        &unit.target_id.to_string(),
    )? {
        return Err(conflict(
            KbScope::Global,
            "relation",
            "kb_relation_cycle",
            "this relation would create a cycle",
        ));
    }
    let now = now_timestamp();
    tx.execute(
        "INSERT INTO kb_relations(id,scope_id,from_item_id,to_item_id,relation_type,
            direction,process_note,structure_note,confidence,created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10)",
        params![
            unit.target_id.to_string(),
            target_scope_id,
            from_unit.target_id.to_string(),
            to_unit.target_id.to_string(),
            relation.relation_type,
            relation.direction,
            relation.process_note,
            relation.structure_note,
            relation.confidence,
            now
        ],
    )
    .map_err(storage_error)?;
    for target_evidence in mapped_evidence {
        tx.execute(
            "INSERT INTO kb_relation_evidence(relation_id,evidence_id) VALUES (?1,?2)",
            params![unit.target_id.to_string(), target_evidence.to_string()],
        )
        .map_err(storage_error)?;
    }
    merge_update_mapping(tx, job.id, "relation", relation.id, "applied", None)?;
    merge_update_unit(tx, unit.id, "applied", None, None)?;
    audit(
        tx,
        KbScope::Global,
        None,
        target_scope_id,
        Some(&unit.target_id.to_string()),
        "merge.relation",
        actor,
        &json!({
            "job_id":job.id,"unit_id":unit.id,"source_ref":unit.source_ref,
            "target_id":unit.target_id,
        }),
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn merge_apply_relation_update(
    tx: &Transaction<'_>,
    job: &MergeJobRow,
    unit: &MergeUnitRow,
    relation: &MergeSourceRelation,
    source_scope_id: &str,
    target_scope_id: &str,
    workspace_id: Uuid,
    materialized: Option<&MergeSourceSnapshot>,
    actor: &str,
    limits: &KbLimits,
) -> KbResult<()> {
    let endpoints = [relation.from_item_id, relation.to_item_id];
    let loaded;
    let endpoint_snapshot = match materialized {
        Some(source) => source,
        None => {
            loaded = merge_source_snapshot(
                tx,
                KbScope::Workspace,
                source_scope_id,
                workspace_id,
                Some(&endpoints),
            )?;
            &loaded
        }
    };
    let mut item_units = Vec::with_capacity(2);
    for source_endpoint in endpoints {
        let item_unit = merge_item_unit_for_source(tx, job.id, source_endpoint)?
            .ok_or_else(|| merge_stale(&job.source_digest))?;
        if item_unit.status != "applied" && item_unit.status != "skipped" {
            return Err(merge_stale(&job.source_digest));
        }
        let current = endpoint_snapshot
            .items
            .iter()
            .find(|item| item.id == source_endpoint)
            .ok_or_else(|| merge_stale(&job.source_digest))?;
        if current.digest != item_unit.source_digest {
            return Err(merge_stale(&job.source_digest));
        }
        let target = get_item_row(tx, target_scope_id, item_unit.target_id)?
            .ok_or_else(|| merge_target_stale("relation_endpoint"))?;
        if target.status != "active" {
            return Err(merge_target_stale("relation_endpoint"));
        }
        item_units.push(item_unit);
    }
    let from_target = item_units[0].target_id;
    let to_target = item_units[1].target_id;
    let mut mapped_evidence = Vec::new();
    for evidence_id in &relation.evidence_ids {
        let target_id =
            merge_mapping_target(tx, job.id, "evidence", *evidence_id)?.ok_or_else(|| {
                conflict(
                    KbScope::Global,
                    "relation",
                    "kb_merge_relation_conflict",
                    "merge relation evidence is unmapped",
                )
            })?;
        let (owner, _) = merge_target_evidence_state(tx, target_scope_id, target_id)?
            .ok_or_else(|| merge_target_stale("relation_evidence"))?;
        if owner != from_target && owner != to_target {
            return Err(conflict(
                KbScope::Global,
                "relation",
                "kb_merge_relation_conflict",
                "relation evidence must belong to one of the relation endpoints",
            ));
        }
        mapped_evidence.push(target_id);
    }
    mapped_evidence.sort();
    mapped_evidence.dedup();
    let desired = json!({
        "from_item_id":from_target,
        "to_item_id":to_target,
        "relation_type":relation.relation_type,
        "direction":relation.direction,
        "process_note":relation.process_note,
        "structure_note":relation.structure_note,
        "confidence":relation.confidence,
        "evidence_ids":&mapped_evidence,
    });
    let desired_digest = canonical_digest(&desired)?;
    let current_digest = merge_target_relation_digest_by_id(tx, target_scope_id, unit.target_id)?
        .ok_or_else(|| merge_target_stale("relation_target"))?;
    let expected_digest = merge_plan_expected_target_digest(
        merge_plan_target_state(job).as_ref(),
        "relations",
        relation.id,
    );
    if expected_digest.as_deref() != Some(current_digest.as_str()) {
        return Err(merge_target_stale("relation_target"));
    }
    if current_digest == desired_digest {
        merge_update_mapping(tx, job.id, "relation", relation.id, "skipped", None)?;
        merge_update_unit(tx, unit.id, "skipped", None, None)?;
        return Ok(());
    }
    if matches!(
        relation.relation_type.as_str(),
        "causal" | "composition" | "dependency"
    ) && acyclic_path_exists_excluding_relation(
        tx,
        target_scope_id,
        &to_target.to_string(),
        &from_target.to_string(),
        &unit.target_id.to_string(),
    )? {
        return Err(conflict(
            KbScope::Global,
            "relation",
            "kb_relation_cycle",
            "this relation would create a cycle",
        ));
    }
    let updated = tx
        .execute(
            "UPDATE kb_relations SET from_item_id=?1,to_item_id=?2,relation_type=?3,
                direction=?4,process_note=?5,structure_note=?6,confidence=?7,updated_at=?8
             WHERE id=?9 AND scope_id=?10",
            params![
                from_target.to_string(),
                to_target.to_string(),
                relation.relation_type,
                relation.direction,
                relation.process_note,
                relation.structure_note,
                relation.confidence,
                now_timestamp(),
                unit.target_id.to_string(),
                target_scope_id
            ],
        )
        .map_err(storage_error)?;
    if updated != 1 {
        return Err(merge_target_stale("relation_target"));
    }
    tx.execute(
        "DELETE FROM kb_relation_evidence WHERE relation_id=?1",
        [unit.target_id.to_string()],
    )
    .map_err(storage_error)?;
    for evidence_id in &mapped_evidence {
        tx.execute(
            "INSERT INTO kb_relation_evidence(relation_id,evidence_id) VALUES (?1,?2)",
            params![unit.target_id.to_string(), evidence_id.to_string()],
        )
        .map_err(storage_error)?;
    }
    let mut bumped = BTreeSet::new();
    for endpoint in [from_target, to_target] {
        if bumped.insert(endpoint) {
            merge_bump_relation_endpoint(
                tx,
                target_scope_id,
                endpoint,
                job.id,
                unit.target_id,
                actor,
                limits,
            )?;
            enforce_item_size(
                tx,
                target_scope_id,
                &endpoint.to_string(),
                limits,
                KbScope::Global,
            )?;
        }
    }
    merge_update_mapping(tx, job.id, "relation", relation.id, "applied", None)?;
    merge_update_unit(tx, unit.id, "applied", None, None)?;
    audit(
        tx,
        KbScope::Global,
        None,
        target_scope_id,
        Some(&unit.target_id.to_string()),
        "merge.relation",
        actor,
        &json!({
            "job_id":job.id,"unit_id":unit.id,"source_ref":unit.source_ref,
            "target_id":unit.target_id,
            "from_item_id":from_target,"to_item_id":to_target,
        }),
    )?;
    Ok(())
}

fn merge_error_code(error: &RpcError) -> String {
    error
        .data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("kb_merge_unit_failed")
        .to_owned()
}

fn merge_failure_status(code: &str) -> &'static str {
    if code == "kb_merge_plan_stale"
        || code == "kb_merge_conflict"
        || code == "kb_merge_relation_conflict"
    {
        "conflict"
    } else {
        "failed"
    }
}

fn merge_plan_unit_digest(unit: &MergePlanUnit) -> KbResult<String> {
    if unit.action == "update" || unit.base_target_revision.is_some() {
        canonical_digest(&json!({
            "contract":"kb.merge.unit.v2",
            "kind":unit.kind,
            "action":unit.action,
            "source_ref":unit.source_ref,
            "source_digest":unit.source_digest,
            "target_id":unit.target_id,
            "base_target_revision":unit.base_target_revision,
        }))
    } else {
        canonical_digest(&json!({
            "contract":"kb.merge.unit.v1",
            "kind":unit.kind,
            "action":unit.action,
            "source_ref":unit.source_ref,
            "source_digest":unit.source_digest,
            "target_id":unit.target_id,
        }))
    }
}

fn merge_plan_mapping_digest(mapping: &MergePlanMapping) -> KbResult<String> {
    canonical_digest(&json!({
        "contract":"kb.merge.mapping.v1",
        "kind":mapping.kind,
        "source_ref":mapping.source_ref,
        "source_key":mapping.source_key,
        "target_id":mapping.target_id,
        "target_key":mapping.target_key,
    }))
}

#[allow(clippy::too_many_arguments)]
fn merge_plan_digest_parts(
    source_scope_id: Uuid,
    target_scope_id: Uuid,
    source_digest: &str,
    selection: &Value,
    target_digest: &str,
    unit_specs: &[Value],
    mapping_specs: &[Value],
    conflicts: &Value,
    update_plan: bool,
) -> KbResult<String> {
    let mut unit_specs = unit_specs.to_vec();
    unit_specs.sort_by_key(|unit| unit["ordinal"].as_u64().unwrap_or_default());
    let mut mapping_specs = mapping_specs.to_vec();
    mapping_specs.sort_by(|left, right| {
        left["kind"]
            .as_str()
            .unwrap_or_default()
            .cmp(right["kind"].as_str().unwrap_or_default())
            .then(
                left["source_ref"]
                    .as_str()
                    .unwrap_or_default()
                    .cmp(right["source_ref"].as_str().unwrap_or_default()),
            )
    });
    canonical_digest(&json!({
        "contract":if update_plan { "kb.merge.plan.v2" } else { "kb.merge.plan.v1" },
        "source_scope_id":source_scope_id,
        "target_scope_id":target_scope_id,
        "source_digest":source_digest,
        "target_digest":target_digest,
        "selection":selection,
        "units":unit_specs,
        "mappings":mapping_specs,
        "conflicts":conflicts,
    }))
}

fn merge_plan_actions(units: &[MergePlanUnit], conflicts: &[Value]) -> Value {
    let create = units.iter().filter(|unit| unit.action == "create").count();
    let update = units.iter().filter(|unit| unit.action == "update").count();
    json!({
        "create":create,
        "update":update,
        "conflict":conflicts.len(),
    })
}

fn merge_plan_digest(plan: &MergePlan) -> KbResult<String> {
    let update_plan = plan.update.is_some();
    let unit_specs = plan
        .units
        .iter()
        .map(|unit| {
            let mut spec = json!({
                "ordinal":unit.ordinal,
                "kind":unit.kind,
                "action":unit.action,
                "source_ref":unit.source_ref,
                "source_digest":unit.source_digest,
                "target_id":unit.target_id,
                "unit_digest":unit.unit_digest,
            });
            if update_plan {
                spec["base_target_revision"] = json!(unit.base_target_revision);
            }
            spec
        })
        .collect::<Vec<_>>();
    let mapping_specs = plan
        .mappings
        .iter()
        .map(|mapping| {
            json!({
                "kind":mapping.kind,
                "source_ref":mapping.source_ref,
                "source_key":mapping.source_key,
                "target_id":mapping.target_id,
                "target_key":mapping.target_key,
                "digest":mapping.digest,
            })
        })
        .collect::<Vec<_>>();
    merge_plan_digest_parts(
        plan.source.scope_id,
        plan.target_scope_id,
        &plan.source.digest,
        &plan.source.selection,
        &plan.target_digest,
        &unit_specs,
        &mapping_specs,
        &Value::Array(plan.conflicts.clone()),
        update_plan,
    )
}

fn merge_job_plan_digest(
    source: &MergeSourceSnapshot,
    job: &MergeJobRow,
    units: &[MergeUnitRow],
    mappings: &[MergeMappingRow],
    conflicts: &Value,
    target_digest: &str,
) -> KbResult<String> {
    let update_plan = source.selection.get("update").is_some()
        || units
            .iter()
            .any(|unit| unit.action == "update" || unit.base_target_revision.is_some());
    let unit_specs = units
        .iter()
        .map(|unit| {
            let mut spec = json!({
                "ordinal":unit.ordinal,
                "kind":unit.kind,
                "action":unit.action,
                "source_ref":unit.source_ref,
                "source_digest":unit.source_digest,
                "target_id":unit.target_id,
                "unit_digest":unit.unit_digest,
            });
            if update_plan {
                spec["base_target_revision"] = json!(unit.base_target_revision);
            }
            spec
        })
        .collect::<Vec<_>>();
    let mapping_specs = mappings
        .iter()
        .map(|mapping| {
            json!({
                "kind":mapping.kind,
                "source_ref":mapping.source_ref,
                "source_key":mapping.source_key,
                "target_id":mapping.target_id,
                "target_key":mapping.target_key,
                "digest":mapping.digest,
            })
        })
        .collect::<Vec<_>>();
    merge_plan_digest_parts(
        source.scope_id,
        job.target_scope_id,
        &source.digest,
        &source.selection,
        target_digest,
        &unit_specs,
        &mapping_specs,
        conflicts,
        update_plan,
    )
}

fn merge_target_state_value(
    target_scope_id: Uuid,
    categories: &[MergePlanCategory],
    tags: &[MergePlanTag],
    evidence: &[MergePlanEvidence],
    target_relations: &[Value],
    units: &[MergePlanUnit],
    update: Option<&MergeUpdateOptions>,
) -> Value {
    let mut category_map = serde_json::Map::new();
    for category in categories {
        category_map.insert(
            category.source_id.to_string(),
            json!({
                "source_key":category.source_path,
                "target_id":category.target_id,
                "target_key":category.target_path,
                "exists":category.exists,
            }),
        );
    }
    let mut tag_map = serde_json::Map::new();
    for tag in tags {
        tag_map.insert(
            tag.source_id.to_string(),
            json!({
                "name_key":tag.name_key,
                "target_id":tag.target_id,
                "exists":tag.exists,
            }),
        );
    }
    let mut evidence_map = serde_json::Map::new();
    for entry in evidence {
        let value = if update.is_some() {
            json!({
                "digest":entry.digest,
                "target_id":entry.target_id,
                "exists":entry.exists,
                "target_digest":entry.target_digest,
            })
        } else {
            json!({
                "digest":entry.digest,
                "target_id":entry.target_id,
                "exists":false,
            })
        };
        evidence_map.insert(entry.source_id.to_string(), value);
    }
    let mut relation_map = serde_json::Map::new();
    for relation in target_relations {
        let source_ref = relation["source_ref"].as_str().unwrap_or_default();
        relation_map.insert(
            source_ref.to_owned(),
            json!({
                "target_ref":relation["target_ref"],
                "target_digest":relation["target_digest"],
                "exists":relation["state"] == "existing",
            }),
        );
    }
    if let Some(update) = update {
        let mut item_map = serde_json::Map::new();
        for unit in units.iter().filter(|unit| unit.kind == "item") {
            item_map.insert(
                unit.source_ref.to_string(),
                json!({
                    "target_id":unit.target_id,
                    "exists":unit.action == "update",
                    "revision":unit.base_target_revision,
                }),
            );
        }
        let mut relation_map = serde_json::Map::new();
        for relation in target_relations {
            let source_ref = relation["source_ref"].as_str().unwrap_or_default();
            relation_map.insert(
                source_ref.to_owned(),
                json!({
                    "target_ref":relation["target_ref"],
                    "target_digest":relation["target_digest"],
                    "exists":relation.get("exists")
                        .and_then(Value::as_bool)
                        .unwrap_or(relation["state"] == "existing"),
                }),
            );
        }
        return json!({
            "contract":"kb.merge.target.v3",
            "target_scope_id":target_scope_id,
            "update":serde_json::to_value(update).unwrap_or(Value::Null),
            "categories":category_map,
            "tags":tag_map,
            "evidence":evidence_map,
            "relations":relation_map,
            "items":item_map,
        });
    }
    json!({
        "contract":"kb.merge.target.v2",
        "target_scope_id":target_scope_id,
        "categories":category_map,
        "tags":tag_map,
        "evidence":evidence_map,
        "relations":relation_map,
    })
}

#[allow(clippy::collapsible_if)]
fn build_merge_plan(
    conn: &Connection,
    source: MergeSourceSnapshot,
    target_scope_id: Uuid,
    update: Option<&MergeUpdateOptions>,
    update_source_items: Option<&BTreeSet<Uuid>>,
) -> KbResult<MergePlan> {
    let target_scope = target_scope_id.to_string();
    let source_scope = source.scope_id.to_string();
    let update_items = update_source_items.cloned().unwrap_or_default();
    let target_categories = merge_target_category_paths(conn, &target_scope)?;
    let target_tags = merge_target_tag_map(conn, &target_scope)?;
    let mut used_ids: HashSet<Uuid> = HashSet::new();

    let mut categories = Vec::new();
    for (source_id, source_path) in &source.categories {
        if !merge_groups::category_needed(&source, update, source_path) {
            continue;
        }
        let target_id = match target_categories.get(source_path) {
            Some(id) => *id,
            None => merge_alloc_id(
                conn,
                "kb_categories",
                &json!({
                    "contract":"kb.merge.target.category.v1",
                    "source_scope_id":source.scope_id,
                    "target_scope_id":target_scope_id,
                    "source_ref":source_id,
                    "path":source_path,
                }),
                &mut used_ids,
            )?,
        };
        categories.push(MergePlanCategory {
            source_id: *source_id,
            source_path: source_path.clone(),
            target_id,
            target_path: source_path.clone(),
            exists: target_categories.get(source_path) == Some(&target_id),
        });
    }

    let mut tags = Vec::new();
    for tag in &source.tags {
        let target_id = match target_tags.get(&tag.name_key) {
            Some(existing) => existing.id,
            None => merge_alloc_id(
                conn,
                "kb_tags",
                &json!({
                    "contract":"kb.merge.target.tag.v1",
                    "source_scope_id":source.scope_id,
                    "target_scope_id":target_scope_id,
                    "source_ref":tag.id,
                    "name_key":tag.name_key,
                }),
                &mut used_ids,
            )?,
        };
        tags.push(MergePlanTag {
            source_id: tag.id,
            name_key: tag.name_key.clone(),
            target_id,
            exists: target_tags
                .get(&tag.name_key)
                .is_some_and(|existing| existing.id == target_id),
        });
    }

    let mut units = Vec::new();
    let mut mappings = Vec::new();
    let mut conflicts = Vec::new();
    let mut target_item_map = HashMap::new();
    let mut item_updates: HashMap<Uuid, Option<u64>> = HashMap::new();
    let mut used_item_targets = HashSet::new();
    let mut ordinal = 0_usize;
    for item in &source.items {
        let mut action = "create";
        let mut base_target_revision = None;
        let mut target_id = Uuid::nil();
        let explicit = update.and_then(|options| options.explicit_mapping(item.id));
        if let Some(mapping) = explicit {
            base_target_revision = Some(merge_explicit_item_target(conn, &target_scope, &mapping)?);
            target_id = mapping.target_item_id;
            action = "update";
        } else if update.is_some() && update_items.contains(&item.id) {
            if let Some(history) = merge_item_history(conn, &source_scope, &target_scope, item.id)?
            {
                if merge_applied_target_owner(
                    conn,
                    &source_scope,
                    &target_scope,
                    "item",
                    history.target_id,
                    item.id,
                )?
                .is_some()
                {
                    return Err(merge_history_ambiguous("item", item.id));
                }
                let target =
                    get_item_row(conn, &target_scope, history.target_id)?.ok_or_else(|| {
                        conflict(
                            KbScope::Global,
                            "history",
                            "kb_merge_history_target_missing",
                            "merge history target is missing",
                        )
                        .with_data(json!({
                            "section":"kb","scope":"global","field":"history",
                            "code":"kb_merge_history_target_missing",
                            "kind":"item","source_ref":item.id.to_string(),
                            "target_ref":history.target_id.to_string()
                        }))
                    })?;
                if target.status != "active" {
                    return Err(merge_target_modified("item", item.id, history.target_id));
                }
                target_id = history.target_id;
                action = "update";
                base_target_revision =
                    Some(u64::try_from(target.revision).map_err(|_| internal())?);
            }
        }
        if action == "create" {
            target_id = merge_alloc_id(
                conn,
                "kb_items",
                &json!({
                    "contract":"kb.merge.target.item.v1",
                    "source_scope_id":source.scope_id,
                    "target_scope_id":target_scope_id,
                    "source_ref":item.id,
                }),
                &mut used_ids,
            )?;
        }
        if !used_item_targets.insert(target_id)
            && update
                .and_then(|options| options.group_for(item.id))
                .is_none()
        {
            return Err(merge_history_ambiguous("item", item.id));
        }
        target_item_map.insert(item.id, target_id);
        item_updates.insert(item.id, base_target_revision);
        let mut unit = MergePlanUnit {
            id: Uuid::new_v4(),
            ordinal,
            kind: "item",
            action,
            source_ref: item.id,
            source_digest: item.digest.clone(),
            target_id,
            base_target_revision,
            unit_digest: String::new(),
            status: "pending",
            error_code: None,
        };
        unit.unit_digest = merge_plan_unit_digest(&unit)?;
        units.push(unit);
        ordinal += 1;
    }

    if update.is_some_and(|options| options.item_groups.is_some()) {
        merge_groups::validate_relations(&source, &target_item_map)?;
    }
    let mut evidence = Vec::new();
    let mut evidence_map = HashMap::new();
    let mut used_evidence_targets = HashSet::new();
    for item in &source.items {
        let target_item_id = *target_item_map.get(&item.id).ok_or_else(internal)?;
        let updating = item_updates.get(&item.id).copied().flatten().is_some();
        for entry in &item.evidence {
            let mut target_id = Uuid::nil();
            let mut exists = false;
            let mut target_digest = None;
            if updating {
                let history = if update.is_some_and(MergeUpdateOptions::is_explicit) {
                    merge_explicit_mapping_history(
                        conn,
                        &source_scope,
                        &target_scope,
                        "evidence",
                        entry.id,
                        (item.id, target_item_id),
                        None,
                    )?
                } else {
                    merge_mapping_history(conn, &source_scope, &target_scope, "evidence", entry.id)?
                };
                if let Some(history) = history {
                    if merge_applied_target_owner(
                        conn,
                        &source_scope,
                        &target_scope,
                        "evidence",
                        history.target_id,
                        entry.id,
                    )?
                    .is_some()
                    {
                        return Err(merge_history_ambiguous("evidence", entry.id));
                    }
                    let (owner, digest) =
                        merge_target_evidence_state(conn, &target_scope, history.target_id)?
                            .ok_or_else(|| {
                                conflict(
                                    KbScope::Global,
                                    "history",
                                    "kb_merge_history_target_missing",
                                    "merge history target is missing",
                                )
                                .with_data(json!({
                                    "section":"kb","scope":"global","field":"history",
                                    "code":"kb_merge_history_target_missing",
                                    "kind":"evidence","source_ref":entry.id.to_string(),
                                    "target_ref":history.target_id.to_string()
                                }))
                            })?;
                    if owner != target_item_id || digest != history.target_key {
                        return Err(merge_target_modified(
                            "evidence",
                            entry.id,
                            history.target_id,
                        ));
                    }
                    target_id = history.target_id;
                    exists = true;
                    target_digest = Some(digest);
                }
            }
            if !exists {
                target_id = merge_alloc_id(
                    conn,
                    "kb_evidence",
                    &json!({
                        "contract":"kb.merge.target.evidence.v1",
                        "source_scope_id":source.scope_id,
                        "target_scope_id":target_scope_id,
                        "source_item_id":item.id,
                        "source_ref":entry.id,
                    }),
                    &mut used_ids,
                )?;
            }
            if !used_evidence_targets.insert(target_id) {
                return Err(merge_history_ambiguous("evidence", entry.id));
            }
            evidence_map.insert(entry.id, target_id);
            evidence.push(MergePlanEvidence {
                source_id: entry.id,
                target_id,
                digest: entry.digest.clone(),
                exists,
                target_digest,
            });
        }
    }

    for category in &categories {
        let source_key = serde_json::to_string(&category.source_path).map_err(storage_error)?;
        let target_key = serde_json::to_string(&category.target_path).map_err(storage_error)?;
        let mut mapping = MergePlanMapping {
            kind: "category",
            source_ref: category.source_id,
            source_key,
            target_id: category.target_id,
            target_key,
            digest: String::new(),
            status: "pending",
            error_code: None,
        };
        mapping.digest = merge_plan_mapping_digest(&mapping)?;
        mappings.push(mapping);
    }
    for tag in &tags {
        let mut mapping = MergePlanMapping {
            kind: "tag",
            source_ref: tag.source_id,
            source_key: tag.name_key.clone(),
            target_id: tag.target_id,
            target_key: tag.name_key.clone(),
            digest: String::new(),
            status: "pending",
            error_code: None,
        };
        mapping.digest = merge_plan_mapping_digest(&mapping)?;
        mappings.push(mapping);
    }
    for entry in &evidence {
        let mut mapping = MergePlanMapping {
            kind: "evidence",
            source_ref: entry.source_id,
            source_key: entry.digest.clone(),
            target_id: entry.target_id,
            target_key: entry.digest.clone(),
            digest: String::new(),
            status: "pending",
            error_code: None,
        };
        mapping.digest = merge_plan_mapping_digest(&mapping)?;
        mappings.push(mapping);
    }

    let mut target_relations = Vec::new();
    let mut used_relation_targets = HashSet::new();
    for relation in &source.relations {
        let Some(&from_target) = target_item_map.get(&relation.from_item_id) else {
            continue;
        };
        let Some(&to_target) = target_item_map.get(&relation.to_item_id) else {
            continue;
        };
        let mut mapped_evidence = Vec::new();
        let mut mapping_error = None;
        for evidence_id in &relation.evidence_ids {
            let owner = source
                .items
                .iter()
                .find(|item| {
                    item.evidence
                        .iter()
                        .any(|evidence| evidence.id == *evidence_id)
                })
                .map(|item| item.id);
            if owner != Some(relation.from_item_id) && owner != Some(relation.to_item_id) {
                mapping_error = Some("kb_merge_relation_conflict");
            }
            match evidence_map.get(evidence_id) {
                Some(target_id) => mapped_evidence.push(*target_id),
                None => mapping_error = Some("kb_merge_relation_conflict"),
            }
        }
        mapped_evidence.sort();
        let desired = json!({
            "from_item_id":from_target,
            "to_item_id":to_target,
            "relation_type":relation.relation_type,
            "direction":relation.direction,
            "process_note":relation.process_note,
            "structure_note":relation.structure_note,
            "confidence":relation.confidence,
            "evidence_ids":mapped_evidence,
        });
        let desired_digest = canonical_digest(&desired)?;
        let endpoints_updating = item_updates
            .get(&relation.from_item_id)
            .copied()
            .flatten()
            .is_some()
            && item_updates
                .get(&relation.to_item_id)
                .copied()
                .flatten()
                .is_some();
        let history = if endpoints_updating {
            if update.is_some_and(MergeUpdateOptions::is_explicit) {
                merge_explicit_mapping_history(
                    conn,
                    &source_scope,
                    &target_scope,
                    "relation",
                    relation.id,
                    (relation.from_item_id, from_target),
                    Some((relation.to_item_id, to_target)),
                )?
            } else {
                merge_mapping_history(conn, &source_scope, &target_scope, "relation", relation.id)?
            }
        } else {
            None
        };
        let (target_id, action, state, target_content_digest, error_code, mapping_target_key) =
            if let Some(history) = history {
                if merge_applied_target_owner(
                    conn,
                    &source_scope,
                    &target_scope,
                    "relation",
                    history.target_id,
                    relation.id,
                )?
                .is_some()
                {
                    return Err(merge_history_ambiguous("relation", relation.id));
                }
                let current =
                    merge_target_relation_digest_by_id(conn, &target_scope, history.target_id)?
                        .ok_or_else(|| {
                            conflict(
                                KbScope::Global,
                                "history",
                                "kb_merge_history_target_missing",
                                "merge history target is missing",
                            )
                            .with_data(json!({
                                "section":"kb","scope":"global","field":"history",
                                "code":"kb_merge_history_target_missing",
                                "kind":"relation","source_ref":relation.id.to_string(),
                                "target_ref":history.target_id.to_string()
                            }))
                        })?;
                if current != history.target_key {
                    return Err(merge_target_modified(
                        "relation",
                        relation.id,
                        history.target_id,
                    ));
                }
                if merge_target_relation_endpoints(conn, &target_scope, history.target_id)?
                    != Some((from_target, to_target))
                {
                    return Err(merge_target_modified(
                        "relation",
                        relation.id,
                        history.target_id,
                    ));
                }
                let error_code = if mapping_error.is_some() {
                    conflicts.push(json!({
                        "kind":"relation", "source_ref":relation.id,
                        "target_ref":history.target_id,
                        "code":"kb_merge_relation_conflict"
                    }));
                    Some("kb_merge_relation_conflict")
                } else {
                    None
                };
                let state = if error_code.is_none() && desired_digest == current {
                    "existing"
                } else {
                    "updated"
                };
                (
                    history.target_id,
                    "update",
                    state,
                    current,
                    error_code,
                    desired_digest,
                )
            } else {
                let existing = merge_target_relation(
                    conn,
                    &target_scope,
                    from_target,
                    to_target,
                    &relation.relation_type,
                    &relation.direction,
                )?;
                match existing {
                    Some((id, existing_digest, existing_value)) => {
                        if mapping_error.is_none() && Value::Object(existing_value) == desired {
                            (
                                id,
                                "create",
                                "existing",
                                existing_digest.clone(),
                                None,
                                existing_digest,
                            )
                        } else {
                            conflicts.push(json!({
                                "kind":"relation", "source_ref":relation.id,
                                "target_ref":id, "code":"kb_merge_relation_conflict"
                            }));
                            (
                                id,
                                "create",
                                "existing",
                                existing_digest.clone(),
                                Some("kb_merge_relation_conflict"),
                                existing_digest,
                            )
                        }
                    }
                    None => {
                        let id = merge_alloc_id(
                            conn,
                            "kb_relations",
                            &json!({
                                "contract":"kb.merge.target.relation.v1",
                                "source_scope_id":source.scope_id,
                                "target_scope_id":target_scope_id,
                                "source_ref":relation.id,
                            }),
                            &mut used_ids,
                        )?;
                        if mapping_error.is_some() {
                            conflicts.push(json!({
                                "kind":"relation", "source_ref":relation.id,
                                "target_ref":id, "code":"kb_merge_relation_conflict"
                            }));
                        }
                        (
                            id,
                            "create",
                            "created",
                            desired_digest.clone(),
                            mapping_error,
                            desired_digest,
                        )
                    }
                }
            };
        if !used_relation_targets.insert(target_id) {
            return Err(merge_history_ambiguous("relation", relation.id));
        }
        if matches!(
            relation.relation_type.as_str(),
            "causal" | "composition" | "dependency"
        ) && acyclic_path_exists_excluding_relation(
            conn,
            &target_scope,
            &to_target.to_string(),
            &from_target.to_string(),
            &target_id.to_string(),
        )? {
            return Err(conflict(
                KbScope::Global,
                "relation",
                "kb_relation_cycle",
                "this relation would create a cycle",
            ));
        }
        target_relations.push(json!({
            "source_ref":relation.id,
            "target_ref":target_id,
            "target_digest":target_content_digest,
            "state":state,
            "exists":state != "created",
        }));
        let mut mapping = MergePlanMapping {
            kind: "relation",
            source_ref: relation.id,
            source_key: relation.digest.clone(),
            target_id,
            target_key: mapping_target_key,
            digest: String::new(),
            status: if state == "existing" {
                "skipped"
            } else {
                "pending"
            },
            error_code,
        };
        mapping.digest = merge_plan_mapping_digest(&mapping)?;
        mappings.push(mapping);
        let mut unit = MergePlanUnit {
            id: Uuid::new_v4(),
            ordinal,
            kind: "relation",
            action,
            source_ref: relation.id,
            source_digest: relation.digest.clone(),
            target_id,
            base_target_revision: None,
            unit_digest: String::new(),
            status: if state == "existing" {
                "skipped"
            } else {
                "pending"
            },
            error_code,
        };
        unit.unit_digest = merge_plan_unit_digest(&unit)?;
        units.push(unit);
        ordinal += 1;
    }

    if units.len() > MAX_MERGE_PLAN_UNITS || mappings.len() > MAX_MERGE_PLAN_MAPPINGS {
        return Err(invalid(
            KbScope::Workspace,
            "units",
            "kb_merge_quota",
            "merge plan exceeds the unit or mapping limit",
        ));
    }

    let target_state = merge_target_state_value(
        target_scope_id,
        &categories,
        &tags,
        &evidence,
        &target_relations,
        &units,
        update,
    );
    let target_digest = canonical_digest(&target_state)?;
    let mut plan = MergePlan {
        source,
        target_scope_id,
        update: update.cloned(),
        target_state,
        target_digest,
        units,
        mappings,
        conflicts,
    };
    plan.conflicts.sort_by(|left, right| {
        left["kind"]
            .as_str()
            .unwrap_or_default()
            .cmp(right["kind"].as_str().unwrap_or_default())
            .then(
                left["source_ref"]
                    .to_string()
                    .cmp(&right["source_ref"].to_string()),
            )
    });
    Ok(plan)
}

struct MergeJobRow {
    id: Uuid,
    source_scope_id: Uuid,
    target_scope_id: Uuid,
    status: String,
    plan_digest: String,
    source_digest: String,
    target_digest: String,
    selection_json: String,
    summary_json: String,
    created_by: String,
    created_at: String,
    updated_at: String,
    confirmed_at: Option<String>,
    completed_at: Option<String>,
    cancel_requested: i64,
    error_json: Option<String>,
    revision: u64,
}

struct MergeUnitRow {
    id: Uuid,
    job_id: Uuid,
    ordinal: u64,
    kind: String,
    action: String,
    source_ref: Uuid,
    source_digest: String,
    target_id: Uuid,
    base_target_revision: Option<u64>,
    unit_digest: String,
    status: String,
    applied_revision: Option<u64>,
    error_code: Option<String>,
    applied_at: Option<String>,
}

struct MergeMappingRow {
    job_id: Uuid,
    kind: String,
    source_ref: Uuid,
    source_key: String,
    target_id: Uuid,
    target_key: String,
    digest: String,
    status: String,
    error_code: Option<String>,
    applied_at: Option<String>,
}

fn merge_job_row(row: &Row<'_>) -> rusqlite::Result<MergeJobRow> {
    Ok(MergeJobRow {
        id: uuid_column(row, 0)?,
        source_scope_id: uuid_column(row, 1)?,
        target_scope_id: uuid_column(row, 2)?,
        status: row.get(3)?,
        plan_digest: row.get(4)?,
        source_digest: row.get(5)?,
        target_digest: row.get(6)?,
        selection_json: row.get(7)?,
        summary_json: row.get(8)?,
        created_by: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        confirmed_at: row.get(12)?,
        completed_at: row.get(13)?,
        cancel_requested: row.get(14)?,
        error_json: row.get(15)?,
        revision: u64::try_from(row.get::<_, i64>(16)?).unwrap_or(1),
    })
}

fn merge_unit_row(row: &Row<'_>) -> rusqlite::Result<MergeUnitRow> {
    Ok(MergeUnitRow {
        id: uuid_column(row, 0)?,
        job_id: uuid_column(row, 1)?,
        ordinal: u64::try_from(row.get::<_, i64>(2)?).unwrap_or_default(),
        kind: row.get(3)?,
        action: row.get(4)?,
        source_ref: uuid_column(row, 5)?,
        source_digest: row.get(6)?,
        target_id: uuid_column(row, 7)?,
        base_target_revision: row
            .get::<_, Option<i64>>(8)?
            .and_then(|value| u64::try_from(value).ok()),
        unit_digest: row.get(9)?,
        status: row.get(10)?,
        applied_revision: row
            .get::<_, Option<i64>>(11)?
            .and_then(|value| u64::try_from(value).ok()),
        error_code: row.get(12)?,
        applied_at: row.get(13)?,
    })
}

fn merge_mapping_row(row: &Row<'_>) -> rusqlite::Result<MergeMappingRow> {
    Ok(MergeMappingRow {
        job_id: uuid_column(row, 0)?,
        kind: row.get(1)?,
        source_ref: uuid_column(row, 2)?,
        source_key: row.get(3)?,
        target_id: uuid_column(row, 4)?,
        target_key: row.get(5)?,
        digest: row.get(6)?,
        status: row.get(7)?,
        error_code: row.get(8)?,
        applied_at: row.get(9)?,
    })
}

const MERGE_JOB_SELECT: &str = "SELECT id,source_scope_id,target_scope_id,status,
    plan_digest,source_digest,target_digest,selection_json,summary_json,created_by,
    created_at,updated_at,confirmed_at,completed_at,cancel_requested,error_json,revision
    FROM kb_merge_jobs";

const MERGE_UNIT_SELECT: &str = "SELECT id,job_id,ordinal,kind,action,source_ref,
    source_digest,target_id,base_target_revision,unit_digest,status,applied_revision,
    error_code,applied_at FROM kb_merge_units";

const MERGE_MAPPING_SELECT: &str = "SELECT job_id,kind,source_ref,source_key,target_id,
    target_key,digest,status,error_code,applied_at FROM kb_merge_mappings";

fn merge_job(conn: &Connection, source_scope_id: &str, id: Uuid) -> KbResult<MergeJobRow> {
    conn.query_row(
        &format!("{MERGE_JOB_SELECT} WHERE id=?1 AND source_scope_id=?2"),
        params![id.to_string(), source_scope_id],
        merge_job_row,
    )
    .optional()
    .map_err(storage_error)?
    .ok_or_else(|| {
        not_found(
            KbScope::Workspace,
            "job_id",
            "kb_merge_not_found",
            "merge job not found",
        )
    })
}

fn merge_units_for_job(conn: &Connection, job_id: Uuid) -> KbResult<Vec<MergeUnitRow>> {
    let mut statement = conn
        .prepare(&format!(
            "{MERGE_UNIT_SELECT} WHERE job_id=?1 ORDER BY ordinal"
        ))
        .map_err(storage_error)?;
    let rows = statement
        .query_map([job_id.to_string()], merge_unit_row)
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    Ok(rows)
}

fn merge_mappings_for_job(conn: &Connection, job_id: Uuid) -> KbResult<Vec<MergeMappingRow>> {
    let mut statement = conn
        .prepare(&format!(
            "{MERGE_MAPPING_SELECT} WHERE job_id=?1 ORDER BY kind,source_ref"
        ))
        .map_err(storage_error)?;
    let rows = statement
        .query_map([job_id.to_string()], merge_mapping_row)
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    Ok(rows)
}

fn merge_unit_value(unit: &MergeUnitRow) -> Value {
    json!({
        "id":unit.id,
        "job_id":unit.job_id,
        "ordinal":unit.ordinal,
        "kind":unit.kind,
        "action":unit.action,
        "source_ref":unit.source_ref,
        "source_digest":unit.source_digest,
        "target_id":unit.target_id,
        "base_target_revision":unit.base_target_revision,
        "unit_digest":unit.unit_digest,
        "status":unit.status,
        "applied_revision":unit.applied_revision,
        "error": unit.error_code.as_ref().map(|code| json!({"code":code})),
        "applied_at":unit.applied_at,
    })
}

fn merge_mapping_value(mapping: &MergeMappingRow) -> Value {
    json!({
        "job_id":mapping.job_id,
        "kind":mapping.kind,
        "source_ref":mapping.source_ref,
        "source_key":mapping.source_key,
        "target_id":mapping.target_id,
        "target_key":mapping.target_key,
        "digest":mapping.digest,
        "status":mapping.status,
        "error": mapping.error_code.as_ref().map(|code| json!({"code":code})),
        "applied_at":mapping.applied_at,
    })
}

fn merge_counts(conn: &Connection, job_id: Uuid) -> KbResult<Value> {
    let mut counts = serde_json::Map::new();
    let units: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM kb_merge_units WHERE job_id=?1",
            [job_id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    counts.insert("units".into(), json!(units));
    for status in ["pending", "applied", "skipped", "failed", "conflict"] {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM kb_merge_units WHERE job_id=?1 AND status=?2",
                params![job_id.to_string(), status],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        counts.insert(status.into(), json!(count));
    }
    let mappings: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM kb_merge_mappings WHERE job_id=?1",
            [job_id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    counts.insert("mappings".into(), json!(mappings));
    Ok(Value::Object(counts))
}

fn merge_job_value(conn: &Connection, job: &MergeJobRow) -> KbResult<Value> {
    let summary: Value = serde_json::from_str(&job.summary_json).unwrap_or_else(|_| json!({}));
    let selection: Value = serde_json::from_str(&job.selection_json).unwrap_or_else(|_| json!({}));
    let error: Option<Value> = job
        .error_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok());
    Ok(json!({
        "scope":"workspace",
        "source_scope":"workspace",
        "target_scope":"global",
        "source_scope_id":job.source_scope_id,
        "target_scope_id":job.target_scope_id,
        "id":job.id,
        "status":job.status,
        "plan_digest":job.plan_digest,
        "source_digest":job.source_digest,
        "target_digest":job.target_digest,
        "selection":selection,
        "collection_details":merge_collections::details_metadata(&summary),
        "counts":merge_counts(conn, job.id)?,
        "excluded":summary.get("excluded").cloned().unwrap_or(json!({})),
        "conflicts":summary.get("conflicts").cloned().unwrap_or(json!([])),
        "created_by":job.created_by,
        "created_at":job.created_at,
        "updated_at":job.updated_at,
        "confirmed_at":job.confirmed_at,
        "completed_at":job.completed_at,
        "cancel_requested":job.cancel_requested != 0,
        "error":error,
        "revision":job.revision,
    }))
}

fn merge_apply_response(conn: &Connection, job: &MergeJobRow) -> KbResult<Value> {
    Ok(json!({
        "scope":"workspace",
        "source_scope":"workspace",
        "target_scope":"global",
        "job":merge_job_with_details(conn, job)?,
    }))
}

fn merge_job_with_details(conn: &Connection, job: &MergeJobRow) -> KbResult<Value> {
    let units = merge_units_for_job(conn, job.id)?
        .iter()
        .map(merge_unit_value)
        .collect::<Vec<_>>();
    let mappings = merge_mappings_for_job(conn, job.id)?
        .iter()
        .map(merge_mapping_value)
        .collect::<Vec<_>>();
    let mut value = merge_job_value(conn, job)?;
    value["units"] = json!(units);
    value["mappings"] = json!(mappings);
    let summary: Value = serde_json::from_str(&job.summary_json).map_err(storage_error)?;
    if let Some(changes) = summary.get("target_changes") {
        value["target_changes"] = changes.clone();
    }
    if let Some(review) = summary.get("candidate_review") {
        value["candidate_review"] = review.clone();
    }
    if let Some(receipt) = summary.get("candidate_application") {
        value["candidate_application"] = receipt.clone();
    }
    Ok(value)
}

// ----------------------------------------------------------------------
// Rows and small helpers
// ----------------------------------------------------------------------

struct ItemRow {
    id: Uuid,
    category_id: Uuid,
    title: String,
    body: String,
    process: String,
    structure: String,
    relation_summary: String,
    confidence: f64,
    status: String,
    revision: i64,
    archived: bool,
    created_at: String,
    updated_at: String,
}

fn uuid_value(row: &Row<'_>, index: usize) -> rusqlite::Result<Uuid> {
    uuid_column(row, index)
}

fn optional_uuid(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<Uuid>> {
    let value: Option<String> = row.get(index)?;
    value
        .map(|value| {
            Uuid::parse_str(&value).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()
}

fn audit_row(row: &Row<'_>) -> rusqlite::Result<KbAudit> {
    Ok(KbAudit {
        id: uuid_value(row, 0)?,
        operation_id: optional_uuid(row, 1)?,
        item_id: optional_uuid(row, 2)?,
        action: row.get(3)?,
        actor: row.get(4)?,
        created_at: row.get(5)?,
    })
}

fn category_row(row: &Row<'_>) -> rusqlite::Result<KbCategory> {
    Ok(KbCategory {
        id: uuid_value(row, 0)?,
        parent_id: optional_uuid(row, 1)?,
        name: row.get(2)?,
        depth: u8::try_from(row.get::<_, i64>(3)?).unwrap_or(1),
        revision: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(1),
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

fn tag_row(row: &Row<'_>) -> rusqlite::Result<KbTag> {
    Ok(KbTag {
        id: uuid_value(row, 0)?,
        name: row.get(1)?,
        revision: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(1),
        created_at: row.get(3)?,
    })
}

fn item_row(row: &Row<'_>) -> rusqlite::Result<ItemRow> {
    Ok(ItemRow {
        id: uuid_value(row, 0)?,
        category_id: uuid_value(row, 1)?,
        title: row.get(2)?,
        body: row.get(3)?,
        process: row.get(4)?,
        structure: row.get(5)?,
        relation_summary: row.get(6)?,
        confidence: row.get(7)?,
        status: row.get(8)?,
        revision: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        archived: row.get(12)?,
    })
}

fn item_status(value: &str) -> KbItemStatus {
    if value == "active" {
        KbItemStatus::Active
    } else {
        KbItemStatus::Draft
    }
}

fn evidence_kind(value: &str) -> KbEvidenceKind {
    match value {
        "url" => KbEvidenceKind::Url,
        "session" => KbEvidenceKind::Session,
        "tool_output" => KbEvidenceKind::ToolOutput,
        "manual" => KbEvidenceKind::Manual,
        _ => KbEvidenceKind::File,
    }
}

fn relation_type(value: &str) -> KbRelationType {
    match value {
        "causal" => KbRelationType::Causal,
        "composition" => KbRelationType::Composition,
        "dependency" => KbRelationType::Dependency,
        "association" => KbRelationType::Association,
        _ => KbRelationType::Evolution,
    }
}

fn direction(value: &str) -> KbDirection {
    match value {
        "reverse" => KbDirection::Reverse,
        "bidirectional" => KbDirection::Bidirectional,
        _ => KbDirection::Forward,
    }
}

fn checked_title(value: &str, scope: KbScope) -> KbResult<String> {
    let value = value.trim();
    if value.is_empty() {
        return Err(invalid(
            scope,
            "title",
            "kb_title_required",
            "title must not be blank",
        ));
    }
    check_text(value, MAX_TITLE_BYTES, scope, "title", "kb_title_too_long")?;
    Ok(value.to_owned())
}

fn revision_mismatch(scope: KbScope, current: u64) -> RpcError {
    RpcError::new(wire::CONFLICT, "revision conflict").with_data(json!({
        "section": "kb", "scope": scope.as_str(), "field": "expected_revision",
        "code": "kb_revision_mismatch", "current_revision": current,
    }))
}

fn get_item_row(conn: &Connection, scope_id: &str, id: Uuid) -> KbResult<Option<ItemRow>> {
    Ok(get_item_row_any(conn, scope_id, id)?.filter(|row| !row.archived))
}

fn get_item_row_any(conn: &Connection, scope_id: &str, id: Uuid) -> KbResult<Option<ItemRow>> {
    conn.query_row(
        "SELECT id,category_id,title,body,process,structure,relation_summary,
                confidence,status,revision,created_at,updated_at,archived
         FROM kb_items WHERE id=?1 AND scope_id=?2",
        params![id.to_string(), scope_id],
        item_row,
    )
    .optional()
    .map_err(storage_error)
}

fn require_item(conn: &Connection, scope_id: &str, id: Uuid, scope: KbScope) -> KbResult<ItemRow> {
    get_item_row(conn, scope_id, id)?
        .ok_or_else(|| not_found(scope, "id", "kb_item_not_found", "item not found"))
}

fn require_category(
    conn: &Connection,
    scope_id: &str,
    id: Uuid,
    scope: KbScope,
) -> KbResult<KbCategory> {
    let category = conn
        .query_row(
            "SELECT id,parent_id,name,depth,revision,created_at,updated_at
             FROM kb_categories WHERE id=?1 AND scope_id=?2",
            params![id.to_string(), scope_id],
            category_row,
        )
        .optional()
        .map_err(storage_error)?;
    category.ok_or_else(|| not_found(scope, "id", "kb_category_not_found", "category not found"))
}

fn require_tag(conn: &Connection, scope_id: &str, id: Uuid, scope: KbScope) -> KbResult<KbTag> {
    let tag = conn
        .query_row(
            "SELECT id,name,revision,created_at FROM kb_tags WHERE id=?1 AND scope_id=?2",
            params![id.to_string(), scope_id],
            tag_row,
        )
        .optional()
        .map_err(storage_error)?;
    tag.ok_or_else(|| not_found(scope, "id", "kb_tag_not_found", "tag not found"))
}

fn require_tags(conn: &Connection, scope_id: &str, tags: &[Uuid], scope: KbScope) -> KbResult<()> {
    for tag in tags {
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM kb_tags WHERE id=?1 AND scope_id=?2",
                params![tag.to_string(), scope_id],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        if exists == 0 {
            return Err(not_found(
                scope,
                "tags",
                "kb_tag_not_found",
                "tag not found",
            ));
        }
    }
    Ok(())
}

fn require_evidence(
    conn: &Connection,
    scope_id: &str,
    id: Uuid,
    scope: KbScope,
) -> KbResult<KbEvidence> {
    let evidence = conn
        .query_row(
            "SELECT id,item_id,kind,locator,excerpt,captured_at,created_at
             FROM kb_evidence WHERE id=?1 AND scope_id=?2",
            params![id.to_string(), scope_id],
            |row| {
                Ok(KbEvidence {
                    id: uuid_value(row, 0)?,
                    item_id: uuid_value(row, 1)?,
                    kind: evidence_kind(&row.get::<_, String>(2)?),
                    locator: row.get(3)?,
                    excerpt: row.get(4)?,
                    captured_at: row.get(5)?,
                    created_at: row.get(6)?,
                })
            },
        )
        .optional()
        .map_err(storage_error)?;
    evidence.ok_or_else(|| {
        not_found(
            scope,
            "evidence_id",
            "kb_evidence_not_found",
            "evidence not found",
        )
    })
}

fn relation_row(row: &Row<'_>) -> rusqlite::Result<KbRelation> {
    Ok(KbRelation {
        id: uuid_value(row, 0)?,
        from_item_id: uuid_value(row, 1)?,
        to_item_id: uuid_value(row, 2)?,
        relation_type: relation_type(&row.get::<_, String>(3)?),
        direction: direction(&row.get::<_, String>(4)?),
        process_note: row.get(5)?,
        structure_note: row.get(6)?,
        confidence: row.get(7)?,
        evidence_ids: Vec::new(),
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn require_relation(
    conn: &Connection,
    scope_id: &str,
    id: Uuid,
    scope: KbScope,
) -> KbResult<KbRelation> {
    let relation = conn
        .query_row(
            "SELECT id,from_item_id,to_item_id,relation_type,direction,process_note,
                    structure_note,confidence,created_at,updated_at
             FROM kb_relations WHERE id=?1 AND scope_id=?2",
            params![id.to_string(), scope_id],
            relation_row,
        )
        .optional()
        .map_err(storage_error)?;
    let Some(mut relation) = relation else {
        return Err(not_found(
            scope,
            "relation_id",
            "kb_relation_not_found",
            "relation not found",
        ));
    };
    relation.evidence_ids = relation_evidence(conn, relation.id)?;
    Ok(relation)
}

fn relation_evidence(conn: &Connection, id: Uuid) -> KbResult<Vec<Uuid>> {
    let mut statement = conn
        .prepare("SELECT evidence_id FROM kb_relation_evidence WHERE relation_id=?1 ORDER BY evidence_id")
        .map_err(storage_error)?;
    let rows = statement
        .query_map([id.to_string()], |row| uuid_value(row, 0))
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    Ok(rows)
}

fn relation_evidence_batch(
    conn: &Connection,
    relation_ids: &[Uuid],
) -> KbResult<HashMap<Uuid, Vec<Uuid>>> {
    if relation_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; relation_ids.len()].join(",");
    let sql = format!(
        "SELECT relation_id,evidence_id FROM kb_relation_evidence\n         WHERE relation_id IN ({placeholders}) ORDER BY relation_id,evidence_id"
    );
    let mut statement = conn.prepare(&sql).map_err(storage_error)?;
    let values = relation_ids
        .iter()
        .map(|relation_id| relation_id.to_string())
        .collect::<Vec<_>>();
    let rows = statement
        .query_map(params_from_iter(values.iter()), |row| {
            Ok((uuid_value(row, 0)?, uuid_value(row, 1)?))
        })
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    let mut evidence: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for (relation_id, evidence_id) in rows {
        evidence.entry(relation_id).or_default().push(evidence_id);
    }
    Ok(evidence)
}

fn relations_for_item(
    conn: &Connection,
    scope_id: &str,
    item_id: Uuid,
) -> KbResult<Vec<KbRelation>> {
    relations_for_item_filtered(conn, scope_id, item_id, false)
}

fn relations_for_item_filtered(
    conn: &Connection,
    scope_id: &str,
    item_id: Uuid,
    outgoing_only: bool,
) -> KbResult<Vec<KbRelation>> {
    let mut statement = conn
        .prepare(
            "SELECT id,from_item_id,to_item_id,relation_type,direction,process_note,
                    structure_note,confidence,created_at,updated_at
             FROM kb_relations WHERE scope_id=?1 AND (from_item_id=?2 OR to_item_id=?2)
             AND (?4=0 OR (from_item_id=?2 AND direction IN ('forward','bidirectional'))
                       OR (to_item_id=?2 AND direction IN ('reverse','bidirectional')))
             ORDER BY created_at, id LIMIT ?3",
        )
        .map_err(storage_error)?;
    let mut relations = statement
        .query_map(
            params![
                scope_id,
                item_id.to_string(),
                MAX_TRAVERSAL_EDGES as i64,
                outgoing_only
            ],
            relation_row,
        )
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    for relation in &mut relations {
        relation.evidence_ids = relation_evidence(conn, relation.id)?;
    }
    Ok(relations)
}

fn logical_neighbor(relation: &KbRelation, current: Uuid) -> Option<Uuid> {
    match relation.direction {
        KbDirection::Forward => {
            if relation.from_item_id == current {
                Some(relation.to_item_id)
            } else {
                None
            }
        }
        KbDirection::Reverse => {
            if relation.to_item_id == current {
                Some(relation.from_item_id)
            } else {
                None
            }
        }
        KbDirection::Bidirectional => {
            if relation.from_item_id == current {
                Some(relation.to_item_id)
            } else if relation.to_item_id == current {
                Some(relation.from_item_id)
            } else {
                None
            }
        }
    }
}

fn load_tag_ids(conn: &Connection, item_id: &str) -> rusqlite::Result<Vec<Uuid>> {
    let mut statement =
        conn.prepare("SELECT tag_id FROM kb_item_tags WHERE item_id=?1 ORDER BY tag_id")?;
    let rows = statement
        .query_map([item_id], |row| uuid_value(row, 0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_tags(conn: &Connection, item_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT t.name FROM kb_item_tags it JOIN kb_tags t ON t.id=it.tag_id
             WHERE it.item_id=?1 ORDER BY t.name_key, t.id",
    )?;
    let rows = statement
        .query_map([item_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_labels(conn: &Connection, item_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT label FROM kb_item_related_labels WHERE item_id=?1 ORDER BY label_key, label",
    )?;
    let rows = statement
        .query_map([item_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn item_summary(conn: &Connection, _scope_id: &str, row: &ItemRow) -> KbResult<KbItemSummary> {
    Ok(KbItemSummary {
        archived: row.archived,
        id: row.id,
        category_id: row.category_id,
        title: row.title.clone(),
        status: item_status(&row.status),
        confidence: row.confidence,
        revision: u64::try_from(row.revision).unwrap_or_default(),
        tags: load_tags(conn, &row.id.to_string()).map_err(storage_error)?,
        related_labels: load_labels(conn, &row.id.to_string()).map_err(storage_error)?,
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
    })
}

fn item_detail(conn: &Connection, scope_id: &str, row: &ItemRow) -> KbResult<KbItemDetail> {
    let evidence = evidence_for_item(conn, scope_id, row.id)?;
    let relations = relations_for_item(conn, scope_id, row.id)?;
    let revisions = revisions_for_item(conn, scope_id, row.id, 0, 20)?;
    Ok(KbItemDetail {
        summary: item_summary(conn, scope_id, row)?,
        body: row.body.clone(),
        process: row.process.clone(),
        structure: row.structure.clone(),
        relation_summary: row.relation_summary.clone(),
        evidence,
        relations,
        revisions,
        size_bytes: u64::try_from(
            item_bytes(conn, scope_id, &row.id.to_string()).map_err(storage_error)?,
        )
        .unwrap_or_default(),
    })
}

fn evidence_for_item(
    conn: &Connection,
    scope_id: &str,
    item_id: Uuid,
) -> KbResult<Vec<KbEvidence>> {
    let mut statement = conn
        .prepare(
            "SELECT id,item_id,kind,locator,excerpt,captured_at,created_at
             FROM kb_evidence WHERE scope_id=?1 AND item_id=?2 ORDER BY created_at, id",
        )
        .map_err(storage_error)?;
    let rows = statement
        .query_map(params![scope_id, item_id.to_string()], |row| {
            Ok(KbEvidence {
                id: uuid_value(row, 0)?,
                item_id: uuid_value(row, 1)?,
                kind: evidence_kind(&row.get::<_, String>(2)?),
                locator: row.get(3)?,
                excerpt: row.get(4)?,
                captured_at: row.get(5)?,
                created_at: row.get(6)?,
            })
        })
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    Ok(rows)
}

fn revisions_for_item(
    conn: &Connection,
    scope_id: &str,
    item_id: Uuid,
    offset: usize,
    limit: usize,
) -> KbResult<Vec<KbRevision>> {
    let mut statement = conn
        .prepare(
            "SELECT id,item_id,seq,change_summary,changed_json,
                    confidence_before,confidence_after,actor,created_at
             FROM kb_revisions WHERE scope_id=?1 AND item_id=?2
             ORDER BY seq DESC LIMIT ?3 OFFSET ?4",
        )
        .map_err(storage_error)?;
    let rows = statement
        .query_map(
            params![scope_id, item_id.to_string(), limit as i64, offset as i64],
            |row| {
                let changed: String = row.get(4)?;
                Ok(KbRevision {
                    id: uuid_value(row, 0)?,
                    item_id: uuid_value(row, 1)?,
                    seq: u64::try_from(row.get::<_, i64>(2)?).unwrap_or_default(),
                    change_summary: row.get(3)?,
                    changed: serde_json::from_str(&changed).unwrap_or(Value::Null),
                    confidence_before: row.get(5)?,
                    confidence_after: row.get(6)?,
                    actor: row.get(7)?,
                    created_at: row.get(8)?,
                })
            },
        )
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    Ok(rows)
}

#[allow(clippy::too_many_arguments)]
fn insert_revision(
    tx: &Transaction<'_>,
    scope_id: &str,
    item_id: &str,
    seq: u64,
    change_summary: &str,
    changed: &Value,
    confidence_before: f64,
    confidence_after: f64,
    actor: &str,
    retention: usize,
) -> KbResult<()> {
    let changed_json = serde_json::to_string(changed).map_err(storage_error)?;
    tx.execute(
        "INSERT INTO kb_revisions(id,scope_id,item_id,seq,change_summary,changed_json,
                confidence_before,confidence_after,actor,created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![
            Uuid::new_v4().to_string(),
            scope_id,
            item_id,
            seq as i64,
            change_summary,
            changed_json,
            confidence_before,
            confidence_after,
            actor,
            now_timestamp()
        ],
    )
    .map_err(storage_error)?;
    let cutoff = (seq as i64).saturating_sub(i64::try_from(retention).unwrap_or(i64::MAX));
    if cutoff >= 1 {
        tx.execute(
            "DELETE FROM kb_revisions WHERE item_id=?1 AND seq<=?2",
            params![item_id, cutoff],
        )
        .map_err(storage_error)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn bump_item_revision(
    tx: &Transaction<'_>,
    scope_id: &str,
    item_id: &str,
    change_summary: &str,
    changed: &Value,
    actor: &str,
    retention: usize,
    confidence_after: Option<f64>,
) -> KbResult<(u64, f64)> {
    let row = tx
        .query_row(
            "SELECT revision,confidence FROM kb_items WHERE id=?1 AND scope_id=?2",
            params![item_id, scope_id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?)),
        )
        .optional()
        .map_err(storage_error)?;
    let Some((revision, confidence_before)) = row else {
        return Err(internal());
    };
    let revision = u64::try_from(revision).unwrap_or_default();
    let next = revision + 1;
    let confidence_after = confidence_after.unwrap_or(confidence_before);
    tx.execute(
        "UPDATE kb_items SET revision=?1,confidence=?2,updated_at=?3 WHERE id=?4 AND scope_id=?5",
        params![
            next as i64,
            confidence_after,
            now_timestamp(),
            item_id,
            scope_id
        ],
    )
    .map_err(storage_error)?;
    insert_revision(
        tx,
        scope_id,
        item_id,
        next,
        change_summary,
        changed,
        confidence_before,
        confidence_after,
        actor,
        retention,
    )?;
    Ok((next, confidence_after))
}

fn fts_upsert(tx: &Transaction<'_>, row: &ItemRow) -> KbResult<()> {
    tx.execute("DELETE FROM kb_fts WHERE item_id=?1", [row.id.to_string()])
        .map_err(storage_error)?;
    if row.status == "active" {
        tx.execute(
            "INSERT INTO kb_fts(item_id,title,body,process,structure,relation_summary)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                row.id.to_string(),
                &row.title,
                &row.body,
                &row.process,
                &row.structure,
                &row.relation_summary
            ],
        )
        .map_err(storage_error)?;
    }
    Ok(())
}

struct NewItem<'a> {
    category_id: Uuid,
    title: &'a str,
    body: &'a str,
    process: &'a str,
    structure: &'a str,
    relation_summary: &'a str,
    confidence: f64,
    status: KbItemStatus,
    tags: &'a [Uuid],
    labels: &'a [String],
    actor: &'a str,
    change_summary: &'a str,
    evidence: Vec<NewEvidence>,
    record_evidence_change: bool,
}

fn insert_item(
    tx: &Transaction<'_>,
    scope: KbScope,
    scope_id: &str,
    item: &NewItem<'_>,
    limits: &KbLimits,
) -> KbResult<Uuid> {
    insert_item_at(tx, scope, scope_id, item, limits, None)
}

fn insert_item_with_id(
    tx: &Transaction<'_>,
    scope: KbScope,
    scope_id: &str,
    item: &NewItem<'_>,
    limits: &KbLimits,
    id: Uuid,
) -> KbResult<Uuid> {
    insert_item_at(tx, scope, scope_id, item, limits, Some(id))
}

fn insert_item_at(
    tx: &Transaction<'_>,
    scope: KbScope,
    scope_id: &str,
    item: &NewItem<'_>,
    limits: &KbLimits,
    assigned_id: Option<Uuid>,
) -> KbResult<Uuid> {
    require_category(tx, scope_id, item.category_id, scope)?;
    require_tags(tx, scope_id, item.tags, scope)?;
    let id = assigned_id.unwrap_or_else(Uuid::new_v4);
    let now = now_timestamp();
    tx.execute(
        "INSERT INTO kb_items(id,scope_id,category_id,title,body,process,structure,
                relation_summary,confidence,status,revision,created_by,created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,1,?11,?12,?12)",
        params![
            id.to_string(),
            scope_id,
            item.category_id.to_string(),
            item.title,
            item.body,
            item.process,
            item.structure,
            item.relation_summary,
            item.confidence,
            item.status.as_str(),
            item.actor,
            now
        ],
    )
    .map_err(storage_error)?;
    for tag in item.tags {
        tx.execute(
            "INSERT INTO kb_item_tags(item_id,tag_id) VALUES (?1,?2)",
            params![id.to_string(), tag.to_string()],
        )
        .map_err(storage_error)?;
    }
    for label in item.labels {
        tx.execute(
            "INSERT INTO kb_item_related_labels(item_id,label,label_key) VALUES (?1,?2,?3)",
            params![id.to_string(), label, name_key(label)],
        )
        .map_err(storage_error)?;
    }
    for evidence in &item.evidence {
        tx.execute(
            "INSERT INTO kb_evidence(id,scope_id,item_id,kind,locator,excerpt,captured_at,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                Uuid::new_v4().to_string(),
                scope_id,
                id.to_string(),
                evidence.kind.as_str(),
                evidence.locator,
                evidence.excerpt,
                evidence.captured_at,
                now_timestamp()
            ],
        )
        .map_err(storage_error)?;
    }
    let mut changed = json!({"status": item.status.as_str(), "confidence": item.confidence});
    if item.record_evidence_change {
        changed["evidence"] = json!({
            "before": [],
            "after": evidence_for_item(tx, scope_id, id)?,
        });
    }
    insert_revision(
        tx,
        scope_id,
        &id.to_string(),
        1,
        item.change_summary,
        &changed,
        0.0,
        item.confidence,
        item.actor,
        limits.revision_retention,
    )?;
    let row = require_item(tx, scope_id, id, scope)?;
    fts_upsert(tx, &row)?;
    enforce_item_size(tx, scope_id, &id.to_string(), limits, scope)?;
    Ok(id)
}

fn acyclic_path_exists(
    tx: &Transaction<'_>,
    scope_id: &str,
    start: &str,
    target: &str,
) -> KbResult<bool> {
    let exists: i64 = tx
        .query_row(
            "WITH RECURSIVE reach(id) AS (
                SELECT to_item_id FROM kb_relations
                 WHERE scope_id=?1 AND from_item_id=?2
                   AND relation_type IN ('causal','composition','dependency')
                UNION
                SELECT r.to_item_id FROM kb_relations r
                  JOIN reach ON r.from_item_id=reach.id
                 WHERE r.scope_id=?1
                   AND r.relation_type IN ('causal','composition','dependency')
             )
             SELECT EXISTS(SELECT 1 FROM reach WHERE id=?3)",
            params![scope_id, start, target],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    Ok(exists != 0)
}

struct SearchRow {
    id: Uuid,
    revision: u64,
    archived: bool,
    title: String,
    body: String,
    process: String,
    structure: String,
    relation_summary: String,
    category_id: Uuid,
    confidence: f64,
    updated_at: String,
    score: f64,
}

#[allow(clippy::too_many_arguments)]
fn search_once(
    conn: &Connection,
    scope_id: &str,
    tokens: &[&str],
    use_fts: bool,
    category_id: Option<Uuid>,
    tags: &[Uuid],
    offset: usize,
    limit: usize,
    include_tags: bool,
    archived: Option<bool>,
) -> KbResult<KbSearchPage> {
    let mut filters = String::from("i.scope_id=? AND i.status='active'");
    if let Some(archived) = archived {
        filters.push_str(if archived {
            " AND i.archived=1"
        } else {
            " AND i.archived=0"
        });
    }
    let mut values: Vec<SqlValue> = vec![SqlValue::Text(scope_id.to_owned())];
    if let Some(category_id) = category_id {
        filters.push_str(" AND i.category_id=?");
        values.push(SqlValue::Text(category_id.to_string()));
    }
    if !tags.is_empty() {
        let marks = vec!["?"; tags.len()].join(",");
        filters.push_str(&format!(
            " AND i.id IN (SELECT item_id FROM kb_item_tags WHERE tag_id IN ({marks}))"
        ));
        for tag in tags {
            values.push(SqlValue::Text(tag.to_string()));
        }
    }
    if use_fts {
        let mut terms = Vec::new();
        for token in tokens {
            terms.push(format!("\"{}\"", token.replace('"', "\"\"")));
        }
        let expression = terms.join(" AND ");
        filters.push_str(" AND kb_fts MATCH ?");
        values.push(SqlValue::Text(expression));
    } else if !tokens.is_empty() {
        for token in tokens {
            filters.push_str(
                " AND (i.title LIKE ? ESCAPE '\\' OR i.body LIKE ? ESCAPE '\\'
                    OR i.process LIKE ? ESCAPE '\\' OR i.structure LIKE ? ESCAPE '\\'
                    OR i.relation_summary LIKE ? ESCAPE '\\')",
            );
            let pattern = like_pattern(token);
            for _ in 0..5 {
                values.push(SqlValue::Text(pattern.clone()));
            }
        }
    }
    let source = if use_fts {
        "kb_fts JOIN kb_items i ON i.id=kb_fts.item_id"
    } else {
        "kb_items i"
    };
    let count_sql = format!("SELECT COUNT(*) FROM {source} WHERE {filters}");
    let total: i64 = conn
        .query_row(&count_sql, params_from_iter(values.iter()), |row| {
            row.get(0)
        })
        .map_err(storage_error)?;
    let score = if use_fts { "bm25(kb_fts)" } else { "0.0" };
    let order = if use_fts {
        "score ASC, i.updated_at DESC, i.id"
    } else {
        "i.updated_at DESC, i.id"
    };
    let sql = format!(
        "SELECT i.id,i.title,i.body,i.process,i.structure,i.relation_summary,
                i.category_id,i.confidence,i.updated_at,{score} AS score,i.revision,i.archived
         FROM {source} WHERE {filters} ORDER BY {order} LIMIT ? OFFSET ?"
    );
    let mut query_values = values;
    query_values.push(SqlValue::Integer(limit as i64));
    query_values.push(SqlValue::Integer(offset as i64));
    let rows: Vec<SearchRow> = {
        let mut statement = conn.prepare(&sql).map_err(storage_error)?;
        statement
            .query_map(params_from_iter(query_values.iter()), |row| {
                Ok(SearchRow {
                    id: uuid_value(row, 0)?,
                    title: row.get(1)?,
                    body: row.get(2)?,
                    process: row.get(3)?,
                    structure: row.get(4)?,
                    relation_summary: row.get(5)?,
                    category_id: uuid_value(row, 6)?,
                    confidence: row.get(7)?,
                    updated_at: row.get(8)?,
                    score: row.get(9)?,
                    revision: row.get(10)?,
                    archived: row.get(11)?,
                })
            })
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?
    };
    let mut hits = Vec::with_capacity(rows.len());
    for row in rows {
        let text = if row.body.trim().is_empty() {
            if !row.process.trim().is_empty() {
                row.process.clone()
            } else if !row.structure.trim().is_empty() {
                row.structure.clone()
            } else if !row.relation_summary.trim().is_empty() {
                row.relation_summary.clone()
            } else {
                row.title.clone()
            }
        } else {
            row.body.clone()
        };
        hits.push(KbSearchHit {
            archived: row.archived,
            id: row.id,
            revision: row.revision,
            three_elements: KbThreeElementsSummary::from_text(
                &row.process,
                &row.structure,
                &row.relation_summary,
            ),
            relations: read_summary::relations(conn, scope_id, row.id)?,
            title: row.title,
            snippet: snippet(&text, tokens, 160),
            score: row.score,
            category_id: row.category_id,
            tags: if include_tags {
                load_tags(conn, &row.id.to_string()).map_err(storage_error)?
            } else {
                Vec::new()
            },
            confidence: row.confidence,
            updated_at: row.updated_at,
        });
    }
    Ok(KbSearchPage {
        total: u64::try_from(total).unwrap_or_default(),
        hits,
    })
}

fn like_pattern(token: &str) -> String {
    let mut pattern = String::with_capacity(token.len() + 2);
    pattern.push('%');
    for character in token.chars() {
        match character {
            '\\' => pattern.push_str("\\\\"),
            '%' => pattern.push_str("\\%"),
            '_' => pattern.push_str("\\_"),
            _ => pattern.push(character),
        }
    }
    pattern.push('%');
    pattern
}

fn snippet(text: &str, tokens: &[&str], max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = collapsed.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let lowered = collapsed.to_lowercase();
    let mut match_char = 0;
    // Lowercasing can expand one scalar into several (for example İ -> i + dot).
    // A byte/character offset in that new string is not an offset in chars.
    // Use match centring only when the one-to-one scalar mapping is preserved.
    if lowered.chars().count() == chars.len() {
        for token in tokens {
            let needle = token.to_lowercase();
            if let Some(byte_index) = lowered.find(&needle) {
                let mut boundary = byte_index.min(lowered.len());
                while boundary > 0 && !lowered.is_char_boundary(boundary) {
                    boundary -= 1;
                }
                match_char = lowered[..boundary].chars().count();
                break;
            }
        }
    }
    let start = match_char.saturating_sub(max_chars / 3).min(chars.len());
    let end = start.saturating_add(max_chars).min(chars.len());
    let Some(window) = chars.get(start..end) else {
        return collapsed;
    };
    let mut output: String = window.iter().collect();
    if start > 0 {
        output.insert(0, '…');
    }
    if end < chars.len() {
        output.push('…');
    }
    output.trim().to_owned()
}

fn usage_bytes(conn: &Connection, scope_id: &str) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT
           COALESCE((SELECT SUM(length(CAST(title AS BLOB)) + length(CAST(body AS BLOB))
                 + length(CAST(process AS BLOB)) + length(CAST(structure AS BLOB))
                 + length(CAST(relation_summary AS BLOB)))
             FROM kb_items WHERE scope_id=?1),0)
         + COALESCE((SELECT SUM(length(CAST(locator AS BLOB)) + length(CAST(excerpt AS BLOB)))
             FROM kb_evidence WHERE scope_id=?1),0)
         + COALESCE((SELECT SUM(length(CAST(change_summary AS BLOB)) + length(CAST(changed_json AS BLOB)))
             FROM kb_revisions WHERE scope_id=?1),0)
         + COALESCE((SELECT SUM(length(CAST(process_note AS BLOB)) + length(CAST(structure_note AS BLOB)))
             FROM kb_relations WHERE scope_id=?1),0)
         + COALESCE((SELECT SUM(length(CAST(name AS BLOB))) FROM kb_tags WHERE scope_id=?1),0)
         + COALESCE((SELECT SUM(length(CAST(name AS BLOB))) FROM kb_categories WHERE scope_id=?1),0)
         + COALESCE((SELECT SUM(length(CAST(candidate_json AS BLOB)) + length(CAST(reason AS BLOB))
                 + COALESCE(length(CAST(review_note AS BLOB)),0))
             FROM kb_change_proposals WHERE scope_id=?1),0)
         + COALESCE((SELECT SUM(length(CAST(l.label AS BLOB)))
             FROM kb_item_related_labels l JOIN kb_items i ON i.id=l.item_id
             WHERE i.scope_id=?1),0)",
        [scope_id],
        |row| row.get(0),
    )
}

fn item_bytes(conn: &Connection, scope_id: &str, item_id: &str) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT
           length(CAST(i.title AS BLOB)) + length(CAST(i.body AS BLOB))
         + length(CAST(i.process AS BLOB)) + length(CAST(i.structure AS BLOB))
         + length(CAST(i.relation_summary AS BLOB))
         + COALESCE((SELECT SUM(length(CAST(l.label AS BLOB)))
             FROM kb_item_related_labels l WHERE l.item_id=i.id),0)
         + COALESCE((SELECT SUM(length(CAST(e.locator AS BLOB)) + length(CAST(e.excerpt AS BLOB)))
             FROM kb_evidence e WHERE e.item_id=i.id),0)
         + COALESCE((SELECT SUM(length(CAST(r.change_summary AS BLOB)) + length(CAST(r.changed_json AS BLOB)))
             FROM kb_revisions r WHERE r.item_id=i.id),0)
         FROM kb_items i WHERE i.id=?1 AND i.scope_id=?2",
        params![item_id, scope_id],
        |row| row.get(0),
    )
}

fn enforce_total_growth(
    before: i64,
    after: i64,
    limits: &KbLimits,
    scope: KbScope,
) -> KbResult<()> {
    if after > before && after > 0 && (after as u64) > limits.max_total_bytes {
        return Err(capacity(
            scope,
            "scope",
            "kb_capacity_full",
            "knowledge base capacity is full",
        ));
    }
    Ok(())
}

fn enforce_item_size(
    conn: &Connection,
    scope_id: &str,
    item_id: &str,
    limits: &KbLimits,
    scope: KbScope,
) -> KbResult<()> {
    let size = item_bytes(conn, scope_id, item_id).map_err(storage_error)?;
    if size > 0 && (size as u64) > limits.max_item_bytes {
        return Err(capacity(
            scope,
            "item",
            "kb_item_too_large",
            "item exceeds the configured item size limit",
        ));
    }
    Ok(())
}

fn counts(conn: &Connection, scope_id: &str) -> rusqlite::Result<KbCounts> {
    let categories = scalar(
        conn,
        "SELECT COUNT(*) FROM kb_categories WHERE scope_id=?1",
        scope_id,
    )?;
    let tags = scalar(
        conn,
        "SELECT COUNT(*) FROM kb_tags WHERE scope_id=?1",
        scope_id,
    )?;
    let items = scalar(
        conn,
        "SELECT COUNT(*) FROM kb_items WHERE scope_id=?1 AND archived=0",
        scope_id,
    )?;
    let active_items = scalar(
        conn,
        "SELECT COUNT(*) FROM kb_items WHERE scope_id=?1 AND status='active' AND archived=0",
        scope_id,
    )?;
    let draft_items = scalar(
        conn,
        "SELECT COUNT(*) FROM kb_items WHERE scope_id=?1 AND status='draft' AND archived=0",
        scope_id,
    )?;
    let evidence = scalar(
        conn,
        "SELECT COUNT(*) FROM kb_evidence WHERE scope_id=?1",
        scope_id,
    )?;
    let relations = scalar(
        conn,
        "SELECT COUNT(*) FROM kb_relations WHERE scope_id=?1",
        scope_id,
    )?;
    let revisions = scalar(
        conn,
        "SELECT COUNT(*) FROM kb_revisions WHERE scope_id=?1",
        scope_id,
    )?;
    Ok(KbCounts {
        categories: u64::try_from(categories).unwrap_or_default(),
        tags: u64::try_from(tags).unwrap_or_default(),
        items: u64::try_from(items).unwrap_or_default(),
        active_items: u64::try_from(active_items).unwrap_or_default(),
        draft_items: u64::try_from(draft_items).unwrap_or_default(),
        evidence: u64::try_from(evidence).unwrap_or_default(),
        relations: u64::try_from(relations).unwrap_or_default(),
        revisions: u64::try_from(revisions).unwrap_or_default(),
    })
}

fn scalar(conn: &Connection, sql: &str, scope_id: &str) -> rusqlite::Result<i64> {
    conn.query_row(sql, [scope_id], |row| row.get(0))
}

fn audit_result_invalid(scope: KbScope) -> RpcError {
    invalid(
        scope,
        "result",
        "kb_audit_result_invalid",
        "audit result is not a supported object",
    )
}

fn is_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn audit_result_uuid(value: &Value) -> bool {
    value
        .as_str()
        .and_then(|value| Uuid::parse_str(value).ok())
        .is_some_and(|value| !value.is_nil())
}

fn audit_result_positive(value: &Value) -> bool {
    value.as_u64().is_some_and(|value| value > 0)
}

fn audit_result_exact_keys(object: &serde_json::Map<String, Value>, required: &[&str]) -> bool {
    object.len() == required.len()
        && required.iter().all(|key| object.contains_key(*key))
        && required.len()
            == object
                .keys()
                .filter(|key| required.contains(&key.as_str()))
                .count()
}

/// Reconstruct only the contract's five exact result shapes. Extra keys,
/// missing keys, wrong scalar types and unsupported actions fail closed before
/// any digest comparison or response construction.
fn audit_result_whitelist(scope: KbScope, action: &str, result: Value) -> KbResult<Value> {
    let Value::Object(object) = &result else {
        return Err(audit_result_invalid(scope));
    };
    let valid = match action {
        "proposal.create" => {
            audit_result_exact_keys(
                object,
                &[
                    "proposal_id",
                    "target_item_id",
                    "base_revision",
                    "candidate_digest",
                    "status",
                ],
            ) && audit_result_uuid(&object["proposal_id"])
                && audit_result_uuid(&object["target_item_id"])
                && (object["base_revision"].is_null() || object["base_revision"].as_u64().is_some())
                && object["candidate_digest"]
                    .as_str()
                    .is_some_and(is_lower_hex_64)
                && object["status"].as_str() == Some("pending_review")
        }
        "proposal.approve" => {
            audit_result_exact_keys(
                object,
                &[
                    "proposal_id",
                    "target_item_id",
                    "proposal_revision",
                    "applied_revision",
                ],
            ) && audit_result_uuid(&object["proposal_id"])
                && audit_result_uuid(&object["target_item_id"])
                && audit_result_positive(&object["proposal_revision"])
                && audit_result_positive(&object["applied_revision"])
        }
        "proposal.reject" => {
            audit_result_exact_keys(object, &["proposal_id", "target_item_id", "revision"])
                && audit_result_uuid(&object["proposal_id"])
                && audit_result_uuid(&object["target_item_id"])
                && audit_result_positive(&object["revision"])
        }
        "item.archive" | "proposal.archive" => {
            audit_result_exact_keys(object, &["id", "revision"])
                && audit_result_uuid(&object["id"])
                && audit_result_positive(&object["revision"])
        }
        "scope.archive" | "scope.restore" => {
            audit_result_exact_keys(object, &["archived", "changed"])
                && object["archived"].is_boolean()
                && object["changed"].is_boolean()
        }
        _ => {
            return Err(conflict(
                scope,
                "action",
                "kb_audit_detail_unsupported",
                "audit action detail is unsupported",
            ));
        }
    };
    if valid {
        Ok(result)
    } else {
        Err(audit_result_invalid(scope))
    }
}

#[allow(clippy::too_many_arguments)]
fn audit(
    tx: &Transaction<'_>,
    scope: KbScope,
    operation: Option<&KbOperation>,
    scope_id: &str,
    item_id: Option<&str>,
    action: &str,
    actor: &str,
    result: &Value,
) -> KbResult<()> {
    let result_json = serde_json::to_string(result).map_err(storage_error)?;
    let digest = value_digest(&json!({
        "action": action,
        "scope_id": scope_id,
        "item_id": item_id,
        "actor": actor,
        "result": result,
        "scope": scope.as_str(),
    }))
    .map_err(storage_error)?;
    tx.execute(
        "INSERT INTO kb_audits(id,operation_id,scope_id,item_id,action,actor,result_json,digest,created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            Uuid::new_v4().to_string(),
            operation.map(|operation| operation.id.to_string()),
            scope_id,
            item_id,
            action,
            actor,
            result_json,
            digest,
            now_timestamp()
        ],
    )
    .map_err(storage_error)?;
    ledger::prune_audits(tx, scope_id)?;
    Ok(())
}

fn operation_check(
    tx: &Transaction<'_>,
    scope: KbScope,
    expected_scope_id: &str,
    operation: Option<&KbOperation>,
) -> KbResult<Option<Value>> {
    let Some(operation) = operation else {
        return Ok(None);
    };
    let row = tx
        .query_row(
            "SELECT kind,digest,result_json,scope_id FROM kb_ops WHERE operation_id=?1",
            [operation.id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()
        .map_err(storage_error)?;
    match row {
        None => Ok(None),
        Some((kind, digest, result_json, scope_id))
            if scope_id == expected_scope_id
                && kind == operation.kind
                && digest == operation.digest =>
        {
            let value: Value = serde_json::from_str(&result_json).map_err(|_| internal())?;
            if ledger::is_truncated(&value) {
                let mut data = serde_json::Map::new();
                data.insert("section".to_owned(), json!("kb"));
                data.insert("scope".to_owned(), json!(scope.as_str()));
                data.insert("field".to_owned(), json!("operation_id"));
                data.insert("code".to_owned(), json!("kb_operation_receipt_truncated"));
                data.insert("already_applied".to_owned(), json!(true));
                data.insert("operation_id".to_owned(), json!(operation.id));
                if let Some(ledger_meta) = value.get("_pa_ledger") {
                    data.insert("ledger".to_owned(), ledger_meta.clone());
                }
                for (key, id) in ledger::entity_ids(&value) {
                    data.insert(key, id);
                }
                return Err(RpcError::new(
                    wire::CONFLICT,
                    "operation already succeeded, but its stored receipt was truncated; re-read current state",
                )
                .with_data(Value::Object(data)));
            }
            Ok(Some(value))
        }
        Some(_) => Err(conflict(
            scope,
            "operation_id",
            "kb_operation_reused",
            "operation_id was used with different parameters",
        )),
    }
}

fn record_operation(
    tx: &Transaction<'_>,
    operation: Option<&KbOperation>,
    scope_id: &str,
    response: &Value,
) -> KbResult<()> {
    let Some(operation) = operation else {
        return Ok(());
    };
    // Organization records are durable state, not replay receipts: the runtime
    // re-reads and updates them, so they are stored verbatim (their own quota
    // caps how many exist) instead of being projected.
    // Organization candidate plan receipts store the exact minimal recovery
    // shape (`job.id`, etc.) needed by `kb_organization::reconcile`, never
    // truncated to a `_pa_ledger` shell.
    let stored = if operation.kind == crate::kb::ORGANIZATION_KIND {
        response.clone()
    } else if operation.kind == crate::kb::ORGANIZATION_PLAN_KIND {
        ledger::organization_plan_receipt(response)?
    } else {
        ledger::bounded_result(response)
    };
    let result_json = serde_json::to_string(&stored).map_err(storage_error)?;
    tx.execute(
        "INSERT INTO kb_ops(operation_id,scope_id,kind,digest,result_json,created_at)
         VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            operation.id.to_string(),
            scope_id,
            operation.kind,
            operation.digest,
            result_json,
            now_timestamp()
        ],
    )
    .map_err(storage_error)?;
    ledger::prune_operations(tx, scope_id)?;
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/storage/kb.rs"]
mod tests;

fn merge_target_category_paths_by_id(
    conn: &Connection,
    scope_id: &str,
) -> KbResult<HashMap<Uuid, Vec<String>>> {
    let categories = merge_category_map(conn, scope_id)?;
    let mut cache = HashMap::new();
    let mut paths = HashMap::new();
    for id in categories.keys() {
        paths.insert(*id, merge_category_path(&categories, *id, &mut cache)?);
    }
    Ok(paths)
}

fn merge_target_relation_endpoints(
    conn: &Connection,
    scope_id: &str,
    relation_id: Uuid,
) -> KbResult<Option<(Uuid, Uuid)>> {
    conn.query_row(
        "SELECT from_item_id,to_item_id FROM kb_relations WHERE id=?1 AND scope_id=?2",
        params![relation_id.to_string(), scope_id],
        |row| Ok((uuid_column(row, 0)?, uuid_value(row, 1)?)),
    )
    .optional()
    .map_err(storage_error)
}

fn merge_target_relation_digest_by_id(
    conn: &Connection,
    scope_id: &str,
    relation_id: Uuid,
) -> KbResult<Option<String>> {
    let row = conn
        .query_row(
            "SELECT from_item_id,to_item_id,relation_type,direction,
                    process_note,structure_note,confidence
             FROM kb_relations WHERE id=?1 AND scope_id=?2",
            params![relation_id.to_string(), scope_id],
            |row| {
                Ok((
                    uuid_value(row, 0)?,
                    uuid_value(row, 1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, f64>(6)?,
                ))
            },
        )
        .optional()
        .map_err(storage_error)?;
    let Some((
        from_item_id,
        to_item_id,
        relation_type,
        direction,
        process_note,
        structure_note,
        confidence,
    )) = row
    else {
        return Ok(None);
    };
    let mut evidence_statement = conn
        .prepare(
            "SELECT evidence_id FROM kb_relation_evidence
             WHERE relation_id=?1 ORDER BY evidence_id",
        )
        .map_err(storage_error)?;
    let evidence_ids = evidence_statement
        .query_map([relation_id.to_string()], |row| uuid_value(row, 0))
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    let digest = canonical_digest(&json!({
        "from_item_id":from_item_id,
        "to_item_id":to_item_id,
        "relation_type":relation_type,
        "direction":direction,
        "process_note":process_note,
        "structure_note":structure_note,
        "confidence":confidence,
        "evidence_ids":evidence_ids,
    }))?;
    Ok(Some(digest))
}

fn merge_job_update(job: &MergeJobRow) -> Option<Value> {
    serde_json::from_str::<Value>(&job.selection_json)
        .ok()
        .and_then(|selection| selection.get("update").cloned())
}

fn merge_current_target_state(
    conn: &Connection,
    job: &MergeJobRow,
    units: &[MergeUnitRow],
    mappings: &[MergeMappingRow],
) -> KbResult<Value> {
    let update = merge_job_update(job);
    let target_scope = job.target_scope_id.to_string();
    let paths = merge_target_category_paths_by_id(conn, &target_scope)?;
    let tags = merge_tag_map(conn, &target_scope)?;
    let mut categories = serde_json::Map::new();
    let mut tag_entries = serde_json::Map::new();
    let mut evidence = serde_json::Map::new();
    let mut relations = serde_json::Map::new();
    for mapping in mappings {
        let source_ref = mapping.source_ref.to_string();
        match mapping.kind.as_str() {
            "category" => {
                let planned = serde_json::from_str::<Value>(&mapping.target_key)
                    .unwrap_or_else(|_| json!([]));
                let current = paths.get(&mapping.target_id);
                let planned_source = serde_json::from_str::<Value>(&mapping.source_key)
                    .unwrap_or_else(|_| json!([]));
                categories.insert(
                    source_ref,
                    json!({
                        "source_key":planned_source,
                        "target_id":mapping.target_id,
                        "target_key":current.cloned().unwrap_or_else(|| {
                            serde_json::from_value(planned.clone()).unwrap_or_default()
                        }),
                        "exists":current.is_some(),
                    }),
                );
            }
            "tag" => {
                let current = tags.get(&mapping.target_id);
                tag_entries.insert(
                    source_ref,
                    json!({
                        "name_key":current.map(|tag| tag.name_key.clone())
                            .unwrap_or_else(|| mapping.target_key.clone()),
                        "target_id":mapping.target_id,
                        "exists":current.is_some(),
                    }),
                );
            }
            "evidence" => {
                if update.is_some() {
                    let current =
                        merge_target_evidence_state(conn, &target_scope, mapping.target_id)?;
                    evidence.insert(
                        source_ref,
                        json!({
                            "digest":mapping.source_key,
                            "target_id":mapping.target_id,
                            "exists":current.is_some(),
                            "target_digest":current.map(|(_, digest)| digest),
                        }),
                    );
                    continue;
                }
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM kb_evidence WHERE id=?1 AND scope_id=?2",
                        params![mapping.target_id.to_string(), target_scope],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(storage_error)?;
                evidence.insert(
                    source_ref,
                    json!({
                        "digest":mapping.source_key,
                        "target_id":mapping.target_id,
                        "exists":exists.is_some(),
                    }),
                );
            }
            "relation" => {
                let current = merge_target_relation_for_mapping(conn, job, mapping, units, None)?;
                relations.insert(
                    source_ref,
                    json!({
                        "target_ref":current.as_ref().map(|(id, _, _)| *id)
                            .unwrap_or(mapping.target_id),
                        "target_digest":current.as_ref().map(|(_, digest, _)| digest.clone())
                            .unwrap_or_else(|| mapping.target_key.clone()),
                        "exists":current.is_some(),
                    }),
                );
            }
            _ => {}
        }
    }
    if let Some(update) = update {
        let mut items = serde_json::Map::new();
        for unit in units.iter().filter(|unit| unit.kind == "item") {
            let current = get_item_row(conn, &target_scope, unit.target_id)?;
            items.insert(
                unit.source_ref.to_string(),
                json!({
                    "target_id":unit.target_id,
                    "exists":current.is_some(),
                    "revision":current.as_ref().map(|item| item.revision),
                }),
            );
        }
        return Ok(json!({
            "contract":"kb.merge.target.v3",
            "target_scope_id":job.target_scope_id,
            "update":update,
            "categories":categories,
            "tags":tag_entries,
            "evidence":evidence,
            "relations":relations,
            "items":items,
        }));
    }
    Ok(json!({
        "contract":"kb.merge.target.v2",
        "target_scope_id":job.target_scope_id,
        "categories":categories,
        "tags":tag_entries,
        "evidence":evidence,
        "relations":relations,
    }))
}

fn merge_plan_target_state(job: &MergeJobRow) -> Option<Value> {
    let summary: Value = serde_json::from_str(&job.summary_json).ok()?;
    summary.get("target_state").cloned()
}

fn merge_plan_conflicts(job: &MergeJobRow) -> Value {
    serde_json::from_str::<Value>(&job.summary_json)
        .ok()
        .and_then(|summary| summary.get("conflicts").cloned())
        .unwrap_or_else(|| json!([]))
}

fn merge_expected_exists(plan_state: Option<&Value>, kind: &str, source_ref: Uuid) -> Option<bool> {
    plan_state?
        .get(kind)?
        .get(source_ref.to_string())?
        .get("exists")?
        .as_bool()
}

fn merge_target_scope_item_exists(conn: &Connection, id: Uuid) -> KbResult<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM kb_items WHERE id=?1",
            [id.to_string()],
            |_| Ok(()),
        )
        .optional()
        .map_err(storage_error)?
        .is_some())
}

fn merge_item_content_matches(row: &ItemRow, item: &MergeSourceItem) -> bool {
    row.title == item.title
        && row.body == item.body
        && row.process == item.process
        && row.structure == item.structure
        && row.relation_summary == item.relation_summary
        && row.confidence == item.confidence
        && row.status == "active"
}

fn merge_current_revision_bumped_for_job(
    conn: &Connection,
    scope_id: &str,
    item_id: Uuid,
    job_id: Uuid,
) -> KbResult<bool> {
    // An older bump cannot authorize later independent edits to this endpoint.
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM kb_revisions r
             JOIN kb_items i ON i.scope_id=r.scope_id AND i.id=r.item_id AND i.revision=r.seq
             WHERE r.scope_id=?1 AND r.item_id=?2 AND r.change_summary=?3 LIMIT 1",
            params![
                scope_id,
                item_id.to_string(),
                format!("merge.relation:{job_id}")
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage_error)?;
    Ok(exists.is_some())
}

#[allow(clippy::collapsible_match)]
fn merge_validate_target_for_job(
    conn: &Connection,
    job: &MergeJobRow,
    units: &[MergeUnitRow],
    mappings: &[MergeMappingRow],
    source: Option<&MergeSourceSnapshot>,
) -> KbResult<()> {
    let target_scope = job.target_scope_id.to_string();
    let paths = merge_target_category_paths_by_id(conn, &target_scope)?;
    let tags = merge_tag_map(conn, &target_scope)?;
    let plan_state = merge_plan_target_state(job);

    for mapping in mappings {
        match mapping.kind.as_str() {
            "category" => {
                let planned: Vec<String> =
                    serde_json::from_str(&mapping.target_key).map_err(storage_error)?;
                let current = paths.get(&mapping.target_id);
                if let Some(path) = current
                    && path != &planned
                {
                    return Err(merge_target_stale("category_path"));
                }
                let expected =
                    merge_expected_exists(plan_state.as_ref(), "categories", mapping.source_ref);
                match mapping.status.as_str() {
                    "applied" if current.is_none() => {
                        return Err(merge_target_stale("category_target"));
                    }
                    "pending" if expected == Some(true) && current.is_none() => {
                        return Err(merge_target_stale("category_target"));
                    }
                    "pending" if expected == Some(false) => {
                        if current.is_some()
                            || merge_id_exists_any_scope(conn, "kb_categories", mapping.target_id)?
                        {
                            return Err(merge_target_stale("category_target"));
                        }
                    }
                    _ => {}
                }
            }
            "tag" => {
                let current = tags.get(&mapping.target_id);
                if let Some(tag) = current
                    && tag.name_key != mapping.target_key
                {
                    return Err(merge_target_stale("tag_name_key"));
                }
                let expected =
                    merge_expected_exists(plan_state.as_ref(), "tags", mapping.source_ref);
                match mapping.status.as_str() {
                    "applied" if current.is_none() => {
                        return Err(merge_target_stale("tag_target"));
                    }
                    "pending" if expected == Some(true) && current.is_none() => {
                        return Err(merge_target_stale("tag_target"));
                    }
                    "pending" if expected == Some(false) => {
                        if current.is_some()
                            || merge_id_exists_any_scope(conn, "kb_tags", mapping.target_id)?
                        {
                            return Err(merge_target_stale("tag_target"));
                        }
                    }
                    _ => {}
                }
            }
            "evidence" => {
                let update_evidence = plan_state
                    .as_ref()
                    .and_then(|state| state.get("evidence"))
                    .and_then(|entries| entries.get(mapping.source_ref.to_string()))
                    .and_then(|entry| entry.get("exists"))
                    .and_then(Value::as_bool)
                    == Some(true);
                let current = merge_target_evidence_state(conn, &target_scope, mapping.target_id)?;
                if update_evidence {
                    match mapping.status.as_str() {
                        "applied" | "skipped" => {
                            let Some((_, digest)) = current else {
                                return Err(merge_target_stale("evidence_target"));
                            };
                            if digest != mapping.target_key {
                                return Err(merge_target_stale("evidence_target"));
                            }
                        }
                        "pending" => {
                            let expected = merge_plan_expected_target_digest(
                                plan_state.as_ref(),
                                "evidence",
                                mapping.source_ref,
                            );
                            match expected {
                                Some(expected) => {
                                    let Some((_, digest)) = current else {
                                        return Err(merge_target_stale("evidence_target"));
                                    };
                                    if digest != expected {
                                        return Err(merge_target_stale("evidence_target"));
                                    }
                                }
                                None => {
                                    if current.is_some()
                                        || merge_id_exists_any_scope(
                                            conn,
                                            "kb_evidence",
                                            mapping.target_id,
                                        )?
                                    {
                                        return Err(merge_target_stale("evidence_target"));
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                let exists: Option<i64> = conn
                    .query_row(
                        "SELECT 1 FROM kb_evidence WHERE id=?1 AND scope_id=?2",
                        params![mapping.target_id.to_string(), target_scope],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(storage_error)?;
                match mapping.status.as_str() {
                    "applied" if exists.is_none() => {
                        return Err(merge_target_stale("evidence_target"));
                    }
                    "pending"
                        if merge_id_exists_any_scope(conn, "kb_evidence", mapping.target_id)? =>
                    {
                        return Err(merge_target_stale("evidence_target"));
                    }
                    _ => {}
                }
            }
            "relation" => {
                let unit = units
                    .iter()
                    .find(|unit| unit.kind == "relation" && unit.source_ref == mapping.source_ref)
                    .ok_or_else(|| merge_target_stale("relation_target"))?;
                if unit.action == "update" {
                    let current_digest =
                        merge_target_relation_digest_by_id(conn, &target_scope, mapping.target_id)?;
                    match unit.status.as_str() {
                        "applied" => {
                            if current_digest.as_deref() != Some(mapping.target_key.as_str()) {
                                return Err(merge_target_stale("relation_target"));
                            }
                        }
                        "skipped" => {
                            if current_digest.as_deref() != Some(mapping.target_key.as_str()) {
                                return Err(merge_target_stale("relation_target"));
                            }
                        }
                        "pending" => {
                            let expected = merge_plan_expected_target_digest(
                                plan_state.as_ref(),
                                "relations",
                                mapping.source_ref,
                            );
                            if current_digest.is_none()
                                || current_digest.as_deref() != expected.as_deref()
                            {
                                return Err(merge_target_stale("relation_target"));
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                let current = merge_target_relation_for_mapping(conn, job, mapping, units, source)?;
                let target_id_used =
                    merge_target_relation_digest_by_id(conn, &target_scope, mapping.target_id)?;
                let expected =
                    merge_expected_exists(plan_state.as_ref(), "relations", mapping.source_ref)
                        .or_else(|| match unit.status.as_str() {
                            "skipped" => Some(true),
                            "pending" => Some(mapping.status == "skipped"),
                            _ => None,
                        });
                match unit.status.as_str() {
                    "applied" | "skipped" => {
                        let Some((current_id, digest, _)) = current else {
                            return Err(merge_target_stale("relation_target"));
                        };
                        if current_id != mapping.target_id || digest != mapping.target_key {
                            return Err(merge_target_stale("relation_target"));
                        }
                    }
                    "pending" => match expected {
                        Some(true) => {
                            let Some((current_id, digest, _)) = current else {
                                return Err(merge_target_stale("relation_target"));
                            };
                            if current_id != mapping.target_id || digest != mapping.target_key {
                                return Err(merge_target_stale("relation_target"));
                            }
                        }
                        Some(false) => {
                            if current.is_some()
                                || target_id_used.is_some()
                                || merge_id_exists_any_scope(
                                    conn,
                                    "kb_relations",
                                    mapping.target_id,
                                )?
                            {
                                return Err(merge_target_stale("relation_target"));
                            }
                        }
                        None => {}
                    },
                    _ => {}
                }
            }
            _ => {}
        }
    }

    for unit in units {
        if unit.kind != "item" {
            continue;
        }
        if unit.action == "update" {
            match unit.status.as_str() {
                "pending" => {
                    let Some(item) = get_item_row(conn, &target_scope, unit.target_id)? else {
                        return Err(merge_target_stale("item_target"));
                    };
                    if item.status != "active"
                        || Some(u64::try_from(item.revision).unwrap_or_default())
                            != unit.base_target_revision
                    {
                        return Err(merge_target_stale("item_target"));
                    }
                }
                "applied" | "skipped" => {
                    let Some(item) = get_item_row(conn, &target_scope, unit.target_id)? else {
                        return Err(merge_target_stale("item_target"));
                    };
                    let expected = unit.applied_revision.or(unit.base_target_revision);
                    let current = u64::try_from(item.revision).unwrap_or_default();
                    let relation_bumped = current != expected.unwrap_or_default()
                        && merge_current_revision_bumped_for_job(
                            conn,
                            &target_scope,
                            unit.target_id,
                            job.id,
                        )?;
                    if item.status != "active" || (Some(current) != expected && !relation_bumped) {
                        return Err(merge_target_stale("item_target"));
                    }
                }
                _ => {}
            }
            continue;
        }
        match unit.status.as_str() {
            "pending" => {
                if merge_target_scope_item_exists(conn, unit.target_id)? {
                    return Err(merge_target_stale("item_target"));
                }
            }
            "applied" => {
                let Some(item) = get_item_row(conn, &target_scope, unit.target_id)? else {
                    return Err(merge_target_stale("item_target"));
                };
                if item.status != "active" {
                    return Err(merge_target_stale("item_target"));
                }
                if let Some(source) = source {
                    let Some(source_item) =
                        source.items.iter().find(|item| item.id == unit.source_ref)
                    else {
                        return Err(merge_target_stale("item_target"));
                    };
                    if !merge_item_content_matches(&item, source_item) {
                        return Err(merge_target_stale("item_target"));
                    }
                    let category_target = mappings
                        .iter()
                        .find(|mapping| {
                            mapping.kind == "category"
                                && mapping.source_ref == source_item.category_id
                        })
                        .map(|mapping| mapping.target_id)
                        .ok_or_else(|| merge_target_stale("category_target"))?;
                    if item.category_id != category_target {
                        return Err(merge_target_stale("category_target"));
                    }
                    let mut expected_tags = Vec::new();
                    for tag in &source_item.tags {
                        expected_tags.push(
                            mappings
                                .iter()
                                .find(|mapping| {
                                    mapping.kind == "tag" && mapping.source_ref == tag.id
                                })
                                .map(|mapping| mapping.target_id)
                                .ok_or_else(|| merge_target_stale("tag_target"))?,
                        );
                    }
                    expected_tags.sort();
                    let mut actual_tags = merge_item_tags(conn, unit.target_id)?
                        .into_iter()
                        .map(|tag| tag.id)
                        .collect::<Vec<_>>();
                    actual_tags.sort();
                    if actual_tags != expected_tags {
                        return Err(merge_target_stale("tag_target"));
                    }
                    let mut expected_evidence = Vec::new();
                    for evidence in &source_item.evidence {
                        expected_evidence.push(
                            mappings
                                .iter()
                                .find(|mapping| {
                                    mapping.kind == "evidence" && mapping.source_ref == evidence.id
                                })
                                .map(|mapping| mapping.target_id)
                                .ok_or_else(|| merge_target_stale("evidence_target"))?,
                        );
                    }
                    expected_evidence.sort();
                    let mut actual_evidence =
                        merge_evidence_map(conn, &target_scope, &[unit.target_id])?
                            .remove(&unit.target_id)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|evidence| evidence.id)
                            .collect::<Vec<_>>();
                    actual_evidence.sort();
                    if actual_evidence != expected_evidence {
                        return Err(merge_target_stale("evidence_target"));
                    }
                    let mut expected_labels = source_item.labels.clone();
                    expected_labels.sort();
                    let mut actual_labels = merge_item_labels(conn, unit.target_id)?;
                    actual_labels.sort();
                    if actual_labels != expected_labels {
                        return Err(merge_target_stale("item_target"));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn merge_item_unit_for_source(
    conn: &Connection,
    job_id: Uuid,
    source_ref: Uuid,
) -> KbResult<Option<MergeUnitRow>> {
    conn.query_row(
        &format!("{MERGE_UNIT_SELECT} WHERE job_id=?1 AND kind='item' AND source_ref=?2"),
        params![job_id.to_string(), source_ref.to_string()],
        merge_unit_row,
    )
    .optional()
    .map_err(storage_error)
}

fn merge_mark_partial_control(
    tx: &Transaction<'_>,
    job_id: Uuid,
    target_scope_id: Uuid,
    actor: &str,
    code: &str,
) -> KbResult<()> {
    merge_update_job_state(tx, job_id, "partial", Some(code), false)?;
    audit(
        tx,
        KbScope::Global,
        None,
        &target_scope_id.to_string(),
        None,
        "merge.partial",
        actor,
        &json!({"job_id":job_id,"status":"partial","error":code}),
    )
}

impl Storage {
    pub(crate) fn kb_merge_mark_partial(
        &mut self,
        source_scope: KbScope,
        job_id: Uuid,
        actor: &str,
        code: &str,
    ) -> KbResult<Value> {
        self.check_healthy()?;
        if source_scope != KbScope::Workspace {
            return Err(invalid(
                KbScope::Workspace,
                "source_scope",
                "kb_merge_scope_unsupported",
                "merge jobs are scoped to the current workspace",
            ));
        }
        let source_id = self.kb_scope_id(source_scope)?.to_string();
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage_error)?;
        let job = merge_job(&tx, &source_id, job_id)?;
        if job.status != "applying" && job.status != "partial" {
            let value = merge_apply_response(&tx, &job)?;
            tx.commit().map_err(storage_error)?;
            return Ok(value);
        }
        merge_mark_partial_control(&tx, job.id, job.target_scope_id, actor, code)?;
        let job = merge_job(&tx, &source_id, job_id)?;
        let value = merge_apply_response(&tx, &job)?;
        tx.commit().map_err(storage_error)?;
        Ok(value)
    }
}

fn merge_target_relation_for_mapping(
    conn: &Connection,
    job: &MergeJobRow,
    mapping: &MergeMappingRow,
    units: &[MergeUnitRow],
    materialized: Option<&MergeSourceSnapshot>,
) -> KbResult<Option<MergeTargetRelationState>> {
    let source_scope = job.source_scope_id.to_string();
    let relation = match materialized {
        Some(source) => source
            .relations
            .iter()
            .find(|r| r.id == mapping.source_ref)
            .cloned(),
        None => merge_source_relation_by_id(conn, &source_scope, mapping.source_ref)?,
    }
    .ok_or_else(|| merge_target_stale("relation_target"))?;
    let from = units
        .iter()
        .find(|unit| unit.kind == "item" && unit.source_ref == relation.from_item_id)
        .ok_or_else(|| merge_target_stale("relation_target"))?
        .target_id;
    let to = units
        .iter()
        .find(|unit| unit.kind == "item" && unit.source_ref == relation.to_item_id)
        .ok_or_else(|| merge_target_stale("relation_target"))?
        .target_id;
    merge_target_relation(
        conn,
        &job.target_scope_id.to_string(),
        from,
        to,
        &relation.relation_type,
        &relation.direction,
    )
}

fn merge_id_exists_any_scope(conn: &Connection, table: &'static str, id: Uuid) -> KbResult<bool> {
    Ok(conn
        .query_row(
            &format!("SELECT 1 FROM {table} WHERE id=?1"),
            [id.to_string()],
            |_| Ok(()),
        )
        .optional()
        .map_err(storage_error)?
        .is_some())
}

impl Storage {
    /// Fixed read-only snapshot of the current KB scope. All reads happen in
    /// one SQLite transaction while the caller owns the Storage mutex; the
    /// returned owned values are later serialized without holding the DB lock.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn kb_export_snapshot(&mut self, scope: KbScope) -> KbResult<KbExportSnapshot> {
        self.check_healthy()?;
        let scope_id = self.kb_scope_id(scope)?;
        let schema_version = self.schema_version();
        let scope_text = scope_id.to_string();
        let scope_name = scope.as_str();
        let tx = self.db.transaction().map_err(storage_error)?;
        // Reject an oversized export before materializing any row.
        let record_count: i64 = tx
            .query_row(
                "SELECT
                    (SELECT COUNT(*) FROM kb_categories WHERE scope_id=?1)
                  + (SELECT COUNT(*) FROM kb_tags WHERE scope_id=?1)
                  + (SELECT COUNT(*) FROM kb_items WHERE scope_id=?1)
                  + (SELECT COUNT(*) FROM kb_evidence WHERE scope_id=?1)
                  + (SELECT COUNT(*) FROM kb_relations WHERE scope_id=?1)
                  + (SELECT COUNT(*) FROM kb_revisions WHERE scope_id=?1)
                  + (SELECT COUNT(*) FROM kb_change_proposals WHERE scope_id=?1)",
                [&scope_text],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        if record_count > crate::kb_export::MAX_RECORDS as i64 {
            return Err(capacity(
                scope,
                "records",
                "kb_export_too_large",
                "knowledge base export has too many records",
            ));
        }
        let categories;
        {
            let mut statement = tx
                .prepare(
                    "SELECT id,parent_id,name,name_key,depth,revision,created_at,updated_at
                     FROM kb_categories WHERE scope_id=?1 ORDER BY name_key,id",
                )
                .map_err(storage_error)?;
            let rows = statement
                .query_map([&scope_text], |row| {
                    Ok(json!({
                        "scope":scope_name,
                        "scope_id":scope_id,
                        "id":uuid_value(row,0)?.to_string(),
                        "parent_id":row.get::<_,Option<String>>(1)?,
                        "name":row.get::<_,String>(2)?,
                        "name_key":row.get::<_,String>(3)?,
                        "depth":row.get::<_,i64>(4)?,
                        "revision":row.get::<_,i64>(5)?,
                        "created_at":row.get::<_,String>(6)?,
                        "updated_at":row.get::<_,String>(7)?,
                    }))
                })
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?;
            categories = rows;
        }
        let tags;
        {
            let mut statement = tx
                .prepare(
                    "SELECT id,name,name_key,revision,created_at
                     FROM kb_tags WHERE scope_id=?1 ORDER BY name_key,id",
                )
                .map_err(storage_error)?;
            let rows = statement
                .query_map([&scope_text], |row| {
                    Ok(json!({
                        "scope":scope_name,
                        "scope_id":scope_id,
                        "id":uuid_value(row,0)?.to_string(),
                        "name":row.get::<_,String>(1)?,
                        "name_key":row.get::<_,String>(2)?,
                        "revision":row.get::<_,i64>(3)?,
                        "created_at":row.get::<_,String>(4)?,
                    }))
                })
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?;
            tags = rows;
        }
        let mut item_tags: HashMap<Uuid, Vec<String>> = HashMap::new();
        let mut item_tag_ids: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
        {
            let mut statement = tx
                .prepare(
                    "SELECT it.item_id,t.id,t.name
                     FROM kb_item_tags it
                     JOIN kb_tags t ON t.id=it.tag_id
                     JOIN kb_items i ON i.id=it.item_id
                     WHERE i.scope_id=?1 ORDER BY it.item_id,t.name_key,t.id",
                )
                .map_err(storage_error)?;
            let rows = statement
                .query_map([&scope_text], |row| {
                    Ok((
                        uuid_value(row, 0)?,
                        uuid_value(row, 1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?;
            for (item_id, tag_id, name) in rows {
                item_tags.entry(item_id).or_default().push(name);
                item_tag_ids.entry(item_id).or_default().push(tag_id);
            }
        }
        let mut item_labels: HashMap<Uuid, Vec<String>> = HashMap::new();
        {
            let mut statement = tx
                .prepare(
                    "SELECT l.item_id,l.label
                     FROM kb_item_related_labels l JOIN kb_items i ON i.id=l.item_id
                     WHERE i.scope_id=?1 ORDER BY l.item_id,l.label_key,l.label",
                )
                .map_err(storage_error)?;
            let rows = statement
                .query_map([&scope_text], |row| {
                    Ok((uuid_value(row, 0)?, row.get::<_, String>(1)?))
                })
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?;
            for (item_id, label) in rows {
                item_labels.entry(item_id).or_default().push(label);
            }
        }
        let mut relation_evidence: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
        {
            let mut statement = tx
                .prepare(
                    "SELECT re.relation_id,re.evidence_id
                     FROM kb_relation_evidence re JOIN kb_relations r ON r.id=re.relation_id
                     WHERE r.scope_id=?1 ORDER BY re.relation_id,re.evidence_id",
                )
                .map_err(storage_error)?;
            let rows = statement
                .query_map([&scope_text], |row| {
                    Ok((uuid_value(row, 0)?, uuid_value(row, 1)?))
                })
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?;
            for (relation_id, evidence_id) in rows {
                relation_evidence
                    .entry(relation_id)
                    .or_default()
                    .push(evidence_id);
            }
        }
        let mut evidence_relations: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
        for (relation_id, evidence_ids) in &relation_evidence {
            for evidence_id in evidence_ids {
                evidence_relations
                    .entry(*evidence_id)
                    .or_default()
                    .push(*relation_id);
            }
        }
        for relations in evidence_relations.values_mut() {
            relations.sort_unstable();
        }
        let mut items = Vec::new();
        {
            let mut statement = tx
                .prepare(
                    "SELECT id,category_id,title,body,process,structure,relation_summary,
                            confidence,status,revision,created_by,created_at,updated_at,archived
                     FROM kb_items WHERE scope_id=?1 ORDER BY id",
                )
                .map_err(storage_error)?;
            let rows = statement
                .query_map([&scope_text], |row| {
                    Ok((
                        uuid_value(row, 0)?,
                        uuid_value(row, 1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, f64>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, i64>(9)?,
                        row.get::<_, String>(10)?,
                        row.get::<_, String>(11)?,
                        row.get::<_, String>(12)?,
                        row.get::<_, bool>(13)?,
                    ))
                })
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?;
            for row in rows {
                let id = row.0;
                items.push(json!({
                    "record_type":"item",
                    "scope":scope_name,
                    "scope_id":scope_id,
                    "id":id.to_string(),
                    "category_id":row.1.to_string(),
                    "title":row.2,
                    "body":row.3,
                    "process":row.4,
                    "structure":row.5,
                    "relation_summary":row.6,
                    "confidence":row.7,
                    "status":row.8,
                    "archived":row.13,
                    "revision":row.9,
                    "created_by":row.10,
                    "tags":item_tags.get(&id).cloned().unwrap_or_default(),
                    "tag_ids":item_tag_ids.get(&id)
                        .cloned()
                        .unwrap_or_default()
                        .iter()
                        .map(Uuid::to_string)
                        .collect::<Vec<_>>(),
                    "related_labels":item_labels.get(&id).cloned().unwrap_or_default(),
                    "labels":item_labels.get(&id).cloned().unwrap_or_default(),
                    "created_at":row.11,
                    "updated_at":row.12,
                }));
            }
        }
        let mut evidence = Vec::new();
        {
            let mut statement = tx
                .prepare(
                    "SELECT id,item_id,kind,locator,excerpt,captured_at,created_at
                     FROM kb_evidence WHERE scope_id=?1 ORDER BY id",
                )
                .map_err(storage_error)?;
            let rows = statement
                .query_map([&scope_text], |row| {
                    Ok((
                        uuid_value(row, 0)?,
                        uuid_value(row, 1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                    ))
                })
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?;
            for row in rows {
                let id = row.0;
                evidence.push(json!({
                    "record_type":"evidence",
                    "scope":scope_name,
                    "scope_id":scope_id,
                    "id":id.to_string(),
                    "item_id":row.1.to_string(),
                    "kind":row.2,
                    "locator":row.3,
                    "excerpt":row.4,
                    "captured_at":row.5,
                    "created_at":row.6,
                    "relation_ids":evidence_relations.get(&id)
                        .cloned()
                        .unwrap_or_default()
                        .iter()
                        .map(Uuid::to_string)
                        .collect::<Vec<_>>(),
                    "relation_evidence_ids":evidence_relations.get(&id)
                        .cloned()
                        .unwrap_or_default()
                        .iter()
                        .map(Uuid::to_string)
                        .collect::<Vec<_>>(),
                }));
            }
        }
        let mut relations = Vec::new();
        {
            let mut statement = tx
                .prepare(
                    "SELECT id,from_item_id,to_item_id,relation_type,direction,
                            process_note,structure_note,confidence,created_at,updated_at
                     FROM kb_relations WHERE scope_id=?1 ORDER BY id",
                )
                .map_err(storage_error)?;
            let rows = statement
                .query_map([&scope_text], |row| {
                    Ok((
                        uuid_value(row, 0)?,
                        uuid_value(row, 1)?,
                        uuid_value(row, 2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, f64>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, String>(9)?,
                    ))
                })
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?;
            for row in rows {
                let id = row.0;
                relations.push(json!({
                    "record_type":"relation",
                    "scope":scope_name,
                    "scope_id":scope_id,
                    "id":id.to_string(),
                    "from_item_id":row.1.to_string(),
                    "to_item_id":row.2.to_string(),
                    "relation_type":row.3,
                    "direction":row.4,
                    "process_note":row.5,
                    "structure_note":row.6,
                    "confidence":row.7,
                    "evidence_ids":relation_evidence.get(&id)
                        .cloned()
                        .unwrap_or_default()
                        .iter()
                        .map(Uuid::to_string)
                        .collect::<Vec<_>>(),
                    "created_at":row.8,
                    "updated_at":row.9,
                }));
            }
        }
        let revisions;
        {
            let mut statement = tx
                .prepare(
                    "SELECT id,item_id,seq,change_summary,changed_json,
                            confidence_before,confidence_after,actor,created_at
                     FROM kb_revisions WHERE scope_id=?1 ORDER BY item_id,seq,id",
                )
                .map_err(storage_error)?;
            let rows = statement
                .query_map([&scope_text], |row| {
                    let changed: String = row.get(4)?;
                    let changed = serde_json::from_str::<Value>(&changed)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?;
                    Ok(json!({
                        "record_type":"revision",
                        "scope":scope_name,
                        "scope_id":scope_id,
                        "id":uuid_value(row,0)?.to_string(),
                        "item_id":uuid_value(row,1)?.to_string(),
                        "seq":row.get::<_,i64>(2)?,
                        "change_summary":row.get::<_,String>(3)?,
                        "changed":changed,
                        "confidence_before":row.get::<_,f64>(5)?,
                        "confidence_after":row.get::<_,f64>(6)?,
                        "actor":row.get::<_,String>(7)?,
                        "created_at":row.get::<_,String>(8)?,
                    }))
                })
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?;
            revisions = rows;
        }
        let proposals;
        {
            let mut statement = tx
                .prepare(
                    "SELECT id,target_item_id,base_revision,candidate_json,candidate_digest,
                            reason,status,revision,created_by,created_at,reviewed_by,
                            reviewed_at,review_note,applied_revision,result_json,error_json,
                            operation_id,archived
                     FROM kb_change_proposals WHERE scope_id=?1
                     ORDER BY created_at,id",
                )
                .map_err(storage_error)?;
            let rows = statement
                .query_map([&scope_text], |row| {
                    let candidate: String = row.get(3)?;
                    let candidate = serde_json::from_str::<Value>(&candidate)
                        .map_err(|_| rusqlite::Error::InvalidQuery)?;
                    let result: Option<String> = row.get(14)?;
                    let result = match result {
                        Some(text) => Some(
                            serde_json::from_str::<Value>(&text)
                                .map_err(|_| rusqlite::Error::InvalidQuery)?,
                        ),
                        None => None,
                    };
                    let error: Option<String> = row.get(15)?;
                    let error = match error {
                        Some(text) => Some(
                            serde_json::from_str::<Value>(&text)
                                .map_err(|_| rusqlite::Error::InvalidQuery)?,
                        ),
                        None => None,
                    };
                    Ok(json!({
                        "record_type":"proposal",
                        "scope":scope_name,
                        "scope_id":scope_id,
                        "id":uuid_value(row,0)?.to_string(),
                        "target_item_id":uuid_value(row,1)?.to_string(),
                        "base_revision":row.get::<_,Option<i64>>(2)?,
                        "candidate":candidate,
                        "candidate_digest":row.get::<_,String>(4)?,
                        "reason":row.get::<_,String>(5)?,
                        "status":row.get::<_,String>(6)?,
                        "archived":row.get::<_,bool>(17)?,
                        "revision":row.get::<_,i64>(7)?,
                        "created_by":row.get::<_,String>(8)?,
                        "created_at":row.get::<_,String>(9)?,
                        "reviewed_by":row.get::<_,Option<String>>(10)?,
                        "reviewed_at":row.get::<_,Option<String>>(11)?,
                        "review_note":row.get::<_,Option<String>>(12)?,
                        "applied_revision":row.get::<_,Option<i64>>(13)?,
                        "result":result,
                        "error":error,
                        "operation_id":row.get::<_,Option<String>>(16)?,
                    }))
                })
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?;
            proposals = rows;
        }
        tx.commit().map_err(storage_error)?;
        Ok(KbExportSnapshot {
            scope,
            scope_id,
            schema_version,
            categories,
            tags,
            items,
            evidence,
            relations,
            revisions,
            proposals,
        })
    }

    pub(crate) fn kb_export_audit(
        &mut self,
        scope: KbScope,
        operation_id: Uuid,
        actor: &str,
        result: &Value,
    ) -> KbResult<()> {
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let operation = KbOperation {
            id: operation_id,
            kind: "kb.export",
            digest: String::new(),
        };
        // Export is the offline inventory path and must stay available when the
        // scope is already at or over its content quota. Use the repair lane so
        // quota admission cannot discard the finished ZIP; the ledger row is
        // still charged to reported usage by the quota triggers.
        self.kb_write_repair(|tx| {
            audit(
                tx,
                scope,
                Some(&operation),
                &scope_id,
                None,
                "kb.export",
                actor,
                result,
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/storage/kb_merge_preview.rs"]
mod merge_preview_tests;
