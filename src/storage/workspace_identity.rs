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
    let exact: Option<Uuid> = tx
        .query_row(
            "SELECT workspace_id FROM workspace_bindings WHERE canonical_path=?1",
            [path],
            |r| uuid_column(r, 0),
        )
        .optional()?;
    let selected: Option<(Vec<u8>, Uuid)> = exact.map(|id| (path.to_vec(), id));
    #[cfg(windows)]
    let selected = match selected {
        Some(found) => Some(found),
        None => find_binding_case_insensitive(&tx, path)?,
    };
    let id = if let Some((stored_path, id)) = selected {
        ensure!(!id.is_nil(), "invalid selected workspace identity");
        ensure!(
            expected.is_none_or(|wanted| wanted == id),
            "fixed workspace ID does not match stored identity"
        );
        let valid: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspaces WHERE id=?1 AND canonical_path=?2)",
            params![id.to_string(), stored_path.as_slice()],
            |r| r.get(0),
        )?;
        ensure!(
            valid,
            "workspace selection does not match its canonical path"
        );
        // On Windows a directory renamed only in casing (e.g. `D:\Proj` -> `D:\proj`)
        // matches via `paths_equal`; refresh stored canonical_path in place via
        // `ON UPDATE CASCADE` so both tables stay aligned with the disk casing.
        if stored_path.as_slice() != path {
            tx.execute(
                "UPDATE workspaces SET canonical_path=?1 WHERE id=?2",
                params![path, id.to_string()],
            )?;
        }
        id
    } else {
        let known: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspaces WHERE canonical_path=?1)",
            [path],
            |r| r.get(0),
        )?;
        #[cfg(windows)]
        let known = known || workspace_path_exists_case_insensitive(&tx, path)?;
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

#[cfg(windows)]
fn find_binding_case_insensitive(
    tx: &rusqlite::Transaction<'_>,
    path: &[u8],
) -> Result<Option<(Vec<u8>, Uuid)>> {
    let Ok(wanted) = std::str::from_utf8(path) else {
        return Ok(None);
    };
    let mut stmt = tx.prepare("SELECT canonical_path, workspace_id FROM workspace_bindings")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let stored_bytes: Vec<u8> = row.get(0)?;
        if let Ok(stored) = std::str::from_utf8(&stored_bytes)
            && crate::platform::paths_equal(Path::new(stored), Path::new(wanted))
        {
            return Ok(Some((stored_bytes, uuid_column(row, 1)?)));
        }
    }
    Ok(None)
}

#[cfg(windows)]
fn workspace_path_exists_case_insensitive(
    tx: &rusqlite::Transaction<'_>,
    path: &[u8],
) -> Result<bool> {
    let Ok(wanted) = std::str::from_utf8(path) else {
        return Ok(false);
    };
    let mut stmt = tx.prepare("SELECT canonical_path FROM workspaces")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let stored_bytes: Vec<u8> = row.get(0)?;
        if let Ok(stored) = std::str::from_utf8(&stored_bytes)
            && crate::platform::paths_equal(Path::new(stored), Path::new(wanted))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../tests/unit/storage/workspace_identity.rs"]
mod tests;

#[cfg(all(test, windows))]
mod windows_case_tests {
    use super::*;

    #[test]
    fn windows_case_only_directory_rename_reopens_same_workspace_identity() {
        let data = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let original = parent.path().join("MyProject");
        fs::create_dir(&original).unwrap();

        let first_storage = Storage::open(data.path(), &original).unwrap();
        let first_id = first_storage.selected_workspace_id();
        drop(first_storage);

        // Perform a case-only directory rename on Windows via an intermediate name.
        let temp_name = parent.path().join("MyProject_tmp_case");
        let renamed = parent.path().join("myproject");
        fs::rename(&original, &temp_name).unwrap();
        fs::rename(&temp_name, &renamed).unwrap();

        // Read-only discovery must resolve the renamed path before write-open refreshes it.
        let (discovered_root, discovered_id) =
            Storage::existing_default_workspace(data.path(), &renamed, false).unwrap();
        assert_eq!(discovered_id, first_id);
        assert!(crate::platform::paths_equal(&discovered_root, &renamed));

        // Normal open must reuse the same workspace identity and cascade-refresh casing.
        let reopened = Storage::open(data.path(), &renamed).unwrap();
        assert_eq!(reopened.selected_workspace_id(), first_id);
        let info = reopened.workspace_info().unwrap();
        let stored_dir = info["workspace_dir"].as_str().unwrap();
        assert!(crate::platform::paths_equal(
            Path::new(stored_dir),
            &renamed
        ));
        assert!(
            stored_dir.ends_with("myproject"),
            "stored canonical_path should refresh to updated on-disk casing: {stored_dir}"
        );
        let binding_bytes: Vec<u8> = reopened
            .db
            .query_row(
                "SELECT canonical_path FROM workspace_bindings WHERE workspace_id=?1",
                [first_id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let binding_dir = String::from_utf8(binding_bytes).unwrap();
        assert!(
            binding_dir.ends_with("myproject"),
            "workspace_bindings should cascade to updated on-disk casing: {binding_dir}"
        );
        drop(reopened);

        // Fixed-workspace open must continue working with the refreshed casing as well.
        let fixed = Storage::open_fixed_workspace(data.path(), &renamed, first_id).unwrap();
        assert_eq!(fixed.selected_workspace_id(), first_id);
    }
}
