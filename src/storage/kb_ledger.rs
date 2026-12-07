//! Bounded operational ledgers.
//!
//! `kb_audits` records what a KB write did and `kb_ops` keeps idempotent
//! operation receipts. Neither table is library content, but both used to grow
//! without limit and were charged to the content quota, so a long-lived library
//! could lose its ability to write content (and, before the export repair lane,
//! to export) to its own bookkeeping.
//!
//! The bound is deliberately two-dimensional and easy to reason about:
//!
//! * every insert prunes the oldest rows of the same scope beyond a fixed row
//!   count and a fixed byte budget, so the ledgers cannot grow with usage time;
//! * operation receipts keep at most `OPERATION_RESULT_MAX_BYTES` of the
//!   original response. A receipt whose response exceeds the cap stores a
//!   structural projection (long strings, deep nesting and long arrays are
//!   elided) plus a top-level `_pa_ledger` marker with the original size and
//!   digest, so one multi-megabyte item detail cannot become a multi-megabyte
//!   ledger row. Responses within the cap are stored verbatim, so ordinary
//!   idempotent replay stays byte-identical.
//!
//! Organization records are exempt from both rules: they are durable
//! state-machine state that the runtime re-reads and updates in place (see
//! `kb_organization`), and they already have an explicit 128-record quota per
//! source with its own admission error. Candidate plan receipts referenced by a
//! pending organization record are kept as well, so pruning cannot strand a
//! request that is still in progress.
//!
//! Retention is per scope and applies to workspace and global alike. Dropping a
//! receipt means an operation_id older than the retention window is no longer
//! replayed idempotently; callers must re-read current state instead.

use super::{KbResult, storage_error};
use rusqlite::{Transaction, params};
use serde_json::{Value, json};

/// Audits kept per scope (oldest rows are dropped first).
pub(crate) const AUDIT_RETENTION_ROWS: i64 = 1024;

/// Operation receipts kept per scope, excluding organization records, which are
/// counted against their own 128-record quota instead.
pub(crate) const OPERATION_RETENTION_ROWS: i64 = 256;

/// Estimated bytes kept across the operation receipts of one scope. Bounds the
/// ledger even when every retained response is close to the per-row cap.
pub(crate) const OPERATION_RETENTION_BYTES: i64 = 4 * 1024 * 1024;

/// Fixed per-row accounting overhead used by the retention byte budget; it
/// tracks the payload sizes without duplicating the quota trigger formula.
const OPERATION_ROW_OVERHEAD: i64 = 96;

/// Largest receipt response stored verbatim; larger responses are projected.
pub(crate) const OPERATION_RESULT_MAX_BYTES: usize = 64 * 1024;

/// Longest string value kept inside a projected receipt response.
const PROJECTION_TEXT_BYTES: usize = 1024;

/// Longest array kept inside a projected receipt response.
const PROJECTION_ARRAY_ITEMS: usize = 16;

/// Deepest nesting kept inside a projected receipt response.
const PROJECTION_DEPTH: usize = 6;

/// Drop the oldest audits of one scope beyond the retention count. Runs in the
/// same transaction as the append, so a reader never observes an unbounded
/// ledger between two writes.
pub(crate) fn prune_audits(tx: &Transaction<'_>, scope_id: &str) -> KbResult<()> {
    let rows: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM main.kb_audits WHERE scope_id=?1",
            [scope_id],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    if rows <= AUDIT_RETENTION_ROWS {
        return Ok(());
    }
    tx.execute(
        "DELETE FROM main.kb_audits WHERE scope_id=?1 AND id NOT IN (
             SELECT id FROM main.kb_audits WHERE scope_id=?1
             ORDER BY created_at DESC, id DESC LIMIT ?2)",
        params![scope_id, AUDIT_RETENTION_ROWS],
    )
    .map_err(storage_error)?;
    Ok(())
}

