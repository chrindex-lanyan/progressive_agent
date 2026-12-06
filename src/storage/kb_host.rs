//! A merge reads the workspace snapshot and commits its target, job and receipts to
//! the host database. Only the private connection of the current worker has these
//! temporary views. The source is attached read-only and no workspace bodies are copied.
use super::*;

impl Storage {
    pub(crate) fn merge_workspace_view(&self, workspace: &Storage) -> Result<Storage> {
        let mut view = Self::open_shared_kb(&self.data_dir)?;
        let path = workspace.data_dir.join(DATABASE_NAME);
        let mut uri = url::Url::from_file_path(path)
            .map_err(|_| anyhow::anyhow!("invalid workspace database path"))?;
        uri.set_query(Some("mode=ro"));
        view.db
            .execute("ATTACH DATABASE ? AS kb_source", [uri.as_str()])?;
        // The parent identities are required by foreign keys on new durable jobs.
        // Workspace lifecycle and revisions are always read from the live source below.
        let tx = view
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "
            INSERT INTO main.workspaces(id,canonical_path,lifecycle,revision)
              SELECT w.id,w.canonical_path,w.lifecycle,w.revision FROM kb_source.workspaces w
              WHERE EXISTS(SELECT 1 FROM kb_source.kb_scopes s WHERE s.workspace_id=w.id)
              ON CONFLICT(id) DO NOTHING;
            INSERT INTO main.kb_scopes(scope_id,kind,workspace_id,archived,created_at)
              SELECT scope_id,kind,workspace_id,archived,created_at FROM kb_source.kb_scopes
              WHERE kind='workspace' ON CONFLICT(scope_id) DO NOTHING;
            CREATE TEMP VIEW kb_scopes AS SELECT * FROM main.kb_scopes WHERE kind='global'
              UNION ALL SELECT * FROM kb_source.kb_scopes WHERE kind='workspace';
        ",
        )?;
        // The current workspace and any source in its original data directory retain
        // their own scope identities. Legacy globals in that directory are excluded.
        let scopes = "SELECT scope_id FROM kb_source.kb_scopes WHERE kind='workspace'";
        for table in [
            "kb_categories",
            "kb_tags",
            "kb_items",
            "kb_evidence",
            "kb_relations",
            "kb_revisions",
            "kb_change_proposals",
            "kb_audits",
        ] {
            tx.execute_batch(&format!(
                "CREATE TEMP VIEW {table} AS SELECT * FROM main.{table}
                UNION ALL SELECT * FROM kb_source.{table} WHERE scope_id IN ({scopes})"
            ))?;
        }
        for (table, key, parent) in [
            ("kb_item_tags", "item_id", "kb_items"),
            ("kb_item_related_labels", "item_id", "kb_items"),
            ("kb_relation_evidence", "relation_id", "kb_relations"),
        ] {
            tx.execute_batch(&format!(
                "CREATE TEMP VIEW {table} AS SELECT * FROM main.{table}
                UNION ALL SELECT * FROM kb_source.{table} WHERE {key} IN
                (SELECT id FROM kb_source.{parent} WHERE scope_id IN ({scopes}))"
            ))?;
        }
        // Organization and merge operation receipts are owned by the host. Other
        // workspace receipts can supply the model's previously staged source candidates.
        tx.execute_batch(&format!(
            "CREATE TEMP VIEW kb_ops AS SELECT * FROM main.kb_ops
            UNION ALL SELECT * FROM kb_source.kb_ops WHERE scope_id IN ({scopes})
            AND kind NOT LIKE 'kb.merge.%' AND kind NOT LIKE 'kb.organization.%';"
        ))?;
        tx.execute_batch(&format!(
            "CREATE TEMP VIEW kb_quota_limits AS
               SELECT l.* FROM main.kb_quota_limits l WHERE l.scope_id NOT IN ({scopes})
               UNION ALL SELECT * FROM kb_source.kb_quota_limits WHERE scope_id IN ({scopes});
             CREATE TEMP VIEW kb_quota_entries AS
               SELECT e.* FROM main.kb_quota_entries e
                 WHERE e.table_name!='kb_scopes' OR e.scope_id NOT IN ({scopes})
               UNION ALL SELECT * FROM kb_source.kb_quota_entries WHERE scope_id IN ({scopes});
             CREATE TEMP VIEW kb_quota_totals AS
               SELECT scope_id,SUM(bytes) AS bytes FROM (
                 SELECT t.scope_id,t.bytes-coalesce((
                     SELECT e.bytes FROM main.kb_quota_entries e
                     WHERE e.table_name='kb_scopes' AND e.row_key=json_array(t.scope_id)
                       AND t.scope_id IN ({scopes})),0) AS bytes
                   FROM main.kb_quota_totals t
                 UNION ALL SELECT * FROM kb_source.kb_quota_totals WHERE scope_id IN ({scopes})
               ) GROUP BY scope_id;"
        ))?;
        for table in [
            "workspaces",
            "sessions",
            "session_metadata",
            "session_controls",
            "runs",
            "inputs",
            "teams",
            "team_member_runs",
            "team_task_dispatches",
            "background_jobs",
        ] {
            tx.execute_batch(&format!(
                "CREATE TEMP VIEW {table} AS SELECT * FROM kb_source.{table}"
            ))?;
        }
        tx.commit()?;
        view.workspace_id = workspace.workspace_id;
        view.workspace_gate = workspace.workspace_gate();
        Ok(view)
    }
}
