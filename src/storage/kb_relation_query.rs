//! Read transactions pin each page; an append-only audit stamp binds pages.
use super::*;
use crate::kb::{RelationFilterDirection, RelationQueryArgs};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

const MAX_SNAPSHOT_BYTES: usize = 2048;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    version: u32,
    workspace: Uuid,
    scope: Uuid,
    item: Uuid,
    relation_type: Option<KbRelationType>,
    direction: RelationFilterDirection,
    limit: usize,
    // Every production KB write appends an audit in the same transaction;
    // audit rows are not pruned. Include the UUID so a replaced/recovered head
    // cannot alias a reused rowid. Clock order is deliberately not used.
    audit: Option<(i64, Uuid, String)>,
    item_revision: i64,
    workspace_revision: i64,
    workspace_lifecycle: String,
    scope_archived: bool,
}

fn invalid_snapshot(scope: KbScope) -> RpcError {
    invalid(
        scope,
        "snapshot",
        "kb_relation_snapshot_invalid",
        "invalid relation query snapshot or binding",
    )
}

impl Storage {
    pub(crate) fn kb_relation_query(&self, args: RelationQueryArgs) -> KbResult<Value> {
        self.check_healthy()?;
        let scope = args.scope;
        let (offset, limit) = args.page()?;
        if args.item_id.is_nil() {
            return Err(invalid(
                scope,
                "item_id",
                "kb_item_id_invalid",
                "item id must not be nil",
            ));
        }
        let prior: Option<Snapshot> = args
            .snapshot
            .as_deref()
            .map(|encoded| {
                if encoded.is_empty() || encoded.len() > MAX_SNAPSHOT_BYTES {
                    return Err(invalid_snapshot(scope));
                }
                let bytes = URL_SAFE_NO_PAD
                    .decode(encoded)
                    .map_err(|_| invalid_snapshot(scope))?;
                serde_json::from_slice(&bytes).map_err(|_| invalid_snapshot(scope))
            })
            .transpose()?;
        if offset != 0 && prior.is_none() {
            return Err(invalid_snapshot(scope));
        }
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let scope_id = self.kb_scope_id(scope)?;
        let scope_text = scope_id.to_string();
        let item = require_item(&tx, &scope_text, args.item_id, scope)?;
        let audit = tx.query_row(
            "SELECT rowid,id,digest FROM kb_audits WHERE scope_id=?1 ORDER BY rowid DESC LIMIT 1",
            [&scope_text], |row| Ok((row.get(0)?, uuid_column(row, 1)?, row.get(2)?)),
        ).optional().map_err(storage_error)?;
        let (workspace_revision, workspace_lifecycle) = tx
            .query_row(
                "SELECT revision,lifecycle FROM workspaces WHERE id=?1",
                [self.workspace_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(storage_error)?;
        let current = Snapshot {
            version: 1,
            workspace: self.workspace_id,
            scope: scope_id,
            item: args.item_id,
            relation_type: args.relation_type,
            direction: args.direction,
            limit,
            audit,
            item_revision: item.revision,
            workspace_revision,
            workspace_lifecycle,
            scope_archived: self.kb_scope_archived(scope)?,
        };
        if let Some(prior) = prior {
            if prior.version != current.version
                || prior.workspace != current.workspace
                || prior.scope != current.scope
                || prior.item != current.item
                || prior.relation_type != current.relation_type
                || prior.direction != current.direction
                || prior.limit != current.limit
            {
                return Err(invalid_snapshot(scope));
            }
            if prior != current {
                return Err(conflict(
                    scope,
                    "snapshot",
                    "kb_relation_snapshot_changed",
                    "knowledge base changed; restart the relation query",
                ));
            }
        }
        let direction = match args.direction {
            RelationFilterDirection::All => "1",
            RelationFilterDirection::Incoming => {
                "(direction='bidirectional' OR (from_item_id=?2 AND direction='reverse') OR (to_item_id=?2 AND direction='forward'))"
            }
            RelationFilterDirection::Outgoing => {
                "(direction='bidirectional' OR (from_item_id=?2 AND direction='forward') OR (to_item_id=?2 AND direction='reverse'))"
            }
            RelationFilterDirection::Bidirectional => "direction='bidirectional'",
        };
        let filter = format!(
            "scope_id=?1 AND (from_item_id=?2 OR to_item_id=?2) AND (?3 IS NULL OR relation_type=?3) AND ({direction})"
        );
        let item_text = args.item_id.to_string();
        let kind = args.relation_type.map(KbRelationType::as_str);
        let total: u64 = tx
            .query_row(
                &format!("SELECT COUNT(*) FROM kb_relations WHERE {filter}"),
                params![scope_text, item_text, kind],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        let mut relations = {
            let mut statement = tx.prepare(&format!(
                "SELECT id,from_item_id,to_item_id,relation_type,direction,process_note,structure_note,confidence,created_at,updated_at
                 FROM kb_relations WHERE {filter} ORDER BY created_at,id LIMIT ?4 OFFSET ?5"
            )).map_err(storage_error)?;
            statement
                .query_map(
                    params![scope_text, item_text, kind, limit as i64, offset as i64],
                    relation_row,
                )
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?
        };
        let ids = relations
            .iter()
            .map(|relation| relation.id)
            .collect::<Vec<_>>();
        let evidence = relation_evidence_batch(&tx, &ids)?;
        for relation in &mut relations {
            relation.evidence_ids = evidence.get(&relation.id).cloned().unwrap_or_default();
        }
        let snapshot = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&current).map_err(storage_error)?);
        if snapshot.len() > MAX_SNAPSHOT_BYTES {
            return Err(internal());
        }
        tx.commit().map_err(storage_error)?;
        Ok(
            json!({"scope":scope.as_str(),"item_id":args.item_id,"relation_type":args.relation_type,
            "direction":args.direction,"offset":offset,"limit":limit,"total":total,
            "relations":relations,"snapshot":snapshot,"consistency":"scope_revision"}),
        )
    }
}
