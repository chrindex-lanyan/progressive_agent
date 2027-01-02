//! Shared test-only helper for fixtures that fabricate an older SQLite schema.
//!
//! Those fixtures open the current schema, insert data through the normal
//! storage API, then rewrite the file to an older `user_version` and reopen it
//! so the real migration chain runs. Doing that by hand breaks whenever a later
//! schema version adds a trigger or an unguarded `CREATE TABLE ...`:
//!
//! * `ALTER TABLE ... DROP COLUMN` re-parses every trigger that mentions the
//!   table, so a later trigger referencing the dropped column aborts the fixture
//!   itself (`no such column: NEW.lifecycle`).
//! * A later table or column left behind makes the next migration fail with
//!   `... already exists` or skips a guarded step.
//!
//! `demote_schema_to` centralizes both steps. Callers keep the version-specific
//! downgrade DDL they actually need; the helper first removes triggers that
//! mention any object added after the target version, runs that DDL, and finally
//! removes the remaining later indexes, tables and columns. When a new schema
//! version adds an object, extend [`ADDITIONS`] only - not every fixture.
//!
//! The helper works on `&Connection` so both lib tests and the `team_vertical`
//! integration test can share it.

use rusqlite::Connection;

enum Added {
    Table(&'static str),
    Index(&'static str),
    Column(&'static str, &'static str),
}

/// Schema objects introduced after v20, oldest first. Fixtures downgrade to
/// versions 1..=33, so every entry newer than the requested version is removed.
/// Triggers are handled generically: any trigger mentioning a removed object is
/// dropped first, which is what makes adding a trigger to a future schema safe.
const ADDITIONS: &[(i64, Added)] = &[
    (21, Added::Column("workspaces", "lifecycle")),
    (21, Added::Column("workspaces", "revision")),
    (21, Added::Table("workspace_actions")),
    (21, Added::Index("workspace_actions_workspace")),
    (22, Added::Index("workspaces_one_active_path")),
    (22, Added::Table("workspace_bindings")),
    (23, Added::Table("session_retirements")),
    (23, Added::Table("retired_operation_ids")),
    (23, Added::Index("session_retirements_workspace")),
    (23, Added::Index("retired_operation_ids_session")),
    (24, Added::Column("inputs", "images_json")),
    (25, Added::Index("inputs_session_id_identity")),
    (25, Added::Table("input_documents")),
    (29, Added::Column("session_metadata", "thinking_level")),
    (30, Added::Table("session_team_modes")),
    (31, Added::Table("session_history_grants")),
    (31, Added::Index("session_history_grants_consumer")),
    (31, Added::Index("session_history_grants_source")),
    (32, Added::Index("input_documents_sha256")),
    (32, Added::Table("attachment_grants")),
    (32, Added::Index("attachment_grants_source")),
    (32, Added::Index("attachment_grants_consumer")),
    (33, Added::Column("session_metadata", "permission_mode")),
    (34, Added::Table("team_task_claims")),
    (34, Added::Index("team_task_claims_team")),
    (36, Added::Table("team_member_deliveries")),
    (36, Added::Index("team_member_deliveries_run")),
    (36, Added::Index("team_member_deliveries_pending")),
    (36, Added::Table("team_leader_message_wakes")),
    (37, Added::Column("journal_heads", "asset_sources_ready")),
    (37, Added::Table("session_asset_sources")),
    (37, Added::Index("session_asset_sources_hash")),
    (37, Added::Index("session_asset_sources_session")),
    (37, Added::Table("session_asset_grants")),
    (37, Added::Index("session_asset_grants_consumer")),
    (37, Added::Index("session_asset_grants_workspace")),
    (38, Added::Index("team_members_active_name")),
    (38, Added::Column("team_members", "thinking_level")),
    (38, Added::Column("team_tasks", "preferred_member_id")),
    (38, Added::Column("team_tasks", "preferred_model_json")),
    (39, Added::Table("session_blackboard_modes")),
    (40, Added::Column("team_members", "read_only")),
];

fn later(version: i64) -> impl DoubleEndedIterator<Item = &'static Added> {
    ADDITIONS
        .iter()
        .filter(move |(added_in, _)| *added_in > version)
        .map(|(_, added)| added)
}

fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn table_has_column(db: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    let count: i64 = db.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name=?2",
        rusqlite::params![table, column],
        |row| row.get(0),
    )?;
    Ok(count != 0)
}

