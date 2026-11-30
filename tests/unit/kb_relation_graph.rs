use super::*;
fn setup() -> (Fixture, Uuid, Uuid) {
    let f = fixture();
    let (category, _) = f.category("Topology", None);
    let (root, _) = f.item(category, "Root", "body", "active");
    (f, category, root)
}
fn edge(f: &Fixture, from: Uuid, to: Uuid, kind: &str, direction: &str) -> Uuid {
    relation_id(&add_relation(
        f,
        from,
        to,
        kind,
        direction,
        "process",
        "structure",
        0.5,
        &[],
    ))
}
fn graph(f: &Fixture, root: Uuid, extra: Value) -> Value {
    let mut args = json!({"item_id":root});
    args.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    f.ok("kb.relation.graph", args)
}
fn has_edge(graph: &Value, id: Uuid) -> bool {
    graph["edges"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["id"] == id.to_string())
}

#[test]
fn filtered_graph_selects_logical_direction_and_types_before_any_row_limit() {
    let (f, category, root) = setup();
    for i in 0..210 {
        let (item, _) = f.item(category, &format!("Incoming {i}"), "body", "active");
        edge(&f, item, root, "association", "forward");
    }
    let (out, _) = f.item(category, "Outgoing", "body", "draft");
    let chosen = edge(&f, root, out, "evolution", "forward");
    let first = graph(&f, root, json!({}));
    assert_eq!(first["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(first["examined_relations"], 1);
    assert_eq!(first["within_depth_complete"], true);
    assert!(has_edge(&first, chosen));
    let legacy = f.ok("kb.relation.list", json!({"item_id":root,"depth":1}));
    assert!(
        has_edge(&legacy, chosen),
        "legacy graph must also filter direction before its row limit"
    );
    assert_eq!(legacy["nodes"].as_array().unwrap().len(), 2);
    for i in 0..210 {
        let (item, _) = f.item(category, &format!("Excluded type {i}"), "body", "active");
        edge(&f, root, item, "association", "forward");
    }
    let selected = graph(&f, root, json!({"relation_types":["evolution"]}));
    assert_eq!(selected["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(selected["examined_relations"], 1);
    assert_eq!(selected["within_depth_complete"], true);
    assert!(has_edge(&selected, chosen));
    let (late, _) = f.item(category, "After excluded types", "body", "active");
    let after_exclusions = edge(&f, root, late, "dependency", "forward");
    let filtered = graph(&f, root, json!({"relation_types":["dependency"]}));
    assert_eq!(filtered["examined_relations"], 1);
    assert_eq!(filtered["within_depth_complete"], true);
    assert!(
        has_edge(&filtered, after_exclusions),
        "over 200 earlier eligible edges of other types cannot hide this one"
    );
    let reverse = edge(&f, out, root, "dependency", "reverse");
    let bidirectional = edge(&f, out, root, "composition", "bidirectional");
    let directions = graph(
        &f,
        root,
        json!({"relation_types":["dependency","composition"]}),
    );
    assert!(has_edge(&directions, reverse) && has_edge(&directions, bidirectional));
}

#[test]
fn filtered_graph_depth_boundary_cycles_and_empty_filter_are_explicit() {
    let (f, category, root) = setup();
    let (child, _) = f.item(category, "Child", "body", "active");
    let (grand, _) = f.item(category, "Grand", "body", "active");
    edge(&f, root, child, "association", "bidirectional");
    edge(&f, child, grand, "evolution", "forward");
    edge(&f, grand, root, "association", "forward");
    let shallow = graph(&f, root, json!({"depth":1}));
    assert_eq!(shallow["within_depth_complete"], true);
    assert_eq!(shallow["depth_boundary_nodes"], 1);
    let deep = graph(&f, root, json!({"depth":2}));
    assert_eq!(deep["nodes"].as_array().unwrap().len(), 3);
    assert_eq!(deep["edges"].as_array().unwrap().len(), 2);
    assert_eq!(
        deep["depth_boundary_nodes"], 1,
        "grand outgoing edge is outside depth-two expansion"
    );
    assert_eq!(deep["within_depth_complete"], true);
    let empty = graph(&f, root, json!({"relation_types":[]}));
    assert_eq!(empty["nodes"].as_array().unwrap().len(), 1);
    assert_eq!(empty["edges"], json!([]));
    assert_eq!(empty["depth_boundary_nodes"], 0);
    assert_eq!(empty["examined_relations"], 0);
    assert_eq!(
        graph(&f, root, json!({"depth":2})),
        deep,
        "same database has deterministic BFS order"
    );
}

#[test]
fn filtered_graph_node_limit_reports_actual_omissions_and_keeps_included_node_edges() {
    let (f, category, root) = setup();
    let mut ids = vec![];
    for i in 0..63 {
        let (item, _) = f.item(category, &format!("Node {i}"), "body", "active");
        ids.push(item);
        edge(&f, root, item, "association", "forward");
    }
    let exact = graph(&f, root, json!({"depth":2}));
    assert_eq!(exact["nodes"].as_array().unwrap().len(), 64);
    assert_eq!(exact["within_depth_complete"], true);
    let (extra, _) = f.item(category, "Overflow", "body", "active");
    edge(&f, root, extra, "association", "forward");
    let included = edge(&f, ids[0], ids[1], "association", "forward");
    let bounded = graph(&f, root, json!({"depth":2}));
    assert_eq!(bounded["truncation"]["node_limit"], true);
    assert_eq!(bounded["within_depth_complete"], false);
    assert!(has_edge(&bounded, included));
    let ids = bounded["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap())
        .collect::<std::collections::HashSet<_>>();
    for e in bounded["edges"].as_array().unwrap() {
        assert!(
            ids.contains(e["from_item_id"].as_str().unwrap())
                && ids.contains(e["to_item_id"].as_str().unwrap())
        );
    }
}

#[test]
fn filtered_graph_edge_limit_distinguishes_exactly_two_hundred_from_omission() {
    let (f, category, root) = setup();
    let mut nodes = vec![root];
    for i in 0..14 {
        let (id, _) = f.item(category, &format!("Dense {i}"), "body", "active");
        nodes.push(id);
        edge(&f, root, id, "association", "forward");
    }
    let mut count = 14;
    let mut extra = None;
    'rows: for &from in &nodes[1..] {
        for &to in &nodes {
            if from == to {
                continue;
            }
            if count == 200 {
                extra = Some((from, to));
                break 'rows;
            }
            edge(&f, from, to, "association", "forward");
            count += 1;
        }
    }
    assert_eq!(count, 200);
    let exact = graph(&f, root, json!({"depth":2}));
    assert_eq!(exact["edges"].as_array().unwrap().len(), 200);
    assert_eq!(exact["within_depth_complete"], true);
    let (from, to) = extra.unwrap();
    edge(&f, from, to, "association", "forward");
    let cut = graph(&f, root, json!({"depth":2}));
    assert_eq!(cut["edges"].as_array().unwrap().len(), 200);
    assert_eq!(cut["truncation"]["edge_limit"], true);
    assert_eq!(cut["within_depth_complete"], false);
    assert_eq!(cut["truncation"]["node_limit"], false);
}

#[test]
fn filtered_graph_work_budget_bounds_even_a_huge_eligible_frontier() {
    let (f, _category, root) = setup();
    // Bulk SQL belongs only to this isolated fixture. The topology has valid
    // identities/foreign keys; bypassing write/audit cost makes the read budget test focused.
    let mut db = rusqlite::Connection::open(f._root.path().join("data/storage.sqlite3")).unwrap();
    let tx = db.transaction().unwrap();
    for i in 0..4200 {
        let id = Uuid::new_v4();
        let relation = Uuid::new_v4();
        let stamp = format!("2026-11-09-{i:05}");
        tx.execute("INSERT INTO kb_items(id,scope_id,category_id,title,body,process,structure,relation_summary,confidence,status,revision,created_by,created_at,updated_at)
            SELECT ?1,scope_id,category_id,'bulk','body',process,structure,relation_summary,confidence,status,1,created_by,created_at,updated_at FROM kb_items WHERE id=?2",
            rusqlite::params![id.to_string(),root.to_string()]).unwrap();
        tx.execute("INSERT INTO kb_relations(id,scope_id,from_item_id,to_item_id,relation_type,direction,process_note,structure_note,confidence,created_at,updated_at)
            SELECT ?1,scope_id,id,?2,'association','forward','p','s',0.5,?3,?3 FROM kb_items WHERE id=?4",
            rusqlite::params![relation.to_string(),id.to_string(),stamp,root.to_string()]).unwrap();
    }
    tx.commit().unwrap();
    let result = graph(&f, root, json!({}));
    assert_eq!(result["examined_relations"], 4096);
    assert_eq!(result["truncation"]["work_limit"], true);
    assert_eq!(result["truncation"]["node_limit"], true);
    assert_eq!(result["within_depth_complete"], false);
    assert_eq!(result["nodes"].as_array().unwrap().len(), 64);
}

#[test]
fn filtered_graph_global_authority_and_archive_reads_do_not_write_audits() {
    let (f, _category, root) = setup();
    let before = f.ok("kb.audit.list", json!({}));
    let original = graph(&f, root, json!({}));
    assert_eq!(f.ok("kb.audit.list", json!({})), before);
    f.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true,"operation_id":Uuid::new_v4()}),
    );
    assert_eq!(graph(&f, root, json!({})), original);
    let args = json!({"scope":"global","item_id":root});
    assert_eq!(
        static_code(&f.err("kb.relation.graph", args.clone())),
        "kb_grant_denied"
    );
    f.ok("grant.grant", json!({"scopes":["write"]}));
    let grant = f.ok("grant.grant", json!({"scopes":["read"]}))["grants"][0]["grant_id"].clone();
    assert_eq!(
        static_code(&f.err("kb.relation.graph", args)),
        "kb_item_not_found"
    );
    let category = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Global graph"}),
    )["category"]["id"]
        .clone();
    let item = f.ok(
        "kb.item.create",
        json!({"scope":"global","category_id":category,"title":"Shared graph root","body":"body",
        "process":"p","structure":"s","relation_summary":"r","status":"active"}),
    )["item"]["id"]
        .clone();
    let params = json!({"scope":"global","item_id":item});
    for method in ["kb.relation.graph", "kb.relation.list"] {
        assert_eq!(f.ok(method, params.clone())["nodes"][0]["id"], item);
    }
    f.ok("grant.revoke", json!({"grant_id":grant}));
    for method in ["kb.relation.graph", "kb.relation.list"] {
        assert_eq!(
            static_code(&f.err(method, params.clone())),
            "kb_grant_denied"
        );
    }
}