/// Drop the oldest operation receipts of one scope beyond the retention count.
/// Organization records and the candidate plan receipt of a pending
/// organization request are never pruned.
pub(crate) fn prune_operations(tx: &Transaction<'_>, scope_id: &str) -> KbResult<()> {
    let kind = crate::kb::ORGANIZATION_KIND;
    let (rows, bytes): (i64, i64) = tx
        .query_row(
            "SELECT COUNT(*),
                COALESCE(SUM(?3+length(CAST(result_json AS BLOB))),0)
             FROM main.kb_ops WHERE scope_id=?1 AND kind<>?2",
            params![scope_id, kind, OPERATION_ROW_OVERHEAD],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(storage_error)?;
    if rows <= OPERATION_RETENTION_ROWS && bytes <= OPERATION_RETENTION_BYTES {
        return Ok(());
    }
    // Rank the prunable receipts newest first and delete everything past the
    // row and byte cutoffs. Pending organization requests stay out of the
    // ranking, so neither they nor the candidate receipt they need can be
    // dropped while the request can still recover.
    tx.execute(
        "WITH ranked AS (
             SELECT operation_id,
                    ROW_NUMBER() OVER (
                        ORDER BY created_at DESC, operation_id DESC) AS ordinal,
                    SUM(?3+length(CAST(result_json AS BLOB))) OVER (
                        ORDER BY created_at DESC, operation_id DESC
                        ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)
                        AS retained_bytes
             FROM main.kb_ops
             WHERE scope_id=?1 AND kind<>?2
               AND operation_id NOT IN (
                   SELECT json_extract(result_json,'$.candidate_operation_id')
                   FROM main.kb_ops
                   WHERE scope_id=?1 AND kind=?2 AND json_valid(result_json)
                     AND json_extract(result_json,'$.candidate_operation_id') IS NOT NULL
                     AND json_extract(result_json,'$.state')
                         IN ('prepared','requesting','ready'))
         )
         DELETE FROM main.kb_ops
         WHERE scope_id=?1 AND kind<>?2
           AND operation_id IN (
               SELECT operation_id FROM ranked
               WHERE ordinal > ?4 OR retained_bytes > ?5)",
        params![
            scope_id,
            kind,
            OPERATION_ROW_OVERHEAD,
            OPERATION_RETENTION_ROWS,
            OPERATION_RETENTION_BYTES
        ],
    )
    .map_err(storage_error)?;
    Ok(())
}

/// Minimal exact recovery receipt for `kb.merge.candidate.organize.plan`.
/// `kb_organization::reconcile` requires `job.id` to recover crash-interrupted
/// organization plans, so this receipt is stored in compact form instead of
/// running lossy projection that could strip `job.id` when plans exceed 64 KiB.
pub(crate) fn organization_plan_receipt(response: &Value) -> KbResult<Value> {
    let job = response
        .get("job")
        .and_then(Value::as_object)
        .ok_or_else(super::internal)?;
    let id = job.get("id").cloned().ok_or_else(super::internal)?;
    let mut minimal = serde_json::Map::new();
    minimal.insert("id".to_owned(), id);
    for field in [
        "status",
        "plan_digest",
        "revision",
        "source_scope_id",
        "target_scope_id",
    ] {
        if let Some(value) = job.get(field) {
            minimal.insert(field.to_owned(), value.clone());
        }
    }
    Ok(json!({ "job": Value::Object(minimal) }))
}

/// Returns `true` when a stored `kb_ops` receipt was truncated by the ledger cap.
pub(crate) fn is_truncated(value: &Value) -> bool {
    value
        .get("_pa_ledger")
        .and_then(|marker| marker.get("truncated"))
        .and_then(Value::as_bool)
        == Some(true)
}