/// Drop every trigger whose definition mentions an object that will disappear.
/// SQLite re-parses such triggers on `ALTER TABLE ... DROP COLUMN`, so they must
/// be gone before the caller's downgrade DDL runs.
fn drop_affected_triggers(db: &Connection, version: i64) -> rusqlite::Result<()> {
    let tokens: Vec<&str> = later(version)
        .map(|added| match added {
            Added::Table(name) | Added::Index(name) => *name,
            Added::Column(_, column) => *column,
        })
        .collect();
    let mut statement =
        db.prepare("SELECT name,sql FROM sqlite_schema WHERE type='trigger' AND sql IS NOT NULL")?;
    let triggers: Vec<(String, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    for (name, sql) in triggers {
        let mentioned = sql
            .split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
            .any(|word| tokens.contains(&word));
        if mentioned {
            db.execute_batch(&format!("DROP TRIGGER IF EXISTS {}", quote(&name)))?;
        }
    }
    Ok(())
}

fn drop_newer_objects(db: &Connection, version: i64) -> rusqlite::Result<()> {
    // Indexes first: a later index can reference a later column.
    for added in later(version) {
        if let Added::Index(name) = added {
            db.execute_batch(&format!("DROP INDEX IF EXISTS {}", quote(name)))?;
        }
    }
    // Then tables, reversed so children are removed before their parents.
    for added in later(version).rev() {
        if let Added::Table(name) = added {
            db.execute_batch(&format!("DROP TABLE IF EXISTS {}", quote(name)))?;
        }
    }
    // Columns last; dropping one is refused while a retained index uses it.
    for added in later(version).rev() {
        if let Added::Column(table, column) = added
            && table_has_column(db, table, column)?
        {
            drop_column(db, table, column)?;
        }
    }
    Ok(())
}

fn drop_column(db: &Connection, table: &str, column: &str) -> rusqlite::Result<()> {
    let mut last = None;
    for _ in 0..8 {
        match db.execute_batch(&format!(
            "ALTER TABLE {} DROP COLUMN {}",
            quote(table),
            quote(column)
        )) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let Some((kind, name)) = blocking_object(&error) else {
                    return Err(error);
                };
                // Fallback for objects added outside the migration registry.
                db.execute_batch(&format!("DROP {kind} IF EXISTS {}", quote(&name)))?;
                last = Some(error);
            }
        }
    }
    Err(last.expect("a retry can only happen after an error"))
}

fn blocking_object(error: &rusqlite::Error) -> Option<(&'static str, String)> {
    let rusqlite::Error::SqliteFailure(_, Some(message)) = error else {
        return None;
    };
    for kind in ["trigger", "index", "view"] {
        if let Some(rest) = message.strip_prefix(&format!("error in {kind} ")) {
            let name = rest.split(" after ").next()?;
            return Some((kind, name.to_string()));
        }
    }
    None
}

/// Rewrite `db` from the current schema down to `version`.
///
/// `downgrade` must contain the fixture-specific DDL and end with
/// `PRAGMA user_version=<version>`; the real migration runs when the store is
/// reopened. Objects added by later schema versions are removed automatically so
/// the reopened migration cannot skip a guarded step or trip over `already
/// exists`.
pub fn demote_schema_to(db: &Connection, version: i64, downgrade: &str) -> rusqlite::Result<()> {
    drop_affected_triggers(db, version)?;
    db.execute_batch(downgrade)?;
    let recorded: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    assert_eq!(
        recorded, version,
        "fixture downgrade did not set the requested user_version"
    );
    drop_newer_objects(db, version)?;
    Ok(())
}
