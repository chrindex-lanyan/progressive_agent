//! Durable identity selection is independent of a workspace's lifecycle.
use super::*;

pub(super) fn migrate(db: &mut Connection) -> Result<()> {
    ensure!(
        db.is_autocommit(),
        "workspace migration requires its own transaction"
    );
    let custom: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE tbl_name='workspaces' AND ((type='index' AND sql IS NOT NULL) OR type='trigger'))",
        [], |r| r.get(0),
    )?;
    ensure!(
        !custom,
        "workspace migration refuses unknown indexes or triggers"
    );
    let mut columns =
        db.prepare("SELECT name FROM pragma_table_info('workspaces') ORDER BY cid")?;
    let names = columns
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    ensure!(
        names == ["id", "canonical_path", "lifecycle", "revision"],
        "workspace migration refuses unknown columns"
    );
    drop(columns);
    db.pragma_update(None, "foreign_keys", "OFF")?;
    let migrated = (|| -> Result<()> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE workspaces_v22 (
                id TEXT PRIMARY KEY NOT NULL,
                canonical_path BLOB NOT NULL,
                lifecycle TEXT NOT NULL DEFAULT 'active' CHECK(lifecycle IN ('active','archived')),
                revision INTEGER NOT NULL DEFAULT 1 CHECK(typeof(revision)='integer' AND revision>0),
                UNIQUE(id,canonical_path)
             );
             INSERT INTO workspaces_v22 SELECT id,canonical_path,lifecycle,revision FROM workspaces;
             DROP TABLE workspaces;
             ALTER TABLE workspaces_v22 RENAME TO workspaces;
             CREATE UNIQUE INDEX workspaces_one_active_path ON workspaces(canonical_path) WHERE lifecycle='active';
             CREATE TABLE workspace_bindings (
                canonical_path BLOB PRIMARY KEY NOT NULL,
                workspace_id TEXT NOT NULL UNIQUE,
                revision INTEGER NOT NULL DEFAULT 1 CHECK(typeof(revision)='integer' AND revision>0),
                FOREIGN KEY(workspace_id,canonical_path) REFERENCES workspaces(id,canonical_path) ON UPDATE CASCADE
             );
             INSERT INTO workspace_bindings(canonical_path,workspace_id) SELECT canonical_path,id FROM workspaces;"
        )?;
        ensure!(
            tx.prepare("PRAGMA foreign_key_check")?
                .query([])?
                .next()?
                .is_none(),
            "workspace migration foreign key check failed"
        );
        tx.pragma_update(None, "user_version", 22)?;
        tx.commit()?;
        Ok(())
    })();
    // Even a failed rebuild must restore enforcement on this connection.
    let enforced = db.pragma_update(None, "foreign_keys", "ON");
    migrated?;
    enforced?;
    ensure!(
        db.pragma_query_value(None, "foreign_keys", |r| r.get::<_, bool>(0))?,
        "foreign keys could not be enabled"
    );
    Ok(())
}

#[cfg(test)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn resolve(db: &mut Connection, path: &[u8], expected: Option<Uuid>) -> Result<Uuid> {
    resolve_binding(db, path, expected, expected.is_some())
}

pub(super) fn resolve_binding(
    db: &mut Connection,
    path: &[u8],
    expected: Option<Uuid>,
    restrict_existing: bool,
) -> Result<Uuid> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let selected: Option<Uuid> = tx
        .query_row(
            "SELECT workspace_id FROM workspace_bindings WHERE canonical_path=?1",
            [path],
            |r| uuid_column(r, 0),
        )
        .optional()?;
    let id = if let Some(id) = selected {
        ensure!(!id.is_nil(), "invalid selected workspace identity");
        ensure!(
            expected.is_none_or(|wanted| wanted == id),
            "fixed workspace ID does not match stored identity"
        );
        let valid: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspaces WHERE id=?1 AND canonical_path=?2)",
            params![id.to_string(), path],
            |r| r.get(0),
        )?;
        ensure!(
            valid,
            "workspace selection does not match its canonical path"
        );
        id
    } else {
        let known: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspaces WHERE canonical_path=?1)",
            [path],
            |r| r.get(0),
        )?;
        ensure!(
            !known,
            "workspace identity selection is missing; select an existing identity explicitly"
        );
        if restrict_existing {
            let empty: bool =
                tx.query_row("SELECT NOT EXISTS(SELECT 1 FROM workspaces)", [], |r| {
                    r.get(0)
                })?;
            ensure!(
                empty,
                "fixed workspace store already belongs to another identity"
            );
        }
        let id = expected.unwrap_or_else(Uuid::new_v4);
        tx.execute(
            "INSERT INTO workspaces(id,canonical_path) VALUES (?1,?2)",
            params![id.to_string(), path],
        )?;
        tx.execute(
            "INSERT INTO workspace_bindings(canonical_path,workspace_id) VALUES (?1,?2)",
            params![path, id.to_string()],
        )?;
        id
    };
    tx.commit()?;
    Ok(id)
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../tests/unit/storage/workspace_identity.rs"]
mod tests;
