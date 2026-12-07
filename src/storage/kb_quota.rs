//! Per-scope accounting for KB tables in the shared Core database.
use super::{KbResult, storage_error};
use crate::kb::{KbScope, KbStorageUsage, capacity};
use crate::wire::RpcError;
use rusqlite::{Connection, Transaction, TransactionBehavior};
use std::{collections::HashMap, ops::Deref};

const MIB: i64 = 1024 * 1024;
const WORKSPACE_DEFAULT: i64 = 100 * MIB;
const GLOBAL_DEFAULT: i64 = 500 * MIB;

// FTS and its shadow tables are derived: charge the indexed text to the item
// instead of using the scope-blind FTS pages. Index metadata is shared/fixed.
//
// `kb_audits` and `kb_ops` stay listed so their (now bounded) footprints remain
// attributed and reportable, but they are not content: `usage()` subtracts the
// ledger charge from `kb_quota_totals` before content admission, so a full or
// over-limit library is never blocked by its own bookkeeping. See
// `crate::storage::kb::ledger` for the retention bounds.
const LEDGER_OWNERS: &[&str] = &["kb_audits", "kb_ops"];
const OWNERS: &[(&str, &str)] = &[
    ("kb_scopes", "r.scope_id"),
    ("kb_categories", "r.scope_id"),
    ("kb_tags", "r.scope_id"),
    ("kb_items", "r.scope_id"),
    (
        "kb_item_tags",
        "(SELECT scope_id FROM kb_items WHERE id=r.item_id)",
    ),
    (
        "kb_item_related_labels",
        "(SELECT scope_id FROM kb_items WHERE id=r.item_id)",
    ),
    ("kb_evidence", "r.scope_id"),
    ("kb_relations", "r.scope_id"),
    (
        "kb_relation_evidence",
        "(SELECT scope_id FROM kb_relations WHERE id=r.relation_id)",
    ),
    ("kb_revisions", "r.scope_id"),
    ("kb_audits", "r.scope_id"),
    ("kb_ops", "r.scope_id"),
    ("kb_change_proposals", "r.scope_id"),
    ("kb_merge_jobs", "r.source_scope_id"),
    (
        "kb_merge_units",
        "(SELECT source_scope_id FROM kb_merge_jobs WHERE id=r.job_id)",
    ),
    (
        "kb_merge_mappings",
        "(SELECT source_scope_id FROM kb_merge_jobs WHERE id=r.job_id)",
    ),
];

const AUX_TABLES: &[&str] = &["kb_quota_totals", "kb_quota_limits", "kb_quota_entries"];
const AUX_TRIGGERS: &[&str] = &["kb_quota_entries_insert", "kb_quota_entries_delete"];

fn is_schema_object(kind: &str, name: &str) -> bool {
    match kind {
        "table" => AUX_TABLES.contains(&name),
        "trigger" => {
            AUX_TRIGGERS.contains(&name)
                || OWNERS.iter().any(|(table, _)| {
                    ["insert", "update", "delete"]
                        .iter()
                        .any(|event| name == format!("{table}_quota_{event}"))
                })
        }
        _ => false,
    }
}

pub(in crate::storage) type SchemaObject = (String, String, String, Option<String>);

pub(in crate::storage) fn expected_schema_objects()
-> anyhow::Result<&'static std::collections::BTreeSet<SchemaObject>> {
    static EXPECTED: std::sync::OnceLock<Result<std::collections::BTreeSet<SchemaObject>, String>> =
        std::sync::OnceLock::new();
    EXPECTED.get_or_init(|| {
        let build = || -> anyhow::Result<_> {
            let mut db = Connection::open_in_memory()?;
            super::super::open::migrate_schema(&mut db, 0)?;
            let mut stmt = db.prepare("SELECT type,name,tbl_name,sql FROM main.sqlite_schema WHERE type IN ('table','trigger')")?;
            let objects = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
                .collect::<rusqlite::Result<Vec<SchemaObject>>>()?;
            Ok(objects.into_iter().filter(|object| is_schema_object(&object.0, &object.1)).collect())
        };
        build().map_err(|error| error.to_string())
    }).as_ref().map_err(|error| anyhow::anyhow!("could not build canonical KB quota schema: {error}"))
}

