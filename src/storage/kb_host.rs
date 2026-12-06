//! A merge reads the workspace snapshot and commits its target, job and receipts to
//! the host database. Only the private connection of the current worker has these
//! temporary views. The source is attached read-only and no workspace bodies are copied.
use super::*;

fn attach_readonly(db: &Connection, name: &str, source: &Path) -> Result<()> {
    let mut uri = url::Url::from_file_path(source.join(DATABASE_NAME))
        .map_err(|_| anyhow::anyhow!("invalid knowledge base path"))?;
    uri.set_query(Some("mode=ro"));
    db.execute(&format!("ATTACH DATABASE ? AS {name}"), [uri.as_str()])?;
    Ok(())
}

// Merge jobs and their receipts are attributed to their originating workspace.
// Both write paths use the same quota triggers, original scope limit and totals.
fn accounting_views(db: &Connection, workspace: &str, host: &str) -> Result<()> {
    let scopes = format!("SELECT scope_id FROM {workspace}.kb_scopes WHERE kind='workspace'");
    let private = format!("scope_id IN ({scopes})");
    let (take_workspace, take_host) = if workspace == "main" {
        ("1", private.as_str())
    } else {
        (private.as_str(), "1")
    };
    let source_operations = if workspace == "main" {
        "1"
    } else {
        "kind NOT LIKE 'kb.merge.%' AND kind NOT LIKE 'kb.organization.%'"
    };
    let audit_limit = super::kb::ledger::AUDIT_RETENTION_ROWS;
    db.execute_batch(&format!(
        "CREATE TEMP VIEW kb_ops AS
           SELECT * FROM {host}.kb_ops WHERE {take_host}
           UNION ALL SELECT * FROM {workspace}.kb_ops WHERE ({take_workspace}) AND ({source_operations});
         CREATE TEMP VIEW kb_audits AS
           SELECT id,operation_id,scope_id,item_id,action,actor,result_json,digest,created_at
           FROM (SELECT events.*,row_number() OVER(
                    PARTITION BY scope_id ORDER BY created_at DESC,id DESC) AS ordinal
                 FROM (SELECT * FROM {host}.kb_audits WHERE {take_host}
                       UNION ALL SELECT * FROM {workspace}.kb_audits WHERE {take_workspace}) events)
           WHERE ordinal<={audit_limit};"
    ))?;
    db.execute_batch(&format!(
        "CREATE TEMP VIEW kb_quota_entries AS
           SELECT e.* FROM {host}.kb_quota_entries e WHERE ({take_host})
             AND (e.table_name!='kb_scopes' OR e.scope_id NOT IN ({scopes}))
           UNION ALL SELECT * FROM {workspace}.kb_quota_entries WHERE {take_workspace};
         CREATE TEMP VIEW kb_quota_totals AS
           SELECT scope_id,SUM(bytes) AS bytes FROM (
             SELECT t.scope_id,t.bytes-coalesce((
                 SELECT e.bytes FROM {host}.kb_quota_entries e
                 WHERE e.table_name='kb_scopes' AND e.row_key=json_array(t.scope_id)
                   AND t.scope_id IN ({scopes})),0) AS bytes
               FROM {host}.kb_quota_totals t WHERE {take_host}
             UNION ALL SELECT * FROM {workspace}.kb_quota_totals WHERE {take_workspace}
           ) GROUP BY scope_id;"
    ))?;
    Ok(())
}

impl Storage {
    pub(crate) fn include_host_merge_accounting(&mut self, host: &Storage) -> Result<()> {
        attach_readonly(&self.db, "kb_host", &host.data_dir)?;
        accounting_views(&self.db, "main", "kb_host")
    }

    pub(crate) fn merge_workspace_view(&self, workspace: &Storage) -> Result<Storage> {
        let mut view = Self::open_shared_kb(&self.data_dir)?;
        attach_readonly(&view.db, "kb_source", &workspace.data_dir)?;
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
        tx.execute_batch(&format!(
            "CREATE TEMP VIEW kb_quota_limits AS
               SELECT l.* FROM main.kb_quota_limits l WHERE l.scope_id NOT IN ({scopes})
               UNION ALL SELECT * FROM kb_source.kb_quota_limits WHERE scope_id IN ({scopes});"
        ))?;
        accounting_views(&tx, "kb_source", "main")?;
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
