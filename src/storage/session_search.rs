//! User-facing workspace history pages. Cursors are positions, never grants.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListSessionPage {
    pub(crate) limit: Option<usize>,
    pub(crate) lifecycle: Option<String>,
    pub(crate) query: Option<String>,
    pub(crate) cursor: Option<String>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Key {
    created_at: String,
    id: Uuid,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListCursor {
    version: u32,
    workspace_id: Uuid,
    lifecycle: String,
    query: String,
    after: Key,
    upper: Key,
}

fn invalid_cursor() -> RpcError {
    RpcError::invalid_params("invalid session list cursor or changed query")
}

impl Storage {
    pub(crate) fn session_list_page(
        &mut self,
        args: ListSessionPage,
    ) -> std::result::Result<Value, RpcError> {
        // Pure read-only query: logical archive expiry is driven by the active
        // workspace's background scheduler via RuntimeService::lifecycle, never
        // by mutating the database during a list read (which may run in a
        // read-only archived workspace).
        self.check_healthy()?;
        Self::read_session_page(&self.db, self.workspace_id, args, Some(self))
    }

    pub(crate) fn archive_fields(
        &self,
        id: Uuid,
        lifecycle: SessionLifecycle,
    ) -> std::result::Result<Option<String>, RpcError> {
        self.archived_at_for(id, lifecycle)
    }

    fn read_session_page(
        db: &Connection,
        workspace_id: Uuid,
        args: ListSessionPage,
        store: Option<&Self>,
    ) -> std::result::Result<Value, RpcError> {
        let limit = args.limit.unwrap_or(100);
        let lifecycle = args.lifecycle.unwrap_or_else(|| "active".into());
        let query = args.query.unwrap_or_default();
        if !(1..=1000).contains(&limit)
            || !matches!(
                lifecycle.as_str(),
                "active" | "archived" | "deleted" | "all"
            )
            || query.len() > 256
            || query.chars().any(char::is_control)
        {
            return Err(RpcError::invalid_params(
                "invalid session list query or limits",
            ));
        }
        let query = query.trim().to_ascii_lowercase();
        let cursor = args
            .cursor
            .as_deref()
            .map(|encoded| {
                if encoded.len() > 4096 {
                    return Err(invalid_cursor());
                }
                let bytes = URL_SAFE_NO_PAD
                    .decode(encoded)
                    .map_err(|_| invalid_cursor())?;
                let cursor: ListCursor =
                    serde_json::from_slice(&bytes).map_err(|_| invalid_cursor())?;
                if cursor.version != 1
                    || cursor.workspace_id != workspace_id
                    || cursor.lifecycle != lifecycle
                    || cursor.query != query
                    || cursor.after > cursor.upper
                    || [&cursor.after, &cursor.upper].iter().any(|key| {
                        key.id.is_nil()
                            || key.created_at.len() > 64
                            || chrono::DateTime::parse_from_rfc3339(&key.created_at).is_err()
                    })
                {
                    return Err(invalid_cursor());
                }
                Ok(cursor)
            })
            .transpose()?;
        let committed = if store.is_none() {
            // The writer may not have finished a creation. Exclude provisional
            // rows from both the page and the upper bound of its cursor.
            "AND EXISTS (SELECT 1 FROM operations o
             WHERE o.session_id=s.id AND o.workspace_id=s.workspace_id AND o.state='completed')"
        } else {
            ""
        };
        let upper = if let Some(cursor) = &cursor {
            Some(cursor.upper.clone())
        } else {
            db.query_row(
                &format!(
                    "SELECT s.created_at,s.id FROM sessions s WHERE s.workspace_id=?1 {committed}
                          ORDER BY s.created_at DESC,s.id DESC LIMIT 1"
                ),
                [workspace_id.to_string()],
                |row| {
                    Ok(Key {
                        created_at: row.get(0)?,
                        id: uuid_column(row, 1)?,
                    })
                },
            )
            .optional()
            .map_err(storage_error)?
        };
        let Some(upper) = upper else {
            let mut page = json!({"sessions":[],"has_more":false,"next_cursor":null});
            if store.is_some() {
                page["metadata"] = json!({});
            }
            return Ok(page);
        };
        let after = cursor.as_ref().map(|cursor| &cursor.after);
        let metadata_columns = if let Some(store) = store {
            format!(",{}", store.session_metadata_columns()?)
        } else {
            String::new()
        };
        let mut statement = db.prepare_cached(&format!(
            "SELECT s.id,s.workspace_id,s.title,s.status,s.created_at,s.updated_at,s.interactive{metadata_columns}
             FROM sessions s JOIN session_metadata m ON m.session_id=s.id
             WHERE s.workspace_id=?1 AND (?2='all' OR m.lifecycle=?2) {committed}
               AND (?3='' OR instr(lower(s.title),?3)>0 OR instr(s.id,?3)>0)
               AND (s.created_at,s.id) <= (?4,?5)
               AND (?6 IS NULL OR (s.created_at,s.id) > (?6,?7))
             ORDER BY s.created_at,s.id LIMIT ?8"
        )).map_err(storage_error)?;
        let mut rows = statement
            .query(params![
                workspace_id.to_string(),
                lifecycle,
                query,
                upper.created_at,
                upper.id.to_string(),
                after.map(|key| &key.created_at),
                after.map(|key| key.id.to_string()),
                (limit + 1) as i64
            ])
            .map_err(storage_error)?;
        let mut sessions = Vec::new();
        let mut metadata = serde_json::Map::new();
        let mut has_more = false;
        while let Some(row) = rows.next().map_err(storage_error)? {
            let info = session_row(row).map_err(storage_error)?;
            if sessions.len() == limit {
                has_more = true;
                break;
            }
            if let Some(store) = store {
                // Validate settings with the same decoder as session.metadata, but
                // never re-query the session or retain its prompt body in the list.
                let value = Self::session_metadata_from_row(row, 7, info.id)?;
                let archived_at = store.archive_fields(info.id, value.lifecycle)?;
                metadata.insert(info.id.to_string(), json!({"session_id":info.id,"lifecycle":value.lifecycle,
                    "selection":value.selection,"revision":value.revision,"has_prompt_override":value.system_prompt.is_some(),
                    "archived_at":archived_at}));
            }
            sessions.push(info);
        }
        let next_cursor = if has_more {
            let last = sessions.last().ok_or_else(invalid_cursor)?;
            let next = ListCursor {
                version: 1,
                workspace_id,
                lifecycle,
                query,
                after: Key {
                    created_at: last.created_at.clone(),
                    id: last.id,
                },
                upper,
            };
            Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&next).map_err(storage_error)?))
        } else {
            None
        };
        let mut page = json!({"sessions":sessions,"has_more":has_more,"next_cursor":next_cursor});
        if store.is_some() {
            page["metadata"] = Value::Object(metadata);
        }
        Ok(page)
    }
}

