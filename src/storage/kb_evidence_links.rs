//! Version invalidation for relation evidence links removed with their owner.
use super::*;

/// Group bounded identifier batches in SQL without materializing relationship
/// bodies. Each reference belongs to exactly one removed evidence identifier;
/// accumulating its count still yields one entry per opposite endpoint.
pub(super) fn removed_endpoints(
    tx: &Transaction<'_>,
    scope_id: &str,
    owner: Uuid,
    removed: &BTreeSet<Uuid>,
) -> KbResult<BTreeMap<Uuid, u64>> {
    let ids = removed.iter().map(Uuid::to_string).collect::<Vec<_>>();
    let mut affected = BTreeMap::<Uuid, u64>::new();
    for batch in ids.chunks(128) {
        let placeholders = (3..3 + batch.len())
            .map(|n| format!("?{n}"))
            .collect::<Vec<_>>()
            .join(",");
        let sql=format!("SELECT CASE WHEN r.from_item_id=?2 THEN r.to_item_id ELSE r.from_item_id END AS endpoint,COUNT(*)
            FROM kb_relation_evidence link
            JOIN kb_relations r ON r.id=link.relation_id
            JOIN kb_evidence e ON e.id=link.evidence_id
            WHERE r.scope_id=?1 AND e.scope_id=?1 AND e.item_id=?2
              AND (r.from_item_id=?2 OR r.to_item_id=?2)
              AND e.id IN ({placeholders})
            GROUP BY endpoint HAVING endpoint<>?2 ORDER BY endpoint");
        let mut params = vec![scope_id.to_owned(), owner.to_string()];
        params.extend(batch.iter().cloned());
        let mut statement = tx.prepare(&sql).map_err(storage_error)?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(params), |row| {
                Ok((uuid_column(row, 0)?, row.get::<_, u64>(1)?))
            })
            .map_err(storage_error)?;
        for row in rows {
            let (endpoint, count) = row.map_err(storage_error)?;
            let total = affected.entry(endpoint).or_default();
            *total = total.checked_add(count).ok_or_else(internal)?;
        }
    }
    Ok(affected)
}

pub(super) fn change(owner: Uuid, references: u64) -> Value {
    json!({"source_item_id":owner,"removed_references":references})
}
