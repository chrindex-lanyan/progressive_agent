//! One read transaction for a filtered, bounded graph topology.
use super::*;
use crate::kb::{GRAPH_TYPES, RelationGraphArgs};
const WORK_LIMIT: usize = 4096;
const RESPONSE_LIMIT: usize = 512 * 1024;
const FILTER: &str = "scope_id=?1
 AND ((from_item_id=?2 AND direction IN ('forward','bidirectional'))
   OR (to_item_id=?2 AND direction IN ('reverse','bidirectional')))
 AND ((?3 AND relation_type='causal') OR (?4 AND relation_type='composition')
   OR (?5 AND relation_type='dependency') OR (?6 AND relation_type='association')
   OR (?7 AND relation_type='evolution'))
 AND EXISTS(SELECT 1 FROM kb_items f WHERE f.scope_id=?1 AND f.id=from_item_id AND f.archived=0)
 AND EXISTS(SELECT 1 FROM kb_items t WHERE t.scope_id=?1 AND t.id=to_item_id AND t.archived=0)";

#[derive(Serialize)]
struct Edge {
    id: Uuid,
    from_item_id: Uuid,
    to_item_id: Uuid,
    relation_type: KbRelationType,
    direction: KbDirection,
    confidence: f64,
}
fn filter_params(scope: &str, item: Uuid, types: &[KbRelationType]) -> Vec<SqlValue> {
    let mut values = vec![
        SqlValue::Text(scope.to_owned()),
        SqlValue::Text(item.to_string()),
    ];
    values.extend(
        GRAPH_TYPES
            .iter()
            .map(|kind| SqlValue::Integer(i64::from(types.contains(kind)))),
    );
    values
}
fn node(conn: &Connection, scope: KbScope, scope_id: &str, id: Uuid) -> KbResult<Value> {
    let mut value: Value = conn.query_row("SELECT id,title,status,confidence,revision FROM kb_items WHERE scope_id=?1 AND id=?2 AND archived=0",
        params![scope_id,id.to_string()],|row|Ok(json!({"id":uuid_column(row,0)?,"title":row.get::<_,String>(1)?,
            "status":row.get::<_,String>(2)?,"confidence":row.get::<_,f64>(3)?,"revision":row.get::<_,u64>(4)?})))
        .optional().map_err(storage_error)?.ok_or_else(||not_found(scope,"item_id","kb_item_not_found","graph item not found"))?;
    value["three_elements"] =
        serde_json::to_value(read_summary::three_elements(conn, scope_id, id)?)
            .map_err(storage_error)?;
    Ok(value)
}
fn candidates(
    conn: &Connection,
    scope_id: &str,
    current: Uuid,
    types: &[KbRelationType],
    limit: usize,
) -> KbResult<Vec<Edge>> {
    let mut statement = conn
        .prepare(&format!(
            "SELECT id,from_item_id,to_item_id,relation_type,direction,confidence
        FROM kb_relations WHERE {FILTER} ORDER BY created_at,id LIMIT ?8"
        ))
        .map_err(storage_error)?;
    let mut values = filter_params(scope_id, current, types);
    values.push(SqlValue::Integer(limit as i64));
    statement
        .query_map(params_from_iter(values), |row| {
            Ok(Edge {
                id: uuid_column(row, 0)?,
                from_item_id: uuid_column(row, 1)?,
                to_item_id: uuid_column(row, 2)?,
                relation_type: relation_type(&row.get::<_, String>(3)?),
                direction: direction(&row.get::<_, String>(4)?),
                confidence: row.get(5)?,
            })
        })
        .map_err(storage_error)?
        .collect::<rusqlite::Result<_>>()
        .map_err(storage_error)
}
fn boundary(
    conn: &Connection,
    scope_id: &str,
    current: Uuid,
    types: &[KbRelationType],
    edges: &[Edge],
) -> KbResult<bool> {
    let mut values = filter_params(scope_id, current, types);
    let excluded = if edges.is_empty() {
        String::new()
    } else {
        let placeholders = (8..8 + edges.len())
            .map(|n| format!("?{n}"))
            .collect::<Vec<_>>()
            .join(",");
        values.extend(edges.iter().map(|edge| SqlValue::Text(edge.id.to_string())));
        format!(" AND id NOT IN ({placeholders})")
    };
    conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM kb_relations WHERE {FILTER}{excluded})"),
        params_from_iter(values),
        |row| row.get(0),
    )
    .map_err(storage_error)
}
impl Storage {
    pub(crate) fn kb_filtered_relation_graph(&self, args: RelationGraphArgs) -> KbResult<Value> {
        self.check_healthy()?;
        args.validate()?;
        let scope = args.scope;
        let scope_id = self.kb_scope_id(scope)?.to_string();
        let tx = self.db.unchecked_transaction().map_err(storage_error)?;
        let types = GRAPH_TYPES
            .into_iter()
            .filter(|kind| args.relation_types.contains(kind))
            .collect::<Vec<_>>();
        let mut nodes = vec![node(&tx, scope, &scope_id, args.item_id)?];
        let mut edges = Vec::new();
        let mut edge_ids = HashSet::new();
        let mut visited = HashSet::from([args.item_id]);
        let mut frontier = VecDeque::from([(args.item_id, 0_u8)]);
        let mut leaves = Vec::new();
        let mut examined = 0_usize;
        let (mut node_limit, mut edge_limit, mut work_limit) = (false, false, false);
        while let Some((current, depth)) = frontier.pop_front() {
            if depth == args.depth {
                leaves.push(current);
                continue;
            }
            let remaining = WORK_LIMIT - examined;
            let rows = candidates(&tx, &scope_id, current, &types, remaining + 1)?;
            if rows.len() > remaining {
                work_limit = true;
            }
            for edge in rows.into_iter().take(remaining) {
                examined += 1;
                if edge_ids.contains(&edge.id) {
                    continue;
                }
                if edges.len() == MAX_TRAVERSAL_EDGES {
                    edge_limit = true;
                    continue;
                }
                // SQL selects only logical outgoing or bidirectional relations.
                let neighbor = if edge.from_item_id == current {
                    edge.to_item_id
                } else {
                    edge.from_item_id
                };
                if !visited.contains(&neighbor) {
                    if nodes.len() == MAX_TRAVERSAL_NODES {
                        node_limit = true;
                        continue;
                    }
                    nodes.push(node(&tx, scope, &scope_id, neighbor)?);
                    visited.insert(neighbor);
                    frontier.push_back((neighbor, depth + 1));
                }
                edge_ids.insert(edge.id);
                edges.push(edge);
            }
        }
        let mut depth_boundary_nodes = 0_usize;
        for leaf in leaves {
            if boundary(&tx, &scope_id, leaf, &types, &edges)? {
                depth_boundary_nodes += 1;
            }
        }
        let truncated = node_limit || edge_limit || work_limit;
        let response = json!({"scope":scope.as_str(),"item_id":args.item_id,"depth":args.depth,"relation_types":types,
            "projection":"topology","consistency":"read_transaction","nodes":nodes,"edges":edges,
            "limits":{"nodes":MAX_TRAVERSAL_NODES,"edges":MAX_TRAVERSAL_EDGES,"examined_relations":WORK_LIMIT},
            "examined_relations":examined,"within_depth_complete":!truncated,
            "truncation":{"node_limit":node_limit,"edge_limit":edge_limit,"work_limit":work_limit},
            "depth_boundary_nodes":depth_boundary_nodes});
        tx.commit().map_err(storage_error)?;
        if serde_json::to_vec(&response).map_err(storage_error)?.len() > RESPONSE_LIMIT {
            return Err(conflict(
                scope,
                "graph",
                "kb_graph_response_too_large",
                "graph topology exceeds response byte budget",
            ));
        }
        Ok(response)
    }
}