/// Extract compact durable entity IDs (UUID strings) from either a live
/// response or a previously stored truncated receipt.
pub(crate) fn entity_ids(value: &Value) -> serde_json::Map<String, Value> {
    let mut ids = serde_json::Map::new();
    if let Some(existing) = value
        .get("_pa_ledger")
        .and_then(|marker| marker.get("entity"))
        .and_then(Value::as_object)
    {
        for (key, val) in existing {
            if let Some(text) = val.as_str()
                && uuid::Uuid::parse_str(text).is_ok()
            {
                ids.insert(key.clone(), Value::String(text.to_owned()));
            }
        }
    }
    for (container, key) in [
        ("item", "item_id"),
        ("proposal", "proposal_id"),
        ("job", "job_id"),
        ("evidence", "evidence_id"),
        ("relation", "relation_id"),
        ("category", "category_id"),
        ("tag", "tag_id"),
    ] {
        if !ids.contains_key(key)
            && let Some(text) = value
                .get(container)
                .and_then(|obj| obj.get("id"))
                .and_then(Value::as_str)
            && uuid::Uuid::parse_str(text).is_ok()
        {
            ids.insert(key.to_owned(), Value::String(text.to_owned()));
        }
    }
    ids
}

/// Bound one operation receipt response before it is written to `kb_ops`.
/// Responses within the cap are stored verbatim so idempotent replay stays
/// byte-identical; larger responses are projected as described in the module
/// comment.
pub(crate) fn bounded_result(response: &Value) -> Value {
    let Ok(raw) = serde_json::to_vec(response) else {
        return marker(0, "", serde_json::Map::new());
    };
    if raw.len() <= OPERATION_RESULT_MAX_BYTES {
        return response.clone();
    }
    let original_bytes = raw.len();
    let digest = crate::kb::canonical_digest(response).unwrap_or_default();
    let entity = entity_ids(response);
    let ledger_meta = ledger_marker(original_bytes, &digest, &entity);
    let mut projected = project(response, 0);
    let Value::Object(object) = &mut projected else {
        return marker(original_bytes, &digest, entity);
    };
    object.insert("_pa_ledger".to_owned(), ledger_meta);
    match serde_json::to_vec(&projected) {
        Ok(bytes) if bytes.len() <= OPERATION_RESULT_MAX_BYTES => projected,
        _ => marker(original_bytes, &digest, entity),
    }
}

fn ledger_marker(
    original_bytes: usize,
    digest: &str,
    entity: &serde_json::Map<String, Value>,
) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("version".to_owned(), json!(1));
    map.insert("truncated".to_owned(), json!(true));
    map.insert("original_bytes".to_owned(), json!(original_bytes));
    map.insert("original_sha256".to_owned(), json!(digest));
    map.insert("max_bytes".to_owned(), json!(OPERATION_RESULT_MAX_BYTES));
    if !entity.is_empty() {
        map.insert("entity".to_owned(), Value::Object(entity.clone()));
    }
    Value::Object(map)
}

fn marker(original_bytes: usize, digest: &str, entity: serde_json::Map<String, Value>) -> Value {
    json!({
        "_pa_ledger": ledger_marker(original_bytes, digest, &entity)
    })
}

fn project(value: &Value, depth: usize) -> Value {
    match value {
        Value::String(text) => Value::String(truncate_text(text)),
        Value::Array(items) if depth < PROJECTION_DEPTH => Value::Array(
            items
                .iter()
                .take(PROJECTION_ARRAY_ITEMS)
                .map(|item| project(item, depth + 1))
                .collect(),
        ),
        Value::Object(map) if depth < PROJECTION_DEPTH => map
            .iter()
            .map(|(key, value)| (key.clone(), project(value, depth + 1)))
            .collect(),
        Value::Array(_) | Value::Object(_) => Value::Null,
        other => other.clone(),
    }
}

fn truncate_text(text: &str) -> String {
    if text.len() <= PROJECTION_TEXT_BYTES {
        return text.to_owned();
    }
    let mut end = PROJECTION_TEXT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}