fn columns(db: &Connection, pragma: &str, name: &str) -> rusqlite::Result<Vec<(String, i64)>> {
    let sql = if pragma == "table_info" {
        "SELECT name,pk FROM pragma_table_info(?1) ORDER BY cid"
    } else {
        "SELECT name,0 FROM pragma_index_info(?1) WHERE name IS NOT NULL ORDER BY seqno"
    };
    let mut stmt = db.prepare(sql)?;
    let rows = stmt.query_map([name], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

fn field(name: &str) -> String {
    format!("r.\"{}\"", name.replace('"', "\"\""))
}

fn payload(name: &str) -> String {
    let name = field(name);
    format!(
        "(1+CASE typeof({name}) WHEN 'integer' THEN 8 WHEN 'real' THEN 8 ELSE coalesce(length(CAST({name} AS BLOB)),0) END)"
    )
}

/// Bootstrap once after the KB schema migrations, without applying admission
/// checks to existing data. Ledger keys use declared primary keys, not rowids:
/// VACUUM can renumber rowids, and cascading children can outlive a parent's
/// visibility while their DELETE triggers fire.
pub(crate) fn install(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let installed: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='kb_quota_entries')",
        [],
        |row| row.get(0),
    )?;
    if installed {
        return Ok(());
    }
    tx.execute_batch(
        "CREATE TABLE kb_quota_totals(scope_id TEXT PRIMARY KEY, bytes INTEGER NOT NULL) WITHOUT ROWID;
         CREATE TABLE kb_quota_limits(scope_id TEXT PRIMARY KEY, bytes INTEGER NOT NULL CHECK(bytes > 0)) WITHOUT ROWID;
         CREATE TABLE kb_quota_entries(table_name TEXT, row_key TEXT, scope_id TEXT NOT NULL,
             bytes INTEGER NOT NULL, PRIMARY KEY(table_name,row_key)) WITHOUT ROWID;
         CREATE TRIGGER kb_quota_entries_insert AFTER INSERT ON kb_quota_entries BEGIN
             INSERT INTO kb_quota_totals VALUES(NEW.scope_id,NEW.bytes)
                 ON CONFLICT(scope_id) DO UPDATE SET bytes=bytes+excluded.bytes;
         END;
         CREATE TRIGGER kb_quota_entries_delete AFTER DELETE ON kb_quota_entries BEGIN
             UPDATE kb_quota_totals SET bytes=bytes-OLD.bytes WHERE scope_id=OLD.scope_id;
         END;",
    )?;
    for &(table, owner) in OWNERS {
        let fields = columns(tx, "table_info", table)?;
        let mut keys: Vec<_> = fields.iter().filter(|(_, pk)| *pk > 0).collect();
        keys.sort_by_key(|(_, pk)| *pk);
        let key = format!(
            "json_array({})",
            keys.iter()
                .map(|(name, _)| field(name))
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut parts = vec!["32".to_owned(), format!("length({key})+length({owner})+24")];
        parts.extend(fields.iter().map(|(name, _)| payload(name)));
        let mut stmt = tx.prepare("SELECT name FROM pragma_index_list(?1) ORDER BY name")?;
        let indexes = stmt
            .query_map([table], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for index in indexes {
            parts.push("16".to_owned());
            parts.extend(
                columns(tx, "index_info", &index)?
                    .iter()
                    .map(|(name, _)| payload(name)),
            );
        }
        if table == "kb_items" {
            // FTS5 stores a second copy of the text plus trigram term/posting data.
            for name in ["title", "body", "process", "structure", "relation_summary"] {
                parts.push(format!("5*{}", payload(name)));
            }
        }
        let bytes = parts.join("+");
        let insert = format!("INSERT INTO kb_quota_entries SELECT '{table}',{key},{owner},{bytes}");
        let remove = |source| {
            let row = pseudo_row(&fields, source);
            format!(
                "DELETE FROM kb_quota_entries WHERE table_name='{table}' AND row_key=(SELECT {key} FROM {row} AS r)"
            )
        };
        let remove_old = remove("OLD");
        let remove_new = remove("NEW");
        let find_current = keys
            .iter()
            .map(|(name, _)| {
                let column = field(name);
                format!("{column} IS NEW.{}", &column[2..])
            })
            .collect::<Vec<_>>()
            .join(" AND ");
        // Another trigger can update NEW before this AFTER trigger runs. Replace
        // the charge with the current stored row, not the original NEW image.
        tx.execute_batch(&format!(
            "{insert} FROM {table} AS r WHERE {owner} IS NOT NULL;
             CREATE TRIGGER {table}_quota_insert AFTER INSERT ON {table} BEGIN
                 {remove_new}; {insert} FROM {table} AS r WHERE {find_current};
             END;
             CREATE TRIGGER {table}_quota_update AFTER UPDATE ON {table} BEGIN
                 {remove_old}; {remove_new}; {insert} FROM {table} AS r WHERE {find_current};
             END;
             CREATE TRIGGER {table}_quota_delete AFTER DELETE ON {table} BEGIN {remove_old}; END;"
        ))?;
    }
    Ok(())
}

fn pseudo_row(fields: &[(String, i64)], source: &str) -> String {
    let source = fields
        .iter()
        .map(|(name, _)| {
            let name = name.replace('"', "\"\"");
            format!("{source}.\"{name}\" AS \"{name}\"")
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("(SELECT {source})")
}

/// Attributed bytes of the bounded operational ledgers per scope. The rows are
/// already charged by the per-table quota triggers; summing them here keeps
/// `kb_quota_totals` authoritative without a second accounting table.
fn ledger_totals(db: &Connection) -> rusqlite::Result<HashMap<String, i64>> {
    let mut stmt = db.prepare_cached(
        "SELECT scope_id,coalesce(sum(bytes),0) FROM kb_quota_entries
         WHERE table_name=?1 OR table_name=?2 GROUP BY scope_id",
    )?;
    let rows = stmt.query_map([LEDGER_OWNERS[0], LEDGER_OWNERS[1]], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    rows.collect()
}

pub(super) fn usage(
    db: &Connection,
) -> rusqlite::Result<HashMap<String, (KbScope, KbStorageUsage)>> {
    let ledger = ledger_totals(db)?;
    let mut stmt = db.prepare_cached(
        "SELECT s.scope_id,s.kind,coalesce(t.bytes,0),
            coalesce(l.bytes,CASE s.kind WHEN 'global' THEN ?1 ELSE ?2 END)
         FROM kb_scopes s LEFT JOIN kb_quota_totals t USING(scope_id)
         LEFT JOIN kb_quota_limits l USING(scope_id)",
    )?;
    let rows = stmt.query_map([GLOBAL_DEFAULT, WORKSPACE_DEFAULT], |r| {
        let kind: String = r.get(1)?;
        let scope = if kind == "global" {
            KbScope::Global
        } else {
            KbScope::Workspace
        };
        let scope_id: String = r.get(0)?;
        let total: i64 = r.get(2)?;
        let ledger_bytes = ledger.get(&scope_id).copied().unwrap_or(0);
        // Admission and the reported usage both describe content only; the
        // ledger is reported apart from the limit it can no longer consume.
        let estimated_bytes = total.saturating_sub(ledger_bytes).max(0);
        Ok((
            scope_id,
            (
                scope,
                KbStorageUsage {
                    estimated_bytes,
                    limit_bytes: r.get(3)?,
                    ledger_bytes,
                },
            ),
        ))
    })?;
    rows.collect()
}

pub(super) fn status(db: &Connection, scope_id: &str) -> KbResult<KbStorageUsage> {
    usage(db)
        .map_err(storage_error)?
        .remove(scope_id)
        .map(|(_, usage)| usage)
        .ok_or_else(super::internal)
}

pub(super) fn set_limit(db: &Connection, scope_id: &str, bytes: i64) -> KbResult<()> {
    db.execute("INSERT INTO kb_quota_limits VALUES (?1,?2) ON CONFLICT(scope_id) DO UPDATE SET bytes=excluded.bytes", (scope_id, bytes)).map_err(storage_error)?;
    Ok(())
}

pub(super) struct Write<'a> {
    tx: Transaction<'a>,
    before: HashMap<String, (KbScope, KbStorageUsage)>,
}

impl<'a> Deref for Write<'a> {
    type Target = Transaction<'a>;

    fn deref(&self) -> &Self::Target {
        &self.tx
    }
}

pub(super) fn begin(db: &mut Connection) -> KbResult<Write<'_>> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage_error)?;
    let before = usage(&tx).map_err(storage_error)?;
    Ok(Write { tx, before })
}

// Keep database failures distinct from a decision to reject growth.
pub(super) fn growth_error(
    db: &Connection,
    before: &HashMap<String, (KbScope, KbStorageUsage)>,
) -> rusqlite::Result<Option<RpcError>> {
    for (id, (scope, after)) in usage(db)? {
        let before = before.get(&id).map_or(0, |(_, u)| u.estimated_bytes);
        if after.estimated_bytes > after.limit_bytes && after.estimated_bytes > before {
            return Ok(Some(capacity(
                scope,
                "storage",
                "kb_storage_quota_exceeded",
                "KB storage quota exceeded",
            )));
        }
    }
    Ok(None)
}

impl Write<'_> {
    pub(super) fn commit(self) -> KbResult<()> {
        if let Some(error) = growth_error(&self.tx, &self.before).map_err(storage_error)? {
            return Err(error);
        }
        self.tx.commit().map_err(storage_error)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/kb_quota.rs"]
mod tests;