#[test]
fn filtered_graph_rejects_unknown_duplicate_and_out_of_range_arguments() {
    let (f, _category, root) = setup();
    for extra in [
        json!({"depth":0}),
        json!({"depth":3}),
        json!({"depth":255}),
        json!({"item_id":Uuid::nil()}),
        json!({"relation_types":["association","association"]}),
        json!({"relation_types":["unknown"]}),
        json!({"workspace_id":Uuid::new_v4()}),
    ] {
        let mut args = json!({"item_id":root});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        assert!(f.call("kb.relation.graph", args).is_err());
    }
    assert!(!CAPABILITIES.contains(&GRAPH_CAPABILITY));
}

#[test]
fn filtered_graph_reopens_consistently_without_selecting_a_foreign_workspace_or_restoring_authority()
 {
    let (f, category, root) = setup();
    let (other, _) = f.item(category, "Other", "body", "active");
    edge(&f, root, other, "association", "bidirectional");
    let first = graph(&f, root, json!({"depth":2}));
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let Fixture {
        _root,
        storage,
        service,
        workspace,
        protected_roots,
    } = f;
    drop(service);
    drop(storage);
    let data = _root.path().join("data");
    let open = |path: &std::path::Path| {
        KbService::new(
            Arc::new(Mutex::new(Storage::open(&data, path).unwrap())),
            path,
            KbLimits::default(),
            protected_roots.clone(),
        )
        .unwrap()
    };
    let reopened = open(&workspace);
    assert_eq!(
        reopened
            .handle(
                "kb.relation.graph",
                json!({"item_id":root,"depth":2}),
                SUBJECT
            )
            .unwrap(),
        first
    );
    assert_eq!(
        static_code(
            &reopened
                .handle(
                    "kb.relation.graph",
                    json!({"scope":"global","item_id":root}),
                    SUBJECT
                )
                .unwrap_err()
        ),
        "kb_grant_denied"
    );
    drop(reopened);
    let second = _root.path().join("second-workspace");
    fs::create_dir(&second).unwrap();
    fs::set_permissions(&second, fs::Permissions::from_mode(0o700)).unwrap();
    let foreign = open(&second);
    for method in ["kb.relation.graph", "kb.relation.list"] {
        assert_eq!(
            foreign
                .handle(method, json!({"item_id":root,"depth":2}), SUBJECT)
                .unwrap_err()
                .code,
            crate::wire::NOT_FOUND
        );
    }
}

#[test]
fn filtered_graph_topology_omits_bodies_notes_and_evidence_payloads() {
    let (f, category, root) = setup();
    let (other, _) = f.item(category, "Other", &"private body".repeat(6000), "active");
    add_relation(
        &f,
        root,
        other,
        "association",
        "forward",
        &"private process".repeat(6000),
        &"private structure".repeat(6000),
        0.5,
        &[],
    );
    let result = graph(&f, root, json!({}));
    let encoded = serde_json::to_string(&result).unwrap();
    assert_eq!(result["projection"], "topology");
    assert!(encoded.len() < 3000);
    assert!(
        !encoded.contains("private body")
            && !encoded.contains("private process")
            && !encoded.contains("private structure")
    );
}
