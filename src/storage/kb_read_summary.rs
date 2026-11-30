//! Bounded read projections share the caller's read transaction and scope.
use super::*;
use crate::kb::{
    KbRelationSummary, KbSearchRelations, KbTextSummary, KbThreeElementsSummary,
    SEARCH_RELATION_LIMIT,
};

// Both endpoints must still be active in this scope. Search never introduces
// draft/deprecated identities through a related item, including in its count.
const RELATION_FILTER: &str = "r.scope_id=?1 AND (r.from_item_id=?2 OR r.to_item_id=?2)
 AND EXISTS(SELECT 1 FROM kb_items f WHERE f.scope_id=r.scope_id AND f.id=r.from_item_id AND f.status='active' AND f.archived=0)
 AND EXISTS(SELECT 1 FROM kb_items t WHERE t.scope_id=r.scope_id AND t.id=r.to_item_id AND t.status='active' AND t.archived=0)";

pub(super) fn relations(
    conn: &Connection,
    scope_id: &str,
    item_id: Uuid,
) -> KbResult<KbSearchRelations> {
    let total: u64 = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM kb_relations r WHERE {RELATION_FILTER}"),
            params![scope_id, item_id.to_string()],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    let mut statement = conn
        .prepare(&format!(
            "SELECT r.id,r.from_item_id,r.to_item_id,r.relation_type,r.direction,r.confidence
        FROM kb_relations r WHERE {RELATION_FILTER} ORDER BY r.created_at,r.id LIMIT ?3"
        ))
        .map_err(storage_error)?;
    let items = statement
        .query_map(
            params![scope_id, item_id.to_string(), SEARCH_RELATION_LIMIT as i64],
            |row| {
                Ok(KbRelationSummary {
                    id: uuid_column(row, 0)?,
                    from_item_id: uuid_column(row, 1)?,
                    to_item_id: uuid_column(row, 2)?,
                    relation_type: relation_type(&row.get::<_, String>(3)?),
                    direction: direction(&row.get::<_, String>(4)?),
                    confidence: row.get(5)?,
                })
            },
        )
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    Ok(KbSearchRelations {
        active_endpoints_only: true,
        total,
        limit: SEARCH_RELATION_LIMIT,
        omitted: total.saturating_sub(items.len() as u64),
        items,
    })
}

pub(super) fn three_elements(
    conn: &Connection,
    scope_id: &str,
    id: Uuid,
) -> KbResult<KbThreeElementsSummary> {
    // BLOB slicing/length preserve embedded NULs and avoid loading full fields.
    // The only possible UTF-8 split is at the end of the 128-byte prefix.
    conn.query_row(
        "SELECT substr(CAST(process AS BLOB),1,128),length(CAST(process AS BLOB)),
        substr(CAST(structure AS BLOB),1,128),length(CAST(structure AS BLOB)),
        substr(CAST(relation_summary AS BLOB),1,128),length(CAST(relation_summary AS BLOB))
        FROM kb_items WHERE scope_id=?1 AND id=?2",
        params![scope_id, id.to_string()],
        |row| {
            Ok(KbThreeElementsSummary {
                process: KbTextSummary::from_bytes(&row.get::<_, Vec<u8>>(0)?, row.get(1)?),
                structure: KbTextSummary::from_bytes(&row.get::<_, Vec<u8>>(2)?, row.get(3)?),
                relation_summary: KbTextSummary::from_bytes(
                    &row.get::<_, Vec<u8>>(4)?,
                    row.get(5)?,
                ),
            })
        },
    )
    .map_err(storage_error)
}