/// A catalog page is a navigation hint, not proof that a worker or a
/// session's journal can be opened. It never migrates or reconciles the store.
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn read_workbench_session_page(
    data_dir: &Path,
    workspace: &Path,
    workspace_id: Uuid,
    args: ListSessionPage,
) -> std::result::Result<Option<(Value, bool)>, RpcError> {
    let mut db = open::open_readonly_database(data_dir).map_err(storage_error)?;
    db.busy_timeout(std::time::Duration::from_millis(500))
        .map_err(storage_error)?;
    let tx = db.transaction().map_err(storage_error)?;
    let version: u32 = match tx.pragma_query_value(None, "user_version", |row| row.get(0)) {
        Ok(version) => version,
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.extended_code == rusqlite::ffi::SQLITE_READONLY_RECOVERY =>
        {
            // The deferred snapshot opens on this first read. Leave WAL
            // recovery to the existing workspace-open path.
            return Ok(None);
        }
        Err(error) => return Err(storage_error(error)),
    };
    if version > DATABASE_SCHEMA_VERSION {
        return Err(storage_error("unsupported session catalog schema"));
    }
    if version < 22 {
        // Pre-binding stores need the existing worker migration path.
        return Ok(None);
    }
    let lifecycle: Option<String> = tx
        .query_row(
            "SELECT w.lifecycle FROM workspace_bindings b
             JOIN workspaces w ON w.id=b.workspace_id AND w.canonical_path=b.canonical_path
             WHERE b.workspace_id=?1 AND b.canonical_path=?2",
            params![
                workspace_id.to_string(),
                workspace.as_os_str().as_encoded_bytes()
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(storage_error)?;
    let lifecycle = match lifecycle {
        Some(value) => value,
        None => {
            #[cfg(windows)]
            {
                let found: Option<(Vec<u8>, String)> = tx
                    .query_row(
                        "SELECT b.canonical_path, w.lifecycle FROM workspace_bindings b
                         JOIN workspaces w ON w.id=b.workspace_id AND w.canonical_path=b.canonical_path
                         WHERE b.workspace_id=?1",
                        [workspace_id.to_string()],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(storage_error)?;
                match found {
                    Some((stored_bytes, value))
                        if std::str::from_utf8(&stored_bytes).is_ok_and(|stored| {
                            crate::platform::paths_equal(Path::new(stored), workspace)
                        }) =>
                    {
                        value
                    }
                    _ => return Err(storage_error("workspace binding not found")),
                }
            }
            #[cfg(not(windows))]
            {
                return Err(storage_error("workspace binding not found"));
            }
        }
    };
    let archived = match lifecycle.as_str() {
        "active" => false,
        "archived" => true,
        _ => return Err(storage_error("invalid workspace lifecycle")),
    };
    let page = Storage::read_session_page(&tx, workspace_id, args, None)?;
    tx.commit().map_err(storage_error)?;
    Ok(Some((page, archived)))
}
