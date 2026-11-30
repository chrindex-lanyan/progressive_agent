use super::*;

fn relation(f: &Fixture, from: Uuid, to: Uuid, kind: &str, direction: &str) -> Value {
    f.ok(
        "kb.relation.create",
        json!({"scope":"workspace", "from_item_id":from, "to_item_id":to,
        "relation_type":kind,"direction":direction,"process_note":"private relationship process",
        "structure_note":"private relationship structure","confidence":0.6}),
    )["relation"]
        .clone()
}

#[test]
fn read_summaries_search_preserves_filters_revision_and_active_endpoint_relation_counts() {
    let f = fixture();
    let (category, _) = f.category("Read summaries", None);
    let (other_category, _) = f.category("Other", None);
    let (item, _) = f.item(category, "系统知识", "智能体系统知识库", "active");
    let (tag, _) = f.tag("selected");
    let mut endpoints = Vec::new();
    for n in 0..4 {
        endpoints.push(
            f.item(
                other_category,
                &format!("Endpoint {n}"),
                "unrelated",
                "active",
            )
            .0,
        );
    }
    let (draft, _) = f.item(other_category, "draft", "hidden", "draft");
    let mut eligible = [
        relation(&f, item, endpoints[0], "association", "forward"),
        relation(&f, endpoints[1], item, "causal", "forward"),
        relation(&f, item, endpoints[2], "composition", "reverse"),
        relation(&f, item, endpoints[3], "dependency", "bidirectional"),
    ];
    relation(&f, item, draft, "association", "forward");
    let original = f.ok("kb.item.get", json!({"id":item}))["item"].clone();
    let process = "过程🙂\0".repeat(40);
    let structure = "<script>literal()</script>结构";
    let updated = f.ok(
        "kb.item.update",
        json!({"id":item,"expected_revision":original["revision"],
        "tags":[tag],"process":process,"structure":structure}),
    )["item"]
        .clone();
    let before = f.ok("kb.observe.summary", json!({}));
    for query in ["智能", "智能体"] {
        let result = f.ok(
            "kb.search",
            json!({"query":query,"category_id":category,"tag_ids":[tag],"limit":1}),
        );
        assert_eq!(result["total"], 1);
        let hit = &result["hits"][0];
        assert_eq!(hit["id"], json!(item));
        assert_eq!(hit["revision"], updated["revision"]);
        assert_eq!(
            hit["three_elements"]["structure"],
            json!({"text":structure,"bytes":structure.len(),"truncated":false})
        );
        let summary = &hit["three_elements"]["process"];
        let prefix = summary["text"].as_str().unwrap();
        assert!(process.starts_with(prefix) && prefix.len() <= 128 && prefix.contains('\0'));
        assert_eq!(summary["bytes"], process.len());
        assert_eq!(summary["truncated"], true);
        let relations = &hit["relations"];
        assert_eq!(relations["total"], 4);
        assert_eq!(relations["omitted"], 1);
        assert_eq!(relations["active_endpoints_only"], true);
        let ids: Vec<_> = relations["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].clone())
            .collect();
        eligible.sort_by(|a, b| {
            a["created_at"]
                .as_str()
                .cmp(&b["created_at"].as_str())
                .then(a["id"].as_str().cmp(&b["id"].as_str()))
        });
        assert_eq!(
            ids,
            eligible[..3]
                .iter()
                .map(|r| r["id"].clone())
                .collect::<Vec<_>>()
        );
        let encoded = serde_json::to_string(hit).unwrap();
        assert!(!encoded.contains("private relationship") && !encoded.contains(&draft.to_string()));
    }
    assert_eq!(
        f.ok("kb.search", json!({"query":"智能","offset":1,"limit":1}))["hits"],
        json!([])
    );
    assert_eq!(
        f.ok(
            "kb.search",
            json!({"query":"智能","category_id":other_category})
        )["total"],
        0
    );
    assert_eq!(
        f.ok("kb.observe.summary", json!({})),
        before,
        "read summaries must not write data/audit"
    );
    let model = f
        .service
        .model_search(Uuid::new_v4(), json!({"query":"智能"}))
        .unwrap();
    assert_eq!(
        model["hits"][0]["three_elements"],
        f.ok("kb.search", json!({"query":"智能"}))["hits"][0]["three_elements"]
    );
    assert_eq!(model["hits"][0]["relations"]["total"], 4);
}

#[test]
fn read_summaries_model_search_bounds_json_escaping_without_dropping_hits_or_omissions() {
    let f = fixture();
    let (category, _) = f.category("Escaped summaries", None);
    let process = "\u{1}".repeat(512) + "末尾";
    let mut ids = BTreeSet::new();
    for n in 0..10 {
        let item=f.ok("kb.item.create",json!({"category_id":category,"title":format!("{}-{n}","\u{2}".repeat(300)),
            "body":"\u{3}".repeat(300),"process":process,"structure":process,"relation_summary":process,"status":"active"}))["item"].clone();
        ids.insert(item["id"].as_str().unwrap().to_owned());
    }
    let ordered = ids
        .iter()
        .map(|id| id.parse::<Uuid>().unwrap())
        .collect::<Vec<_>>();
    for (from, to) in ordered.iter().zip(ordered.iter().cycle().skip(1)) {
        relation(&f, *from, *to, "association", "forward");
    }
    let result = f
        .service
        .model_search(Uuid::new_v4(), json!({"limit":10}))
        .unwrap();
    assert!(serde_json::to_vec(&result).unwrap().len() <= 32 * 1024);
    assert_eq!(result["total"], 10);
    assert_eq!(result["offset"], 0);
    assert_eq!(result["limit"], 10);
    let hits = result["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 10);
    assert_eq!(
        hits.iter()
            .map(|h| h["id"].as_str().unwrap().to_owned())
            .collect::<BTreeSet<_>>(),
        ids
    );
    for hit in hits {
        for field in ["process", "structure", "relation_summary"] {
            let summary = &hit["three_elements"][field];
            assert_eq!(summary["bytes"], process.len());
            assert_eq!(summary["truncated"], true);
            assert!(process.starts_with(summary["text"].as_str().unwrap()));
        }
        let relations = &hit["relations"];
        assert_eq!(relations["total"], 2);
        assert_eq!(
            relations["omitted"].as_u64().unwrap()
                + relations["items"].as_array().unwrap().len() as u64,
            2
        );
    }
    assert!(
        hits.iter()
            .any(|hit| hit["relations"]["omitted"].as_u64().unwrap() > 0),
        "the escaping stress case must exercise relation-sample reduction"
    );
}

#[test]
fn read_summaries_graphs_keep_unicode_prefix_and_type_depth_boundaries_without_extra_relations() {
    let f = fixture();
    let (category, _) = f.category("Summary graph", None);
    let (root, _) = f.item(category, "root", "body", "active");
    let (other, _) = f.item(category, "other", "body", "active");
    let (hidden, _) = f.item(category, "excluded by type", "body", "active");
    let source = "中\0🙂".repeat(100);
    let original = f.ok("kb.item.get", json!({"id":root}))["item"].clone();
    f.ok("kb.item.update",json!({"id":root,"expected_revision":original["revision"],"process":source,"structure":source,"relation_summary":source}));
    let selected = relation(&f, root, other, "association", "forward");
    relation(&f, root, hidden, "causal", "forward");
    relation(&f, other, root, "association", "forward");
    for method in ["kb.relation.graph", "kb.relation.list"] {
        let mut params = json!({"item_id":root,"depth":2});
        if method.ends_with("graph") {
            params["relation_types"] = json!(["association"]);
        }
        let graph = f.ok(method, params);
        let node = graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["id"] == json!(root))
            .unwrap();
        for field in ["process", "structure", "relation_summary"] {
            let summary = &node["three_elements"][field];
            let prefix = summary["text"].as_str().unwrap();
            assert!(prefix.len() <= 128 && prefix.contains('\0') && source.starts_with(prefix));
            assert_eq!(summary["bytes"], source.len());
            assert_eq!(summary["truncated"], true);
        }
        assert!(
            node.get("relations").is_none(),
            "node summaries must not introduce unfiltered edge samples"
        );
        if method.ends_with("graph") {
            assert_eq!(graph["nodes"].as_array().unwrap().len(), 2);
            assert!(
                graph["edges"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["id"] == selected["id"])
            );
            assert_eq!(graph["within_depth_complete"], true);
            assert!(
                !serde_json::to_string(&graph)
                    .unwrap()
                    .contains(&hidden.to_string())
            );
        }
    }
}
