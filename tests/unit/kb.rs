#[path = "kb_evidence_endpoints.rs"]
mod evidence_endpoint_tests;
#[path = "kb_item_delete.rs"]
mod item_delete_tests;
use super::*;
#[path = "kb_merge_candidate_apply.rs"]
mod merge_candidate_apply_tests;
#[path = "kb_merge_candidate_content.rs"]
mod merge_candidate_content_tests;
#[path = "kb_merge_candidate_plan.rs"]
mod merge_candidate_plan_tests;
#[path = "kb_merge_candidate_review.rs"]
mod merge_candidate_review_tests;
#[path = "kb_merge_candidates.rs"]
mod merge_candidate_tests;
#[path = "kb_merge_mapping.rs"]
mod merge_mapping_tests;
#[path = "kb_merge_source.rs"]
mod merge_source_tests;
#[path = "kb_model_collections.rs"]
mod model_collection_tests;
#[path = "kb_model_delete.rs"]
mod model_delete_tests;
#[path = "kb_model_global.rs"]
mod model_global_tests;
#[path = "kb_model_new.rs"]
mod model_new_tests;
#[path = "kb_read_summary.rs"]
mod read_summary_tests;
#[path = "kb_relation_graph.rs"]
mod relation_graph_tests;
#[path = "kb_relation_query.rs"]
mod relation_query_tests;
#[path = "kb_revision_detail.rs"]
mod revision_detail_tests;
#[path = "kb_revision_query.rs"]
mod revision_query_tests;
use crate::storage::Storage;
use crate::wire::RpcError;
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const SUBJECT: &str = "test-client";

struct Fixture {
    _root: tempfile::TempDir,
    storage: Arc<Mutex<Storage>>,
    service: KbService,
    workspace: PathBuf,
    protected_roots: Vec<PathBuf>,
}

impl Fixture {
    fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.service.handle(method, params, SUBJECT)
    }

    fn ok(&self, method: &str, params: Value) -> Value {
        self.call(method, params)
            .unwrap_or_else(|error| panic!("{method} failed: {error:?}"))
    }

    fn err(&self, method: &str, params: Value) -> RpcError {
        self.call(method, params)
            .expect_err("expected kb call to fail")
    }

    fn category(&self, name: &str, parent: Option<Uuid>) -> (Uuid, u64) {
        let value = self.ok(
            "kb.category.create",
            json!({"scope": "workspace", "name": name, "parent_id": parent}),
        );
        (
            value["category"]["id"].as_str().unwrap().parse().unwrap(),
            value["category"]["revision"].as_u64().unwrap(),
        )
    }

    fn tag(&self, name: &str) -> (Uuid, u64) {
        let value = self.ok("kb.tag.create", json!({"scope": "workspace", "name": name}));
        (
            value["tag"]["id"].as_str().unwrap().parse().unwrap(),
            value["tag"]["revision"].as_u64().unwrap(),
        )
    }

    fn item(&self, category: Uuid, title: &str, body: &str, status: &str) -> (Uuid, u64) {
        let value = self.ok(
            "kb.item.create",
            json!({
                "scope": "workspace",
                "category_id": category,
                "title": title,
                "body": body,
                "process": "source and steps",
                "structure": "parts and hierarchy",
                "relation_summary": "links to other knowledge",
                "confidence": 0.5,
                "status": status,
            }),
        );
        (
            value["item"]["id"].as_str().unwrap().parse().unwrap(),
            value["item"]["revision"].as_u64().unwrap(),
        )
    }
}

fn fixture_with(limits: KbLimits) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    fs::create_dir(&data).unwrap();
    fs::create_dir(&workspace).unwrap();
    for path in [&data, &workspace] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let protected_workspace_data = workspace.join(".progressive-agent");
    fs::create_dir(&protected_workspace_data).unwrap();
    fs::set_permissions(&protected_workspace_data, fs::Permissions::from_mode(0o700)).unwrap();
    let protected_roots = vec![data.clone(), protected_workspace_data];
    let store = Storage::open(&data, &workspace).unwrap();
    let storage = Arc::new(Mutex::new(store));
    let service =
        KbService::new(storage.clone(), &workspace, limits, protected_roots.clone()).unwrap();
    Fixture {
        _root: root,
        storage,
        service,
        workspace: fs::canonicalize(&workspace).unwrap(),
        protected_roots,
    }
}

fn fixture() -> Fixture {
    fixture_with(KbLimits::default())
}

fn static_code(error: &RpcError) -> String {
    error.data.as_ref().unwrap()["code"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn static_scope(error: &RpcError) -> String {
    error.data.as_ref().unwrap()["scope"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn schema_scopes_and_summary_are_idempotent() {
    let fixture = fixture();
    let summary = fixture.ok("kb.observe.summary", json!({"scope": "workspace"}));
    assert_eq!(summary["schema_version"], 6);
    assert_eq!(
        summary["proposal_candidate_fields"],
        json!(["evidence", "relations"])
    );
    assert_eq!(summary["scope"], "workspace");
    assert_eq!(summary["counts"]["items"], 0);
    assert_eq!(summary["limits"]["revision_retention"], 50);
    assert_eq!(summary["warnings"].as_array().unwrap().len(), 0);
    assert!(
        summary["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item == "kb.search")
    );

    // A second service over the same store must not create another scope row
    // or lose existing state.
    let second = KbService::new(
        fixture.storage.clone(),
        fixture.workspace.clone(),
        KbLimits::default(),
        fixture.protected_roots.clone(),
    )
    .unwrap();
    let global = second
        .handle("kb.observe.summary", json!({"scope": "workspace"}), SUBJECT)
        .unwrap();
    assert_eq!(global["counts"]["items"], 0);

    let invalid = fixture.err("kb.observe.summary", json!({"scope": "elsewhere"}));
    assert_eq!(static_code(&invalid), "kb_invalid_params");
}

#[test]
fn opening_prunes_active_kb_ledgers_and_preserves_archived_scopes() {
    let f = fixture();
    let db = rusqlite::Connection::open(f._root.path().join("data/storage.sqlite3")).unwrap();
    // Old stores can exceed today's bounds without making another KB write.
    db.execute_batch(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1026)
         INSERT INTO kb_audits(id,scope_id,action,actor,result_json,digest,created_at)
         SELECT printf('%s-%04d',kind,i),scope_id,'item.create','test','{}','d','2020-01-01'
         FROM kb_scopes CROSS JOIN n;
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<258)
         INSERT INTO kb_ops(operation_id,scope_id,kind,digest,result_json,created_at)
         SELECT printf('%s-%04d',kind,i),scope_id,'item.create','d','{}','2020-01-01'
         FROM kb_scopes CROSS JOIN n;
         UPDATE kb_scopes SET archived=1 WHERE kind='workspace';",
    )
    .unwrap();
    let counts = |kind: &str| -> (i64, i64) {
        db.query_row(
            "SELECT (SELECT count(*) FROM kb_audits a WHERE a.scope_id=s.scope_id),
                    (SELECT count(*) FROM kb_ops o WHERE o.scope_id=s.scope_id)
             FROM kb_scopes s WHERE s.kind=?1",
            [kind],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };
    let reopen = || {
        KbService::new(
            f.storage.clone(),
            &f.workspace,
            KbLimits::default(),
            f.protected_roots.clone(),
        )
        .unwrap()
    };
    reopen();
    assert_eq!(counts("workspace"), (1026, 258));
    assert_eq!(counts("global"), (1024, 256));
    db.execute("UPDATE kb_scopes SET archived=0 WHERE kind='workspace'", [])
        .unwrap();
    reopen();
    assert_eq!(counts("workspace"), (1024, 256));
}

#[test]
fn categories_enforce_depth_uniqueness_cycles_and_cas() {
    let fixture = fixture();
    let (root, root_revision) = fixture.category("Root", None);
    assert_eq!(root_revision, 1);
    let (middle, _) = fixture.category("Middle", Some(root));
    let (leaf, _) = fixture.category("Leaf", Some(middle));

    let too_deep = fixture.err(
        "kb.category.create",
        json!({"scope": "workspace", "name": "Too deep", "parent_id": leaf}),
    );
    assert_eq!(static_code(&too_deep), "kb_category_depth");

    let duplicate = fixture.err(
        "kb.category.create",
        json!({"scope": "workspace", "name": "root", "parent_id": null}),
    );
    assert_eq!(static_code(&duplicate), "kb_category_exists");
    assert_eq!(duplicate.code, crate::wire::CONFLICT);

    let cycle = fixture.err(
        "kb.category.move",
        json!({"scope": "workspace", "id": root, "parent_id": leaf, "expected_revision": 1}),
    );
    assert_eq!(static_code(&cycle), "kb_category_cycle");

    let stale = fixture.err(
        "kb.category.rename",
        json!({"scope": "workspace", "id": middle, "name": "Renamed", "expected_revision": 0}),
    );
    assert_eq!(stale.code, crate::wire::CONFLICT);
    assert_eq!(static_code(&stale), "kb_revision_mismatch");
    assert_eq!(stale.data.as_ref().unwrap()["current_revision"], 1);

    let renamed = fixture.ok(
        "kb.category.rename",
        json!({"scope": "workspace", "id": middle, "name": "Renamed", "expected_revision": 1}),
    );
    assert_eq!(renamed["category"]["revision"], 2);

    let (other, _) = fixture.category("Other", None);
    let moved = fixture.ok(
        "kb.category.move",
        json!({"scope": "workspace", "id": middle, "parent_id": other, "expected_revision": 2}),
    );
    assert_eq!(moved["category"]["revision"], 3);
    assert_eq!(moved["category"]["depth"], 2);
    let list = fixture.ok("kb.category.list", json!({"scope": "workspace"}));
    let leaf_view = list["categories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|category| category["id"] == json!(leaf))
        .unwrap();
    assert_eq!(leaf_view["depth"], 3);
    assert_eq!(leaf_view["parent_id"], json!(middle));
}

#[test]
fn tags_are_unique_case_insensitively_and_delete_detaches() {
    let fixture = fixture();
    let (category, _) = fixture.category("Root", None);
    let (tag, tag_revision) = fixture.tag("Alpha");
    assert_eq!(tag_revision, 1);

    let duplicate = fixture.err(
        "kb.tag.create",
        json!({"scope": "workspace", "name": "alpha"}),
    );
    assert_eq!(static_code(&duplicate), "kb_tag_exists");

    let renamed = fixture.ok(
        "kb.tag.rename",
        json!({"scope": "workspace", "id": tag, "name": "Beta", "expected_revision": 1}),
    );
    assert_eq!(renamed["tag"]["revision"], 2);

    let item = fixture.ok(
        "kb.item.create",
        json!({
            "scope": "workspace", "category_id": category, "title": "Tagged",
            "body": "body", "process": "p", "structure": "s", "relation_summary": "r",
            "confidence": 0.5, "status": "active", "tags": [tag],
        }),
    );
    let item_id = item["item"]["id"].as_str().unwrap();
    assert_eq!(item["item"]["tags"], json!(["Beta"]));

    let deleted = fixture.ok(
        "kb.tag.delete",
        json!({"scope": "workspace", "id": tag, "expected_revision": 2}),
    );
    assert_eq!(deleted["deleted"], true);
    let detail = fixture.ok("kb.item.get", json!({"scope": "workspace", "id": item_id}));
    assert_eq!(detail["item"]["tags"], json!([]));

    let gone = fixture.err(
        "kb.tag.delete",
        json!({"scope": "workspace", "id": tag, "expected_revision": 2}),
    );
    assert_eq!(gone.code, crate::wire::NOT_FOUND);
}

#[test]
fn items_require_three_elements_for_active_and_drafts_stay_out_of_search() {
    let fixture = fixture();
    let (category, _) = fixture.category("Root", None);

    let draft = fixture.ok(
        "kb.item.create",
        json!({
            "scope": "workspace", "category_id": category, "title": "alpha draft",
            "body": "智能体", "status": "draft",
        }),
    );
    assert_eq!(draft["item"]["status"], "draft");
    assert_eq!(draft["item"]["process"], "");
    let draft_id = draft["item"]["id"].as_str().unwrap();

    let invalid = fixture.err(
        "kb.item.create",
        json!({
            "scope": "workspace", "category_id": category, "title": "incomplete",
            "body": "body", "status": "active",
        }),
    );
    assert_eq!(invalid.code, -32602);
    assert_eq!(static_code(&invalid), "kb_three_elements_required");

    let active = fixture.ok(
        "kb.item.create",
        json!({
            "scope": "workspace", "category_id": category, "title": "系统知识",
            "body": "智能体系统知识库", "process": "来源与步骤", "structure": "组成与层级",
            "relation_summary": "与其他知识连接", "confidence": 0.7, "status": "active",
        }),
    );
    let active_id = active["item"]["id"].as_str().unwrap();
    assert_eq!(active["item"]["status"], "active");

    // less than 3 characters uses the LIKE fallback (trigram cannot match it).
    let short = fixture.ok("kb.search", json!({"scope": "workspace", "query": "智能"}));
    assert_eq!(
        short["total"], 1,
        "2-character query must use LIKE fallback"
    );
    assert_eq!(short["hits"][0]["id"], json!(active_id));

    let fts = fixture.ok(
        "kb.search",
        json!({"scope": "workspace", "query": "智能体"}),
    );
    assert_eq!(fts["total"], 1);
    assert!(!fts["hits"][0]["snippet"].as_str().unwrap().is_empty());

    let english = fixture.ok("kb.search", json!({"scope": "workspace", "query": "alpha"}));
    assert_eq!(english["total"], 0, "draft items must not enter search");

    let all = fixture.ok("kb.search", json!({"scope": "workspace", "query": ""}));
    assert_eq!(all["total"], 1);
    assert_eq!(all["hits"][0]["id"], json!(active_id));
    assert_ne!(all["hits"][0]["id"], json!(draft_id));

    let listed = fixture.ok("kb.item.list", json!({"scope": "workspace"}));
    assert_eq!(listed["total"], 2);
    let drafts = fixture.ok(
        "kb.item.list",
        json!({"scope": "workspace", "status": "draft"}),
    );
    assert_eq!(drafts["total"], 1);
    assert_eq!(drafts["items"][0]["id"], json!(draft_id));

    let missing = fixture.err(
        "kb.item.get",
        json!({"scope": "workspace", "id": Uuid::new_v4()}),
    );
    assert_eq!(missing.code, crate::wire::NOT_FOUND);
    assert_eq!(static_code(&missing), "kb_item_not_found");
}

#[test]
fn item_updates_use_cas_and_prune_revisions() {
    let fixture = fixture_with(KbLimits {
        revision_retention: 3,
        ..KbLimits::default()
    });
    let (category, _) = fixture.category("Root", None);
    let (item, revision) = fixture.item(category, "v1", "body", "active");
    assert_eq!(revision, 1);

    let updated = fixture.ok(
        "kb.item.update",
        json!({"scope": "workspace", "id": item, "expected_revision": 1, "title": "v2"}),
    );
    assert_eq!(updated["item"]["revision"], 2);
    assert_eq!(updated["item"]["title"], "v2");

    let stale = fixture.err(
        "kb.item.update",
        json!({"scope": "workspace", "id": item, "expected_revision": 1, "title": "stale"}),
    );
    assert_eq!(stale.code, crate::wire::CONFLICT);
    assert_eq!(static_code(&stale), "kb_revision_mismatch");
    assert_eq!(stale.data.as_ref().unwrap()["current_revision"], 2);

    for expected in 2..=5 {
        let value = fixture.ok(
            "kb.item.update",
            json!({
                "scope": "workspace", "id": item, "expected_revision": expected,
                "body": format!("body {expected}"),
            }),
        );
        assert_eq!(value["item"]["revision"], expected + 1);
    }
    let detail = fixture.ok("kb.item.get", json!({"scope": "workspace", "id": item}));
    assert_eq!(detail["item"]["revision"], 6);
    let revisions = fixture.ok(
        "kb.revision.list",
        json!({"scope": "workspace", "item_id": item, "offset": 0, "limit": 100}),
    );
    assert_eq!(
        revisions["total"], 3,
        "retention must keep only the newest 3 revisions"
    );
    assert_eq!(revisions["revisions"][0]["seq"], 6);
    assert_eq!(revisions["revisions"][2]["seq"], 4);

    // A no-op update keeps the revision stable.
    let unchanged = fixture.ok(
        "kb.item.update",
        json!({"scope": "workspace", "id": item, "expected_revision": 6, "title": "v2"}),
    );
    assert_eq!(unchanged["item"]["revision"], 6);
}

#[test]
fn evidence_relations_and_traversal_guard_cycles() {
    let fixture = fixture();
    let (category, _) = fixture.category("Root", None);
    let (a, _) = fixture.item(category, "A", "alpha", "active");
    let (b, _) = fixture.item(category, "B", "beta", "active");
    let (c, _) = fixture.item(category, "C", "gamma", "active");

    let evidence = fixture.ok(
        "kb.evidence.add",
        json!({
            "scope": "workspace", "item_id": a, "kind": "file",
            "locator": "docs/a.md", "excerpt": "supporting quote",
            "captured_at": "2026-11-02T12:00:00Z",
        }),
    );
    assert_eq!(evidence["revision"], 2);
    let evidence_id = evidence["evidence"]["id"].as_str().unwrap();
    assert_eq!(evidence["evidence"]["kind"], "file");

    let relation = fixture.ok(
        "kb.relation.create",
        json!({
            "scope": "workspace", "from_item_id": a, "to_item_id": b,
            "relation_type": "dependency", "direction": "forward",
            "process_note": "how it was established", "structure_note": "what is connected",
            "confidence": 0.6, "evidence_ids": [evidence_id],
        }),
    );
    let relation_id = relation["relation"]["id"].as_str().unwrap();
    assert_eq!(relation["relation"]["evidence_ids"], json!([evidence_id]));

    fixture.ok(
        "kb.relation.create",
        json!({
            "scope": "workspace", "from_item_id": b, "to_item_id": c,
            "relation_type": "dependency", "process_note": "p", "structure_note": "s",
        }),
    );

    let cycle = fixture.err(
        "kb.relation.create",
        json!({
            "scope": "workspace", "from_item_id": c, "to_item_id": a,
            "relation_type": "dependency", "process_note": "p", "structure_note": "s",
        }),
    );
    assert_eq!(static_code(&cycle), "kb_relation_cycle");

    // Association is descriptive and may close a loop; traversal still must not
    // loop forever because it keeps a visited set.
    fixture.ok(
        "kb.relation.create",
        json!({
            "scope": "workspace", "from_item_id": c, "to_item_id": a,
            "relation_type": "association", "process_note": "p", "structure_note": "s",
        }),
    );

    let graph = fixture.ok(
        "kb.relation.list",
        json!({"scope": "workspace", "item_id": a, "depth": 2}),
    );
    assert_eq!(graph["depth"], 2);
    assert_eq!(graph["nodes"].as_array().unwrap().len(), 3);
    assert!(graph["edges"].as_array().unwrap().len() >= 2);

    let duplicate = fixture.err(
        "kb.relation.create",
        json!({
            "scope": "workspace", "from_item_id": a, "to_item_id": b,
            "relation_type": "dependency", "direction": "forward",
            "process_note": "p", "structure_note": "s",
        }),
    );
    assert_eq!(static_code(&duplicate), "kb_relation_exists");

    let deleted_relation = fixture.ok(
        "kb.relation.delete",
        json!({"scope": "workspace", "relation_id": relation_id}),
    );
    assert_eq!(deleted_relation["deleted"], true);

    let removed = fixture.ok(
        "kb.evidence.remove",
        json!({"scope": "workspace", "evidence_id": evidence_id}),
    );
    assert_eq!(removed["deleted"], true);
    let detail = fixture.ok("kb.item.get", json!({"scope": "workspace", "id": a}));
    assert!(detail["item"]["evidence"].as_array().unwrap().is_empty());

    let self_relation = fixture.err(
        "kb.relation.create",
        json!({
            "scope": "workspace", "from_item_id": a, "to_item_id": a,
            "relation_type": "association", "process_note": "p", "structure_note": "s",
        }),
    );
    assert_eq!(static_code(&self_relation), "kb_relation_self");
}

#[test]
fn bounded_relation_graph_keeps_every_edge_endpoint_in_nodes() {
    let fixture = fixture();
    let (category, _) = fixture.category("Root", None);
    let (center, _) = fixture.item(category, "center", "body", "active");
    for index in 0..65 {
        let (neighbor, _) = fixture.item(category, &format!("neighbor-{index}"), "body", "active");
        fixture.ok(
            "kb.relation.create",
            json!({
                "scope":"workspace", "from_item_id":center, "to_item_id":neighbor,
                "relation_type":"association", "process_note":"p", "structure_note":"s"
            }),
        );
    }
    let params = json!({"scope":"workspace", "item_id":center, "depth":2});
    let first = fixture.ok("kb.relation.list", params.clone());
    assert_eq!(first["nodes"].as_array().unwrap().len(), 64);
    let from = &first["nodes"][1]["id"];
    let to = &first["nodes"][2]["id"];
    let added = fixture.ok(
        "kb.relation.create",
        json!({
            "scope":"workspace", "from_item_id":from, "to_item_id":to,
            "relation_type":"association", "process_note":"p", "structure_note":"s"
        }),
    );
    let graph = fixture.ok("kb.relation.list", params);
    let nodes: std::collections::HashSet<_> = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["id"].as_str().unwrap())
        .collect();
    assert_eq!(nodes.len(), 64);
    let edges = graph["edges"].as_array().unwrap();
    for edge in edges {
        assert!(nodes.contains(edge["from_item_id"].as_str().unwrap()));
        assert!(nodes.contains(edge["to_item_id"].as_str().unwrap()));
    }
    assert!(
        edges
            .iter()
            .any(|edge| edge["id"] == added["relation"]["id"]),
        "reaching the node limit must still retain edges between included nodes"
    );
}

#[test]
fn label_renames_enforce_capacity_atomically_and_allow_shrinking() {
    let fixture = fixture_with(KbLimits {
        max_total_bytes: 16,
        max_item_bytes: 16,
        evidence_max_bytes: 16,
        revision_retention: 1,
    });
    let (category, _) = fixture.category("c", None);
    let tag = fixture.ok("kb.tag.create", json!({"scope":"workspace", "name":"t"}));
    let tag = tag["tag"]["id"].as_str().unwrap();
    for (method, id) in [
        ("kb.category.rename", category.to_string()),
        ("kb.tag.rename", tag.into()),
    ] {
        let error = fixture.err(
            method,
            json!({
                "scope":"workspace", "id":id, "name":"x".repeat(64), "expected_revision":1
            }),
        );
        assert_eq!(static_code(&error), "kb_capacity_full");
        let usage = fixture.ok("kb.observe.summary", json!({"scope":"workspace"}));
        assert_eq!(usage["usage"]["used_bytes"], 2);
    }
    fixture.ok(
        "kb.category.rename",
        json!({
            "scope":"workspace", "id":category, "name":"category", "expected_revision":1
        }),
    );
    fixture.ok(
        "kb.tag.rename",
        json!({
            "scope":"workspace", "id":tag, "name":"12345678", "expected_revision":1
        }),
    );
    let usage = fixture.ok("kb.observe.summary", json!({"scope":"workspace"}));
    assert_eq!(usage["usage"]["used_bytes"], 16);
    for (method, id) in [
        ("kb.category.rename", category.to_string()),
        ("kb.tag.rename", tag.into()),
    ] {
        assert_eq!(
            static_code(&fixture.err(
                method,
                json!({
                    "scope":"workspace", "id":id, "name":"x".repeat(9), "expected_revision":2
                })
            )),
            "kb_capacity_full"
        );
    }
    fixture.ok(
        "kb.category.rename",
        json!({
            "scope":"workspace", "id":category, "name":"类", "expected_revision":2
        }),
    );
    fixture.ok(
        "kb.tag.rename",
        json!({
            "scope":"workspace", "id":tag, "name":"签", "expected_revision":2
        }),
    );
    let usage = fixture.ok("kb.observe.summary", json!({"scope":"workspace"}));
    assert_eq!(usage["usage"]["used_bytes"], 6);
}

#[test]
fn capacity_counts_utf8_bytes_warns_and_blocks_growth() {
    let fixture = fixture_with(KbLimits {
        max_total_bytes: 1000,
        max_item_bytes: 500,
        evidence_max_bytes: 128,
        revision_retention: 10,
    });
    let (category, _) = fixture.category("Root", None);

    let first = fixture.ok(
        "kb.item.create",
        json!({
            "scope": "workspace", "category_id": category, "title": "t",
            "body": "x".repeat(400), "process": "p", "structure": "s",
            "relation_summary": "r", "status": "active",
        }),
    );
    assert_eq!(first["item"]["status"], "active");
    let second = fixture.ok(
        "kb.item.create",
        json!({
            "scope": "workspace", "category_id": category, "title": "t",
            "body": "y".repeat(400), "process": "p", "structure": "s",
            "relation_summary": "r", "status": "active",
        }),
    );
    let second_id = second["item"]["id"].as_str().unwrap();

    let summary = fixture.ok("kb.observe.summary", json!({"scope": "workspace"}));
    assert!(summary["usage"]["used_bytes"].as_u64().unwrap() >= 800);
    assert!(
        summary["usage"]["warning"].as_bool().unwrap(),
        "90% warning must be visible"
    );
    assert!(!summary["usage"]["full"].as_bool().unwrap());

    let full = fixture.err(
        "kb.item.create",
        json!({
            "scope": "workspace", "category_id": category, "title": "t",
            "body": "z".repeat(400), "process": "p", "structure": "s",
            "relation_summary": "r", "status": "active",
        }),
    );
    assert_eq!(full.code, crate::wire::CAPACITY_FULL);
    assert_eq!(static_code(&full), "kb_capacity_full");

    // Deletion is allowed even at 100% and frees room for the next write.
    fixture.ok(
        "kb.item.delete",
        json!({"scope": "workspace", "id": second_id, "expected_revision": 1, "confirm": true}),
    );
    let replacement = fixture.ok(
        "kb.item.create",
        json!({
            "scope": "workspace", "category_id": category, "title": "t2",
            "body": "z".repeat(400), "process": "p", "structure": "s",
            "relation_summary": "r", "status": "active",
        }),
    );
    let replacement_id = replacement["item"]["id"].as_str().unwrap();

    // A single item larger than the item limit is rejected.
    let oversized = fixture.err(
        "kb.item.create",
        json!({
            "scope": "workspace", "category_id": category, "title": "big",
            "body": "q".repeat(900), "process": "p", "structure": "s",
            "relation_summary": "r", "status": "active",
        }),
    );
    assert_eq!(static_code(&oversized), "kb_item_too_large");

    // Free the space again before checking UTF-8 byte accounting.
    fixture.ok(
        "kb.item.delete",
        json!({"scope": "workspace", "id": replacement_id, "expected_revision": 1, "confirm": true}),
    );

    // UTF-8 multi-byte accounting: 20 Chinese characters are 60 bytes.
    let utf8 = fixture.ok(
        "kb.item.create",
        json!({
            "scope": "workspace", "category_id": category, "title": "utf8",
            "body": "中".repeat(20), "status": "draft",
        }),
    );
    assert!(utf8["item"]["id"].as_str().is_some());
    let after = fixture.ok("kb.observe.summary", json!({"scope": "workspace"}));
    let detail = fixture.ok(
        "kb.item.get",
        json!({"scope": "workspace", "id": utf8["item"]["id"].as_str().unwrap()}),
    );
    assert!(detail["item"]["size_bytes"].as_u64().unwrap() >= 60);
    assert!(after["usage"]["used_bytes"].as_u64().unwrap() >= 60);
}

#[test]
fn global_scope_is_default_deny_and_grants_are_separate() {
    let fixture = fixture();
    let (category, _) = fixture.category("Root", None);
    let (workspace_item, _) =
        fixture.item(category, "workspaceonlytoken", "workspace body", "active");

    let denied = fixture.err("kb.observe.summary", json!({"scope": "global"}));
    assert_eq!(denied.code, crate::wire::CONFLICT);
    assert_eq!(static_code(&denied), "kb_grant_denied");
    assert_eq!(static_scope(&denied), "global");
    let required = fixture
        .service
        .handle("kb.observe.summary", json!({"scope": "global"}), "")
        .unwrap_err();
    assert_eq!(static_code(&required), "kb_grant_required");

    let read_grant = fixture.ok("grant.grant", json!({"scopes": ["read"]}));
    let read_id = read_grant["grants"][0]["grant_id"].as_str().unwrap();
    let global_summary = fixture.ok("kb.observe.summary", json!({"scope": "global"}));
    assert_eq!(global_summary["scope"], "global");

    // A read grant cannot write.
    let write_denied = fixture.err(
        "kb.category.create",
        json!({"scope": "global", "name": "Global root"}),
    );
    assert_eq!(static_code(&write_denied), "kb_grant_denied");

    fixture.ok("grant.grant", json!({"scopes": ["write"]}));
    let global_category = fixture.ok(
        "kb.category.create",
        json!({"scope": "global", "name": "Global root"}),
    );
    let global_category_id = global_category["category"]["id"].as_str().unwrap();
    let global_item = fixture.ok(
        "kb.item.create",
        json!({
            "scope": "global", "category_id": global_category_id,
            "title": "globalonlytoken", "body": "global body",
            "process": "p", "structure": "s", "relation_summary": "r", "status": "active",
        }),
    );
    let global_item_id = global_item["item"]["id"].as_str().unwrap();

    let workspace_search = fixture.ok(
        "kb.search",
        json!({"scope": "workspace", "query": "globalonlytoken"}),
    );
    assert_eq!(workspace_search["total"], 0);
    let global_search = fixture.ok(
        "kb.search",
        json!({"scope": "global", "query": "globalonlytoken"}),
    );
    assert_eq!(global_search["total"], 1);
    assert_eq!(global_search["hits"][0]["id"], json!(global_item_id));

    // Workspace items never leak into the global scope.
    let workspace_only = fixture.ok(
        "kb.search",
        json!({"scope": "global", "query": "workspaceonlytoken"}),
    );
    assert_eq!(workspace_only["total"], 0);

    let list = fixture.ok("grant.list", json!({}));
    assert_eq!(list["grants"].as_array().unwrap().len(), 2);

    let revoked = fixture.ok("grant.revoke", json!({"grant_id": read_id}));
    assert_eq!(revoked["revoked"], true);
    let read_after_revoke = fixture.err("kb.observe.summary", json!({"scope": "global"}));
    assert_eq!(static_code(&read_after_revoke), "kb_grant_denied");

    fixture.service.grants().clear_subject(SUBJECT);
    assert!(fixture.service.grants().is_empty());
    let workspace_still_ok = fixture.ok(
        "kb.item.get",
        json!({"scope": "workspace", "id": workspace_item}),
    );
    assert_eq!(workspace_still_ok["item"]["id"], json!(workspace_item));
}

#[test]
fn operation_ids_are_idempotent_for_create_import_and_delete() {
    let fixture = fixture();
    let (category, _) = fixture.category("Root", None);
    let operation = Uuid::new_v4();
    let params = json!({
        "scope": "workspace", "category_id": category, "title": "idempotent",
        "body": "body", "process": "p", "structure": "s", "relation_summary": "r",
        "status": "active", "operation_id": operation,
    });
    let first = fixture.ok("kb.item.create", params.clone());
    let second = fixture.ok("kb.item.create", params);
    assert_eq!(first["item"]["id"], second["item"]["id"]);
    let item_id = first["item"]["id"].as_str().unwrap();

    let reused = fixture.err(
        "kb.item.create",
        json!({
            "scope": "workspace", "category_id": category, "title": "different",
            "body": "body", "process": "p", "structure": "s", "relation_summary": "r",
            "status": "active", "operation_id": operation,
        }),
    );
    assert_eq!(static_code(&reused), "kb_operation_reused");

    let delete_operation = Uuid::new_v4();
    let delete_params = json!({
        "scope": "workspace", "id": item_id, "expected_revision": 1,
        "confirm": true, "operation_id": delete_operation,
    });
    let deleted = fixture.ok("kb.item.delete", delete_params.clone());
    assert_eq!(deleted["deleted"], true);
    let replayed = fixture.ok("kb.item.delete", delete_params);
    assert_eq!(
        deleted, replayed,
        "delete retry must return the original response"
    );

    let evidence_operation = Uuid::new_v4();
    let (item, _) = fixture.item(category, "evidence", "body", "active");
    let evidence_params = json!({
        "scope": "workspace", "item_id": item, "kind": "manual",
        "locator": "manual note", "excerpt": "quote", "operation_id": evidence_operation,
    });
    let first = fixture.ok("kb.evidence.add", evidence_params.clone());
    let second = fixture.ok("kb.evidence.add", evidence_params);
    assert_eq!(first["evidence"]["id"], second["evidence"]["id"]);
}

#[test]
fn import_reads_workspace_text_files_and_rejects_escapes() {
    let fixture = fixture();
    let (category, _) = fixture.category("Root", None);
    let notes = fixture.workspace.join("notes");
    fs::create_dir(&notes).unwrap();
    fs::write(notes.join("a.md"), "# Heading\n\nimported body\n").unwrap();
    fs::write(fixture.workspace.join("binary.txt"), [0x66, 0x80, 0x81]).unwrap();
    fs::write(fixture.workspace.join("report.docx"), "not really a docx").unwrap();
    std::os::unix::fs::symlink(notes.join("a.md"), fixture.workspace.join("link.md")).unwrap();

    let imported = fixture.ok(
        "kb.item.import",
        json!({"scope": "workspace", "category_id": category, "path": "notes/a.md"}),
    );
    assert_eq!(imported["item"]["status"], "draft");
    assert_eq!(imported["item"]["body"], "# Heading\n\nimported body\n");
    assert_eq!(imported["item"]["evidence"].as_array().unwrap().len(), 1);
    assert_eq!(imported["item"]["evidence"][0]["kind"], "file");
    assert_eq!(imported["item"]["evidence"][0]["locator"], "notes/a.md");
    assert_eq!(
        imported["item"]["evidence"][0]["excerpt"],
        "# Heading\n\nimported body\n"
    );
    let item_id = imported["item"]["id"].as_str().unwrap();

    let operation = Uuid::new_v4();
    let params = json!({
        "scope": "workspace", "category_id": category, "path": "notes/a.md",
        "operation_id": operation,
    });
    let first = fixture.ok("kb.item.import", params.clone());
    let second = fixture.ok("kb.item.import", params);
    assert_eq!(first["item"]["id"], second["item"]["id"]);

    for (path, code) in [
        ("../escape.md", "kb_import_path_invalid"),
        ("/etc/passwd", "kb_import_path_invalid"),
        ("binary.txt", "kb_import_not_utf8"),
        ("report.docx", "kb_import_unsupported_type"),
        ("link.md", "kb_import_symlink"),
        ("missing.md", "kb_import_path_not_found"),
    ] {
        let error = fixture.err(
            "kb.item.import",
            json!({"scope": "workspace", "category_id": category, "path": path}),
        );
        assert_eq!(static_code(&error), code, "path {path}");
    }

    let active = fixture.err(
        "kb.item.import",
        json!({"scope": "workspace", "category_id": category, "path": "notes/a.md", "status": "active"}),
    );
    assert_eq!(static_code(&active), "kb_import_requires_draft");

    // The locator is workspace-relative, never the absolute path.
    let stored = fixture.ok("kb.item.get", json!({"scope": "workspace", "id": item_id}));
    let locator = stored["item"]["evidence"][0]["locator"].as_str().unwrap();
    assert!(!locator.starts_with('/'));
    assert!(!locator.contains(fixture.workspace.to_str().unwrap()));
}

#[test]
fn errors_never_echo_item_content_or_paths() {
    let fixture = fixture();
    let (category, _) = fixture.category("Root", None);
    let error = fixture.err(
        "kb.item.create",
        json!({
            "scope": "workspace", "category_id": category,
            "title": "secret title", "body": "SECRET_BODY_MARKER", "status": "active",
        }),
    );
    let rendered = format!("{error:?}");
    assert!(
        !rendered.contains("SECRET_BODY_MARKER"),
        "error leaked body: {rendered}"
    );
    assert!(!rendered.contains("secret title"));
    assert_eq!(error.code, -32602);
    assert_eq!(error.data.as_ref().unwrap()["section"], "kb");

    let import = fixture.err(
        "kb.item.import",
        json!({"scope": "workspace", "category_id": category, "path": "../PRIVATE_PATH.md"}),
    );
    let rendered = format!("{import:?}");
    assert!(
        !rendered.contains("PRIVATE_PATH"),
        "error leaked path: {rendered}"
    );
}

#[test]
fn fts_index_can_be_rebuilt_and_scope_is_enforced_on_reopen() {
    let fixture = fixture();
    let (category, _) = fixture.category("Root", None);
    let (item, _) = fixture.item(category, "rebuild", "索引可以重建", "active");
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_rebuild_index(KbScope::Workspace)
        .unwrap();
    let search = fixture.ok("kb.search", json!({"scope": "workspace", "query": "索引"}));
    assert_eq!(search["total"], 1);
    assert_eq!(search["hits"][0]["id"], json!(item));

    // Reopen the same database for another workspace: the previous workspace's
    // scope must not be addressable through the new service.
    let Fixture {
        _root,
        storage,
        service,
        workspace,
        protected_roots: _,
    } = fixture;
    drop(service);
    drop(storage);
    let data = _root.path().join("data");
    let second_workspace = _root.path().join("second");
    fs::create_dir(&second_workspace).unwrap();
    fs::set_permissions(&second_workspace, fs::Permissions::from_mode(0o700)).unwrap();
    let store = Storage::open(&data, &second_workspace).unwrap();
    let second = KbService::new(
        Arc::new(Mutex::new(store)),
        &second_workspace,
        KbLimits::default(),
        vec![data.clone()],
    )
    .unwrap();
    let missing = second
        .handle(
            "kb.item.get",
            json!({"scope": "workspace", "id": item}),
            SUBJECT,
        )
        .unwrap_err();
    assert_eq!(missing.code, crate::wire::NOT_FOUND);
    let search = second
        .handle(
            "kb.search",
            json!({"scope": "workspace", "query": "索引"}),
            SUBJECT,
        )
        .unwrap();
    assert_eq!(search["total"], 0);

    // Keep the workspace path alive for the assert above; it is also a reminder
    // that only the current workspace scope is reachable.
    assert!(workspace.is_dir());
}

#[test]
fn search_filters_pagination_and_draft_promotion_work() {
    let fixture = fixture();
    let (category_a, _) = fixture.category("A", None);
    let (category_b, _) = fixture.category("B", None);
    let (tag_x, _) = fixture.tag("x");
    let (tag_y, _) = fixture.tag("y");

    let mut ids = Vec::new();
    let combinations = [
        (category_a, Some(tag_x)),
        (category_a, Some(tag_y)),
        (category_b, None),
        (category_b, Some(tag_x)),
    ];
    for (index, (category, tag)) in combinations.into_iter().enumerate() {
        let tags: Vec<Uuid> = tag.into_iter().collect();
        let value = fixture.ok(
            "kb.item.create",
            json!({
                "scope": "workspace", "category_id": category,
                "title": format!("item {index}"), "body": format!("common token {index}"),
                "process": "p", "structure": "s", "relation_summary": "r",
                "confidence": 0.5, "status": "active", "tags": tags,
            }),
        );
        ids.push(value["item"]["id"].as_str().unwrap().to_owned());
    }

    let by_category = fixture.ok(
        "kb.search",
        json!({"scope": "workspace", "query": "common", "category_id": category_a}),
    );
    assert_eq!(by_category["total"], 2);
    let by_tag = fixture.ok(
        "kb.search",
        json!({"scope": "workspace", "query": "common", "tag_ids": [tag_x]}),
    );
    assert_eq!(by_tag["total"], 2);
    let model_combined = model_search_call(
        &fixture,
        json!({"query":"common","category_id":category_b,"tag_ids":[tag_x]}),
    )
    .unwrap();
    assert_eq!(model_combined["total"], 1);
    assert_eq!(model_combined["hits"][0]["id"], ids[3]);
    let model_any = model_search_call(&fixture, json!({"tag_ids":[tag_x,tag_y]})).unwrap();
    assert_eq!(model_any["total"], 3);
    let model_unknown = model_search_call(&fixture, json!({"tag_ids":[Uuid::new_v4()]})).unwrap();
    assert_eq!(model_unknown["total"], 0);
    let page = fixture.ok(
        "kb.search",
        json!({"scope": "workspace", "query": "common", "offset": 1, "limit": 2}),
    );
    assert_eq!(page["total"], 4);
    assert_eq!(page["hits"].as_array().unwrap().len(), 2);

    let listed = fixture.ok(
        "kb.item.list",
        json!({"scope": "workspace", "category_id": category_b, "tag_ids": [tag_x]}),
    );
    assert_eq!(listed["total"], 1);
    assert_eq!(listed["items"][0]["id"], json!(ids[3]));

    fixture.ok(
        "kb.item.archive",
        json!({"scope":"workspace","id":ids[3],
        "expected_revision":model_combined["hits"][0]["revision"]}),
    );
    let model_after_archive = model_search_call(
        &fixture,
        json!({"category_id":category_b,"tag_ids":[tag_x]}),
    )
    .unwrap();
    assert_eq!(model_after_archive["total"], 0);

    let draft = fixture.ok(
        "kb.item.create",
        json!({
            "scope": "workspace", "category_id": category_a, "title": "promote",
            "body": "b", "process": "p", "structure": "s",
            "relation_summary": "r", "status": "draft",
        }),
    );
    let draft_id = draft["item"]["id"].as_str().unwrap();
    let promoted = fixture.ok(
        "kb.item.update",
        json!({"scope": "workspace", "id": draft_id, "expected_revision": 1, "status": "active"}),
    );
    assert_eq!(promoted["item"]["status"], "active");

    let bare = fixture.ok(
        "kb.item.create",
        json!({"scope": "workspace", "category_id": category_a, "title": "bare", "body": "b"}),
    );
    let bare_id = bare["item"]["id"].as_str().unwrap();
    let invalid_promotion = fixture.err(
        "kb.item.update",
        json!({"scope": "workspace", "id": bare_id, "expected_revision": 1, "status": "active"}),
    );
    assert_eq!(
        static_code(&invalid_promotion),
        "kb_three_elements_required"
    );

    let unconfirmed = fixture.err(
        "kb.item.delete",
        json!({"scope": "workspace", "id": bare_id, "expected_revision": 1, "confirm": false}),
    );
    assert_eq!(static_code(&unconfirmed), "kb_delete_confirmation_required");
}

#[test]
fn import_preserves_utf8_text() {
    let fixture = fixture();
    let (category, _) = fixture.category("Root", None);
    fs::create_dir(fixture.workspace.join("docs")).unwrap();
    fs::write(fixture.workspace.join("docs/zh.md"), "中文导入内容\n第二行").unwrap();
    let value = fixture.ok(
        "kb.item.import",
        json!({"scope": "workspace", "category_id": category, "path": "docs/zh.md"}),
    );
    assert_eq!(value["item"]["body"], "中文导入内容\n第二行");
    assert_eq!(value["item"]["evidence"][0]["locator"], "docs/zh.md");
    assert_eq!(
        value["item"]["evidence"][0]["excerpt"],
        "中文导入内容\n第二行"
    );
}

#[test]
fn import_rejects_protected_application_data_inside_workspace() {
    let fixture = fixture();
    let (category, _) = fixture.category("Root", None);
    let private = fixture.workspace.join(".progressive-agent");
    fs::write(private.join("events.jsonl"), "PRIVATE_SESSION_JOURNAL").unwrap();
    let error = fixture.err(
        "kb.item.import",
        json!({
            "scope": "workspace", "category_id": category,
            "path": ".progressive-agent/events.jsonl",
        }),
    );
    assert_eq!(static_code(&error), "kb_import_protected");
    assert!(!format!("{error:?}").contains("PRIVATE_SESSION_JOURNAL"));
    let items = fixture.ok(
        "kb.item.list",
        json!({"scope": "workspace", "offset": 0, "limit": 20}),
    );
    assert_eq!(items["total"], 0);

    fs::write(fixture.workspace.join("public.md"), "public notes").unwrap();
    let imported = fixture.ok(
        "kb.item.import",
        json!({"scope": "workspace", "category_id": category, "path": "public.md"}),
    );
    assert_eq!(imported["item"]["body"], "public notes");
}

#[test]
fn search_snippet_handles_expanding_lowercase_without_poisoning_storage() {
    let fixture = fixture();
    let (category, _) = fixture.category("Root", None);
    let body = format!("{}b", "İ".repeat(55));
    let (item, _) = fixture.item(category, "Unicode expansion", &body, "active");
    let search = fixture.ok("kb.search", json!({"scope": "workspace", "query": "b"}));
    assert_eq!(search["total"], 1);
    assert_eq!(search["hits"][0]["id"], json!(item));
    assert!(search["hits"][0]["snippet"].is_string());
    let summary = fixture.ok("kb.observe.summary", json!({"scope": "workspace"}));
    assert_eq!(summary["counts"]["items"], 1);
}

#[test]
fn proposal_pending_is_separate_and_approve_applies_active_revision() {
    let fixture = fixture();
    let (category, _) = fixture.category("Proposal root", None);
    let (tag, _) = fixture.tag("reviewed");
    let (item, revision) = fixture.item(category, "old title", "old body", "active");
    let operation = Uuid::new_v4();
    let params = json!({
        "scope": "workspace",
        "target_item_id": item,
        "base_revision": revision,
        "candidate": {
            "title": "reviewed title",
            "tags": [tag],
            "confidence": 0.9
        },
        "reason": "user reviewed the candidate",
        "operation_id": operation
    });
    let created = fixture.ok("kb.proposal.create", params.clone());
    assert_eq!(created["scope"], "workspace");
    assert_eq!(created["proposal"]["scope"], "workspace");
    assert_eq!(created["proposal"]["target_item_id"], json!(item));
    assert_eq!(created["proposal"]["base_revision"], revision);
    assert_eq!(created["proposal"]["status"], "pending_review");
    assert_eq!(created["proposal"]["revision"], 1);
    let proposal_id = created["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let retried = fixture.ok("kb.proposal.create", params);
    assert_eq!(retried["proposal"]["id"], created["proposal"]["id"]);
    let duplicate_pending = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":revision,
            "candidate":{"title":"second pending"},"reason":"must not coexist"
        }),
    );
    assert_eq!(static_code(&duplicate_pending), "kb_proposal_pending");
    let reused = fixture.err(
        "kb.proposal.create",
        json!({
            "scope": "workspace", "target_item_id": item, "base_revision": revision,
            "candidate": {"title": "different"}, "reason": "different reason",
            "operation_id": operation
        }),
    );
    assert_eq!(static_code(&reused), "kb_operation_reused");

    let pending = fixture.ok(
        "kb.proposal.list",
        json!({"scope": "workspace", "status": "pending_review"}),
    );
    assert_eq!(pending["total"], 1);
    assert_eq!(pending["proposals"][0]["id"], created["proposal"]["id"]);
    assert_eq!(pending["proposals"][0]["scope"], "workspace");
    let current = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    assert_eq!(current["item"]["title"], "old title");
    assert_eq!(current["item"]["revision"], revision);
    let old_search = fixture.ok(
        "kb.search",
        json!({"scope":"workspace","query":"old title"}),
    );
    assert_eq!(old_search["total"], 1);
    let new_search = fixture.ok(
        "kb.search",
        json!({"scope":"workspace","query":"reviewed title"}),
    );
    assert_eq!(new_search["total"], 0);

    let wrong_cas = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":99}),
    );
    assert_eq!(static_code(&wrong_cas), "kb_proposal_conflict");
    assert_eq!(wrong_cas.data.as_ref().unwrap()["current_revision"], 1);

    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    );
    assert_eq!(approved["proposal"]["scope"], "workspace");
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["proposal"]["revision"], 2);
    assert_eq!(approved["proposal"]["applied_revision"], revision + 1);
    assert_eq!(approved["item"]["title"], "reviewed title");
    assert_eq!(approved["item"]["revision"], revision + 1);
    assert_eq!(approved["item"]["status"], "active");
    assert_eq!(approved["item"]["tags"], json!(["reviewed"]));
    assert_eq!(approved["item"]["confidence"], 0.9);
    let new_search = fixture.ok(
        "kb.search",
        json!({"scope":"workspace","query":"reviewed title"}),
    );
    assert_eq!(new_search["total"], 1);

    let repeated = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    );
    assert_eq!(repeated["proposal"]["revision"], 2);
    assert_eq!(repeated["item"]["revision"], revision + 1);
    let get = fixture.ok(
        "kb.proposal.get",
        json!({"scope":"workspace","proposal_id":proposal_id}),
    );
    assert_eq!(get["proposal"]["scope"], "workspace");
    assert_eq!(get["proposal"]["status"], "approved");
}

#[test]
fn proposal_reject_is_idempotent_and_never_changes_active_item() {
    let fixture = fixture();
    let (category, _) = fixture.category("Reject root", None);
    let (item, revision) = fixture.item(category, "keep title", "keep body", "active");
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace", "target_item_id":item, "base_revision":revision,
            "candidate":{"title":"rejected title"}, "reason":"try candidate"
        }),
    );
    let proposal_id = created["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let rejected = fixture.ok(
        "kb.proposal.reject",
        json!({
            "scope":"workspace","proposal_id":proposal_id,
            "reason":"not accepted","expected_revision":1
        }),
    );
    assert_eq!(rejected["proposal"]["scope"], "workspace");
    assert_eq!(rejected["proposal"]["status"], "rejected");
    assert_eq!(rejected["proposal"]["revision"], 2);
    let repeated = fixture.ok(
        "kb.proposal.reject",
        json!({
            "scope":"workspace","proposal_id":proposal_id,
            "reason":"ignored on retry","expected_revision":1
        }),
    );
    assert_eq!(repeated["proposal"]["revision"], 2);
    assert_eq!(repeated["proposal"]["review_note"], "not accepted");
    let item_after = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    assert_eq!(item_after["item"]["title"], "keep title");
    assert_eq!(item_after["item"]["revision"], revision);
    let approved = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":2}),
    );
    assert_eq!(static_code(&approved), "kb_proposal_not_pending");
}

#[test]
fn proposal_new_target_preallocates_and_approve_forces_searchable_active() {
    let fixture = fixture();
    let (category, _) = fixture.category("New proposal root", None);
    let (_, revision) = fixture.item(category, "existing", "body", "active");
    assert_eq!(revision, 1);
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace",
            "candidate":{
                "title":"new active candidate",
                "body":"fresh body",
                "process":"how it was made",
                "structure":"what it is made of",
                "relation_summary":"how it relates",
                "status":"draft",
                "confidence":0.7,
                "category_id":category
            },
            "reason":"create new reviewed item"
        }),
    );
    assert_eq!(created["proposal"]["scope"], "workspace");
    let target = created["proposal"]["target_item_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    assert_ne!(target, Uuid::nil());
    assert_eq!(created["proposal"]["base_revision"], Value::Null);
    let proposal_id = created["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let before = fixture.err("kb.item.get", json!({"scope":"workspace","id":target}));
    assert_eq!(static_code(&before), "kb_item_not_found");
    let search_before = fixture.ok(
        "kb.search",
        json!({"scope":"workspace","query":"new active candidate"}),
    );
    assert_eq!(search_before["total"], 0);
    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    );
    assert_eq!(approved["proposal"]["scope"], "workspace");
    assert_eq!(approved["item"]["id"], json!(target));
    assert_eq!(approved["item"]["status"], "active");
    assert_eq!(approved["item"]["revision"], 1);
    let search_after = fixture.ok(
        "kb.search",
        json!({"scope":"workspace","query":"new active candidate"}),
    );
    assert_eq!(search_after["total"], 1);
    assert_eq!(search_after["hits"][0]["id"], json!(target));
    assert_eq!(approved["item"]["category_id"], json!(category));
}

#[test]
fn proposal_candidate_boundaries_and_incomplete_new_target_are_rejected() {
    let fixture = fixture();
    let (category, _) = fixture.category("Boundary root", None);
    let (existing, revision) = fixture.item(category, "boundary item", "body", "active");
    let missing_base = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":existing,
            "candidate":{"title":"missing base"},"reason":"missing base"
        }),
    );
    assert_eq!(static_code(&missing_base), "kb_proposal_base_required");
    let invalid_new_base = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","base_revision":revision,
            "candidate":{"title":"invalid base"},"reason":"invalid base"
        }),
    );
    assert_eq!(static_code(&invalid_new_base), "kb_proposal_base_invalid");
    let missing_target = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":Uuid::new_v4(),"base_revision":revision,
            "candidate":{"title":"missing target"},"reason":"missing target"
        }),
    );
    assert_eq!(static_code(&missing_target), "kb_item_not_found");
    let empty = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","candidate":{},"reason":"empty candidate"}),
    );
    assert_eq!(static_code(&empty), "kb_proposal_candidate_empty");
    let no_title = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace",
            "candidate":{"body":"body without a display title"},
            "reason":"new target without title"
        }),
    );
    assert_eq!(static_code(&no_title), "kb_proposal_title_required");
    let incomplete = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace",
            "candidate":{"title":"incomplete candidate","category_id":category},
            "reason":"missing three elements"
        }),
    );
    let target = incomplete["proposal"]["target_item_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let proposal_id = incomplete["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let approve = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    );
    assert_eq!(static_code(&approve), "kb_three_elements_required");
    let not_created = fixture.err("kb.item.get", json!({"scope":"workspace","id":target}));
    assert_eq!(static_code(&not_created), "kb_item_not_found");
    let rejected = fixture.ok(
        "kb.proposal.reject",
        json!({"scope":"workspace","proposal_id":proposal_id,"reason":"incomplete","expected_revision":1}),
    );
    assert_eq!(rejected["proposal"]["status"], "rejected");

    let no_category = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace",
            "candidate":{
                "title":"categoryless candidate","body":"body",
                "process":"p","structure":"s","relation_summary":"r"
            },
            "reason":"missing category"
        }),
    );
    let no_category_id = no_category["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let target = no_category["proposal"]["target_item_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let approve = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":no_category_id,"expected_revision":1}),
    );
    assert_eq!(static_code(&approve), "kb_proposal_incomplete");
    assert_eq!(
        static_code(&fixture.err("kb.item.get", json!({"scope":"workspace","id":target}))),
        "kb_item_not_found"
    );
    fixture.ok(
        "kb.proposal.reject",
        json!({"scope":"workspace","proposal_id":no_category_id,"reason":"category","expected_revision":1}),
    );
}

#[test]
fn proposal_base_revision_conflict_preserves_new_active_version() {
    let fixture = fixture();
    let (category, _) = fixture.category("Base root", None);
    let (item, revision) = fixture.item(category, "base title", "base body", "active");
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":revision,
            "candidate":{"title":"stale candidate"},"reason":"stale proposal"
        }),
    );
    let proposal_id = created["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture.ok(
        "kb.item.update",
        json!({"scope":"workspace","id":item,"expected_revision":revision,"title":"newer title"}),
    );
    let conflict = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    );
    assert_eq!(static_code(&conflict), "kb_proposal_base_mismatch");
    assert_eq!(
        conflict.data.as_ref().unwrap()["current_revision"],
        revision + 1
    );
    let active = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    assert_eq!(active["item"]["title"], "newer title");
    assert_eq!(active["item"]["revision"], revision + 1);
}

#[test]
fn concurrent_proposal_approve_applies_exactly_one_active_revision() {
    let fixture = fixture();
    let (category, _) = fixture.category("Concurrent root", None);
    let (item, revision) = fixture.item(category, "concurrent title", "body", "active");
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":revision,
            "candidate":{"title":"concurrent approved"},"reason":"race"
        }),
    );
    let proposal_id = created["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let results = std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            fixture.call(
                "kb.proposal.approve",
                json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
            )
        });
        let second = scope.spawn(|| {
            fixture.call(
                "kb.proposal.approve",
                json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
            )
        });
        (first.join().unwrap(), second.join().unwrap())
    });
    assert!(results.0.is_ok(), "{:?}", results.0);
    assert!(results.1.is_ok(), "{:?}", results.1);
    let active = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    assert_eq!(active["item"]["revision"], revision + 1);
    assert_eq!(active["item"]["title"], "concurrent approved");
    let proposal = fixture.ok(
        "kb.proposal.get",
        json!({"scope":"workspace","proposal_id":proposal_id}),
    );
    assert_eq!(proposal["proposal"]["revision"], 2);
    assert_eq!(proposal["proposal"]["applied_revision"], revision + 1);
}

#[test]
fn archived_scope_freezes_proposal_review_but_keeps_reads() {
    let fixture = fixture();
    let (category, _) = fixture.category("Archive root", None);
    let (item, revision) = fixture.item(category, "archive title", "body", "active");
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":revision,
            "candidate":{"title":"archived candidate"},"reason":"archive review"
        }),
    );
    let proposal_id = created["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Workspace, true)
        .unwrap();
    assert_eq!(
        fixture.ok(
            "kb.proposal.get",
            json!({"scope":"workspace","proposal_id":proposal_id})
        )["proposal"]["status"],
        "pending_review"
    );
    let approve = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    );
    assert_eq!(static_code(&approve), "kb_scope_archived");
    let reject = fixture.err(
        "kb.proposal.reject",
        json!({"scope":"workspace","proposal_id":proposal_id,"reason":"archived","expected_revision":1}),
    );
    assert_eq!(static_code(&reject), "kb_scope_archived");
    let create_archived = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":revision,
            "candidate":{"title":"another candidate"},"reason":"should freeze"
        }),
    );
    assert_eq!(static_code(&create_archived), "kb_scope_archived");
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Workspace, false)
        .unwrap();
    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    );
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["item"]["title"], "archived candidate");
}

#[test]
fn global_proposals_require_read_write_grants_and_recheck_revoke() {
    let fixture = fixture();
    let granted = fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
    let grants = granted["grants"].as_array().unwrap();
    let write_id = grants
        .iter()
        .find(|grant| grant["scope"] == "write")
        .unwrap()["grant_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let read_id = grants
        .iter()
        .find(|grant| grant["scope"] == "read")
        .unwrap()["grant_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let global_category = fixture.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Global proposal root"}),
    )["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"global",
            "candidate":{
                "title":"global reviewed candidate",
                "body":"global body",
                "process":"process",
                "structure":"structure",
                "relation_summary":"relation",
                "category_id":global_category
            },
            "reason":"global review"
        }),
    );
    assert_eq!(created["proposal"]["scope"], "global");
    let proposal_id = created["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let target = created["proposal"]["target_item_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    assert_eq!(
        fixture.ok("kb.proposal.list", json!({"scope":"workspace"}))["total"],
        0,
        "workspace cannot address a global proposal"
    );
    assert_eq!(
        static_code(&fixture.err(
            "kb.proposal.get",
            json!({"scope":"workspace","proposal_id":proposal_id}),
        )),
        "kb_proposal_not_found"
    );

    fixture.ok("grant.revoke", json!({"grant_id":write_id}));
    let denied = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"global","proposal_id":proposal_id,"expected_revision":1}),
    );
    assert_eq!(static_code(&denied), "kb_grant_denied");
    assert_eq!(
        static_code(&fixture.err("kb.item.get", json!({"scope":"global","id":target}))),
        "kb_item_not_found"
    );
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"global","proposal_id":proposal_id,"expected_revision":1}),
    );
    assert_eq!(approved["proposal"]["scope"], "global");
    assert_eq!(approved["item"]["status"], "active");
    assert_eq!(
        fixture.ok("kb.item.get", json!({"scope":"global","id":target})),
        json!({"scope":"global","item":approved["item"]})
    );

    fixture.ok("grant.revoke", json!({"grant_id":read_id}));
    let read_denied = fixture.err(
        "kb.proposal.get",
        json!({"scope":"global","proposal_id":proposal_id}),
    );
    assert_eq!(static_code(&read_denied), "kb_grant_denied");
}

#[test]
fn proposal_category_and_tags_must_belong_to_target_scope() {
    let fixture = fixture();
    let (workspace_category, _) = fixture.category("Workspace scope", None);
    let (workspace_item, revision) =
        fixture.item(workspace_category, "scope item", "body", "active");
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let global_category = fixture.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Global category"}),
    )["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let global_tag = fixture.ok(
        "kb.tag.create",
        json!({"scope":"global","name":"global-tag"}),
    )["tag"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();

    let wrong_category = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":workspace_item,"base_revision":revision,
            "candidate":{"category_id":global_category},"reason":"wrong category scope"
        }),
    );
    let proposal_id = wrong_category["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let error = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    );
    assert_eq!(static_code(&error), "kb_category_not_found");
    fixture.ok(
        "kb.proposal.reject",
        json!({"scope":"workspace","proposal_id":proposal_id,"reason":"wrong scope","expected_revision":1}),
    );

    let wrong_tag = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":workspace_item,"base_revision":revision,
            "candidate":{"tags":[global_tag]},"reason":"wrong tag scope"
        }),
    );
    let proposal_id = wrong_tag["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let error = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    );
    assert_eq!(static_code(&error), "kb_tag_not_found");
    let active = fixture.ok(
        "kb.item.get",
        json!({"scope":"workspace","id":workspace_item}),
    );
    assert_eq!(active["item"]["revision"], revision);
    assert_eq!(active["item"]["title"], "scope item");
}

#[test]
fn proposal_capacity_is_rechecked_before_active_apply() {
    let fixture = fixture_with(KbLimits {
        max_total_bytes: 2_000,
        max_item_bytes: 1_900,
        evidence_max_bytes: 512,
        revision_retention: 50,
    });
    let (category, _) = fixture.category("Capacity root", None);
    let body = "x".repeat(1_200);
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace",
            "candidate":{
                "title":"capacity candidate","body":body,
                "process":"p","structure":"s","relation_summary":"r",
                "category_id":category
            },
            "reason":"capacity review"
        }),
    );
    let proposal_id = created["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let target = created["proposal"]["target_item_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let error = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    );
    assert_eq!(static_code(&error), "kb_capacity_full");
    assert_eq!(
        static_code(&fixture.err("kb.item.get", json!({"scope":"workspace","id":target}))),
        "kb_item_not_found"
    );
    fixture.ok(
        "kb.proposal.reject",
        json!({"scope":"workspace","proposal_id":proposal_id,"reason":"capacity","expected_revision":1}),
    );
}

#[test]
fn proposal_audit_contains_only_static_summary_not_candidate_content() {
    let fixture = fixture();
    let (category, _) = fixture.category("Audit root", None);
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace",
            "candidate":{
                "title":"audit title","body":"SECRET_CANDIDATE_BODY_MARKER",
                "process":"p","structure":"s","relation_summary":"r",
                "category_id":category
            },
            "reason":"audit reason"
        }),
    );
    let proposal_id = created["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture.ok(
        "kb.proposal.reject",
        json!({
            "scope":"workspace","proposal_id":proposal_id,
            "reason":"audit rejection reason","expected_revision":1
        }),
    );
    let audits = fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Workspace)
        .unwrap();
    assert!(audits.iter().any(|(action, _)| action == "proposal.create"));
    assert!(audits.iter().any(|(action, _)| action == "proposal.reject"));
    for (_, result) in audits {
        let rendered = result.to_string();
        assert!(!rendered.contains("SECRET_CANDIDATE_BODY_MARKER"));
        assert!(!rendered.contains("audit title"));
        assert!(!rendered.contains("audit reason"));
    }
}

#[test]
fn proposal_candidate_digest_tamper_is_rejected_before_apply() {
    let fixture = fixture();
    let (category, _) = fixture.category("Digest root", None);
    let (item, revision) = fixture.item(category, "digest title", "body", "active");
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":revision,
            "candidate":{"title":"digest candidate"},"reason":"digest review"
        }),
    );
    let proposal_id = created["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_tamper_candidate(KbScope::Workspace, proposal_id)
        .unwrap();
    let error = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    );
    assert_eq!(static_code(&error), "kb_proposal_digest_mismatch");
    let active = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    assert_eq!(active["item"]["title"], "digest title");
    assert_eq!(active["item"]["revision"], revision);
}

#[test]
fn proposal_reject_review_note_counts_against_capacity_and_rolls_back() {
    let fixture = fixture_with(KbLimits {
        max_total_bytes: 1_000,
        max_item_bytes: 900,
        evidence_max_bytes: 128,
        revision_retention: 50,
    });
    let _ = fixture.category("Tight", None);
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace",
            "candidate":{"title":"tiny"},
            "reason":"initial"
        }),
    );
    let proposal_id = created["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let target = created["proposal"]["target_item_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let before =
        fixture.ok("kb.observe.summary", json!({"scope":"workspace"}))["usage"]["used_bytes"]
            .as_u64()
            .unwrap();
    let before_audits = fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Workspace)
        .unwrap();
    assert!(
        !before_audits
            .iter()
            .any(|(action, _)| action == "proposal.reject")
    );
    let long_reason = "r".repeat(4_096);
    let error = fixture.err(
        "kb.proposal.reject",
        json!({
            "scope":"workspace","proposal_id":proposal_id,
            "reason":long_reason,"expected_revision":1
        }),
    );
    assert_eq!(static_code(&error), "kb_capacity_full");
    assert_eq!(
        fixture.ok(
            "kb.proposal.get",
            json!({"scope":"workspace","proposal_id":proposal_id})
        )["proposal"]["status"],
        "pending_review"
    );
    let pending = fixture.ok(
        "kb.proposal.get",
        json!({"scope":"workspace","proposal_id":proposal_id}),
    );
    assert_eq!(pending["proposal"]["revision"], 1);
    assert_eq!(pending["proposal"]["review_note"], Value::Null);
    assert_eq!(
        static_code(&fixture.err("kb.item.get", json!({"scope":"workspace","id":target}))),
        "kb_item_not_found"
    );
    let after_failure =
        fixture.ok("kb.observe.summary", json!({"scope":"workspace"}))["usage"]["used_bytes"]
            .as_u64()
            .unwrap();
    assert_eq!(after_failure, before);
    let audits_after_failure = fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Workspace)
        .unwrap();
    assert_eq!(audits_after_failure.len(), before_audits.len());

    let rejected = fixture.ok(
        "kb.proposal.reject",
        json!({
            "scope":"workspace","proposal_id":proposal_id,
            "reason":"no","expected_revision":1
        }),
    );
    assert_eq!(rejected["proposal"]["scope"], "workspace");
    assert_eq!(rejected["proposal"]["status"], "rejected");
    assert_eq!(rejected["proposal"]["revision"], 2);
    assert_eq!(rejected["proposal"]["review_note"], "no");
    let after_short =
        fixture.ok("kb.observe.summary", json!({"scope":"workspace"}))["usage"]["used_bytes"]
            .as_u64()
            .unwrap();
    assert_eq!(after_short, before + 2);
    let once = fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Workspace)
        .unwrap();
    assert_eq!(
        once.iter()
            .filter(|(action, _)| action == "proposal.reject")
            .count(),
        1
    );

    let repeated = fixture.ok(
        "kb.proposal.reject",
        json!({
            "scope":"workspace","proposal_id":proposal_id,
            "reason":"a much longer retry reason","expected_revision":1
        }),
    );
    assert_eq!(repeated["proposal"]["revision"], 2);
    assert_eq!(repeated["proposal"]["review_note"], "no");
    let after_repeat =
        fixture.ok("kb.observe.summary", json!({"scope":"workspace"}))["usage"]["used_bytes"]
            .as_u64()
            .unwrap();
    assert_eq!(after_repeat, after_short);
    let repeated_audits = fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Workspace)
        .unwrap();
    assert_eq!(
        repeated_audits
            .iter()
            .filter(|(action, _)| action == "proposal.reject")
            .count(),
        1
    );

    // Fill the remaining capacity exactly with candidate_json + reason bytes.
    // The next byte of growth must fail because the rejected review_note is
    // already part of used_bytes.
    let remaining = 1_000 - after_short;
    let candidate_json_len = 13_u64; // {"title":"x"}
    let reason_len = usize::try_from(remaining - candidate_json_len).unwrap();
    fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace",
            "candidate":{"title":"x"},
            "reason":"f".repeat(reason_len)
        }),
    );
    let filled =
        fixture.ok("kb.observe.summary", json!({"scope":"workspace"}))["usage"]["used_bytes"]
            .as_u64()
            .unwrap();
    assert_eq!(filled, 1_000);
    let full = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace",
            "candidate":{"title":"y"},
            "reason":"g"
        }),
    );
    assert_eq!(static_code(&full), "kb_capacity_full");
}

#[test]
fn merge_preview_plan_apply_copies_active_graph_without_touching_source() {
    let fixture = fixture();
    let (category, _) = fixture.category("Merge root", None);
    let (tag, _) = fixture.tag("merge-tag");
    let first = fixture.ok(
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"merge first",
            "body":"first body","process":"first process","structure":"first structure",
            "relation_summary":"first relation","confidence":0.7,"status":"active",
            "tags":[tag],"related_labels":["merge-label"]
        }),
    )["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let second = fixture.ok(
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"merge second",
            "body":"second body","process":"second process","structure":"second structure",
            "relation_summary":"second relation","confidence":0.6,"status":"active"
        }),
    )["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let evidence = fixture.ok(
        "kb.evidence.add",
        json!({
            "scope":"workspace","item_id":first,"kind":"manual",
            "locator":"merge-note","excerpt":"merge excerpt marker"
        }),
    )["evidence"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture.ok(
        "kb.relation.create",
        json!({
            "scope":"workspace","from_item_id":first,"to_item_id":second,
            "relation_type":"association","process_note":"merge relation process",
            "structure_note":"merge relation structure","confidence":0.8,
            "evidence_ids":[evidence]
        }),
    );

    let source_revision =
        fixture.ok("kb.item.get", json!({"scope":"workspace","id":first}))["item"]["revision"]
            .as_u64()
            .unwrap();
    let preview = fixture.ok("kb.merge.preview", json!({"source_scope":"workspace"}));
    assert_eq!(preview["source_scope"], "workspace");
    assert_eq!(preview["target_scope"], "global");
    assert_eq!(preview["counts"]["items"], 2);
    assert_eq!(preview["counts"]["evidence"], 1);
    assert_eq!(preview["counts"]["relations"], 1);
    assert_eq!(preview["excluded"]["drafts"], 0);
    assert_eq!(preview["excluded"]["pending_proposals"], 0);
    assert_eq!(preview["source_digest"].as_str().unwrap().len(), 64);
    assert!(preview.get("actions").is_none());
    assert!(preview.get("conflicts").is_none());
    let summary = fixture.ok("kb.observe.summary", json!({"scope":"workspace"}));
    assert_eq!(
        summary["merge_update_modes"],
        json!(["conservative_v1", "explicit_v1", "primary_groups_v1"])
    );
    let source_digest = preview["source_digest"].as_str().unwrap().to_owned();

    let read = fixture.ok("grant.grant", json!({"scopes":["read"]}));
    assert_eq!(read["grants"].as_array().unwrap().len(), 1);
    let plan = fixture.ok(
        "kb.merge.plan",
        json!({
            "source_scope":"workspace","target_scope":"global",
            "item_ids":[second, first],
            "expected_source_digest":source_digest
        }),
    );
    assert_eq!(plan["source_digest"], source_digest);
    assert_eq!(plan["units"].as_array().unwrap().len(), 3);
    assert_eq!(plan["mappings"].as_array().unwrap().len(), 4);
    assert_eq!(plan["job"]["status"], "planned");
    assert_eq!(
        fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}))["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    // Item ids are normalized before they enter the plan digest.
    let mut ordered = [first, second];
    ordered.sort();
    assert_eq!(
        plan["selection"]["item_ids"],
        json!(ordered.iter().map(Uuid::to_string).collect::<Vec<_>>())
    );
    // A second create plan is serialized behind the first planned job.
    let busy_replan = fixture.err(
        "kb.merge.plan",
        json!({"source_scope":"workspace","item_ids":[first, second]}),
    );
    assert_eq!(static_code(&busy_replan), "kb_merge_history_busy");

    let unconfirmed = fixture.err(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":false}),
    );
    assert_eq!(static_code(&unconfirmed), "kb_merge_confirm_required");
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let applied = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(applied["job"]["status"], "completed");
    assert_eq!(applied["job"]["counts"]["applied"], 3);
    assert_eq!(applied["job"]["counts"]["pending"], 0);
    assert_eq!(applied["job"]["counts"]["failed"], 0);
    let units = applied["job"]["units"].as_array().unwrap();
    let target_items = units
        .iter()
        .filter(|unit| unit["kind"] == "item")
        .map(|unit| unit["target_id"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(target_items.len(), 2);
    let mut copied_first = None;
    for target in &target_items {
        let item = fixture.ok("kb.item.get", json!({"scope":"global","id":target}));
        assert_eq!(item["item"]["status"], "active");
        assert_eq!(item["item"]["revision"], 1);
        if item["item"]["title"] == "merge first" {
            assert_eq!(item["item"]["tags"], json!(["merge-tag"]));
            assert_eq!(item["item"]["related_labels"], json!(["merge-label"]));
            assert_eq!(item["item"]["evidence"].as_array().unwrap().len(), 1);
            assert_eq!(
                item["item"]["evidence"][0]["excerpt"],
                "merge excerpt marker"
            );
            assert_eq!(item["item"]["revisions"].as_array().unwrap().len(), 1);
            copied_first = Some(target.clone());
        }
    }
    let copied_first = copied_first.expect("first item copied");
    let graph = fixture.ok(
        "kb.relation.list",
        json!({"scope":"global","item_id":copied_first,"depth":1}),
    );
    assert_eq!(graph["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(graph["edges"].as_array().unwrap().len(), 1);
    assert_eq!(graph["edges"][0]["process_note"], "merge relation process");
    let audits = fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Global)
        .unwrap();
    let rendered = audits
        .iter()
        .map(|(_, result)| result.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!rendered.contains("merge excerpt marker"));
    assert!(!rendered.contains("merge-note"));
    assert!(!rendered.contains("merge first"));
    assert!(!rendered.contains("first body"));
    assert!(!rendered.contains("merge relation process"));
    let global_items = fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}));
    assert_eq!(global_items["items"].as_array().unwrap().len(), 2);
    let global_search = fixture.ok("kb.search", json!({"scope":"global","query":"merge first"}));
    assert_eq!(global_search["total"], 1);
    let source_after = fixture.ok("kb.item.get", json!({"scope":"workspace","id":first}));
    assert_eq!(source_after["item"]["title"], "merge first");
    assert_eq!(source_after["item"]["revision"], source_revision);
    let jobs = fixture.ok("kb.merge.list", json!({"source_scope":"workspace"}));
    assert_eq!(jobs["total"], 1);
    let got = fixture.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    );
    assert_eq!(got["job"]["status"], "completed");
    assert_eq!(got["job"]["plan_digest"], plan_digest);
}

#[test]
fn merge_update_v1_preserves_target_identity_and_independent_data() {
    let fixture = fixture();
    let (category, _) = fixture.category("Update root", None);
    let (_tag, _) = fixture.tag("update-tag");
    let first = fixture
        .item(category, "update first", "first body", "active")
        .0;
    let second = fixture
        .item(category, "update second", "second body", "active")
        .0;
    let evidence = fixture.ok(
        "kb.evidence.add",
        json!({
            "scope":"workspace","item_id":first,"kind":"manual",
            "locator":"update-note","excerpt":"update excerpt"
        }),
    )["evidence"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let relation_id = fixture.ok(
        "kb.relation.create",
        json!({
            "scope":"workspace","from_item_id":first,"to_item_id":second,
            "relation_type":"association","process_note":"update process",
            "structure_note":"update structure","confidence":0.8,"evidence_ids":[evidence]
        }),
    )["relation"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let target_first = plan["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|unit| unit["kind"] == "item" && unit["source_ref"] == first.to_string())
        .unwrap()["target_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let applied = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(applied["job"]["status"], "completed");

    // Add target-independent tag and label after the first merge.
    let independent_tag = fixture.ok(
        "kb.tag.create",
        json!({"scope":"global","name":"target-only"}),
    )["tag"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let target_before = fixture.ok("kb.item.get", json!({"scope":"global","id":target_first}));
    assert_eq!(target_before["item"]["revision"], 1);
    fixture.ok(
        "kb.item.update",
        json!({
            "scope":"global","id":target_first,"expected_revision":1,
            "tags":[independent_tag],
            "related_labels":["target-only-label"]
        }),
    );
    let target_after_independent =
        fixture.ok("kb.item.get", json!({"scope":"global","id":target_first}));
    assert_eq!(target_after_independent["item"]["revision"], 2);

    // Change source scalar fields while the target has independent data.
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_set_relation_process_note(KbScope::Workspace, relation_id, "update process v2")
        .unwrap();
    let source_revision =
        fixture.ok("kb.item.get", json!({"scope":"workspace","id":first}))["item"]["revision"]
            .as_u64()
            .unwrap();
    fixture.ok(
        "kb.item.update",
        json!({
            "scope":"workspace","id":first,"expected_revision":source_revision,
            "title":"update first v2","body":"first body v2"
        }),
    );
    let preview = fixture.ok(
        "kb.merge.preview",
        json!({"source_scope":"workspace","update":{}}),
    );
    assert_eq!(preview["actions"]["update"], 3);
    assert_eq!(preview["actions"]["create"], 0);
    assert_eq!(preview["actions"]["conflict"], 0);
    assert_eq!(preview["selection"]["update"], json!({}));

    let update_plan = fixture.ok(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global","update":{}}),
    );
    assert_eq!(update_plan["selection"]["update"], json!({}));
    assert_eq!(update_plan["actions"]["create"], 0);
    assert_eq!(update_plan["actions"]["update"], 3);
    let update_units = update_plan["units"].as_array().unwrap();
    let item_unit = update_units
        .iter()
        .find(|unit| unit["kind"] == "item" && unit["source_ref"] == first.to_string())
        .unwrap();
    assert_eq!(item_unit["action"], "update");
    assert_eq!(item_unit["target_id"], target_first);
    assert_eq!(item_unit["base_target_revision"], 2);
    assert!(
        update_units
            .iter()
            .filter(|unit| unit["kind"] == "relation")
            .all(|unit| unit["base_target_revision"].is_null())
    );
    let update_digest = update_plan["plan_digest"].as_str().unwrap().to_owned();
    let update_job = update_plan["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let updated = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":update_job,"plan_digest":update_digest,"confirm":true}),
    );
    assert_eq!(updated["job"]["status"], "completed");
    let target = fixture.ok("kb.item.get", json!({"scope":"global","id":target_first}));
    assert_eq!(target["item"]["revision"], 4);
    assert_eq!(target["item"]["title"], "update first v2");
    assert_eq!(target["item"]["body"], "first body v2");
    assert!(
        target["item"]["tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tag| tag == "target-only")
    );
    assert!(
        target["item"]["related_labels"]
            .as_array()
            .unwrap()
            .iter()
            .any(|label| label == "target-only-label")
    );
    assert_eq!(target["item"]["evidence"].as_array().unwrap().len(), 1);

    // Replaying the same apply is stable.
    let replay = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":update_job,"plan_digest":update_digest,"confirm":true}),
    );
    assert_eq!(replay["job"]["status"], "completed");
    assert_eq!(
        replay["job"]["units"]
            .as_array()
            .unwrap()
            .iter()
            .find(|unit| unit["kind"] == "item" && unit["source_ref"] == first.to_string())
            .unwrap()["applied_revision"],
        3
    );

    // A no-change update plans skipped units and does not bump revisions.
    let noop_plan = fixture.ok(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global","update":{}}),
    );
    let noop_digest = noop_plan["plan_digest"].as_str().unwrap().to_owned();
    let noop_job = noop_plan["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let noop = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":noop_job,"plan_digest":noop_digest,"confirm":true}),
    );
    assert_eq!(noop["job"]["status"], "completed");
    let stable = fixture.ok("kb.item.get", json!({"scope":"global","id":target_first}));
    assert_eq!(stable["item"]["revision"], 4);
    let graph = fixture.ok(
        "kb.relation.list",
        json!({"scope":"global","item_id":target_first,"depth":1}),
    );
    assert_eq!(graph["edges"][0]["process_note"], "update process v2");
}

#[test]
fn merge_update_history_ambiguity_and_busy_fail_closed() {
    let fixture = fixture();
    let (category, _) = fixture.category("Ambiguity root", None);
    let _item = fixture.item(category, "ambiguous item", "body", "active").0;
    fixture.ok("grant.grant", json!({"scopes":["read","write"]}));

    for _ in 0..2 {
        let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
        let digest = plan["plan_digest"].as_str().unwrap().to_owned();
        let job = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let applied = fixture.ok(
            "kb.merge.apply",
            json!({"job_id":job,"plan_digest":digest,"confirm":true}),
        );
        assert_eq!(applied["job"]["status"], "completed");
    }
    let preview = fixture.ok(
        "kb.merge.preview",
        json!({"source_scope":"workspace","update":{}}),
    );
    assert!(preview["actions"]["conflict"].as_u64().unwrap() >= 1);
    assert!(
        preview["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|conflict| conflict["code"] == "kb_merge_history_ambiguous")
    );
    let ambiguous = fixture.err(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global","update":{}}),
    );
    assert_eq!(static_code(&ambiguous), "kb_merge_history_ambiguous");

    // A clean source item still rejects a second update plan while the first is in flight.
    let second = self::fixture();
    let (category, _) = second.category("Busy root", None);
    let item = second.item(category, "busy item", "body", "active").0;
    let _ = item;
    second.ok("grant.grant", json!({"scopes":["read","write"]}));
    let first = second.ok(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global","update":{}}),
    );
    assert_eq!(first["job"]["status"], "planned");
    let busy_plan = second.err(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global","update":{}}),
    );
    assert_eq!(static_code(&busy_plan), "kb_merge_history_busy");
    let busy_preview = second.ok(
        "kb.merge.preview",
        json!({"source_scope":"workspace","update":{}}),
    );
    assert!(
        busy_preview["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|conflict| conflict["code"] == "kb_merge_history_busy")
    );
}

#[test]
fn merge_create_and_update_serialize_both_directions() {
    // A planned update job blocks every create plan on the same source.
    let source = fixture();
    let (category, _) = source.category("Reverse busy root", None);
    source.item(category, "reverse busy item", "body", "active");
    let read = source.ok("grant.grant", json!({"scopes":["read"]}));
    let read_grant = read["grants"][0]["grant_id"].as_str().unwrap().to_owned();
    let update = source.ok(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global","update":{}}),
    );
    assert_eq!(update["job"]["status"], "planned");
    let busy_create = source.err(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global"}),
    );
    assert_eq!(static_code(&busy_create), "kb_merge_history_busy");
    // Create preview stays read-only and grant-free while a job is active:
    // the new guard only gates plan/apply, it is not a read gate.
    source.ok("grant.revoke", json!({"grant_id":read_grant}));
    let preview = source.ok("kb.merge.preview", json!({"source_scope":"workspace"}));
    assert_eq!(preview["counts"]["items"], 1);
    assert!(preview.get("actions").is_none());
    assert!(preview.get("conflicts").is_none());
    // The planned update still applies: its own job is never counted as busy.
    source.ok("grant.grant", json!({"scopes":["write"]}));
    let update_digest = update["plan_digest"].as_str().unwrap().to_owned();
    let update_job = update["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let applied = source.ok(
        "kb.merge.apply",
        json!({"job_id":update_job,"plan_digest":update_digest,"confirm":true}),
    );
    assert_eq!(applied["job"]["status"], "completed");

    // A planned create job blocks an update plan and a second create plan,
    // yet applying the create job itself is allowed.
    let second = self::fixture();
    let (category, _) = second.category("Create busy root", None);
    second.item(category, "create busy item", "body", "active");
    second.ok("grant.grant", json!({"scopes":["read","write"]}));
    let create = second.ok(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global"}),
    );
    assert_eq!(create["job"]["status"], "planned");
    let busy_update = second.err(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global","update":{}}),
    );
    assert_eq!(static_code(&busy_update), "kb_merge_history_busy");
    let busy_create = second.err(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global"}),
    );
    assert_eq!(static_code(&busy_create), "kb_merge_history_busy");
    let create_digest = create["plan_digest"].as_str().unwrap().to_owned();
    let create_job = create["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let applied = second.ok(
        "kb.merge.apply",
        json!({"job_id":create_job,"plan_digest":create_digest,"confirm":true}),
    );
    assert_eq!(applied["job"]["status"], "completed");
    assert_eq!(
        second.ok("kb.item.list", json!({"scope":"global","status":"active"}))["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // A pre-fix database can hold a planned create job next to a planned
    // update job. Applying that create job must fail closed before any unit
    // writes into the shared target scope.
    let legacy = self::fixture();
    let (category, _) = legacy.category("Legacy dual root", None);
    legacy.item(category, "legacy dual item", "body", "active");
    legacy.ok("grant.grant", json!({"scopes":["read","write"]}));
    let create = legacy.ok(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global"}),
    );
    let create_job = create["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let create_digest = create["plan_digest"].as_str().unwrap().to_owned();
    // Park the create job without touching its planned units so the update
    // plan can run; restoring `planned` reproduces the pre-fix state.
    legacy
        .storage
        .lock()
        .unwrap()
        .kb_test_set_merge_job_status(create_job, "cancelled")
        .unwrap();
    let update = legacy.ok(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global","update":{}}),
    );
    assert_eq!(update["job"]["status"], "planned");
    let update_job = update["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    legacy
        .storage
        .lock()
        .unwrap()
        .kb_test_set_merge_job_status(create_job, "planned")
        .unwrap();
    // Every active status of the competing job must keep the create job out
    // of the shared target scope.
    for status in ["planned", "applying", "partial"] {
        legacy
            .storage
            .lock()
            .unwrap()
            .kb_test_set_merge_job_status(update_job, status)
            .unwrap();
        let blocked = legacy.err(
            "kb.merge.apply",
            json!({"job_id":create_job,"plan_digest":create_digest,"confirm":true}),
        );
        assert_eq!(static_code(&blocked), "kb_merge_history_busy");
        assert_eq!(
            legacy.ok("kb.item.list", json!({"scope":"global","status":"active"}))["items"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
    }
    let job = legacy.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":create_job}),
    );
    assert_eq!(job["job"]["status"], "planned");
    assert_eq!(job["job"]["counts"]["applied"], 0);
    assert_eq!(
        job["job"]["counts"]["pending"],
        create["units"].as_array().unwrap().len()
    );
}

#[test]
fn merge_update_target_revision_stale_does_not_write() {
    let fixture = fixture();
    let (category, _) = fixture.category("Stale update root", None);
    let item = fixture.item(category, "stale update", "body", "active").0;
    fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
    let created = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let created_digest = created["plan_digest"].as_str().unwrap().to_owned();
    let created_job = created["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let target = created["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|unit| unit["source_ref"] == item.to_string())
        .unwrap()["target_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fixture.ok(
        "kb.merge.apply",
        json!({"job_id":created_job,"plan_digest":created_digest,"confirm":true}),
    );
    let update = fixture.ok(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global","update":{}}),
    );
    let update_digest = update["plan_digest"].as_str().unwrap().to_owned();
    let update_job = update["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture.ok(
        "kb.item.update",
        json!({
            "scope":"global","id":target,"expected_revision":1,"title":"independent target edit"
        }),
    );
    let stale = fixture.err(
        "kb.merge.apply",
        json!({"job_id":update_job,"plan_digest":update_digest,"confirm":true}),
    );
    assert_eq!(static_code(&stale), "kb_merge_target_stale");
    let target_after = fixture.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(target_after["item"]["revision"], 2);
    assert_eq!(target_after["item"]["title"], "independent target edit");
    let job = fixture.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":update_job}),
    );
    assert_eq!(job["job"]["status"], "conflict");
}

#[test]
fn merge_update_history_target_evidence_or_relation_deletion_conflicts() {
    let fixture = fixture();
    let (category, _) = fixture.category("History deletion root", None);
    let first = fixture.item(category, "history first", "body", "active").0;
    let second = fixture.item(category, "history second", "body", "active").0;
    let evidence = fixture.ok(
        "kb.evidence.add",
        json!({
            "scope":"workspace","item_id":first,"kind":"manual",
            "locator":"history-note","excerpt":"history evidence"
        }),
    )["evidence"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture.ok(
        "kb.relation.create",
        json!({
            "scope":"workspace","from_item_id":first,"to_item_id":second,
            "relation_type":"association","process_note":"history process",
            "structure_note":"history structure","confidence":0.8,"evidence_ids":[evidence]
        }),
    );
    fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let mappings = plan["mappings"].as_array().unwrap();
    let target_evidence = mappings
        .iter()
        .find(|mapping| mapping["kind"] == "evidence")
        .unwrap()["target_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let target_relation = mappings
        .iter()
        .find(|mapping| mapping["kind"] == "relation")
        .unwrap()["target_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let digest = plan["plan_digest"].as_str().unwrap().to_owned();
    let job = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job,"plan_digest":digest,"confirm":true}),
    );
    fixture.ok(
        "kb.relation.delete",
        json!({"scope":"global","relation_id":target_relation}),
    );
    fixture.ok(
        "kb.evidence.remove",
        json!({"scope":"global","evidence_id":target_evidence}),
    );
    let conflict = fixture.err(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global","update":{}}),
    );
    assert!(
        matches!(
            static_code(&conflict).as_str(),
            "kb_merge_history_target_missing" | "kb_merge_target_modified"
        ),
        "unexpected code: {:?}",
        conflict
    );
}

#[test]
fn merge_update_source_deletion_does_not_delete_target() {
    let fixture = fixture();
    let (category, _) = fixture.category("Source deletion root", None);
    let item = fixture
        .item(category, "source deletion", "body", "active")
        .0;
    fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
    let created = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let created_digest = created["plan_digest"].as_str().unwrap().to_owned();
    let created_job = created["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let target = created["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|unit| unit["source_ref"] == item.to_string())
        .unwrap()["target_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fixture.ok(
        "kb.merge.apply",
        json!({"job_id":created_job,"plan_digest":created_digest,"confirm":true}),
    );
    fixture.ok(
        "kb.item.delete",
        json!({"scope":"workspace","id":item,"expected_revision":1,"confirm":true}),
    );
    let update = fixture.ok(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global","update":{}}),
    );
    assert_eq!(update["actions"]["create"], 0);
    assert_eq!(update["actions"]["update"], 0);
    let digest = update["plan_digest"].as_str().unwrap().to_owned();
    let job = update["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let applied = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job,"plan_digest":digest,"confirm":true}),
    );
    assert_eq!(applied["job"]["status"], "completed");
    let target_after = fixture.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(target_after["item"]["title"], "source deletion");
    assert_eq!(target_after["item"]["revision"], 1);
}

#[test]
fn merge_update_plan_mixes_create_and_update_items() {
    let fixture = fixture();
    let (category, _) = fixture.category("Mixed root", None);
    let existing = fixture.item(category, "mixed existing", "body", "active").0;
    fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
    let created = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let created_digest = created["plan_digest"].as_str().unwrap().to_owned();
    let created_job = created["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let existing_target = created["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|unit| unit["source_ref"] == existing.to_string())
        .unwrap()["target_id"]
        .as_str()
        .unwrap()
        .to_owned();
    fixture.ok(
        "kb.merge.apply",
        json!({"job_id":created_job,"plan_digest":created_digest,"confirm":true}),
    );
    let added = fixture.item(category, "mixed added", "body", "active").0;
    let update = fixture.ok(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global","update":{}}),
    );
    assert_eq!(update["actions"]["create"], 1);
    assert_eq!(update["actions"]["update"], 1);
    let units = update["units"].as_array().unwrap();
    let existing_unit = units
        .iter()
        .find(|unit| unit["source_ref"] == existing.to_string())
        .unwrap();
    let added_unit = units
        .iter()
        .find(|unit| unit["source_ref"] == added.to_string())
        .unwrap();
    assert_eq!(existing_unit["action"], "update");
    assert_eq!(existing_unit["base_target_revision"], 1);
    assert_eq!(added_unit["action"], "create");
    assert!(added_unit["base_target_revision"].is_null());
    let digest = update["plan_digest"].as_str().unwrap().to_owned();
    let job = update["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let applied = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job,"plan_digest":digest,"confirm":true}),
    );
    assert_eq!(applied["job"]["status"], "completed");
    let old_target = fixture.ok(
        "kb.item.get",
        json!({"scope":"global","id":existing_target}),
    );
    assert_eq!(old_target["item"]["revision"], 1);
    let global = fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}));
    assert_eq!(global["items"].as_array().unwrap().len(), 2);
    assert!(
        global["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["title"] == "mixed added" && item["revision"] == 1)
    );
}

#[test]
fn merge_update_preserves_target_independent_evidence_and_relations() {
    let fixture = fixture();
    let (category, _) = fixture.category("Independent root", None);
    let first = fixture
        .item(category, "independent first", "body", "active")
        .0;
    let second = fixture
        .item(category, "independent second", "body", "active")
        .0;
    fixture.ok(
        "kb.relation.create",
        json!({
            "scope":"workspace","from_item_id":first,"to_item_id":second,
            "relation_type":"association","process_note":"source relation",
            "structure_note":"source structure","confidence":0.8
        }),
    );
    fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let mut targets = std::collections::HashMap::new();
    for unit in plan["units"].as_array().unwrap() {
        if unit["kind"] == "item" {
            targets.insert(
                unit["source_ref"].as_str().unwrap().to_owned(),
                unit["target_id"].as_str().unwrap().to_owned(),
            );
        }
    }
    let target_first = targets[&first.to_string()].clone();
    let target_second = targets[&second.to_string()].clone();
    let digest = plan["plan_digest"].as_str().unwrap().to_owned();
    let job = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job,"plan_digest":digest,"confirm":true}),
    );
    fixture.ok(
        "kb.evidence.add",
        json!({
            "scope":"global","item_id":target_first,"kind":"manual",
            "locator":"target-only-note","excerpt":"target-only evidence"
        }),
    );
    fixture.ok(
        "kb.relation.create",
        json!({
            "scope":"global","from_item_id":target_first,"to_item_id":target_second,
            "relation_type":"dependency","direction":"forward",
            "process_note":"target-only relation","structure_note":"target-only structure",
            "confidence":0.6
        }),
    );
    let source_revision =
        fixture.ok("kb.item.get", json!({"scope":"workspace","id":first}))["item"]["revision"]
            .as_u64()
            .unwrap();
    fixture.ok(
        "kb.item.update",
        json!({
            "scope":"workspace","id":first,"expected_revision":source_revision,
            "title":"independent first v2"
        }),
    );
    let update = fixture.ok(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global","update":{}}),
    );
    let update_digest = update["plan_digest"].as_str().unwrap().to_owned();
    let update_job = update["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let applied = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":update_job,"plan_digest":update_digest,"confirm":true}),
    );
    assert_eq!(applied["job"]["status"], "completed");
    let target = fixture.ok("kb.item.get", json!({"scope":"global","id":target_first}));
    assert_eq!(target["item"]["title"], "independent first v2");
    assert!(
        target["item"]["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|evidence| evidence["locator"] == "target-only-note")
    );
    let graph = fixture.ok(
        "kb.relation.list",
        json!({"scope":"global","item_id":target_first,"depth":1}),
    );
    assert!(
        graph["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| edge["process_note"] == "target-only relation")
    );
    assert!(
        graph["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| edge["process_note"] == "source relation")
    );
}

#[test]
fn merge_plan_rejects_scope_update_and_grant_boundaries() {
    let fixture = fixture();
    let bad_scope = fixture.err("kb.merge.preview", json!({"source_scope":"global"}));
    assert_eq!(static_code(&bad_scope), "kb_merge_scope_unsupported");
    let preview_drafts = fixture.err(
        "kb.merge.preview",
        json!({"source_scope":"workspace","include":{"drafts":true}}),
    );
    assert_eq!(static_code(&preview_drafts), "kb_merge_scope_unsupported");
    let update_preview_no_grant = fixture.err(
        "kb.merge.preview",
        json!({"source_scope":"workspace","update":{}}),
    );
    assert_eq!(static_code(&update_preview_no_grant), "kb_grant_denied");
    let no_read = fixture.err(
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global"}),
    );
    assert_eq!(static_code(&no_read), "kb_grant_denied");
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let drafts = fixture.err(
        "kb.merge.plan",
        json!({
            "source_scope":"workspace","target_scope":"global",
            "include":{"drafts":true}
        }),
    );
    assert_eq!(static_code(&drafts), "kb_merge_scope_unsupported");
    let update = fixture.err(
        "kb.merge.plan",
        json!({
            "source_scope":"workspace","target_scope":"global",
            "item_mappings":[{"source_item_id":Uuid::new_v4()}]
        }),
    );
    assert_eq!(static_code(&update), "kb_invalid_params");
    let update_mode = fixture.err(
        "kb.merge.plan",
        json!({
            "source_scope":"workspace","target_scope":"global",
            "update":{"target_item_id":Uuid::new_v4()}
        }),
    );
    assert_eq!(static_code(&update_mode), "kb_invalid_params");
    let explicit_empty = fixture.err(
        "kb.merge.plan",
        json!({
            "source_scope":"workspace","target_scope":"global",
            "update":{"source_item_ids":[]}
        }),
    );
    assert_eq!(static_code(&explicit_empty), "kb_merge_update_empty");
}

#[test]
fn merge_partial_capacity_keeps_source_and_reports_partial() {
    let fixture = fixture_with(KbLimits {
        max_total_bytes: 1_000,
        max_item_bytes: 700,
        evidence_max_bytes: 128,
        revision_retention: 50,
    });
    let (category, _) = fixture.category("Partial", None);
    let mut source_ids = Vec::new();
    for suffix in ["one", "two"] {
        let item = fixture.ok(
            "kb.item.create",
            json!({
                "scope":"workspace","category_id":category,"title":format!("partial {suffix}"),
                "body":"b".repeat(300),"process":"p","structure":"s",
                "relation_summary":"r","status":"active"
            }),
        );
        source_ids.push(item["item"]["id"].clone());
    }
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let global_category = fixture.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Global prefill"}),
    )["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture.ok(
        "kb.item.create",
        json!({
            "scope":"global","category_id":global_category,"title":"prefill target",
            "body":"p".repeat(300),"process":"p","structure":"s",
            "relation_summary":"r","status":"active"
        }),
    );
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let applied = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(applied["job"]["status"], "partial");
    assert_eq!(applied["job"]["counts"]["applied"], 1);
    assert_eq!(applied["job"]["counts"]["failed"], 1);
    assert_eq!(applied["job"]["error"]["code"], "kb_capacity_full");
    let global_items = fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}));
    assert_eq!(global_items["items"].as_array().unwrap().len(), 2);
    for source_id in source_ids {
        let source = fixture.ok("kb.item.get", json!({"scope":"workspace","id":source_id}));
        assert_eq!(source["item"]["status"], "active");
    }
}

#[test]
fn merge_stale_source_marks_conflict_without_target_writes() {
    let fixture = fixture();
    let (category, _) = fixture.category("Stale", None);
    let item = fixture.ok(
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"stale item",
            "body":"body","process":"p","structure":"s","relation_summary":"r",
            "status":"active"
        }),
    );
    let item_id = item["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let revision = item["item"]["revision"].as_u64().unwrap();
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    // Capture the source digest from a read-only preview so the plan-level
    // stale check runs before any merge job exists on this source.
    let preview = fixture.ok("kb.merge.preview", json!({"source_scope":"workspace"}));
    let source_digest = preview["source_digest"].as_str().unwrap().to_owned();
    fixture.ok(
        "kb.item.update",
        json!({
            "scope":"workspace","id":item_id,"expected_revision":revision,
            "title":"stale item changed"
        }),
    );
    let stale_plan = fixture.err(
        "kb.merge.plan",
        json!({"source_scope":"workspace","expected_source_digest":source_digest}),
    );
    assert_eq!(static_code(&stale_plan), "kb_merge_plan_stale");
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let changed = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item_id}));
    fixture.ok(
        "kb.item.update",
        json!({
            "scope":"workspace","id":item_id,
            "expected_revision":changed["item"]["revision"],
            "title":"stale item changed again"
        }),
    );
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let stale = fixture.err(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(static_code(&stale), "kb_merge_plan_stale");
    let job = fixture.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    );
    assert_eq!(job["job"]["status"], "conflict");
    let global_items = fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}));
    assert_eq!(global_items["items"].as_array().unwrap().len(), 0);
}

#[test]
fn merge_cancel_uses_job_revision_and_prevents_unexecuted_units() {
    let fixture = fixture();
    let (category, _) = fixture.category("Cancel", None);
    fixture.ok(
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"cancel item",
            "body":"body","process":"p","structure":"s","relation_summary":"r",
            "status":"active"
        }),
    );
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let missing_revision = fixture.err("kb.merge.cancel", json!({"job_id":job_id}));
    assert_eq!(static_code(&missing_revision), "kb_invalid_params");
    let no_write = fixture.err(
        "kb.merge.cancel",
        json!({"job_id":job_id,"expected_revision":1}),
    );
    assert_eq!(static_code(&no_write), "kb_grant_denied");
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let wrong = fixture.err(
        "kb.merge.cancel",
        json!({"job_id":job_id,"expected_revision":99}),
    );
    assert_eq!(static_code(&wrong), "kb_merge_revision_mismatch");
    assert_eq!(wrong.data.as_ref().unwrap()["current_revision"], 1);
    let cancelled = fixture.ok(
        "kb.merge.cancel",
        json!({"job_id":job_id,"expected_revision":1}),
    );
    assert_eq!(cancelled["job"]["status"], "cancelled");
    assert_eq!(cancelled["job"]["counts"]["skipped"], 1);
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let after = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(after["job"]["status"], "cancelled");
    let global_items = fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}));
    assert_eq!(global_items["items"].as_array().unwrap().len(), 0);
}

#[test]
fn merge_apply_reentry_resumes_applying_job_after_reopen() {
    let fixture = fixture();
    let (category, _) = fixture.category("Reentry", None);
    fixture.ok(
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"reentry item",
            "body":"body","process":"p","structure":"s","relation_summary":"r",
            "status":"active"
        }),
    );
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_start(
            KbScope::Workspace,
            job_id,
            &plan_digest,
            "test",
            &KbLimits::default(),
        )
        .unwrap();
    let Fixture {
        _root,
        storage,
        service,
        workspace,
        protected_roots,
    } = fixture;
    drop(service);
    drop(storage);
    let data = _root.path().join("data");
    let reopened = Storage::open(&data, &workspace).unwrap();
    let storage = Arc::new(Mutex::new(reopened));
    let service =
        KbService::new(storage, &workspace, KbLimits::default(), protected_roots).unwrap();
    service
        .handle("grant.grant", json!({"scopes":["read","write"]}), SUBJECT)
        .unwrap();
    let applied = service
        .handle(
            "kb.merge.apply",
            json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
            SUBJECT,
        )
        .unwrap();
    assert_eq!(applied["job"]["status"], "completed");
    assert_eq!(applied["job"]["counts"]["applied"], 1);
    let global = service
        .handle(
            "kb.item.list",
            json!({"scope":"global","status":"active"}),
            SUBJECT,
        )
        .unwrap();
    assert_eq!(global["items"].as_array().unwrap().len(), 1);
}

#[test]
fn merge_preview_plan_copy_only_active_items_and_exclude_proposals() {
    let fixture = fixture();
    let (category, _) = fixture.category("Active only", None);
    let active = fixture.item(category, "active copy", "body", "active");
    fixture.item(category, "draft copy", "body", "draft");
    let proposal = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":active.0,"base_revision":active.1,
            "candidate":{"title":"proposal candidate"},"reason":"pending for merge exclusion"
        }),
    );
    let preview = fixture.ok("kb.merge.preview", json!({"source_scope":"workspace"}));
    assert_eq!(preview["counts"]["items"], 1);
    assert_eq!(preview["excluded"]["drafts"], 1);
    assert_eq!(preview["excluded"]["pending_proposals"], 1);
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    assert_eq!(plan["units"].as_array().unwrap().len(), 1);
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let applied = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(applied["job"]["status"], "completed");
    let global = fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}));
    assert_eq!(global["items"].as_array().unwrap().len(), 1);
    assert_eq!(global["items"][0]["title"], "active copy");
    let still_pending = fixture.ok(
        "kb.proposal.get",
        json!({"scope":"workspace","proposal_id":proposal["proposal"]["id"]}),
    );
    assert_eq!(still_pending["proposal"]["status"], "pending_review");
}

#[test]
fn merge_apply_rechecks_write_grant_after_applied_units_and_resumes() {
    let fixture = fixture();
    let (category, _) = fixture.category("Grant step", None);
    for title in ["grant one", "grant two"] {
        fixture.item(category, title, "body", "active");
    }
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    let started = fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_start(
            KbScope::Workspace,
            job_id,
            &plan_digest,
            "test",
            &KbLimits::default(),
        )
        .unwrap();
    assert_eq!(started["job"]["status"], "applying");
    let stepped = fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_step(KbScope::Workspace, job_id, "test", &KbLimits::default())
        .unwrap();
    assert_eq!(stepped["job"]["counts"]["applied"], 1);
    let denied = fixture.err(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(static_code(&denied), "kb_grant_denied");
    let applying = fixture.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    );
    assert_eq!(applying["job"]["status"], "applying");
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let resumed = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(resumed["job"]["status"], "completed");
    assert_eq!(resumed["job"]["counts"]["applied"], 2);
    let global = fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}));
    assert_eq!(global["items"].as_array().unwrap().len(), 2);
}

#[test]
fn concurrent_merge_apply_creates_one_target_copy_per_unit() {
    let fixture = fixture();
    let (category, _) = fixture.category("Concurrent merge", None);
    fixture.item(category, "concurrent merge item", "body", "active");
    fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    let results = std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            fixture.call(
                "kb.merge.apply",
                json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
            )
        });
        let second = scope.spawn(|| {
            fixture.call(
                "kb.merge.apply",
                json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
            )
        });
        (first.join().unwrap(), second.join().unwrap())
    });
    assert!(results.0.is_ok(), "{:?}", results.0);
    assert!(results.1.is_ok(), "{:?}", results.1);
    let global = fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}));
    assert_eq!(global["items"].as_array().unwrap().len(), 1);
    let job = fixture.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    );
    assert_eq!(job["job"]["counts"]["applied"], 1);
    assert_eq!(job["job"]["counts"]["pending"], 0);
}

#[test]
fn merge_relation_does_not_overwrite_existing_different_target_relation() {
    let fixture = fixture();
    let (category, _) = fixture.category("Relation conflict", None);
    let first = fixture
        .item(category, "relation source one", "body", "active")
        .0;
    let second = fixture
        .item(category, "relation source two", "body", "active")
        .0;
    fixture.ok(
        "kb.relation.create",
        json!({
            "scope":"workspace","from_item_id":first,"to_item_id":second,
            "relation_type":"association","process_note":"source relation note",
            "structure_note":"source relation structure"
        }),
    );
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    let mut target_items = std::collections::HashMap::new();
    let mut relation_target = None;
    for unit in plan["units"].as_array().unwrap() {
        if unit["kind"] == "item" {
            target_items.insert(
                unit["source_ref"].as_str().unwrap().to_owned(),
                unit["target_id"].as_str().unwrap().parse::<Uuid>().unwrap(),
            );
        } else if unit["kind"] == "relation" {
            relation_target = Some(unit["target_id"].as_str().unwrap().parse::<Uuid>().unwrap());
        }
    }
    assert!(relation_target.is_some());
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_start(
            KbScope::Workspace,
            job_id,
            &plan_digest,
            "test",
            &KbLimits::default(),
        )
        .unwrap();
    for _ in 0..2 {
        fixture
            .storage
            .lock()
            .unwrap()
            .kb_merge_apply_step(KbScope::Workspace, job_id, "test", &KbLimits::default())
            .unwrap();
    }
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    fixture.ok(
        "kb.relation.create",
        json!({
            "scope":"global","from_item_id":target_items[&first.to_string()],
            "to_item_id":target_items[&second.to_string()],
            "relation_type":"association","process_note":"target relation note",
            "structure_note":"target relation structure"
        }),
    );
    let stale = fixture.err(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(static_code(&stale), "kb_merge_target_stale");
    let job = fixture.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    );
    assert_eq!(job["job"]["status"], "conflict");
    assert_eq!(job["job"]["counts"]["applied"], 2);
    let target_graph = fixture.ok(
        "kb.relation.list",
        json!({"scope":"global","item_id":target_items[&first.to_string()],"depth":1}),
    );
    assert_eq!(target_graph["edges"].as_array().unwrap().len(), 1);
    assert_eq!(
        target_graph["edges"][0]["process_note"],
        "target relation note"
    );
    let source_graph = fixture.ok(
        "kb.relation.list",
        json!({"scope":"workspace","item_id":first,"depth":1}),
    );
    assert_eq!(source_graph["edges"].as_array().unwrap().len(), 1);
    assert_eq!(
        source_graph["edges"][0]["process_note"],
        "source relation note"
    );
}

#[test]
fn merge_category_paths_are_recreated_with_parent_relationships() {
    let fixture = fixture();
    let (root, _) = fixture.category("Path root", None);
    let child = fixture.ok(
        "kb.category.create",
        json!({"scope":"workspace","name":"Path child","parent_id":root}),
    )["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture.item(child, "nested category item", "body", "active");
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let mut target_categories = std::collections::HashMap::new();
    for mapping in plan["mappings"].as_array().unwrap() {
        if mapping["kind"] == "category" {
            target_categories.insert(
                mapping["source_ref"].as_str().unwrap().to_owned(),
                mapping["target_id"]
                    .as_str()
                    .unwrap()
                    .parse::<Uuid>()
                    .unwrap(),
            );
        }
    }
    let target_root = target_categories[&root.to_string()];
    let target_child = target_categories[&child.to_string()];
    assert_ne!(target_root, target_child);
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let applied = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(applied["job"]["status"], "completed");
    let categories = fixture.ok("kb.category.list", json!({"scope":"global"}));
    let categories = categories["categories"].as_array().unwrap();
    let root_row = categories
        .iter()
        .find(|category| category["id"] == json!(target_root))
        .unwrap();
    assert_eq!(root_row["parent_id"], Value::Null);
    assert_eq!(root_row["name"], "Path root");
    let child_row = categories
        .iter()
        .find(|category| category["id"] == json!(target_child))
        .unwrap();
    assert_eq!(child_row["parent_id"], json!(target_root));
    assert_eq!(child_row["name"], "Path child");
}

#[test]
fn merge_plan_operation_id_replays_the_same_job_and_rejects_reuse() {
    let fixture = fixture();
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let operation = Uuid::new_v4();
    let params = json!({
        "source_scope":"workspace","target_scope":"global",
        "operation_id":operation
    });
    let first = fixture.ok("kb.merge.plan", params.clone());
    let second = fixture.ok("kb.merge.plan", params);
    assert_eq!(first["job"]["id"], second["job"]["id"]);
    assert_eq!(first["plan_digest"], second["plan_digest"]);
    let reused = fixture.err(
        "kb.merge.plan",
        json!({
            "source_scope":"workspace","target_scope":"global",
            "operation_id":operation,
            "expected_source_digest":"0".repeat(64)
        }),
    );
    assert_eq!(static_code(&reused), "kb_operation_reused");
}

#[test]
fn merge_selected_item_becoming_draft_marks_apply_conflict() {
    let fixture = fixture();
    let (category, _) = fixture.category("Selected stale", None);
    let item = fixture.item(category, "selected stale item", "body", "active");
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok(
        "kb.merge.plan",
        json!({"source_scope":"workspace","item_ids":[item.0]}),
    );
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    fixture.ok(
        "kb.item.update",
        json!({
            "scope":"workspace","id":item.0,"expected_revision":item.1,
            "status":"draft"
        }),
    );
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let stale = fixture.err(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(static_code(&stale), "kb_merge_plan_stale");
    let job = fixture.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    );
    assert_eq!(job["job"]["status"], "conflict");
    assert_eq!(
        fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}))["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

fn busy_run(fixture: &Fixture) -> (Uuid, Uuid) {
    let session = fixture
        .storage
        .lock()
        .unwrap()
        .create_session(Uuid::new_v4(), "merge busy source")
        .unwrap()
        .id;
    let run = fixture
        .storage
        .lock()
        .unwrap()
        .create_run(session, Uuid::new_v4())
        .unwrap()
        .id;
    (session, run)
}

fn finish_run(fixture: &Fixture, run: Uuid) {
    fixture
        .storage
        .lock()
        .unwrap()
        .update_run(run, "completed", 0, 0, None)
        .unwrap();
}

#[test]
fn merge_plan_and_apply_start_return_source_busy_best_effort() {
    let fixture = fixture();
    let (category, _) = fixture.category("Busy gate", None);
    fixture.item(category, "busy gate item", "body", "active");
    let (_, run) = busy_run(&fixture);
    let preview = fixture.ok("kb.merge.preview", json!({"source_scope":"workspace"}));
    assert_eq!(preview["busy"]["busy"], true);
    assert_eq!(preview["busy"]["authoritative"], false);
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let busy_plan = fixture.err("kb.merge.plan", json!({"source_scope":"workspace"}));
    assert_eq!(static_code(&busy_plan), "kb_merge_source_busy");
    assert_eq!(busy_plan.data.as_ref().unwrap()["authoritative"], false);
    finish_run(&fixture, run);
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let (_, second_run) = busy_run(&fixture);
    let busy_apply = fixture.err(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(static_code(&busy_apply), "kb_merge_source_busy");
    let planned = fixture.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    );
    assert_eq!(planned["job"]["status"], "planned");
    finish_run(&fixture, second_run);
    let applied = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(applied["job"]["status"], "completed");
}

#[test]
fn merge_apply_step_stops_on_new_busy_without_writing_units() {
    let fixture = fixture();
    let (category, _) = fixture.category("Busy step", None);
    fixture.item(category, "busy step item", "body", "active");
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_start(
            KbScope::Workspace,
            job_id,
            &plan_digest,
            "test",
            &KbLimits::default(),
        )
        .unwrap();
    let (_, run) = busy_run(&fixture);
    let stepped = fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_step(KbScope::Workspace, job_id, "test", &KbLimits::default())
        .unwrap();
    assert_eq!(stepped["job"]["status"], "partial");
    assert_eq!(stepped["job"]["error"]["code"], "kb_merge_source_busy");
    assert_eq!(stepped["job"]["counts"]["applied"], 0);
    assert_eq!(stepped["job"]["counts"]["pending"], 1);
    assert_eq!(
        fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}))["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    finish_run(&fixture, run);
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let resumed = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(resumed["job"]["status"], "completed");
    assert_eq!(resumed["job"]["counts"]["applied"], 1);
}

#[test]
fn merge_planned_apply_rejects_target_category_rename_and_move() {
    let fixture = fixture();
    let (source, _) = fixture.category("Target root", None);
    fixture.item(source, "target rename item", "body", "active");
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let target_root = fixture.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Target root"}),
    )["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let target_mapping = plan["mappings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|mapping| mapping["kind"] == "category")
        .unwrap();
    assert_eq!(target_mapping["target_id"], json!(target_root));
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_rename_category(KbScope::Global, target_root, "Target renamed", None)
        .unwrap();
    let stale = fixture.err(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(static_code(&stale), "kb_merge_target_stale");
    let job = fixture.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    );
    assert_eq!(job["job"]["status"], "conflict");
    assert_eq!(
        fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}))["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn merge_resume_rejects_target_category_move_after_item_applied() {
    let fixture = fixture();
    let (source, _) = fixture.category("Resume root", None);
    fixture.item(source, "resume move item", "body", "active");
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let target_root = fixture.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Resume root"}),
    )["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let target_parent = fixture.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Resume moved parent"}),
    )["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_start(
            KbScope::Workspace,
            job_id,
            &plan_digest,
            "test",
            &KbLimits::default(),
        )
        .unwrap();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_step(KbScope::Workspace, job_id, "test", &KbLimits::default())
        .unwrap();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_rename_category(
            KbScope::Global,
            target_root,
            "Resume root",
            Some(target_parent),
        )
        .unwrap();
    let stale = fixture.err(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(static_code(&stale), "kb_merge_target_stale");
    let job = fixture.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    );
    assert_eq!(job["job"]["status"], "conflict");
    assert_eq!(
        fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}))["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn merge_planned_apply_rejects_target_tag_rename() {
    let fixture = fixture();
    let (category, _) = fixture.category("Tag rename", None);
    let (source_tag, _) = fixture.tag("Target tag");
    fixture.ok(
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"tag rename item",
            "body":"body","process":"p","structure":"s","relation_summary":"r",
            "status":"active","tags":[source_tag]
        }),
    );
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let target_tag = fixture.ok(
        "kb.tag.create",
        json!({"scope":"global","name":"Target tag"}),
    )["tag"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let target_mapping = plan["mappings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|mapping| mapping["kind"] == "tag")
        .unwrap();
    assert_eq!(target_mapping["target_id"], json!(target_tag));
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_rename_tag(KbScope::Global, target_tag, "Target tag renamed")
        .unwrap();
    let stale = fixture.err(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(static_code(&stale), "kb_merge_target_stale");
    let job = fixture.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    );
    assert_eq!(job["job"]["status"], "conflict");
}

#[test]
fn merge_relation_endpoint_change_after_item_apply_stops_before_relation_write() {
    let fixture = fixture();
    let (category, _) = fixture.category("Endpoint change", None);
    let first = fixture.item(category, "endpoint first", "body", "active");
    let second = fixture.item(category, "endpoint second", "body", "active");
    fixture.ok(
        "kb.relation.create",
        json!({
            "scope":"workspace","from_item_id":first.0,"to_item_id":second.0,
            "relation_type":"association","process_note":"endpoint relation",
            "structure_note":"endpoint structure","confidence":0.5,"evidence_ids":[]
        }),
    );
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_start(
            KbScope::Workspace,
            job_id,
            &plan_digest,
            "test",
            &KbLimits::default(),
        )
        .unwrap();
    for _ in 0..2 {
        fixture
            .storage
            .lock()
            .unwrap()
            .kb_merge_apply_step(KbScope::Workspace, job_id, "test", &KbLimits::default())
            .unwrap();
    }
    let revision =
        fixture.ok("kb.item.get", json!({"scope":"workspace","id":first.0}))["item"]["revision"]
            .as_u64()
            .unwrap();
    fixture.ok(
        "kb.item.update",
        json!({"scope":"workspace","id":first.0,"expected_revision":revision,"title":"endpoint changed"}),
    );
    let stepped = fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_step(KbScope::Workspace, job_id, "test", &KbLimits::default())
        .unwrap();
    assert_eq!(stepped["job"]["status"], "partial");
    assert_eq!(stepped["job"]["counts"]["applied"], 2);
    assert_eq!(stepped["job"]["counts"]["conflict"], 1);
    assert_eq!(stepped["job"]["error"]["code"], "kb_merge_plan_stale");
    let target_items = fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}));
    assert_eq!(target_items["items"].as_array().unwrap().len(), 2);
    let first_target = &target_items["items"][0]["id"];
    let graph = fixture.ok(
        "kb.relation.list",
        json!({"scope":"global","item_id":first_target,"depth":1}),
    );
    assert_eq!(graph["edges"].as_array().unwrap().len(), 0);
}

#[test]
fn merge_apply_mid_start_grant_revoke_bookkeeps_partial_and_resumes() {
    let fixture = fixture();
    let (category, _) = fixture.category("Grant lost", None);
    fixture.item(category, "grant lost item", "body", "active");
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    let write_grant = fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let write_grant_id = write_grant["grants"][0]["grant_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let partial = fixture
        .service
        .kb_test_merge_apply_with_after_start_hook(
            SUBJECT,
            json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
            &|| {
                fixture
                    .service
                    .grants()
                    .revoke(SUBJECT, write_grant_id)
                    .unwrap();
            },
        )
        .unwrap();
    assert_eq!(partial["job"]["status"], "partial");
    assert_eq!(partial["job"]["error"]["code"], "kb_grant_denied");
    assert_eq!(partial["job"]["counts"]["applied"], 0);
    assert_eq!(partial["job"]["counts"]["pending"], 1);
    let observable = fixture.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    );
    assert_eq!(observable["job"]["status"], "partial");
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let resumed = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(resumed["job"]["status"], "completed");
    assert_eq!(resumed["job"]["counts"]["applied"], 1);
    assert_eq!(
        fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}))["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn merge_resume_rejects_target_tag_rename_after_item_applied() {
    let fixture = fixture();
    let (category, _) = fixture.category("Resume tag", None);
    let (source_tag, _) = fixture.tag("Resume tag name");
    fixture.ok(
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"resume tag item",
            "body":"body","process":"p","structure":"s","relation_summary":"r",
            "status":"active","tags":[source_tag]
        }),
    );
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let target_tag = fixture.ok(
        "kb.tag.create",
        json!({"scope":"global","name":"Resume tag name"}),
    )["tag"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_start(
            KbScope::Workspace,
            job_id,
            &plan_digest,
            "test",
            &KbLimits::default(),
        )
        .unwrap();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_step(KbScope::Workspace, job_id, "test", &KbLimits::default())
        .unwrap();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_rename_tag(KbScope::Global, target_tag, "Resume tag renamed")
        .unwrap();
    let stale = fixture.err(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(static_code(&stale), "kb_merge_target_stale");
    let job = fixture.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    );
    assert_eq!(job["job"]["status"], "conflict");
    assert_eq!(
        fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}))["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn merge_apply_step_archives_into_partial_control_state_and_resumes() {
    let fixture = fixture();
    let (category, _) = fixture.category("Archive step", None);
    fixture.item(category, "archive step item", "body", "active");
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_start(
            KbScope::Workspace,
            job_id,
            &plan_digest,
            "test",
            &KbLimits::default(),
        )
        .unwrap();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Global, true)
        .unwrap();
    let stepped = fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_step(KbScope::Workspace, job_id, "test", &KbLimits::default())
        .unwrap();
    assert_eq!(stepped["job"]["status"], "partial");
    assert_eq!(stepped["job"]["error"]["code"], "kb_scope_archived");
    assert_eq!(stepped["job"]["counts"]["applied"], 0);
    assert_eq!(stepped["job"]["counts"]["pending"], 1);
    assert_eq!(
        fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}))["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Global, false)
        .unwrap();
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let resumed = fixture.ok(
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    );
    assert_eq!(resumed["job"]["status"], "completed");
    assert_eq!(resumed["job"]["counts"]["applied"], 1);
    assert_eq!(
        fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}))["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn merge_apply_step_rejects_external_target_item_tampering_before_next_unit() {
    let fixture = fixture();
    let (category, _) = fixture.category("Step target tamper", None);
    fixture.item(category, "step tamper first", "body", "active");
    fixture.item(category, "step tamper second", "body", "active");
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", json!({"source_scope":"workspace"}));
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_start(
            KbScope::Workspace,
            job_id,
            &plan_digest,
            "test",
            &KbLimits::default(),
        )
        .unwrap();
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_step(KbScope::Workspace, job_id, "test", &KbLimits::default())
        .unwrap();
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let target = fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}));
    let target_item = target["items"][0]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let target_revision = target["items"][0]["revision"].as_u64().unwrap();
    fixture.ok(
        "kb.item.update",
        json!({
            "scope":"global","id":target_item,"expected_revision":target_revision,
            "title":"externally tampered target"
        }),
    );
    let tampered = fixture
        .storage
        .lock()
        .unwrap()
        .kb_merge_apply_step(KbScope::Workspace, job_id, "test", &KbLimits::default())
        .unwrap_err();
    assert_eq!(static_code(&tampered), "kb_merge_target_stale");
    let job = fixture.ok(
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    );
    assert_eq!(job["job"]["status"], "conflict");
    assert_eq!(job["job"]["counts"]["applied"], 1);
    assert_eq!(job["job"]["counts"]["pending"], 1);
    assert_eq!(job["job"]["counts"]["failed"], 0);
    assert_eq!(
        fixture.ok("kb.item.list", json!({"scope":"global","status":"active"}))["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let first_target = fixture.ok("kb.item.get", json!({"scope":"global","id":target_item}));
    assert_eq!(first_target["item"]["title"], "externally tampered target");
}

fn evidence_id(value: &Value) -> Uuid {
    value["evidence"]["id"].as_str().unwrap().parse().unwrap()
}

fn proposal_id(value: &Value) -> Uuid {
    value["proposal"]["id"].as_str().unwrap().parse().unwrap()
}

fn add_evidence(
    fixture: &Fixture,
    item: Uuid,
    kind: &str,
    locator: &str,
    excerpt: &str,
    captured_at: Option<&str>,
) -> Value {
    let mut params = json!({
        "scope":"workspace","item_id":item,"kind":kind,"locator":locator,"excerpt":excerpt
    });
    if let Some(captured_at) = captured_at {
        params["captured_at"] = json!(captured_at);
    }
    fixture.ok("kb.evidence.add", params)
}

fn evidence_item(detail: &Value, id: Uuid) -> &Value {
    detail["item"]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|evidence| evidence["id"] == json!(id))
        .unwrap()
}

#[test]
fn proposal_evidence_replacement_is_atomic_once_and_preserves_identity() {
    let fixture = fixture();
    let (category, _) = fixture.category("Evidence proposal root", None);
    let (item, _) = fixture.item(category, "evidence proposal", "body", "active");
    let first = add_evidence(
        &fixture,
        item,
        "file",
        "docs/first.md",
        "first excerpt",
        Some("2026-01-01T00:00:00Z"),
    );
    let second = add_evidence(
        &fixture,
        item,
        "url",
        "https://example.invalid/second",
        "second excerpt",
        Some("2026-01-02T00:00:00Z"),
    );
    let removed = add_evidence(
        &fixture,
        item,
        "manual",
        "remove/me",
        "remove excerpt",
        Some("2026-01-03T00:00:00Z"),
    );
    let first_id = evidence_id(&first);
    let second_id = evidence_id(&second);
    let removed_id = evidence_id(&removed);
    let before = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    let first_before = evidence_item(&before, first_id).clone();
    let second_before = evidence_item(&before, second_id).clone();
    let base = before["item"]["revision"].as_u64().unwrap();
    let revisions_before = fixture.ok(
        "kb.revision.list",
        json!({"scope":"workspace","item_id":item,"limit":100}),
    )["total"]
        .as_u64()
        .unwrap();

    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{
                "title":"evidence proposal updated",
                "confidence":0.9,
                "evidence":[
                    {"id":first_id,"kind":"manual","locator":"  docs/renamed.md  ","excerpt":"changed excerpt","captured_at":"2026-09-01T00:00:00Z"},
                    {"id":second_id,"kind":"url","locator":"https://example.invalid/second"},
                    {"kind":"session","locator":"session/abc","excerpt":"new excerpt"}
                ]
            },
            "reason":"review evidence replacement"
        }),
    );
    let proposal = proposal_id(&created);
    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal,"expected_revision":1}),
    );
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["proposal"]["revision"], 2);
    assert_eq!(approved["item"]["revision"], base + 1);
    assert_eq!(approved["item"]["title"], "evidence proposal updated");
    assert_eq!(approved["item"]["confidence"], 0.9);
    assert_eq!(approved["item"]["evidence"].as_array().unwrap().len(), 3);
    let first_after = evidence_item(&approved, first_id);
    assert_eq!(first_after["kind"], "manual");
    assert_eq!(first_after["locator"], "docs/renamed.md");
    assert_eq!(first_after["excerpt"], "changed excerpt");
    assert_eq!(first_after["captured_at"], "2026-09-01T00:00:00Z");
    assert_eq!(first_after["created_at"], first_before["created_at"]);
    let second_after = evidence_item(&approved, second_id);
    assert_eq!(second_after["kind"], "url");
    assert_eq!(second_after["excerpt"], "");
    assert_eq!(second_after["captured_at"], second_before["captured_at"]);
    assert_eq!(second_after["created_at"], second_before["created_at"]);
    assert!(
        approved["item"]["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .all(|evidence| evidence["id"] != json!(removed_id))
    );
    let new_evidence = approved["item"]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|evidence| evidence["id"] != json!(first_id) && evidence["id"] != json!(second_id))
        .unwrap();
    assert_eq!(new_evidence["kind"], "session");
    assert_eq!(new_evidence["locator"], "session/abc");
    assert_eq!(new_evidence["excerpt"], "new excerpt");
    assert!(new_evidence["id"].as_str().unwrap().parse::<Uuid>().is_ok());
    assert!(
        chrono::DateTime::parse_from_rfc3339(new_evidence["captured_at"].as_str().unwrap()).is_ok()
    );
    let new_id: Uuid = new_evidence["id"].as_str().unwrap().parse().unwrap();

    let revisions = fixture.ok(
        "kb.revision.list",
        json!({"scope":"workspace","item_id":item,"limit":100}),
    );
    assert_eq!(revisions["total"].as_u64().unwrap(), revisions_before + 1);
    let latest = &revisions["revisions"][0];
    assert_eq!(latest["seq"], base + 1);
    assert_eq!(latest["change_summary"], "proposal.approved");
    let changed_evidence = &latest["changed"]["evidence"];
    assert_eq!(changed_evidence["before"].as_array().unwrap().len(), 3);
    assert_eq!(changed_evidence["after"].as_array().unwrap().len(), 3);
    assert!(
        changed_evidence["after"]
            .as_array()
            .unwrap()
            .iter()
            .any(|evidence| evidence["id"] == json!(new_id))
    );

    let repeated = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal,"expected_revision":1}),
    );
    assert_eq!(repeated["proposal"]["revision"], 2);
    assert_eq!(repeated["item"]["revision"], base + 1);
    let repeated_evidence = repeated["item"]["evidence"].as_array().unwrap();
    assert_eq!(repeated_evidence.len(), 3);
    assert!(
        repeated_evidence
            .iter()
            .any(|evidence| evidence["id"] == json!(new_id))
    );
    let revisions_after_repeat = fixture.ok(
        "kb.revision.list",
        json!({"scope":"workspace","item_id":item,"limit":100}),
    );
    assert_eq!(
        revisions_after_repeat["total"].as_u64().unwrap(),
        revisions_before + 1
    );
}

#[test]
fn proposal_explicit_empty_evidence_clears_relation_evidence_and_bumps_once() {
    let fixture = fixture();
    let (category, _) = fixture.category("Evidence clear root", None);
    let (item, _) = fixture.item(category, "clear evidence", "body", "active");
    let (other, _) = fixture.item(category, "other item", "other body", "active");
    let evidence = add_evidence(
        &fixture,
        item,
        "file",
        "docs/to-clear.md",
        "clear me",
        Some("2026-02-01T00:00:00Z"),
    );
    let evidence_id = evidence_id(&evidence);
    let relation = fixture.ok(
        "kb.relation.create",
        json!({
            "scope":"workspace","from_item_id":item,"to_item_id":other,
            "relation_type":"association","process_note":"p","structure_note":"s",
            "evidence_ids":[evidence_id]
        }),
    );
    let relation_id = relation["relation"]["id"].as_str().unwrap().to_owned();
    let item_before = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    let base = item_before["item"]["revision"].as_u64().unwrap();
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[]},"reason":"clear evidence"
        }),
    );
    let proposal = proposal_id(&created);
    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal,"expected_revision":1}),
    );
    assert_eq!(approved["item"]["revision"], base + 1);
    assert!(approved["item"]["evidence"].as_array().unwrap().is_empty());
    let relations = fixture.ok(
        "kb.relation.list",
        json!({"scope":"workspace","item_id":item,"depth":1}),
    );
    let relation = relations["edges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|relation| relation["id"] == json!(relation_id))
        .unwrap();
    assert!(relation["evidence_ids"].as_array().unwrap().is_empty());
    let summary = fixture.ok("kb.observe.summary", json!({"scope":"workspace"}));
    assert_eq!(summary["counts"]["evidence"], 0);
    let revisions = fixture.ok(
        "kb.revision.list",
        json!({"scope":"workspace","item_id":item,"limit":20}),
    );
    let latest = &revisions["revisions"][0];
    assert_eq!(
        latest["changed"]["evidence"]["before"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        latest["changed"]["evidence"]["after"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn proposal_omitted_evidence_preserves_and_reordered_set_does_not_bump_revision() {
    let fixture = fixture();
    let (category, _) = fixture.category("Evidence order root", None);
    let (item, _) = fixture.item(category, "order title", "body", "active");
    let first = add_evidence(
        &fixture,
        item,
        "file",
        "docs/order-a.md",
        "a",
        Some("2026-03-01T00:00:00Z"),
    );
    let second = add_evidence(
        &fixture,
        item,
        "url",
        "https://example.invalid/order-b",
        "b",
        Some("2026-03-02T00:00:00Z"),
    );
    let first_id = evidence_id(&first);
    let second_id = evidence_id(&second);
    let before_omit = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    let base = before_omit["item"]["revision"].as_u64().unwrap();
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"title":"order title reviewed"},"reason":"omit evidence"
        }),
    );
    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&created),"expected_revision":1}),
    );
    assert_eq!(approved["item"]["revision"], base + 1);
    assert_eq!(approved["item"]["evidence"].as_array().unwrap().len(), 2);
    let first_after = evidence_item(&approved, first_id);
    assert_eq!(
        first_after["created_at"],
        evidence_item(&before_omit, first_id)["created_at"]
    );
    assert_eq!(
        first_after["captured_at"],
        evidence_item(&before_omit, first_id)["captured_at"]
    );
    let second_after = evidence_item(&approved, second_id);
    assert_eq!(
        second_after["created_at"],
        evidence_item(&before_omit, second_id)["created_at"]
    );
    assert_eq!(
        second_after["captured_at"],
        evidence_item(&before_omit, second_id)["captured_at"]
    );
    let revision_after_omit = fixture.ok(
        "kb.revision.list",
        json!({"scope":"workspace","item_id":item,"limit":100}),
    )["total"]
        .as_u64()
        .unwrap();

    let current = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    let base = current["item"]["revision"].as_u64().unwrap();
    let ordered = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[
                {"id":second_id,"kind":"url","locator":"https://example.invalid/order-b","excerpt":"b"},
                {"id":first_id,"kind":"file","locator":"docs/order-a.md","excerpt":"a"}
            ]},
            "reason":"reorder only"
        }),
    );
    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&ordered),"expected_revision":1}),
    );
    assert_eq!(approved["item"]["revision"], base);
    assert_eq!(approved["item"]["evidence"].as_array().unwrap().len(), 2);
    assert_eq!(
        fixture.ok(
            "kb.revision.list",
            json!({"scope":"workspace","item_id":item,"limit":100}),
        )["total"]
            .as_u64()
            .unwrap(),
        revision_after_omit
    );
}

#[test]
fn proposal_new_target_creates_two_evidence_rows_at_revision_one_once() {
    let fixture = fixture();
    let (category, _) = fixture.category("New evidence root", None);
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace",
            "candidate":{
                "title":"new evidence item",
                "body":"body","process":"p","structure":"s","relation_summary":"r",
                "category_id":category,
                "evidence":[
                    {"kind":"file","locator":"docs/new-a.md","excerpt":"a"},
                    {"kind":"manual","locator":"note/new-b","excerpt":"b","captured_at":"2026-04-01T00:00:00Z"}
                ]
            },
            "reason":"new target evidence"
        }),
    );
    let target = created["proposal"]["target_item_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let proposal = proposal_id(&created);
    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal,"expected_revision":1}),
    );
    assert_eq!(approved["item"]["id"], json!(target));
    assert_eq!(approved["item"]["revision"], 1);
    assert_eq!(approved["item"]["evidence"].as_array().unwrap().len(), 2);
    let evidence = approved["item"]["evidence"].as_array().unwrap();
    assert_ne!(evidence[0]["id"], evidence[1]["id"]);
    let file_evidence = evidence
        .iter()
        .find(|value| value["kind"] == "file")
        .unwrap();
    let manual_evidence = evidence
        .iter()
        .find(|value| value["kind"] == "manual")
        .unwrap();
    assert_eq!(manual_evidence["captured_at"], "2026-04-01T00:00:00Z");
    assert!(
        chrono::DateTime::parse_from_rfc3339(file_evidence["captured_at"].as_str().unwrap())
            .is_ok()
    );
    let first_ids = evidence
        .iter()
        .map(|value| value["id"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    let revisions = fixture.ok(
        "kb.revision.list",
        json!({"scope":"workspace","item_id":target,"limit":100}),
    );
    assert_eq!(revisions["total"], 1);
    let changed = &revisions["revisions"][0]["changed"]["evidence"];
    assert!(changed["before"].as_array().unwrap().is_empty());
    assert_eq!(changed["after"].as_array().unwrap().len(), 2);

    let repeated = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal,"expected_revision":1}),
    );
    assert_eq!(repeated["item"]["revision"], 1);
    assert_eq!(repeated["proposal"]["revision"], 2);
    assert_eq!(
        repeated["item"]["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>(),
        first_ids
    );
    assert_eq!(
        fixture.ok(
            "kb.revision.list",
            json!({"scope":"workspace","item_id":target,"limit":100}),
        )["total"],
        1
    );
}

#[test]
fn proposal_base_revision_covers_direct_evidence_changes() {
    let fixture = fixture();
    let (category, _) = fixture.category("Evidence base root", None);
    let (item, _) = fixture.item(category, "evidence base", "body", "active");
    let base =
        fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}))["item"]["revision"]
            .as_u64()
            .unwrap();
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[]},"reason":"stale evidence base"
        }),
    );
    fixture.ok(
        "kb.evidence.add",
        json!({
            "scope":"workspace","item_id":item,"kind":"file","locator":"docs/late.md",
            "excerpt":"late","captured_at":"2026-05-01T00:00:00Z"
        }),
    );
    let error = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&created),"expected_revision":1}),
    );
    assert_eq!(static_code(&error), "kb_proposal_base_mismatch");
    assert_eq!(error.data.as_ref().unwrap()["current_revision"], base + 1);
    let item_now = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    assert_eq!(item_now["item"]["revision"], base + 1);
    assert_eq!(item_now["item"]["evidence"].as_array().unwrap().len(), 1);
}

#[test]
fn proposal_evidence_ids_are_target_scoped_non_nil_and_unique() {
    let fixture = fixture();
    let (category, _) = fixture.category("Evidence id root", None);
    let (item, _) = fixture.item(category, "id target", "body", "active");
    let (other, _) = fixture.item(category, "other target", "other body", "active");
    let other_evidence = add_evidence(
        &fixture,
        other,
        "file",
        "docs/other.md",
        "other",
        Some("2026-06-01T00:00:00Z"),
    );
    let other_id = evidence_id(&other_evidence);
    let base =
        fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}))["item"]["revision"]
            .as_u64()
            .unwrap();
    let cross = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[{"id":other_id,"kind":"file","locator":"x"}]},
            "reason":"cross item"
        }),
    );
    assert_eq!(static_code(&cross), "kb_evidence_not_found");
    let nil = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[{"id":Uuid::nil(),"kind":"file","locator":"x"}]},
            "reason":"nil id"
        }),
    );
    assert_eq!(static_code(&nil), "kb_evidence_id_invalid");
    let duplicate = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[
                {"id":other_id,"kind":"file","locator":"x"},
                {"id":other_id,"kind":"url","locator":"y"}
            ]},
            "reason":"duplicate id"
        }),
    );
    assert_eq!(static_code(&duplicate), "kb_evidence_id_duplicate");
    let new_target = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace",
            "candidate":{
                "title":"new target with id","category_id":category,
                "evidence":[{"id":Uuid::new_v4(),"kind":"file","locator":"x"}]
            },
            "reason":"new target id"
        }),
    );
    assert_eq!(static_code(&new_target), "kb_evidence_id_invalid");
}

#[test]
fn proposal_evidence_fields_reject_invalid_kind_locator_excerpt_and_time() {
    let limits = KbLimits {
        max_total_bytes: 10_000_000,
        max_item_bytes: 1_000_000,
        evidence_max_bytes: 8,
        revision_retention: 50,
    };
    let fixture = fixture_with(limits);
    let (category, _) = fixture.category("Evidence field root", None);
    let (item, _) = fixture.item(category, "field target", "body", "active");
    let base =
        fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}))["item"]["revision"]
            .as_u64()
            .unwrap();
    let blank = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[{"kind":"file","locator":"   "}]},
            "reason":"blank locator"
        }),
    );
    assert_eq!(static_code(&blank), "kb_locator_required");
    let long_locator = "x".repeat(crate::kb::MAX_LOCATOR_BYTES + 1);
    let long = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[{"kind":"file","locator":long_locator}]},
            "reason":"long locator"
        }),
    );
    assert_eq!(static_code(&long), "kb_locator_too_long");
    let excerpt = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[{"kind":"file","locator":"x","excerpt":"123456789"}]},
            "reason":"long excerpt"
        }),
    );
    assert_eq!(static_code(&excerpt), "kb_evidence_too_large");
    let timestamp = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[{"kind":"file","locator":"x","captured_at":"yesterday"}]},
            "reason":"bad timestamp"
        }),
    );
    assert_eq!(static_code(&timestamp), "kb_timestamp_invalid");
    let kind = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[{"kind":"unknown","locator":"x"}]},
            "reason":"bad kind"
        }),
    );
    assert_eq!(static_code(&kind), "kb_invalid_params");
    let item_field = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[{"kind":"file","locator":"x","item_id":item}]},
            "reason":"item id field"
        }),
    );
    assert_eq!(static_code(&item_field), "kb_invalid_params");
    let created_field = fixture.err(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[{"kind":"file","locator":"x","created_at":"2026-01-01T00:00:00Z"}]},
            "reason":"created at field"
        }),
    );
    assert_eq!(static_code(&created_field), "kb_invalid_params");
}

#[test]
fn proposal_evidence_capacity_failure_rolls_back_evidence_and_revision() {
    let limits = KbLimits {
        max_total_bytes: 10_000_000,
        max_item_bytes: 2_000,
        evidence_max_bytes: 1024,
        revision_retention: 50,
    };
    let fixture = fixture_with(limits);
    let (category, _) = fixture.category("Evidence capacity root", None);
    let (item, _) = fixture.item(category, "capacity evidence", "body", "active");
    let base =
        fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}))["item"]["revision"]
            .as_u64()
            .unwrap();
    let large = "x".repeat(900);
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[
                {"kind":"file","locator":"docs/a.md","excerpt":large},
                {"kind":"file","locator":"docs/b.md","excerpt":large},
                {"kind":"file","locator":"docs/c.md","excerpt":large}
            ]},
            "reason":"capacity rollback"
        }),
    );
    let approval = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&created),"expected_revision":1}),
    );
    assert_eq!(static_code(&approval), "kb_item_too_large");
    let item_after = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    assert_eq!(item_after["item"]["revision"], base);
    assert!(
        item_after["item"]["evidence"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        fixture.ok(
            "kb.proposal.get",
            json!({"scope":"workspace","proposal_id":proposal_id(&created)}),
        )["proposal"]["status"],
        "pending_review"
    );
    let summary = fixture.ok("kb.observe.summary", json!({"scope":"workspace"}));
    assert_eq!(summary["counts"]["evidence"], 0);
}

#[test]
fn proposal_new_evidence_without_ids_allows_duplicate_content() {
    let fixture = fixture();
    let (category, _) = fixture.category("Evidence duplicate root", None);
    let (item, _) = fixture.item(category, "duplicate evidence", "body", "active");
    let base =
        fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}))["item"]["revision"]
            .as_u64()
            .unwrap();
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[
                {"kind":"file","locator":"docs/duplicate.md","excerpt":"same"},
                {"kind":"file","locator":"docs/duplicate.md","excerpt":"same"}
            ]},
            "reason":"duplicate new evidence"
        }),
    );
    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&created),"expected_revision":1}),
    );
    assert_eq!(approved["item"]["revision"], base + 1);
    let evidence = approved["item"]["evidence"].as_array().unwrap();
    assert_eq!(evidence.len(), 2);
    assert_eq!(evidence[0]["locator"], "docs/duplicate.md");
    assert_eq!(evidence[1]["locator"], "docs/duplicate.md");
    assert_ne!(evidence[0]["id"], evidence[1]["id"]);
}

#[test]
fn proposal_evidence_reject_and_archive_never_change_active_evidence() {
    let fixture = fixture();
    let (category, _) = fixture.category("Evidence reject root", None);
    let (item, _) = fixture.item(category, "reject evidence", "body", "active");
    let evidence = add_evidence(
        &fixture,
        item,
        "file",
        "docs/keep.md",
        "keep",
        Some("2026-08-01T00:00:00Z"),
    );
    let evidence_id = evidence_id(&evidence);
    let before = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    let base = before["item"]["revision"].as_u64().unwrap();
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[]},"reason":"reject clear"
        }),
    );
    let rejected = fixture.ok(
        "kb.proposal.reject",
        json!({
            "scope":"workspace","proposal_id":proposal_id(&created),
            "reason":"keep evidence","expected_revision":1
        }),
    );
    assert_eq!(rejected["proposal"]["status"], "rejected");
    let after = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    assert_eq!(after["item"]["revision"], base);
    assert_eq!(after["item"]["evidence"].as_array().unwrap().len(), 1);
    assert_eq!(after["item"]["evidence"][0]["id"], json!(evidence_id));

    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"evidence":[]},"reason":"archive clear"
        }),
    );
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Workspace, true)
        .unwrap();
    let archived = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&created),"expected_revision":1}),
    );
    assert_eq!(static_code(&archived), "kb_scope_archived");
    let after = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    assert_eq!(after["item"]["revision"], base);
    assert_eq!(after["item"]["evidence"][0]["id"], json!(evidence_id));
}

fn relation_id(value: &Value) -> Uuid {
    value["relation"]["id"].as_str().unwrap().parse().unwrap()
}

#[allow(clippy::too_many_arguments)]
fn add_relation(
    fixture: &Fixture,
    from: Uuid,
    to: Uuid,
    relation_type: &str,
    direction: &str,
    process_note: &str,
    structure_note: &str,
    confidence: f64,
    evidence_ids: &[Uuid],
) -> Value {
    fixture.ok(
        "kb.relation.create",
        json!({
            "scope":"workspace","from_item_id":from,"to_item_id":to,
            "relation_type":relation_type,"direction":direction,
            "process_note":process_note,"structure_note":structure_note,
            "confidence":confidence,"evidence_ids":evidence_ids,
        }),
    )
}

fn outgoing_relations(fixture: &Fixture, item: Uuid) -> Vec<Value> {
    let detail = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    detail["item"]["relations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|relation| relation["from_item_id"] == json!(item))
        .cloned()
        .collect()
}

fn endpoint_revisions(fixture: &Fixture, target: Uuid, extra: &[Uuid]) -> Value {
    let mut ids = outgoing_relations(fixture, target)
        .iter()
        .map(|relation| {
            relation["to_item_id"]
                .as_str()
                .unwrap()
                .parse::<Uuid>()
                .unwrap()
        })
        .collect::<Vec<_>>();
    ids.extend_from_slice(extra);
    ids.sort_unstable();
    ids.dedup();
    Value::Array(
        ids.into_iter()
            .map(|id| {
                let detail = fixture.ok("kb.item.get", json!({"scope":"workspace","id":id}));
                json!({"item_id":id,"revision":detail["item"]["revision"]})
            })
            .collect(),
    )
}

fn item_revision(fixture: &Fixture, item: Uuid) -> u64 {
    fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}))["item"]["revision"]
        .as_u64()
        .unwrap()
}

fn relation_in(value: &Value, id: Uuid) -> Value {
    value["item"]["relations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|relation| relation["id"] == json!(id))
        .cloned()
        .unwrap()
}

#[test]
fn proposal_relations_replace_outgoing_preserve_identity_and_incoming() {
    let fixture = fixture();
    let (category, _) = fixture.category("Relation proposal root", None);
    let (a, _) = fixture.item(category, "A", "alpha", "active");
    let (b, _) = fixture.item(category, "B", "beta", "active");
    let (c, _) = fixture.item(category, "C", "gamma", "active");
    let (d, _) = fixture.item(category, "D", "delta", "active");
    let (e, _) = fixture.item(category, "E", "epsilon", "active");
    let evidence = add_evidence(&fixture, a, "file", "docs/a.md", "quote", None);
    let evidence_id = evidence_id(&evidence);
    let ab = add_relation(
        &fixture,
        a,
        b,
        "dependency",
        "forward",
        "old p",
        "old s",
        0.5,
        &[evidence_id],
    );
    let ab_id = relation_id(&ab);
    let ab_created_at = ab["relation"]["created_at"].clone();
    let ac = add_relation(
        &fixture,
        a,
        c,
        "association",
        "forward",
        "remove p",
        "remove s",
        0.5,
        &[],
    );
    let ac_id = relation_id(&ac);
    let incoming = add_relation(
        &fixture,
        e,
        a,
        "association",
        "forward",
        "incoming p",
        "incoming s",
        0.5,
        &[],
    );
    let incoming_id = relation_id(&incoming);
    let b_revision = item_revision(&fixture, b);
    let c_revision = item_revision(&fixture, c);
    let d_revision = item_revision(&fixture, d);
    let e_revision = item_revision(&fixture, e);
    let base = item_revision(&fixture, a);
    let endpoint_revisions = endpoint_revisions(&fixture, a, &[d]);
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{
                "relations":[
                    {"to_item_id":d,"relation_type":"association","direction":"reverse",
                     "process_note":"new p","structure_note":"new s","confidence":0.7},
                    {"id":ab_id,"to_item_id":b,"relation_type":"dependency","direction":"forward",
                     "process_note":"changed p","structure_note":"old s","confidence":0.6,
                     "evidence_ids":[evidence_id]}
                ],
                "relation_endpoint_revisions":endpoint_revisions
            },
            "reason":"replace outgoing"
        }),
    );
    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&created),"expected_revision":1}),
    );
    assert_eq!(approved["item"]["revision"], base + 1);
    let outgoing = approved["item"]["relations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|relation| relation["from_item_id"] == json!(a))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(outgoing.len(), 2);
    assert!(
        outgoing
            .iter()
            .all(|relation| relation["id"] != json!(ac_id))
    );
    let ab_after = outgoing
        .iter()
        .find(|relation| relation["id"] == json!(ab_id))
        .unwrap();
    assert_eq!(ab_after["created_at"], ab_created_at);
    assert_eq!(ab_after["process_note"], "changed p");
    assert_eq!(ab_after["evidence_ids"], json!([evidence_id]));
    let d_after = outgoing
        .iter()
        .find(|relation| relation["to_item_id"] == json!(d))
        .unwrap();
    assert!(d_after["id"].as_str().unwrap().parse::<Uuid>().is_ok());
    assert_ne!(d_after["id"], json!(ab_id));
    assert_eq!(d_after["direction"], "reverse");
    assert_eq!(item_revision(&fixture, b), b_revision + 1);
    assert_eq!(item_revision(&fixture, c), c_revision + 1);
    assert_eq!(item_revision(&fixture, d), d_revision + 1);
    assert_eq!(item_revision(&fixture, e), e_revision);
    let incoming_after = outgoing_relations(&fixture, e);
    assert!(
        incoming_after
            .iter()
            .any(|relation| relation["id"] == json!(incoming_id)
                && relation["to_item_id"] == json!(a))
    );
    let revisions = fixture.ok(
        "kb.revision.list",
        json!({"scope":"workspace","item_id":a,"offset":0,"limit":1}),
    );
    let changed = &revisions["revisions"][0]["changed"];
    assert_eq!(changed["relations"]["before"].as_array().unwrap().len(), 2);
    assert_eq!(changed["relations"]["after"].as_array().unwrap().len(), 2);

    let repeated = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&created),"expected_revision":2}),
    );
    assert_eq!(repeated["item"]["revision"], base + 1);
    assert_eq!(item_revision(&fixture, b), b_revision + 1);
    assert_eq!(item_revision(&fixture, c), c_revision + 1);
    assert_eq!(item_revision(&fixture, d), d_revision + 1);
    let d_id = d_after["id"].clone();
    let d_repeat = repeated["item"]["relations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|relation| relation["to_item_id"] == json!(d))
        .unwrap();
    assert_eq!(d_repeat["id"], d_id);
}

#[test]
fn proposal_relation_omitted_order_and_empty_follow_set_semantics() {
    let fixture = fixture();
    let (category, _) = fixture.category("Relation sets root", None);
    let (a, _) = fixture.item(category, "A", "alpha", "active");
    let (b, _) = fixture.item(category, "B", "beta", "active");
    let (c, _) = fixture.item(category, "C", "gamma", "active");
    let (e, _) = fixture.item(category, "E", "epsilon", "active");
    let ab = add_relation(
        &fixture,
        a,
        b,
        "association",
        "forward",
        "ab p",
        "ab s",
        0.5,
        &[],
    );
    let ab_id = relation_id(&ab);
    let ac = add_relation(
        &fixture,
        a,
        c,
        "association",
        "forward",
        "ac p",
        "ac s",
        0.5,
        &[],
    );
    let ac_id = relation_id(&ac);
    let incoming = add_relation(
        &fixture,
        e,
        a,
        "association",
        "forward",
        "in p",
        "in s",
        0.5,
        &[],
    );
    let incoming_id = relation_id(&incoming);
    let base = item_revision(&fixture, a);
    let b_revision = item_revision(&fixture, b);
    let c_revision = item_revision(&fixture, c);
    let e_revision = item_revision(&fixture, e);
    let ab_before = relation_in(
        &fixture.ok("kb.item.get", json!({"scope":"workspace","id":a})),
        ab_id,
    );
    let ab_updated_at = ab_before["updated_at"].clone();
    let a_updated_at =
        fixture.ok("kb.item.get", json!({"scope":"workspace","id":a}))["item"]["updated_at"]
            .clone();

    let omitted = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"confidence":0.5},"reason":"omitted relations"
        }),
    );
    let omitted_approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&omitted),"expected_revision":1}),
    );
    assert_eq!(omitted_approved["item"]["revision"], base);
    assert_eq!(outgoing_relations(&fixture, a).len(), 2);

    let ordered = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{
                "relations":[
                    {"id":ac_id,"to_item_id":c,"relation_type":"association","direction":"forward",
                     "process_note":"ac p","structure_note":"ac s","confidence":0.5},
                    {"id":ab_id,"to_item_id":b,"relation_type":"association","direction":"forward",
                     "process_note":"ab p","structure_note":"ab s","confidence":0.5}
                ],
                "relation_endpoint_revisions":endpoint_revisions(&fixture, a, &[])
            },
            "reason":"order only"
        }),
    );
    let mut canonical_endpoints = [b, c];
    canonical_endpoints.sort_unstable();
    assert_eq!(
        ordered["proposal"]["candidate"]["relations"][0]["to_item_id"],
        json!(canonical_endpoints[0])
    );
    assert_eq!(
        ordered["proposal"]["candidate"]["relations"][1]["to_item_id"],
        json!(canonical_endpoints[1])
    );
    let ordered_approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&ordered),"expected_revision":1}),
    );
    assert_eq!(ordered_approved["item"]["revision"], base);
    assert_eq!(item_revision(&fixture, b), b_revision);
    assert_eq!(item_revision(&fixture, c), c_revision);
    assert_eq!(item_revision(&fixture, e), e_revision);
    let a_after = fixture.ok("kb.item.get", json!({"scope":"workspace","id":a}));
    assert_eq!(a_after["item"]["updated_at"], a_updated_at);
    assert_eq!(relation_in(&a_after, ab_id)["updated_at"], ab_updated_at);

    let cleared = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":[],"relation_endpoint_revisions":endpoint_revisions(&fixture, a, &[])},
            "reason":"clear outgoing"
        }),
    );
    let cleared_approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&cleared),"expected_revision":1}),
    );
    assert_eq!(cleared_approved["item"]["revision"], base + 1);
    assert!(outgoing_relations(&fixture, a).is_empty());
    assert_eq!(item_revision(&fixture, b), b_revision + 1);
    assert_eq!(item_revision(&fixture, c), c_revision + 1);
    assert_eq!(item_revision(&fixture, e), e_revision);
    assert!(
        outgoing_relations(&fixture, e)
            .iter()
            .any(|relation| relation["id"] == json!(incoming_id))
    );
    let revisions = fixture.ok(
        "kb.revision.list",
        json!({"scope":"workspace","item_id":a,"offset":0,"limit":1}),
    );
    assert_eq!(
        revisions["revisions"][0]["changed"]["relations"]["before"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(
        revisions["revisions"][0]["changed"]["relations"]["after"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn proposal_relation_endpoint_map_is_exact_and_revision_cas() {
    let fixture = fixture();
    let (category, _) = fixture.category("Relation endpoint root", None);
    let (a, _) = fixture.item(category, "A", "alpha", "active");
    let (b, _) = fixture.item(category, "B", "beta", "active");
    let (c, _) = fixture.item(category, "C", "gamma", "active");
    let (d, _) = fixture.item(category, "D", "delta", "active");
    let (e, _) = fixture.item(category, "E", "epsilon", "active");
    let ab = add_relation(
        &fixture,
        a,
        b,
        "association",
        "forward",
        "ab p",
        "ab s",
        0.5,
        &[],
    );
    let ab_id = relation_id(&ab);
    let ac = add_relation(
        &fixture,
        a,
        c,
        "association",
        "forward",
        "ac p",
        "ac s",
        0.5,
        &[],
    );
    let ac_id = relation_id(&ac);
    let base = item_revision(&fixture, a);
    let b_revision = item_revision(&fixture, b);
    let relations = json!([
        {"id":ab_id,"to_item_id":b,"relation_type":"association","direction":"forward",
         "process_note":"ab p","structure_note":"ab s","confidence":0.5},
        {"to_item_id":d,"relation_type":"association","direction":"forward",
         "process_note":"new p","structure_note":"new s","confidence":0.5}
    ]);
    let valid_map = endpoint_revisions(&fixture, a, &[d]);
    let mut missing_old = valid_map.as_array().unwrap().clone();
    missing_old.retain(|entry| entry["item_id"] != json!(c));
    let mut extra = valid_map.as_array().unwrap().clone();
    extra.push(json!({"item_id":e,"revision":item_revision(&fixture,e)}));
    let mut target_key = valid_map.as_array().unwrap().clone();
    target_key.push(json!({"item_id":a,"revision":base}));
    let mut nil_key = valid_map.as_array().unwrap().clone();
    nil_key.push(json!({"item_id":Uuid::nil(),"revision":1}));
    let mut duplicate = valid_map.as_array().unwrap().clone();
    duplicate.push(valid_map[0].clone());
    let mut stale = valid_map.as_array().unwrap().clone();
    for entry in stale.iter_mut() {
        if entry["item_id"] == json!(b) {
            entry["revision"] = json!(b_revision + 1);
        }
    }

    let missing_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":relations,"relation_endpoint_revisions":missing_old},
            "reason":"missing old endpoint"}),
    );
    assert_eq!(
        static_code(&missing_error),
        "kb_relation_endpoint_set_mismatch"
    );
    let extra_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":relations,"relation_endpoint_revisions":extra},
            "reason":"extra endpoint"}),
    );
    assert_eq!(
        static_code(&extra_error),
        "kb_relation_endpoint_set_mismatch"
    );
    let target_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":relations,"relation_endpoint_revisions":target_key},
            "reason":"target key"}),
    );
    assert_eq!(static_code(&target_error), "kb_relation_endpoint_target");
    let nil_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":relations,"relation_endpoint_revisions":nil_key},
            "reason":"nil key"}),
    );
    assert_eq!(static_code(&nil_error), "kb_relation_endpoint_id_invalid");
    let duplicate_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":relations,"relation_endpoint_revisions":duplicate},
            "reason":"duplicate key"}),
    );
    assert_eq!(
        static_code(&duplicate_error),
        "kb_relation_endpoint_duplicate"
    );
    let stale_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":relations,"relation_endpoint_revisions":stale},
            "reason":"stale endpoint"}),
    );
    assert_eq!(static_code(&stale_error), "kb_proposal_endpoint_conflict");
    let no_map_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":relations},"reason":"no endpoint map"}),
    );
    assert_eq!(
        static_code(&no_map_error),
        "kb_relation_endpoint_revisions_required"
    );
    let unexpected_map_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relation_endpoint_revisions":valid_map.clone()},
            "reason":"unexpected endpoint map"}),
    );
    assert_eq!(
        static_code(&unexpected_map_error),
        "kb_relation_endpoint_revisions_unexpected"
    );
    let no_map_clear_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":[]},"reason":"clear without endpoint map"}),
    );
    assert_eq!(
        static_code(&no_map_clear_error),
        "kb_relation_endpoint_revisions_required"
    );

    let mut reversed_map = valid_map.as_array().unwrap().clone();
    reversed_map.reverse();
    let created = fixture.ok(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":relations,"relation_endpoint_revisions":reversed_map},
            "reason":"valid then stale"}),
    );
    fixture.ok(
        "kb.item.update",
        json!({"scope":"workspace","id":b,"expected_revision":b_revision,"title":"B changed"}),
    );
    let stale_approve = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&created),"expected_revision":1}),
    );
    assert_eq!(static_code(&stale_approve), "kb_proposal_endpoint_conflict");
    assert_eq!(item_revision(&fixture, a), base);
    let after = fixture.ok("kb.item.get", json!({"scope":"workspace","id":a}));
    let outgoing = after["item"]["relations"].as_array().unwrap();
    assert_eq!(outgoing.len(), 2);
    assert!(
        outgoing
            .iter()
            .any(|relation| relation["id"] == json!(ab_id))
    );
    assert!(
        outgoing
            .iter()
            .any(|relation| relation["id"] == json!(ac_id))
    );
    assert!(
        !outgoing
            .iter()
            .any(|relation| relation["to_item_id"] == json!(d))
    );
}

#[test]
fn proposal_relation_shared_endpoint_allows_only_one_approval() {
    let fixture = fixture();
    let (category, _) = fixture.category("Shared endpoint root", None);
    let (t1, _) = fixture.item(category, "T1", "one", "active");
    let (t2, _) = fixture.item(category, "T2", "two", "active");
    let (x, _) = fixture.item(category, "X", "shared", "active");
    add_relation(
        &fixture,
        t1,
        x,
        "association",
        "forward",
        "t1 p",
        "t1 s",
        0.5,
        &[],
    );
    let t2_relation = add_relation(
        &fixture,
        t2,
        x,
        "association",
        "forward",
        "t2 p",
        "t2 s",
        0.5,
        &[],
    );
    let t2_relation_id = relation_id(&t2_relation);
    let t1_base = item_revision(&fixture, t1);
    let t2_base = item_revision(&fixture, t2);
    let x_revision = item_revision(&fixture, x);
    let p1 = fixture.ok(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":t1,"base_revision":t1_base,
            "candidate":{"relations":[],"relation_endpoint_revisions":endpoint_revisions(&fixture,t1,&[])},
            "reason":"remove t1"}),
    );
    let p2 = fixture.ok(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":t2,"base_revision":t2_base,
            "candidate":{"relations":[],"relation_endpoint_revisions":endpoint_revisions(&fixture,t2,&[])},
            "reason":"remove t2"}),
    );
    fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&p1),"expected_revision":1}),
    );
    assert_eq!(item_revision(&fixture, t1), t1_base + 1);
    assert_eq!(item_revision(&fixture, x), x_revision + 1);
    let conflict = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&p2),"expected_revision":1}),
    );
    assert_eq!(static_code(&conflict), "kb_proposal_endpoint_conflict");
    assert_eq!(item_revision(&fixture, t2), t2_base);
    assert_eq!(item_revision(&fixture, x), x_revision + 1);
    let t2_relations = outgoing_relations(&fixture, t2);
    assert_eq!(t2_relations.len(), 1);
    assert_eq!(t2_relations[0]["id"], json!(t2_relation_id));
}

#[test]
fn proposal_relation_rejects_self_cycle_ids_and_duplicates() {
    let fixture = fixture();
    let (category, _) = fixture.category("Relation reject root", None);
    let (a, _) = fixture.item(category, "A", "alpha", "active");
    let (b, _) = fixture.item(category, "B", "beta", "active");
    let (c, _) = fixture.item(category, "C", "gamma", "active");
    let incoming = add_relation(
        &fixture,
        b,
        a,
        "dependency",
        "forward",
        "in p",
        "in s",
        0.5,
        &[],
    );
    let incoming_id = relation_id(&incoming);
    let base = item_revision(&fixture, a);

    let self_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":[
                {"to_item_id":a,"relation_type":"association","process_note":"p","structure_note":"s"}
            ],"relation_endpoint_revisions":[]},
            "reason":"self"}),
    );
    assert_eq!(static_code(&self_error), "kb_relation_self");

    let cycle_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":[
                {"to_item_id":b,"relation_type":"dependency","process_note":"p","structure_note":"s"}
            ],"relation_endpoint_revisions":[{"item_id":b,"revision":item_revision(&fixture,b)}]},
            "reason":"cycle"}),
    );
    assert_eq!(static_code(&cycle_error), "kb_relation_cycle");

    let association = fixture.ok(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":[
                {"to_item_id":b,"relation_type":"association","process_note":"p","structure_note":"s"}
            ],"relation_endpoint_revisions":[{"item_id":b,"revision":item_revision(&fixture,b)}]},
            "reason":"association allowed"}),
    );
    fixture.ok(
        "kb.proposal.reject",
        json!({"scope":"workspace","proposal_id":proposal_id(&association),"reason":"done","expected_revision":1}),
    );

    let cross_item_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":[
                {"id":incoming_id,"to_item_id":b,"relation_type":"association","process_note":"p","structure_note":"s"}
            ],"relation_endpoint_revisions":[{"item_id":b,"revision":item_revision(&fixture,b)}]},
            "reason":"incoming relation id"}),
    );
    assert_eq!(static_code(&cross_item_error), "kb_relation_not_outgoing");

    let nil_id_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":[
                {"id":Uuid::nil(),"to_item_id":b,"relation_type":"association","process_note":"p","structure_note":"s"}
            ],"relation_endpoint_revisions":[{"item_id":b,"revision":item_revision(&fixture,b)}]},
            "reason":"nil relation id"}),
    );
    assert_eq!(static_code(&nil_id_error), "kb_relation_id_invalid");

    add_relation(
        &fixture,
        a,
        b,
        "association",
        "forward",
        "ab p",
        "ab s",
        0.5,
        &[],
    );
    let ab_relation = outgoing_relations(&fixture, a).into_iter().next().unwrap();
    let ab_id = relation_id(&json!({"relation":ab_relation}));
    let duplicate_id_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":item_revision(&fixture,a),
            "candidate":{"relations":[
                {"id":ab_id,"to_item_id":b,"relation_type":"association","process_note":"ab p","structure_note":"ab s"},
                {"id":ab_id,"to_item_id":c,"relation_type":"association","process_note":"c p","structure_note":"c s"}
            ],"relation_endpoint_revisions":endpoint_revisions(&fixture,a,&[c])},
            "reason":"duplicate id"}),
    );
    assert_eq!(static_code(&duplicate_id_error), "kb_relation_id_duplicate");

    let duplicate_identity_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":item_revision(&fixture,a),
            "candidate":{"relations":[
                {"to_item_id":c,"relation_type":"association","direction":"forward","process_note":"p","structure_note":"s"},
                {"to_item_id":c,"relation_type":"association","direction":"forward","process_note":"p2","structure_note":"s2"}
            ],"relation_endpoint_revisions":endpoint_revisions(&fixture,a,&[c])},
            "reason":"duplicate identity"}),
    );
    assert_eq!(static_code(&duplicate_identity_error), "kb_relation_exists");

    let missing_to = Uuid::new_v4();
    let missing_to_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":item_revision(&fixture,a),
            "candidate":{"relations":[
                {"to_item_id":missing_to,"relation_type":"association","process_note":"p","structure_note":"s"}
            ],"relation_endpoint_revisions":[
                {"item_id":b,"revision":item_revision(&fixture,b)},
                {"item_id":missing_to,"revision":1}
            ]},
            "reason":"missing endpoint item"}),
    );
    assert_eq!(static_code(&missing_to_error), "kb_item_not_found");
}

#[test]
fn proposal_relation_evidence_is_endpoint_scoped_and_rolls_back_with_candidate_evidence() {
    let fixture = fixture();
    let (category, _) = fixture.category("Relation evidence root", None);
    let (a, _) = fixture.item(category, "A", "alpha", "active");
    let (b, _) = fixture.item(category, "B", "beta", "active");
    let (c, _) = fixture.item(category, "C", "gamma", "active");
    let ev_a = evidence_id(&add_evidence(&fixture, a, "file", "docs/a.md", "a", None));
    let ev_b = evidence_id(&add_evidence(&fixture, b, "file", "docs/b.md", "b", None));
    let ev_c = evidence_id(&add_evidence(&fixture, c, "file", "docs/c.md", "c", None));
    let relation = add_relation(
        &fixture,
        a,
        b,
        "association",
        "forward",
        "p",
        "s",
        0.5,
        &[ev_a],
    );
    let relation_id = relation_id(&relation);
    let relation_created_at = relation["relation"]["created_at"].clone();
    let base = item_revision(&fixture, a);
    let b_revision = item_revision(&fixture, b);
    let mut sorted_evidence = vec![ev_a, ev_b];
    sorted_evidence.sort_unstable();
    let created = fixture.ok(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":[
                {"id":relation_id,"to_item_id":b,"relation_type":"association","direction":"forward",
                 "process_note":"p","structure_note":"s","confidence":0.5,
                 "evidence_ids":[ev_b,ev_a]}
            ],"relation_endpoint_revisions":endpoint_revisions(&fixture,a,&[])},
            "reason":"relation evidence order"}),
    );
    assert_eq!(
        created["proposal"]["candidate"]["relations"][0]["evidence_ids"],
        json!(sorted_evidence)
    );
    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&created),"expected_revision":1}),
    );
    assert_eq!(approved["item"]["revision"], base + 1);
    assert_eq!(item_revision(&fixture, b), b_revision + 1);
    let relation_after = relation_in(&approved, relation_id);
    assert_eq!(relation_after["created_at"], relation_created_at);
    assert_eq!(relation_after["evidence_ids"], json!(sorted_evidence));
    let relation_updated_at = relation_after["updated_at"].clone();
    let reordered = fixture.ok(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base + 1,
            "candidate":{"relations":[
                {"id":relation_id,"to_item_id":b,"relation_type":"association","direction":"forward",
                 "process_note":"p","structure_note":"s","confidence":0.5,
                 "evidence_ids":[ev_b,ev_a]}
            ],"relation_endpoint_revisions":endpoint_revisions(&fixture,a,&[])},
            "reason":"evidence order only"}),
    );
    let reordered_approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&reordered),"expected_revision":1}),
    );
    assert_eq!(reordered_approved["item"]["revision"], base + 1);
    assert_eq!(item_revision(&fixture, b), b_revision + 1);
    assert_eq!(
        relation_in(&reordered_approved, relation_id)["updated_at"],
        relation_updated_at
    );

    let third_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base + 1,
            "candidate":{"relations":[
                {"id":relation_id,"to_item_id":b,"relation_type":"association","direction":"forward",
                 "process_note":"p","structure_note":"s","confidence":0.5,
                 "evidence_ids":[ev_c]}
            ],"relation_endpoint_revisions":endpoint_revisions(&fixture,a,&[])},
            "reason":"third evidence"}),
    );
    assert_eq!(static_code(&third_error), "kb_relation_evidence_scope");

    let remove_evidence = fixture.ok(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base + 1,
            "candidate":{
                "evidence":[],
                "relations":[
                    {"id":relation_id,"to_item_id":b,"relation_type":"association","direction":"forward",
                     "process_note":"p","structure_note":"s","confidence":0.5,
                     "evidence_ids":sorted_evidence}
                ],
                "relation_endpoint_revisions":endpoint_revisions(&fixture,a,&[])
            },
            "reason":"remove referenced evidence"}),
    );
    let failed = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&remove_evidence),"expected_revision":1}),
    );
    assert_eq!(static_code(&failed), "kb_evidence_not_found");
    assert_eq!(item_revision(&fixture, a), base + 1);
    assert_eq!(item_revision(&fixture, b), b_revision + 1);
    let after = fixture.ok("kb.item.get", json!({"scope":"workspace","id":a}));
    assert!(
        after["item"]["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|evidence| evidence["id"] == json!(ev_a))
    );
    assert_eq!(
        relation_in(&after, relation_id)["evidence_ids"],
        json!(sorted_evidence)
    );
}

#[test]
fn proposal_new_target_relations_are_rejected() {
    let fixture = fixture();
    let (category, _) = fixture.category("New target relation root", None);
    let (to, _) = fixture.item(category, "To", "target", "active");
    let relation_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":null,
            "candidate":{"title":"New","category_id":category,
                "relations":[],"relation_endpoint_revisions":[]},
            "reason":"new target relation"}),
    );
    assert_eq!(
        static_code(&relation_error),
        "kb_relation_new_target_unsupported"
    );
    let endpoint_error = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":null,
            "candidate":{"title":"New","category_id":category,
                "relation_endpoint_revisions":[{"item_id":to,"revision":item_revision(&fixture,to)}]},
            "reason":"new target endpoint map"}),
    );
    assert_eq!(
        static_code(&endpoint_error),
        "kb_relation_endpoint_revisions_unexpected"
    );
}

#[test]
fn proposal_relation_full_outgoing_has_no_traversal_limit() {
    let fixture = fixture();
    let (category, _) = fixture.category("Relation limit root", None);
    let (target, _) = fixture.item(category, "Target", "target", "active");
    let mut endpoints = Vec::new();
    for index in 0..201 {
        let (endpoint, _) = fixture.item(category, &format!("Endpoint {index}"), "body", "active");
        add_relation(
            &fixture,
            target,
            endpoint,
            "association",
            "forward",
            &format!("p{index}"),
            &format!("s{index}"),
            0.5,
            &[],
        );
        endpoints.push(endpoint);
    }
    let base = item_revision(&fixture, target);
    let endpoint_revisions = endpoints
        .iter()
        .map(|endpoint| json!({"item_id":endpoint,"revision":item_revision(&fixture,*endpoint)}))
        .collect::<Vec<_>>();
    let created = fixture.ok(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":target,"base_revision":base,
            "candidate":{"relations":[],"relation_endpoint_revisions":endpoint_revisions},
            "reason":"clear more than traversal limit"}),
    );
    fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&created),"expected_revision":1}),
    );
    assert_eq!(item_revision(&fixture, target), base + 1);
    let summary = fixture.ok("kb.observe.summary", json!({"scope":"workspace"}));
    assert_eq!(summary["counts"]["relations"], 0);
    for endpoint in endpoints {
        assert_eq!(item_revision(&fixture, endpoint), 3);
    }
}

#[test]
fn proposal_relation_capacity_failure_rolls_back_relations_and_revisions() {
    let fixture = fixture();
    let (category, _) = fixture.category("Relation capacity root", None);
    let (a, _) = fixture.item(category, "A", "alpha", "active");
    let (b, _) = fixture.item(category, "B", "beta", "active");
    let (c, _) = fixture.item(category, "C", "gamma", "active");
    let ab = add_relation(
        &fixture,
        a,
        b,
        "association",
        "forward",
        "ab p",
        "ab s",
        0.5,
        &[],
    );
    let ab_id = relation_id(&ab);
    let ac = add_relation(
        &fixture,
        a,
        c,
        "association",
        "forward",
        "ac p",
        "ac s",
        0.5,
        &[],
    );
    let ac_id = relation_id(&ac);
    let base = item_revision(&fixture, a);
    let b_revision = item_revision(&fixture, b);
    let c_revision = item_revision(&fixture, c);
    let note = "x".repeat(600_000);
    let created = fixture.ok(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":[
                {"id":ab_id,"to_item_id":b,"relation_type":"association","direction":"forward",
                 "process_note":note,"structure_note":"ab s","confidence":0.5},
                {"id":ac_id,"to_item_id":c,"relation_type":"association","direction":"forward",
                 "process_note":note,"structure_note":"ac s","confidence":0.5}
            ],"relation_endpoint_revisions":endpoint_revisions(&fixture,a,&[])},
            "reason":"oversized relation notes"}),
    );
    let failed = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&created),"expected_revision":1}),
    );
    assert_eq!(static_code(&failed), "kb_item_too_large");
    assert_eq!(item_revision(&fixture, a), base);
    assert_eq!(item_revision(&fixture, b), b_revision);
    assert_eq!(item_revision(&fixture, c), c_revision);
    let after = fixture.ok("kb.item.get", json!({"scope":"workspace","id":a}));
    assert_eq!(relation_in(&after, ab_id)["process_note"], "ab p");
    assert_eq!(relation_in(&after, ac_id)["process_note"], "ac p");
}

#[test]
fn proposal_relation_move_endpoint_cas_bumps_old_and_new_endpoints() {
    let fixture = fixture();
    let (category, _) = fixture.category("Relation move root", None);
    let (a, _) = fixture.item(category, "A", "alpha", "active");
    let (b, _) = fixture.item(category, "B", "beta", "active");
    let (c, _) = fixture.item(category, "C", "gamma", "active");
    let relation = add_relation(&fixture, a, b, "association", "forward", "p", "s", 0.5, &[]);
    let relation_id = relation_id(&relation);
    let created_at = relation["relation"]["created_at"].clone();
    let base = item_revision(&fixture, a);
    let b_revision = item_revision(&fixture, b);
    let c_revision = item_revision(&fixture, c);
    let proposal = fixture.ok(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"relations":[
                {"id":relation_id,"to_item_id":c,"relation_type":"association","direction":"forward",
                 "process_note":"p","structure_note":"s","confidence":0.5}
            ],"relation_endpoint_revisions":endpoint_revisions(&fixture,a,&[c])},
            "reason":"move endpoint"}),
    );
    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&proposal),"expected_revision":1}),
    );
    assert_eq!(approved["item"]["revision"], base + 1);
    assert_eq!(item_revision(&fixture, b), b_revision + 1);
    assert_eq!(item_revision(&fixture, c), c_revision + 1);
    let relation_after = relation_in(&approved, relation_id);
    assert_eq!(relation_after["to_item_id"], json!(c));
    assert_eq!(relation_after["created_at"], created_at);
    assert!(outgoing_relations(&fixture, b).is_empty());
}

#[test]
fn proposal_create_rejects_stale_target_base_without_inserting() {
    let fixture = fixture();
    let (category, _) = fixture.category("Create CAS root", None);
    let (item, base) = fixture.item(category, "A", "alpha", "active");
    let updated = fixture.ok(
        "kb.item.update",
        json!({"scope":"workspace","id":item,"expected_revision":base,"title":"changed"}),
    );
    let current = updated["item"]["revision"].as_u64().unwrap();
    let stale = fixture.err(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":item,"base_revision":base,
            "candidate":{"title":"stale"},"reason":"stale create"}),
    );
    assert_eq!(static_code(&stale), "kb_proposal_base_mismatch");
    let created = fixture.ok(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":item,"base_revision":current,
            "candidate":{"title":"fresh"},"reason":"fresh create"}),
    );
    assert_eq!(created["proposal"]["base_revision"], current);
}

#[test]
fn proposal_evidence_removal_without_relations_cleans_incoming_links() {
    let fixture = fixture();
    let (category, _) = fixture.category("Evidence incoming cleanup root", None);
    let (a, _) = fixture.item(category, "A", "alpha", "active");
    let (b, _) = fixture.item(category, "B", "beta", "active");
    let ev_a = evidence_id(&add_evidence(&fixture, a, "file", "docs/a.md", "a", None));
    let incoming = add_relation(
        &fixture,
        b,
        a,
        "association",
        "forward",
        "in p",
        "in s",
        0.5,
        &[ev_a],
    );
    let incoming_id = relation_id(&incoming);
    let base = item_revision(&fixture, a);
    let b_revision = item_revision(&fixture, b);
    let created = fixture.ok(
        "kb.proposal.create",
        json!({"scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{"evidence":[]},"reason":"remove evidence, keep incoming relation"}),
    );
    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id(&created),"expected_revision":1}),
    );
    assert_eq!(approved["item"]["revision"], base + 1);
    assert!(approved["item"]["evidence"].as_array().unwrap().is_empty());
    assert_eq!(item_revision(&fixture, b), b_revision + 1);
    let incoming_after = relation_in(&approved, incoming_id);
    assert_eq!(incoming_after["from_item_id"], json!(b));
    assert_eq!(incoming_after["evidence_ids"], json!([]));
}

#[test]
fn proposal_relation_retarget_cas_covers_old_and_new_endpoints() {
    for stale_endpoint in ["old", "new"] {
        let fixture = fixture();
        let (category, _) = fixture.category("Retarget CAS root", None);
        let (a, _) = fixture.item(category, "A", "alpha", "active");
        let (b, _) = fixture.item(category, "B", "beta", "active");
        let (c, _) = fixture.item(category, "C", "gamma", "active");
        let relation = add_relation(&fixture, a, b, "association", "forward", "p", "s", 0.5, &[]);
        let relation_id = relation_id(&relation);
        let created_at = relation["relation"]["created_at"].clone();
        let base = item_revision(&fixture, a);
        let b_revision = item_revision(&fixture, b);
        let c_revision = item_revision(&fixture, c);
        let proposal = fixture.ok(
            "kb.proposal.create",
            json!({"scope":"workspace","target_item_id":a,"base_revision":base,
                "candidate":{"relations":[
                    {"id":relation_id,"to_item_id":c,"relation_type":"association",
                     "direction":"forward","process_note":"p","structure_note":"s","confidence":0.5}
                ],"relation_endpoint_revisions":endpoint_revisions(&fixture,a,&[c])},
                "reason":"retarget CAS"}),
        );
        let stale = if stale_endpoint == "old" { b } else { c };
        fixture.ok(
            "kb.item.update",
            json!({"scope":"workspace","id":stale,"expected_revision":item_revision(&fixture,stale),"title":"stale endpoint"}),
        );
        let conflict = fixture.err(
            "kb.proposal.approve",
            json!({"scope":"workspace","proposal_id":proposal_id(&proposal),"expected_revision":1}),
        );
        assert_eq!(static_code(&conflict), "kb_proposal_endpoint_conflict");
        assert_eq!(item_revision(&fixture, a), base);
        let expected_b = if stale_endpoint == "old" {
            b_revision + 1
        } else {
            b_revision
        };
        let expected_c = if stale_endpoint == "new" {
            c_revision + 1
        } else {
            c_revision
        };
        assert_eq!(item_revision(&fixture, b), expected_b);
        assert_eq!(item_revision(&fixture, c), expected_c);
        let after = fixture.ok("kb.item.get", json!({"scope":"workspace","id":a}));
        let unchanged = relation_in(&after, relation_id);
        assert_eq!(unchanged["to_item_id"], json!(b));
        assert_eq!(unchanged["created_at"], created_at);
    }
}

fn model_session() -> Uuid {
    Uuid::parse_str("00000000-0000-4000-8000-0000000000aa").unwrap()
}

fn model_search_call(fixture: &Fixture, params: Value) -> Result<Value, RpcError> {
    fixture.service.model_search(model_session(), params)
}

fn model_item_call(fixture: &Fixture, params: Value) -> Result<Value, RpcError> {
    fixture.service.model_item_get(model_session(), params)
}

const MODEL_PROPOSAL_REASON: &str = "model unit-test proposal rationale";

fn model_proposal_call(
    fixture: &Fixture,
    operation_id: Uuid,
    mut params: Value,
) -> Result<Value, RpcError> {
    if params.get("reason").is_none() {
        params["reason"] = json!(MODEL_PROPOSAL_REASON);
    }
    fixture
        .service
        .model_proposal_create(model_session(), operation_id, params)
}

fn hit_keys(value: &Value) -> Vec<String> {
    let mut keys = value
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    keys.sort();
    keys
}

#[test]
fn model_search_is_active_workspace_only_bounded_and_tag_free() {
    let fixture = fixture();
    let (category, _) = fixture.category("Model search root", None);
    let (tag, _) = fixture.tag("model-search-tag");
    let long_title = "T".repeat(300);
    let active = fixture.ok(
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":long_title,
            "body":"needle workspace body","process":"p","structure":"s",
            "relation_summary":"r","confidence":0.7,"status":"active","tags":[tag],
        }),
    );
    let active_id = active["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let draft = fixture.ok(
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"needle draft",
            "body":"needle draft body","status":"draft",
        }),
    );
    let _draft_id = draft["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();

    // A global item exists and the client subject even holds read/write grants;
    // the model API must still see only the current workspace.
    fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
    let global_category = fixture.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Model global root"}),
    );
    let global_category_id = global_category["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture.ok(
        "kb.item.create",
        json!({
            "scope":"global","category_id":global_category_id,"title":"needle global",
            "body":"needle global body","process":"p","structure":"s",
            "relation_summary":"r","confidence":0.7,"status":"active",
        }),
    );

    let page = model_search_call(&fixture, json!({"query":"needle","limit":10})).unwrap();
    assert_eq!(page["total"], 1);
    let hits = page["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["id"], json!(active_id));
    assert_eq!(
        hit_keys(&hits[0]),
        vec![
            "category_id",
            "confidence",
            "id",
            "relations",
            "revision",
            "score",
            "snippet",
            "three_elements",
            "title",
            "updated_at",
        ]
    );
    assert!(hits[0].get("tags").is_none());
    assert!(hits[0]["title"].as_str().unwrap().len() <= 256);
    assert!(hits[0]["snippet"].as_str().unwrap().chars().count() <= 160);
    let raw = page.to_string();
    assert!(!raw.contains("needle draft"));
    assert!(!raw.contains("needle global"));

    // Empty query is accepted and still active-only + workspace-only.
    let empty = model_search_call(&fixture, json!({"query":"","limit":5})).unwrap();
    assert_eq!(empty["total"], 1);
    assert_eq!(empty["hits"][0]["id"], json!(active_id));

    let too_long = model_search_call(&fixture, json!({"query":"q".repeat(257)})).unwrap_err();
    assert_eq!(static_code(&too_long), "kb_query_too_long");
    let padded = model_search_call(
        &fixture,
        json!({"query":format!("{}needle", " ".repeat(257))}),
    )
    .unwrap_err();
    assert_eq!(static_code(&padded), "kb_query_too_long");
    for limit in [0, 11] {
        let error = model_search_call(&fixture, json!({"query":"x","limit":limit})).unwrap_err();
        assert_eq!(static_code(&error), "kb_limit_invalid");
    }
    let offset = model_search_call(&fixture, json!({"query":"x","offset":1001})).unwrap_err();
    assert_eq!(static_code(&offset), "kb_offset_invalid");
    let nil_category =
        model_search_call(&fixture, json!({"query":"x","category_id":Uuid::nil()})).unwrap_err();
    assert_eq!(static_code(&nil_category), "kb_category_invalid");
    let unknown =
        model_search_call(&fixture, json!({"query":"x","include_archived":true})).unwrap_err();
    assert_eq!(static_code(&unknown), "kb_invalid_params");
    let nil_tag = model_search_call(&fixture, json!({"tag_ids":[Uuid::nil()]})).unwrap_err();
    assert_eq!(static_code(&nil_tag), "kb_tag_invalid");
    let repeated = vec![Uuid::new_v4(); MAX_TAGS + 1];
    let excessive = model_search_call(&fixture, json!({"tag_ids":repeated})).unwrap_err();
    assert_eq!(static_code(&excessive), "kb_tags_too_many");

    for params in [
        json!({"scope":"global"}),
        json!({"scope":"workspace"}),
        json!({"subject":"model:session:attacker"}),
    ] {
        let denied = model_search_call(&fixture, params).unwrap_err();
        assert_eq!(static_code(&denied), "kb_scope_denied");
    }
}

#[test]
fn model_item_get_is_bounded_and_hides_drafts_and_global_items() {
    let limits = KbLimits {
        max_item_bytes: 2 * 1024 * 1024,
        ..KbLimits::default()
    };
    let fixture = fixture_with(limits);
    let (category, _) = fixture.category("Model item root", None);
    let tags = (0..18)
        .map(|index| fixture.tag(&format!("model item tag {index}")).0)
        .collect::<Vec<_>>();
    let labels = (0..18)
        .map(|index| format!("model label {index}"))
        .collect::<Vec<_>>();
    let big_body = "b".repeat(1024 * 1024);
    let long_text = "p".repeat(6000);
    let created = fixture.ok(
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"model item",
            "body":big_body,"process":long_text,"structure":long_text,
            "relation_summary":long_text,"confidence":0.7,"status":"active",
            "tags":tags,"related_labels":labels,
        }),
    );
    let item = created["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();

    for index in 0..6 {
        add_evidence(
            &fixture,
            item,
            "file",
            &format!("docs/{}-{}.md", "l".repeat(600), index),
            &"e".repeat(2000),
            None,
        );
    }
    for index in 0..10 {
        let (target, _) = fixture.item(
            category,
            &format!("model relation target {index}"),
            "target body",
            "active",
        );
        add_relation(
            &fixture,
            item,
            target,
            "association",
            "forward",
            &"n".repeat(900),
            &"s".repeat(900),
            0.5,
            &[],
        );
    }

    let response = model_item_call(&fixture, json!({"id":item})).unwrap();
    let serialized = serde_json::to_vec(&response).unwrap();
    assert!(serialized.len() <= 32 * 1024);
    let detail = &response["item"];
    assert!(detail.get("revisions").is_none());
    assert!(!response.to_string().contains("revisions"));
    assert_eq!(response["truncated"], true);
    assert!(detail["body"].as_str().unwrap().len() <= 4096);
    assert!(detail["process"].as_str().unwrap().len() <= 4096);
    assert!(detail["structure"].as_str().unwrap().len() <= 4096);
    assert!(detail["relation_summary"].as_str().unwrap().len() <= 4096);
    let evidence = detail["evidence"].as_array().unwrap();
    assert!(evidence.len() <= 4);
    assert!(!evidence.is_empty());
    for row in evidence {
        assert!(row["locator"].as_str().unwrap().len() <= 512);
        assert!(row["excerpt"].as_str().unwrap().len() <= 1024);
    }
    let relations = detail["relations"].as_array().unwrap();
    assert!(relations.len() <= 8);
    assert!(!relations.is_empty());
    for row in relations {
        assert!(row["process_note"].as_str().unwrap().len() <= 512);
        assert!(row["structure_note"].as_str().unwrap().len() <= 512);
    }
    assert!(detail["tags"].as_array().unwrap().len() <= 16);
    assert!(detail["labels"].as_array().unwrap().len() <= 16);
    assert!(response["omitted"]["evidence"].as_u64().unwrap() >= 2);
    assert!(response["omitted"]["relations"].as_u64().unwrap() >= 2);
    assert!(response["omitted"]["tags"].as_u64().unwrap() >= 2);
    assert!(response["omitted"]["labels"].as_u64().unwrap() >= 2);
    assert!(response["omitted"]["body_bytes"].as_u64().unwrap() > 0);

    // The model schema and Core both accept only the canonical id field.
    let alias = model_item_call(&fixture, json!({"item_id":item})).unwrap_err();
    assert_eq!(static_code(&alias), "kb_invalid_params");

    let draft = fixture.ok(
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"hidden draft",
            "body":"draft body","status":"draft",
        }),
    );
    let draft_id = draft["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let hidden = model_item_call(&fixture, json!({"id":draft_id})).unwrap_err();
    assert_eq!(hidden.code, crate::wire::NOT_FOUND);
    assert_eq!(static_code(&hidden), "kb_item_not_found");

    // Grants are irrelevant: global items are not visible to the model path.
    fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
    let global_category = fixture.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Model item global root"}),
    );
    let global_category_id = global_category["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let global_item = fixture.ok(
        "kb.item.create",
        json!({
            "scope":"global","category_id":global_category_id,"title":"global item",
            "body":"global body","process":"p","structure":"s",
            "relation_summary":"r","confidence":0.7,"status":"active",
        }),
    );
    let global_id = global_item["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let global_hidden = model_item_call(&fixture, json!({"id":global_id})).unwrap_err();
    assert_eq!(static_code(&global_hidden), "kb_item_not_found");

    for params in [
        json!({"id":item,"scope":"global"}),
        json!({"id":item,"scope":"workspace"}),
        json!({"id":item,"subject":"model:session:attacker"}),
    ] {
        let denied = model_item_call(&fixture, params).unwrap_err();
        assert_eq!(static_code(&denied), "kb_scope_denied");
    }
    let unknown = model_item_call(&fixture, json!({"id":item,"tags":[]})).unwrap_err();
    assert_eq!(static_code(&unknown), "kb_invalid_params");
    let missing = model_item_call(&fixture, json!({})).unwrap_err();
    assert_eq!(static_code(&missing), "kb_item_id_required");
}

#[test]
fn model_proposal_reuses_review_cas_pending_and_operation_semantics() {
    let fixture = fixture();
    let (category, _) = fixture.category("Model proposal root", None);
    let (item, base) = fixture.item(category, "model proposal target", "old body", "active");
    let session = model_session();
    let operation = Uuid::new_v4();
    let params = json!({
        "target_item_id":item,"base_revision":base,
        "candidate":{
            "title":"model candidate","body":"candidate body","process":"candidate p",
            "structure":"candidate s","relation_summary":"candidate r","confidence":0.9,
        },
    });
    let created = model_proposal_call(&fixture, operation, params.clone()).unwrap();
    let mut keys = created
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "applied",
            "base",
            "candidate_digest",
            "proposal_id",
            "requires_review",
            "revision",
            "status",
            "target",
        ]
    );
    assert_eq!(created["status"], "pending_review");
    assert_eq!(created["revision"], 1);
    assert_eq!(created["target"], json!(item));
    assert_eq!(created["base"], json!(base));
    assert_eq!(created["applied"], false);
    assert_eq!(created["requires_review"], true);
    assert_eq!(created["candidate_digest"].as_str().unwrap().len(), 64);
    let proposal_id = created["proposal_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();

    // Active content and revision do not change while a proposal is pending.
    let unchanged = fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}));
    assert_eq!(unchanged["item"]["title"], "model proposal target");
    assert_eq!(unchanged["item"]["body"], "old body");
    assert_eq!(unchanged["item"]["revision"], json!(base));

    let stored = fixture.ok(
        "kb.proposal.get",
        json!({"scope":"workspace","proposal_id":proposal_id}),
    );
    assert_eq!(
        stored["proposal"]["created_by"],
        json!(format!("model:session:{session}"))
    );
    assert_eq!(stored["proposal"]["status"], "pending_review");
    assert_eq!(stored["proposal"]["target_item_id"], json!(item));
    assert_eq!(stored["proposal"]["reason"], MODEL_PROPOSAL_REASON);

    // The Runtime call_id is the operation id: an exact replay is idempotent.
    let replayed = model_proposal_call(&fixture, operation, params.clone()).unwrap();
    assert_eq!(replayed["proposal_id"], created["proposal_id"]);
    let pending = fixture.ok(
        "kb.proposal.list",
        json!({"scope":"workspace","status":"pending_review"}),
    );
    assert_eq!(pending["total"], 1);

    let reused = model_proposal_call(
        &fixture,
        operation,
        json!({
            "target_item_id":item,"base_revision":base,
            "candidate":{"title":"different candidate"},
        }),
    )
    .unwrap_err();
    assert_eq!(static_code(&reused), "kb_operation_reused");

    let second_operation = Uuid::new_v4();
    let duplicate_pending = model_proposal_call(
        &fixture,
        second_operation,
        json!({
            "target_item_id":item,"base_revision":base,
            "candidate":{"title":"second pending"},
        }),
    )
    .unwrap_err();
    assert_eq!(static_code(&duplicate_pending), "kb_proposal_pending");

    let stale = model_proposal_call(
        &fixture,
        Uuid::new_v4(),
        json!({
            "target_item_id":item,"base_revision":base - 1,
            "candidate":{"title":"stale"},
        }),
    )
    .unwrap_err();
    assert_eq!(static_code(&stale), "kb_proposal_base_mismatch");

    let draft = fixture.ok(
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"draft target",
            "body":"draft body","status":"draft",
        }),
    );
    let draft_id = draft["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let draft_error = model_proposal_call(
        &fixture,
        Uuid::new_v4(),
        json!({
            "target_item_id":draft_id,"base_revision":1,
            "candidate":{"title":"draft candidate"},
        }),
    )
    .unwrap_err();
    assert_eq!(static_code(&draft_error), "kb_item_not_found");
    assert_eq!(draft_error.code, crate::wire::NOT_FOUND);

    let new_target = model_proposal_call(
        &fixture,
        Uuid::new_v4(),
        json!({"base_revision":1,"candidate":{"title":"new target"}}),
    )
    .unwrap_err();
    assert_eq!(static_code(&new_target), "kb_invalid_params");
    for field in [
        "category_id",
        "status",
        "tags",
        "related_labels",
        "evidence",
        "relations",
        "relation_endpoint_revisions",
    ] {
        let mut params = json!({
            "target_item_id":item,"base_revision":base,
            "candidate":{"title":"forbidden"},
        });
        params["candidate"][field] = json!([]);
        let denied = model_proposal_call(&fixture, Uuid::new_v4(), params).unwrap_err();
        assert_eq!(static_code(&denied), "kb_invalid_params");
    }

    let missing_reason = fixture
        .service
        .model_proposal_create(
            model_session(),
            Uuid::new_v4(),
            json!({
                "target_item_id":item,"base_revision":base,
                "candidate":{"title":"missing reason"},
            }),
        )
        .unwrap_err();
    assert_eq!(static_code(&missing_reason), "kb_invalid_params");
    for (reason, expected) in [
        ("  \t\n".to_owned(), "kb_proposal_reason_required"),
        ("r".repeat(4097), "kb_proposal_reason_too_long"),
        ("bad\0reason".to_owned(), "kb_proposal_reason_invalid"),
    ] {
        let error = model_proposal_call(
            &fixture,
            Uuid::new_v4(),
            json!({
                "target_item_id":item,"base_revision":base,"reason":reason,
                "candidate":{"title":"invalid reason"},
            }),
        )
        .unwrap_err();
        assert_eq!(static_code(&error), expected);
    }

    let too_long_title = model_proposal_call(
        &fixture,
        Uuid::new_v4(),
        json!({
            "target_item_id":item,"base_revision":base,
            "candidate":{"title":"t".repeat(513)},
        }),
    )
    .unwrap_err();
    assert_eq!(static_code(&too_long_title), "kb_title_too_long");
    let too_long_body = model_proposal_call(
        &fixture,
        Uuid::new_v4(),
        json!({
            "target_item_id":item,"base_revision":base,
            "candidate":{"body":"b".repeat(8193)},
        }),
    )
    .unwrap_err();
    assert_eq!(static_code(&too_long_body), "kb_text_too_long");
    let empty = model_proposal_call(
        &fixture,
        Uuid::new_v4(),
        json!({"target_item_id":item,"base_revision":base,"candidate":{}}),
    )
    .unwrap_err();
    assert_eq!(static_code(&empty), "kb_proposal_candidate_empty");

    for params in [
        json!({"scope":"global","target_item_id":item,"base_revision":base,"candidate":{"title":"x"}}),
        json!({"scope":"workspace","target_item_id":item,"base_revision":base,"candidate":{"title":"x"}}),
        json!({"subject":"model:session:attacker","target_item_id":item,"base_revision":base,"candidate":{"title":"x"}}),
    ] {
        let denied = model_proposal_call(&fixture, Uuid::new_v4(), params).unwrap_err();
        assert_eq!(static_code(&denied), "kb_scope_denied");
    }
}

#[test]
fn relation_incidents_paginates_past_item_get_200_cap() {
    let fixture = fixture();
    let (category, _) = fixture.category("Incident page root", None);
    let (selected, _) = fixture.item(category, "incident selected", "body", "active");
    let mut targets = Vec::new();
    for index in 0..14 {
        targets.push(
            fixture
                .item(
                    category,
                    &format!("incident target {index}"),
                    "body",
                    "active",
                )
                .0,
        );
    }
    let relation_types = [
        "causal",
        "composition",
        "dependency",
        "association",
        "evolution",
    ];
    let directions = ["forward", "reverse", "bidirectional"];
    let mut created = 0usize;
    'outer: for target in &targets {
        for relation_type in relation_types {
            for direction in directions {
                if created >= 201 {
                    break 'outer;
                }
                let _ = add_relation(
                    &fixture,
                    selected,
                    *target,
                    relation_type,
                    direction,
                    "page process",
                    "page structure",
                    0.5,
                    &[],
                );
                created += 1;
            }
        }
    }
    assert_eq!(created, 201);

    let default_page = fixture.ok(
        "kb.relation.incidents",
        json!({"scope": "workspace", "item_id": selected}),
    );
    assert_eq!(default_page["scope"], "workspace");
    assert_eq!(default_page["item_id"], json!(selected));
    assert_eq!(default_page["offset"], 0);
    assert_eq!(default_page["limit"], 50);
    assert_eq!(default_page["total"], 201);
    assert_eq!(default_page["relations"].as_array().unwrap().len(), 50);

    let mut seen: Vec<String> = Vec::new();
    let mut order: Vec<(String, String)> = Vec::new();
    let mut page_lengths = Vec::new();
    for offset in [0, 100, 200] {
        let page = fixture.ok(
            "kb.relation.incidents",
            json!({
                "scope": "workspace", "item_id": selected,
                "offset": offset, "limit": 100,
            }),
        );
        assert_eq!(page["scope"], "workspace");
        assert_eq!(page["item_id"], json!(selected));
        assert_eq!(page["offset"], offset);
        assert_eq!(page["limit"], 100);
        assert_eq!(page["total"], 201);
        let rows = page["relations"].as_array().unwrap();
        page_lengths.push(rows.len());
        for row in rows {
            let id = row["id"].as_str().unwrap().to_owned();
            assert!(!seen.contains(&id), "duplicate relation id across pages");
            seen.push(id.clone());
            order.push((row["created_at"].as_str().unwrap().to_owned(), id));
            assert_eq!(row["evidence_ids"], json!([]));
        }
    }
    assert_eq!(page_lengths, vec![100, 100, 1]);
    assert_eq!(seen.len(), 201);

    let mut expected_order = order.clone();
    expected_order.sort();
    assert_eq!(
        order, expected_order,
        "pages must follow created_at,id order"
    );

    let beyond = fixture.ok(
        "kb.relation.incidents",
        json!({
            "scope": "workspace", "item_id": selected,
            "offset": 201, "limit": 50,
        }),
    );
    assert_eq!(beyond["total"], 201);
    assert_eq!(beyond["offset"], 201);
    assert_eq!(beyond["limit"], 50);
    assert!(beyond["relations"].as_array().unwrap().is_empty());

    let far_beyond = fixture.ok(
        "kb.relation.incidents",
        json!({
            "scope": "workspace", "item_id": selected,
            "offset": 1_000_000, "limit": 100,
        }),
    );
    assert_eq!(far_beyond["total"], 201);
    assert!(far_beyond["relations"].as_array().unwrap().is_empty());

    let detail = fixture.ok("kb.item.get", json!({"scope": "workspace", "id": selected}));
    assert_eq!(
        detail["item"]["relations"].as_array().unwrap().len(),
        200,
        "item.get keeps its existing LIMIT 200 contract"
    );
    assert!(detail["item"].get("total").is_none());
}

#[test]
fn relation_incidents_strict_args_and_bounds() {
    let fixture = fixture();
    let (category, _) = fixture.category("Incident args root", None);
    let (selected, _) = fixture.item(category, "incident args item", "body", "active");

    for (params, expected) in [
        (
            json!({"scope": "workspace", "item_id": selected, "limit": 0}),
            "kb_limit_invalid",
        ),
        (
            json!({"scope": "workspace", "item_id": selected, "limit": 101}),
            "kb_limit_invalid",
        ),
        (
            json!({"scope": "workspace", "item_id": selected, "offset": 1_000_001}),
            "kb_offset_invalid",
        ),
    ] {
        let error = fixture.err("kb.relation.incidents", params);
        assert_eq!(static_code(&error), expected);
    }

    let unknown = fixture.err(
        "kb.relation.incidents",
        json!({"scope": "workspace", "item_id": selected, "direction": "forward"}),
    );
    assert_eq!(static_code(&unknown), "kb_invalid_params");

    let missing_item_id = fixture.err("kb.relation.incidents", json!({"scope": "workspace"}));
    assert_eq!(static_code(&missing_item_id), "kb_invalid_params");

    let missing_item = fixture.err(
        "kb.relation.incidents",
        json!({"scope": "workspace", "item_id": Uuid::new_v4()}),
    );
    assert_eq!(static_code(&missing_item), "kb_item_not_found");

    let empty = fixture.ok(
        "kb.relation.incidents",
        json!({
            "scope": "workspace", "item_id": selected,
            "offset": 1_000_000, "limit": 100,
        }),
    );
    assert_eq!(empty["total"], 0);
    assert_eq!(empty["offset"], 1_000_000);
    assert_eq!(empty["limit"], 100);
    assert!(empty["relations"].as_array().unwrap().is_empty());
}

#[test]
fn relation_incidents_include_draft_and_evidence() {
    let fixture = fixture();
    let (category, _) = fixture.category("Incident draft root", None);
    let (selected, _) = fixture.item(category, "incident active", "body", "active");
    let (draft, _) = fixture.item(category, "incident draft", "body", "draft");
    let evidence = add_evidence(
        &fixture,
        selected,
        "manual",
        "incident evidence",
        "quote",
        None,
    );
    let first_evidence_id = evidence_id(&evidence);
    let second_evidence = add_evidence(
        &fixture,
        selected,
        "manual",
        "incident evidence two",
        "quote two",
        None,
    );
    let second_evidence_id = evidence_id(&second_evidence);
    let mut expected_evidence = vec![first_evidence_id, second_evidence_id];
    expected_evidence.sort_by_key(|id| id.to_string());
    let outgoing = add_relation(
        &fixture,
        selected,
        draft,
        "association",
        "forward",
        "draft process",
        "draft structure",
        0.5,
        &[first_evidence_id, second_evidence_id],
    );
    let outgoing_id = outgoing["relation"]["id"].as_str().unwrap().to_owned();
    let incoming = add_relation(
        &fixture,
        draft,
        selected,
        "association",
        "forward",
        "incoming process",
        "incoming structure",
        0.5,
        &[],
    );
    let incoming_id = incoming["relation"]["id"].as_str().unwrap().to_owned();

    let page = fixture.ok(
        "kb.relation.incidents",
        json!({"scope": "workspace", "item_id": selected}),
    );
    assert_eq!(page["total"], 2);
    let rows = page["relations"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let outgoing_row = rows
        .iter()
        .find(|row| row["id"] == json!(outgoing_id))
        .unwrap();
    assert_eq!(outgoing_row["evidence_ids"], json!(expected_evidence));
    assert_eq!(outgoing_row["to_item_id"], json!(draft));
    let incoming_row = rows
        .iter()
        .find(|row| row["id"] == json!(incoming_id))
        .unwrap();
    assert_eq!(incoming_row["evidence_ids"], json!([]));
    assert_eq!(incoming_row["from_item_id"], json!(draft));
    assert_eq!(incoming_row["to_item_id"], json!(selected));
}

#[test]
fn relation_incidents_require_read_grant_for_global() {
    let fixture = fixture();
    let denied = fixture.err(
        "kb.relation.incidents",
        json!({"scope": "global", "item_id": Uuid::new_v4()}),
    );
    assert_eq!(static_code(&denied), "kb_grant_denied");

    let grants = fixture.ok("grant.grant", json!({"scopes": ["read", "write"]}));
    let read_id = grants["grants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|grant| grant["scope"] == "read")
        .unwrap()["grant_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let global_category = fixture.ok(
        "kb.category.create",
        json!({"scope": "global", "name": "Incident global root"}),
    );
    let global_category_id = global_category["category"]["id"].as_str().unwrap();
    let global_selected = fixture.ok(
        "kb.item.create",
        json!({
            "scope": "global", "category_id": global_category_id,
            "title": "incident global selected", "body": "body",
            "process": "p", "structure": "s", "relation_summary": "r",
            "status": "active",
        }),
    )["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let global_other = fixture.ok(
        "kb.item.create",
        json!({
            "scope": "global", "category_id": global_category_id,
            "title": "incident global other", "body": "body",
            "process": "p", "structure": "s", "relation_summary": "r",
            "status": "draft",
        }),
    )["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    fixture.ok(
        "kb.relation.create",
        json!({
            "scope": "global", "from_item_id": global_selected,
            "to_item_id": global_other, "relation_type": "association",
            "process_note": "global p", "structure_note": "global s",
        }),
    );

    let page = fixture.ok(
        "kb.relation.incidents",
        json!({"scope": "global", "item_id": global_selected, "limit": 50}),
    );
    assert_eq!(page["total"], 1);
    assert_eq!(page["relations"].as_array().unwrap().len(), 1);
    assert_eq!(page["relations"][0]["to_item_id"], json!(global_other));

    fixture.ok("grant.revoke", json!({"grant_id": read_id}));
    let denied_after_revoke = fixture.err(
        "kb.relation.incidents",
        json!({"scope": "global", "item_id": global_selected}),
    );
    assert_eq!(static_code(&denied_after_revoke), "kb_grant_denied");

    fixture.ok("grant.grant", json!({"scopes": ["read"]}));
    let restored = fixture.ok(
        "kb.relation.incidents",
        json!({"scope": "global", "item_id": global_selected}),
    );
    assert_eq!(restored["total"], 1);
}

fn audit_keys(value: &Value) -> Vec<String> {
    let mut keys = value
        .as_object()
        .expect("audit row must be an object")
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    keys.sort();
    keys
}

fn expected_audit_keys() -> Vec<String> {
    vec![
        "action".to_owned(),
        "actor".to_owned(),
        "created_at".to_owned(),
        "id".to_owned(),
        "item_id".to_owned(),
        "operation_id".to_owned(),
    ]
}

#[test]
fn audit_list_pages_filters_and_orders_real_audits() {
    let fixture = fixture();
    let (category, _) = fixture.category("Audit list root", None);
    let (item, revision) = fixture.item(category, "audit list item", "body", "active");
    let (other, _) = fixture.item(category, "audit list other", "body", "draft");
    fixture.ok(
        "kb.item.update",
        json!({
            "scope": "workspace", "id": item, "expected_revision": revision,
            "title": "audit list item updated",
        }),
    );
    fixture.ok(
        "kb.relation.create",
        json!({
            "scope": "workspace", "from_item_id": item, "to_item_id": other,
            "relation_type": "association", "process_note": "p", "structure_note": "s",
        }),
    );
    let audits_before = fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Workspace)
        .unwrap()
        .len();
    assert!(audits_before >= 5);

    let page = fixture.ok("kb.audit.list", json!({"scope": "workspace"}));
    assert_eq!(page["scope"], "workspace");
    assert_eq!(page["offset"], 0);
    assert_eq!(page["limit"], 20);
    assert_eq!(page["total"], json!(audits_before as u64));
    let rows = page["audits"].as_array().unwrap();
    assert_eq!(rows.len(), audits_before);
    for row in rows {
        assert_eq!(audit_keys(row), expected_audit_keys());
        assert!(row["id"].as_str().is_some());
        assert!(row["created_at"].as_str().is_some());
    }
    let mut previous: Option<(String, String)> = None;
    for row in rows {
        let key = (
            row["created_at"].as_str().unwrap().to_owned(),
            row["id"].as_str().unwrap().to_owned(),
        );
        if let Some(previous) = &previous {
            assert!(
                previous > &key,
                "rows must order by created_at DESC then id DESC"
            );
        }
        previous = Some(key);
    }

    let item_page = fixture.ok(
        "kb.audit.list",
        json!({"scope": "workspace", "item_id": item, "limit": 100}),
    );
    assert_eq!(item_page["total"], 3);
    let item_rows = item_page["audits"].as_array().unwrap();
    assert_eq!(item_rows.len(), 3);
    let mut actions = item_rows
        .iter()
        .map(|row| row["action"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    actions.sort();
    assert_eq!(
        actions,
        vec!["item.create", "item.update", "relation.create"]
    );
    assert!(
        item_rows.iter().all(|row| row["item_id"] == json!(item)),
        "the item filter is exact equality on the audit item_id"
    );

    let relation_page = fixture.ok(
        "kb.audit.list",
        json!({"scope": "workspace", "action": "relation.create"}),
    );
    assert_eq!(relation_page["total"], 1);
    let relation_rows = relation_page["audits"].as_array().unwrap();
    assert_eq!(relation_rows.len(), 1);
    assert_eq!(relation_rows[0]["action"], "relation.create");
    assert_eq!(relation_rows[0]["item_id"], json!(item));

    let unknown_action = fixture.ok(
        "kb.audit.list",
        json!({"scope": "workspace", "action": "item.nonexistent"}),
    );
    assert_eq!(unknown_action["total"], 0);
    assert!(unknown_action["audits"].as_array().unwrap().is_empty());

    let missing_item = fixture.ok(
        "kb.audit.list",
        json!({"scope": "workspace", "item_id": Uuid::new_v4()}),
    );
    assert_eq!(missing_item["total"], 0);
    assert!(
        missing_item["audits"].as_array().unwrap().is_empty(),
        "a deleted or missing item id is a valid empty filter, not kb_item_not_found"
    );

    let first_two = fixture.ok(
        "kb.audit.list",
        json!({"scope": "workspace", "offset": 0, "limit": 2}),
    );
    assert_eq!(first_two["total"], json!(audits_before as u64));
    assert_eq!(first_two["offset"], 0);
    assert_eq!(first_two["limit"], 2);
    assert_eq!(
        first_two["audits"].as_array().unwrap().len(),
        2,
        "a short page is expected when limit is below total"
    );
    let expected_first_two = page["audits"].as_array().unwrap()[..2].to_vec();
    assert_eq!(first_two["audits"], Value::Array(expected_first_two));

    let beyond = fixture.ok(
        "kb.audit.list",
        json!({"scope": "workspace", "offset": audits_before, "limit": 20}),
    );
    assert_eq!(beyond["total"], json!(audits_before as u64));
    assert_eq!(beyond["offset"], json!(audits_before));
    assert!(beyond["audits"].as_array().unwrap().is_empty());
    let far_beyond = fixture.ok(
        "kb.audit.list",
        json!({"scope": "workspace", "offset": 1_000_000, "limit": 100}),
    );
    assert_eq!(far_beyond["total"], json!(audits_before as u64));
    assert!(far_beyond["audits"].as_array().unwrap().is_empty());

    let audits_after = fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Workspace)
        .unwrap()
        .len();
    assert_eq!(
        audits_before, audits_after,
        "kb.audit.list must never append an audit row"
    );
}

#[test]
fn audit_list_rejects_invalid_arguments_without_echoing_action() {
    let fixture = fixture();
    for action in [
        "",
        "UPPER",
        "with space",
        "slash/action",
        "item.create ",
        "item.create\n",
        "é",
        "item.create!",
    ] {
        let error = fixture.err(
            "kb.audit.list",
            json!({"scope": "workspace", "action": action}),
        );
        assert_eq!(static_code(&error), "kb_audit_action_invalid");
        let rendered = serde_json::to_string(&error.data).unwrap();
        assert!(
            action.is_empty() || !rendered.contains(action),
            "the invalid action value must not be echoed back"
        );
    }
    let too_long = "a".repeat(129);
    let error = fixture.err(
        "kb.audit.list",
        json!({"scope": "workspace", "action": too_long}),
    );
    assert_eq!(static_code(&error), "kb_audit_action_invalid");
    assert!(
        !serde_json::to_string(&error.data)
            .unwrap()
            .contains(&too_long)
    );

    // Exactly 128 bytes of the allowed alphabet is accepted even when empty.
    let max_action = format!("{}{}", "a".repeat(121), ".b_c-d0");
    assert_eq!(max_action.len(), 128);
    let accepted = fixture.ok(
        "kb.audit.list",
        json!({"scope": "workspace", "action": max_action}),
    );
    assert_eq!(accepted["total"], 0);
    let mixed = fixture.ok(
        "kb.audit.list",
        json!({"scope": "workspace", "action": "item.create-1_2.3"}),
    );
    assert_eq!(mixed["total"], 0);

    for (params, expected) in [
        (
            json!({"scope": "workspace", "limit": 0}),
            "kb_limit_invalid",
        ),
        (
            json!({"scope": "workspace", "limit": 101}),
            "kb_limit_invalid",
        ),
        (
            json!({"scope": "workspace", "offset": 1_000_001}),
            "kb_offset_invalid",
        ),
    ] {
        let error = fixture.err("kb.audit.list", params);
        assert_eq!(static_code(&error), expected);
    }
    for params in [
        json!({"scope": "workspace", "unexpected": true}),
        json!({"scope": "workspace", "item_id": "not-a-uuid"}),
        json!({"scope": "workspace", "action": 42}),
        json!({"scope": "elsewhere"}),
    ] {
        let error = fixture.err("kb.audit.list", params);
        assert_eq!(static_code(&error), "kb_invalid_params");
    }
}

#[test]
fn audit_list_sanitizes_injected_secret_columns_and_tie_orders() {
    let fixture = fixture();
    let item = Uuid::parse_str("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa").unwrap();
    let operation = Uuid::parse_str("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb").unwrap();
    let low = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
    let high = Uuid::parse_str("99999999-9999-4999-8999-999999999999").unwrap();
    let timestamp = "2099-01-01T00:00:00.000000Z";
    let result_marker = "SECRET_RESULT_JSON_MARKER";
    let digest_marker = "SECRET_DIGEST_MARKER";
    {
        let mut store = fixture.storage.lock().unwrap();
        store
            .kb_test_insert_audit(
                KbScope::Workspace,
                low,
                None,
                Some(item),
                "item.create",
                "alice",
                &format!(r#"{{"body":"{result_marker}","evidence":["SECRET_RAW"]}}"#),
                digest_marker,
                timestamp,
            )
            .unwrap();
        store
            .kb_test_insert_audit(
                KbScope::Workspace,
                high,
                Some(operation),
                None,
                "relation.delete",
                "bob",
                &format!(r#"{{"result":"{result_marker}"}}"#),
                digest_marker,
                timestamp,
            )
            .unwrap();
    }

    let page = fixture.ok("kb.audit.list", json!({"scope": "workspace", "limit": 20}));
    assert_eq!(page["scope"], "workspace");
    assert_eq!(page["total"], 2);
    assert_eq!(page["offset"], 0);
    assert_eq!(page["limit"], 20);
    let rows = page["audits"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0]["id"],
        json!(high),
        "same created_at must tie-break by id descending"
    );
    assert_eq!(rows[0]["operation_id"], json!(operation));
    assert_eq!(rows[0]["item_id"], Value::Null);
    assert_eq!(rows[0]["action"], "relation.delete");
    assert_eq!(rows[0]["actor"], "bob");
    assert_eq!(rows[0]["created_at"], timestamp);
    assert_eq!(rows[1]["id"], json!(low));
    assert_eq!(rows[1]["operation_id"], Value::Null);
    assert_eq!(rows[1]["item_id"], json!(item));
    for row in rows {
        assert_eq!(audit_keys(row), expected_audit_keys());
    }

    let rendered = page.to_string();
    for marker in [
        result_marker,
        digest_marker,
        "SECRET_RAW",
        "result_json",
        "digest",
        "scope_id",
        "evidence",
        "candidate",
        "body",
    ] {
        assert!(
            !rendered.contains(marker),
            "serialized kb.audit.list response leaked {marker}"
        );
    }
}

#[test]
fn audit_list_requires_same_scope_read_grant_without_cross_scope_leak() {
    let fixture = fixture();
    let (category, _) = fixture.category("Audit grant workspace root", None);
    let (workspace_item, _) =
        fixture.item(category, "audit grant workspace item", "body", "active");

    let denied = fixture.err("kb.audit.list", json!({"scope": "global"}));
    assert_eq!(static_code(&denied), "kb_grant_denied");

    let grants = fixture.ok("grant.grant", json!({"scopes": ["read", "write"]}));
    let read_id = grants["grants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|grant| grant["scope"] == "read")
        .unwrap()["grant_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let global_category = fixture.ok(
        "kb.category.create",
        json!({"scope": "global", "name": "Audit grant global root"}),
    )["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let global_item = fixture.ok(
        "kb.item.create",
        json!({
            "scope": "global", "category_id": global_category,
            "title": "audit grant global item", "body": "body",
            "process": "p", "structure": "s", "relation_summary": "r",
            "status": "active",
        }),
    )["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();

    let global_page = fixture.ok("kb.audit.list", json!({"scope": "global", "limit": 100}));
    assert_eq!(global_page["scope"], "global");
    assert_eq!(global_page["total"], 2);
    let global_rows = global_page["audits"].as_array().unwrap();
    assert_eq!(global_rows.len(), 2);
    let mut global_actions = global_rows
        .iter()
        .map(|row| row["action"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    global_actions.sort();
    assert_eq!(global_actions, vec!["category.create", "item.create"]);
    let global_item_text = global_item.to_string();
    for row in global_rows {
        let item_id = row["item_id"].as_str();
        assert!(
            item_id.is_none() || item_id == Some(global_item_text.as_str()),
            "global page must not leak workspace item ids"
        );
        assert_ne!(row["item_id"], json!(workspace_item));
    }

    let filtered = fixture.ok(
        "kb.audit.list",
        json!({"scope": "global", "item_id": global_item, "action": "item.create"}),
    );
    assert_eq!(filtered["total"], 1);
    assert_eq!(filtered["audits"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["audits"][0]["item_id"], json!(global_item));

    let workspace_page = fixture.ok("kb.audit.list", json!({"scope": "workspace", "limit": 100}));
    let workspace_rows = workspace_page["audits"].as_array().unwrap();
    let workspace_ids = workspace_rows
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert!(
        workspace_rows
            .iter()
            .all(|row| row["item_id"] != json!(global_item)),
        "workspace page must not leak global audit rows"
    );
    for row in global_rows {
        let global_id = row["id"].as_str().unwrap();
        assert!(!workspace_ids.iter().any(|id| id == global_id));
    }

    fixture.ok("grant.revoke", json!({"grant_id": read_id}));
    let denied_after_revoke = fixture.err("kb.audit.list", json!({"scope": "global"}));
    assert_eq!(static_code(&denied_after_revoke), "kb_grant_denied");
}

#[test]
fn audit_capability_stays_out_of_base_kb_capabilities() {
    let fixture = fixture();
    let summary = fixture.ok("kb.observe.summary", json!({"scope": "workspace"}));
    let capabilities = summary["capabilities"].as_array().unwrap();
    assert_eq!(capabilities.len(), 13);
    for capability in [
        "kb.observe",
        "kb.categories",
        "kb.tags",
        "kb.items",
        "kb.evidence",
        "kb.relations",
        "kb.revisions",
        "kb.search",
        "kb.proposals",
        "kb.review",
        "kb.merge",
        "kb.merge.apply",
        "grant.manage",
    ] {
        assert!(
            capabilities.iter().any(|value| value == capability),
            "base capability {capability} must be preserved"
        );
    }
    assert!(
        !capabilities.iter().any(|value| value == "kb.audit.list"),
        "kb.audit.list must stay a system.info-only capability"
    );
    assert!(
        !capabilities
            .iter()
            .any(|value| value == "kb.relation.incidents"),
        "kb.relation.incidents must stay a system.info-only capability"
    );
}

#[test]
fn workspace_scope_archive_is_strict_gated_idempotent_and_audited() {
    let fixture = fixture();
    let global = fixture.err("kb.scope.archive", json!({"scope":"global","confirm":true}));
    assert_eq!(static_code(&global), "kb_scope_denied");
    assert_eq!(static_scope(&global), "global");
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let global_with_grant =
        fixture.err("kb.scope.restore", json!({"scope":"global","confirm":true}));
    assert_eq!(static_code(&global_with_grant), "kb_scope_denied");

    assert_eq!(
        static_code(&fixture.err(
            "kb.scope.archive",
            json!({"scope":"workspace","confirm":false})
        )),
        "kb_confirm_required"
    );
    assert_eq!(
        static_code(&fixture.err("kb.scope.archive", json!({"confirm":true}))),
        "kb_invalid_params"
    );
    assert_eq!(
        static_code(&fixture.err(
            "kb.scope.archive",
            json!({"scope":"workspace","confirm":true,"unknown":1})
        )),
        "kb_invalid_params"
    );
    let nil_operation = fixture.err(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true,"operation_id":Uuid::nil()}),
    );
    assert_eq!(static_code(&nil_operation), "kb_operation_invalid");

    let (category, _) = fixture.category("Archive root", None);
    let (item, revision) = fixture.item(category, "archive title", "body", "active");
    let operation = Uuid::new_v4();
    let archived = fixture.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true,"operation_id":operation}),
    );
    assert_eq!(archived["scope"], "workspace");
    assert_eq!(archived["archived"], true);
    assert_eq!(archived["changed"], true);
    assert_eq!(archived["operation_id"], json!(operation));
    let summary = fixture.ok("kb.observe.summary", json!({"scope":"workspace"}));
    assert_eq!(summary["archived"], true);
    assert_eq!(
        summary["capabilities"].as_array().unwrap().len(),
        13,
        "the base KB group must not grow with the archive seam"
    );
    assert!(
        summary["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .all(|value| value != "kb.scope.archive")
    );

    assert_eq!(
        static_code(&fixture.err(
            "kb.category.create",
            json!({"scope":"workspace","name":"blocked while archived"})
        )),
        "kb_scope_archived"
    );
    assert_eq!(
        fixture.ok("kb.item.get", json!({"scope":"workspace","id":item}))["item"]["revision"],
        revision
    );
    assert_eq!(
        fixture.ok(
            "kb.search",
            json!({"scope":"workspace","query":"archive title"})
        )["total"],
        1
    );
    assert!(
        !fixture.ok("kb.category.list", json!({"scope":"workspace"}))["categories"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let replay = fixture.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true,"operation_id":operation}),
    );
    assert_eq!(replay, archived);
    let noop = fixture.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true}),
    );
    assert_eq!(noop["changed"], false);
    assert_eq!(noop["archived"], true);
    assert_eq!(noop["operation_id"], Value::Null);

    let audits = fixture.ok(
        "kb.audit.list",
        json!({"scope":"workspace","action":"scope.archive"}),
    );
    assert_eq!(audits["total"], 1);
    let audit = &audits["audits"][0];
    assert_eq!(audit["item_id"], Value::Null);
    assert_eq!(audit["operation_id"], json!(operation));
    assert!(audit.get("result_json").is_none());
    assert!(audit.get("digest").is_none());
    assert!(audit.get("scope_id").is_none());

    let reused = fixture.err(
        "kb.scope.restore",
        json!({"scope":"workspace","confirm":true,"operation_id":operation}),
    );
    assert_eq!(static_code(&reused), "kb_operation_reused");

    let restore_operation = Uuid::new_v4();
    let restored = fixture.ok(
        "kb.scope.restore",
        json!({"scope":"workspace","confirm":true,"operation_id":restore_operation}),
    );
    assert_eq!(restored["archived"], false);
    assert_eq!(restored["changed"], true);
    assert_eq!(
        fixture.ok("kb.observe.summary", json!({"scope":"workspace"}))["archived"],
        false
    );
    let created = fixture.ok(
        "kb.category.create",
        json!({"scope":"workspace","name":"writable after restore"}),
    );
    assert!(created["category"]["id"].is_string());
    let audits = fixture.ok(
        "kb.audit.list",
        json!({"scope":"workspace","action":"scope.restore"}),
    );
    assert_eq!(audits["total"], 1);
    assert_eq!(audits["audits"][0]["item_id"], Value::Null);
}

#[test]
fn archive_preserves_pending_proposal_until_restore_without_auto_approval() {
    let fixture = fixture();
    let (category, _) = fixture.category("Proposal archive root", None);
    let (item, revision) = fixture.item(category, "proposal archive item", "body", "active");
    let created = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":revision,
            "candidate":{"title":"restored proposal title"},"reason":"archive proposal"
        }),
    );
    let proposal = created["proposal"]["id"].as_str().unwrap().to_owned();
    fixture.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true}),
    );

    let pending = fixture.ok(
        "kb.proposal.list",
        json!({"scope":"workspace","status":"pending_review"}),
    );
    assert_eq!(pending["total"], 1);
    assert_eq!(pending["proposals"][0]["id"], json!(proposal));
    assert_eq!(
        fixture.ok(
            "kb.proposal.get",
            json!({"scope":"workspace","proposal_id":proposal})
        )["proposal"]["status"],
        "pending_review"
    );
    assert_eq!(
        fixture.ok(
            "kb.revision.list",
            json!({"scope":"workspace","item_id":item})
        )["total"],
        1
    );
    let blocked = fixture.err(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal,"expected_revision":1}),
    );
    assert_eq!(static_code(&blocked), "kb_scope_archived");
    let still = fixture.ok(
        "kb.proposal.get",
        json!({"scope":"workspace","proposal_id":proposal}),
    );
    assert_eq!(still["proposal"]["status"], "pending_review");

    fixture.ok(
        "kb.scope.restore",
        json!({"scope":"workspace","confirm":true}),
    );
    let approved = fixture.ok(
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal,"expected_revision":1}),
    );
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["proposal"]["revision"], 2);
    assert_eq!(approved["proposal"]["id"], json!(proposal));
    assert_eq!(approved["item"]["id"], json!(item));
    assert_eq!(approved["item"]["revision"], revision + 1);
}

#[test]
fn workspace_archive_busy_and_operation_replay_boundaries() {
    let fixture = fixture();
    let (_, run) = busy_run(&fixture);
    let busy = fixture.err(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true}),
    );
    assert_eq!(static_code(&busy), "workspace_busy");
    assert_eq!(busy.data.as_ref().unwrap()["active_runs"], 1);
    assert_eq!(busy.data.as_ref().unwrap()["authoritative"], false);
    finish_run(&fixture, run);
    assert_eq!(
        fixture.ok("kb.observe.summary", json!({"scope":"workspace"}))["archived"],
        false
    );

    let operation = Uuid::new_v4();
    let archived = fixture.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true,"operation_id":operation}),
    );
    assert_eq!(archived["changed"], true);
    let (_, second_run) = busy_run(&fixture);
    let replay = fixture.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true,"operation_id":operation}),
    );
    assert_eq!(replay, archived, "replay wins while a new run is busy");
    finish_run(&fixture, second_run);
    let restored = fixture.ok(
        "kb.scope.restore",
        json!({"scope":"workspace","confirm":true}),
    );
    assert_eq!(restored["changed"], true);
    assert_eq!(restored["archived"], false);
}

fn sorted_keys(value: &Value) -> Vec<String> {
    let mut keys = value
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    keys.sort();
    keys
}

fn validate_audit_detail(detail: &Value, action: &str, list_row: &Value) {
    assert_eq!(
        sorted_keys(detail),
        vec![
            "audit",
            "digest",
            "digest_coverage",
            "integrity",
            "result",
            "scope",
        ]
    );
    assert_eq!(
        sorted_keys(&detail["audit"]),
        vec![
            "action",
            "actor",
            "created_at",
            "id",
            "item_id",
            "operation_id",
        ]
    );
    assert_eq!(detail["audit"]["action"], action);
    for key in ["id", "actor", "created_at"] {
        assert_eq!(
            detail["audit"][key].as_str().unwrap().to_ascii_lowercase(),
            list_row[key].as_str().unwrap().to_ascii_lowercase(),
            "detail {key} must bind to the selected list row"
        );
    }
    for key in ["operation_id", "item_id"] {
        assert_eq!(
            detail["audit"][key].as_str().map(str::to_ascii_lowercase),
            list_row[key].as_str().map(str::to_ascii_lowercase),
            "detail {key} must bind to the selected list row"
        );
    }
    assert_eq!(detail["integrity"], "verified");
    assert_eq!(
        detail["digest_coverage"],
        json!(["action", "scope_id", "item_id", "actor", "result", "scope"])
    );
    let digest = detail["digest"].as_str().unwrap();
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let result = detail["result"].as_object().unwrap();
    let expected = match action {
        "proposal.create" => vec![
            "base_revision",
            "candidate_digest",
            "proposal_id",
            "status",
            "target_item_id",
        ],
        "proposal.approve" => vec![
            "applied_revision",
            "proposal_id",
            "proposal_revision",
            "target_item_id",
        ],
        "proposal.reject" => vec!["proposal_id", "revision", "target_item_id"],
        "scope.archive" | "scope.restore" => vec!["archived", "changed"],
        _ => panic!("unexpected audit action"),
    };
    let mut keys = result.keys().cloned().collect::<Vec<_>>();
    keys.sort();
    assert_eq!(keys, expected);
    match action {
        "proposal.create" => {
            assert_eq!(result["status"], "pending_review");
            assert!(
                result["base_revision"].is_null() || result["base_revision"].as_u64().is_some()
            );
            assert_eq!(result["candidate_digest"].as_str().unwrap().len(), 64);
        }
        "proposal.approve" => {
            assert!(result["proposal_revision"].as_u64().unwrap() > 0);
            assert!(result["applied_revision"].as_u64().unwrap() > 0);
        }
        "proposal.reject" => {
            assert!(result["revision"].as_u64().unwrap() > 0);
        }
        "scope.archive" | "scope.restore" => {
            assert!(result["archived"].is_boolean());
            assert!(result["changed"].is_boolean());
        }
        _ => {}
    }
}

#[test]
fn audit_get_returns_supported_real_rows_and_never_writes() {
    let fixture = fixture();
    let (category, _) = fixture.category("Audit detail root", None);
    let (first, first_revision) =
        fixture.item(category, "audit detail first", "body one", "active");
    let first_proposal = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":first,"base_revision":first_revision,
            "reason":"detail create","candidate":{"body":"candidate one"}
        }),
    );
    fixture.ok(
        "kb.proposal.approve",
        json!({
            "scope":"workspace",
            "proposal_id":first_proposal["proposal"]["id"],
            "expected_revision":first_proposal["proposal"]["revision"]
        }),
    );
    let (second, second_revision) =
        fixture.item(category, "audit detail second", "body two", "active");
    let second_proposal = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":second,"base_revision":second_revision,
            "reason":"detail reject","candidate":{"body":"candidate two"}
        }),
    );
    fixture.ok(
        "kb.proposal.reject",
        json!({
            "scope":"workspace",
            "proposal_id":second_proposal["proposal"]["id"],
            "reason":"rejected detail",
            "expected_revision":second_proposal["proposal"]["revision"]
        }),
    );
    fixture.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true,"operation_id":Uuid::new_v4()}),
    );

    let audits = fixture.ok("kb.audit.list", json!({"scope":"workspace","limit":100}));
    let rows = audits["audits"].as_array().unwrap();
    let mut supported = Vec::new();
    for row in rows {
        let action = row["action"].as_str().unwrap();
        if [
            "proposal.create",
            "proposal.approve",
            "proposal.reject",
            "scope.archive",
        ]
        .contains(&action)
        {
            supported.push(row.clone());
        }
    }
    assert_eq!(
        supported
            .iter()
            .filter(|row| row["action"] == "proposal.create")
            .count(),
        2
    );
    assert_eq!(
        supported
            .iter()
            .filter(|row| row["action"] == "proposal.approve")
            .count(),
        1
    );
    assert_eq!(
        supported
            .iter()
            .filter(|row| row["action"] == "proposal.reject")
            .count(),
        1
    );
    assert_eq!(
        supported
            .iter()
            .filter(|row| row["action"] == "scope.archive")
            .count(),
        1
    );

    let audits_before = fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Workspace)
        .unwrap()
        .len();
    let ops_before = fixture.storage.lock().unwrap().kb_test_ops_count().unwrap();
    for row in &supported {
        let action = row["action"].as_str().unwrap();
        let detail = fixture.ok("kb.audit.get", json!({"scope":"workspace","id":row["id"]}));
        validate_audit_detail(&detail, action, row);
        assert_eq!(detail["scope"], "workspace");
    }
    let audits_after = fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Workspace)
        .unwrap()
        .len();
    let ops_after = fixture.storage.lock().unwrap().kb_test_ops_count().unwrap();
    assert_eq!(
        audits_before, audits_after,
        "detail reads must not append audits"
    );
    assert_eq!(ops_before, ops_after, "detail reads must not append kb_ops");
    let list_after = fixture.ok("kb.audit.list", json!({"scope":"workspace","limit":100}));
    assert_eq!(list_after["total"], audits["total"]);
    assert_eq!(
        list_after["audits"].as_array().unwrap().len(),
        rows.len(),
        "list projection remains unchanged"
    );

    // Archived workspace remains readable; restore creates the fifth shape.
    fixture.ok(
        "kb.scope.restore",
        json!({"scope":"workspace","confirm":true,"operation_id":Uuid::new_v4()}),
    );
    let restored = fixture.ok(
        "kb.audit.list",
        json!({"scope":"workspace","action":"scope.restore","limit":100}),
    );
    let restore_row = &restored["audits"][0];
    let detail = fixture.ok(
        "kb.audit.get",
        json!({"scope":"workspace","id":restore_row["id"]}),
    );
    validate_audit_detail(&detail, "scope.restore", restore_row);
    assert_eq!(detail["result"]["archived"], false);
    assert_eq!(detail["result"]["changed"], true);
}

#[allow(clippy::too_many_arguments)]
fn insert_synthetic_audit(
    fixture: &Fixture,
    scope: KbScope,
    action: &str,
    result: &Value,
    item_id: Option<Uuid>,
    result_json_override: Option<&str>,
    digest_override: Option<&str>,
) -> Uuid {
    let id = Uuid::new_v4();
    let raw = result_json_override
        .map(str::to_owned)
        .unwrap_or_else(|| result.to_string());
    let mut store = fixture.storage.lock().unwrap();
    let scope_id = store.kb_scope_id(scope).unwrap().to_string();
    let item_text = item_id.map(|value| value.to_string());
    let digest = digest_override.map(str::to_owned).unwrap_or_else(|| {
        canonical_digest(&json!({
            "action": action,
            "scope_id": scope_id,
            "item_id": item_text,
            "actor": "auditor",
            "result": result,
            "scope": scope.as_str(),
        }))
        .unwrap()
    });
    store
        .kb_test_insert_audit(
            scope,
            id,
            None,
            item_id,
            action,
            "auditor",
            &raw,
            &digest,
            "2026-09-01T00:00:00.000000Z",
        )
        .unwrap();
    id
}

#[test]
fn audit_get_enforces_args_grants_scope_and_archive_readability() {
    let fixture = fixture();
    assert_eq!(
        static_code(&fixture.err("kb.audit.get", json!({}))),
        "kb_invalid_params"
    );
    assert_eq!(
        static_code(&fixture.err("kb.audit.get", json!({"id":Uuid::new_v4(),"extra":true}))),
        "kb_invalid_params"
    );
    assert_eq!(
        static_code(&fixture.err("kb.audit.get", json!({"id":"not-a-uuid"}))),
        "kb_invalid_params"
    );
    let nil = fixture.err("kb.audit.get", json!({"id":Uuid::nil()}));
    assert_eq!(static_code(&nil), "kb_audit_id_invalid");
    let missing = fixture.err("kb.audit.get", json!({"id":Uuid::new_v4()}));
    assert_eq!(static_code(&missing), "kb_audit_not_found");

    let workspace_audit = insert_synthetic_audit(
        &fixture,
        KbScope::Workspace,
        "scope.archive",
        &json!({"archived":true,"changed":true}),
        None,
        None,
        None,
    );
    let denied_global = fixture.err(
        "kb.audit.get",
        json!({"scope":"global","id":workspace_audit}),
    );
    assert_eq!(static_code(&denied_global), "kb_grant_denied");
    let grants = fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
    let read_grant = grants["grants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|grant| grant["scope"] == "read")
        .unwrap()["grant_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let cross_scope = fixture.err(
        "kb.audit.get",
        json!({"scope":"global","id":workspace_audit}),
    );
    assert_eq!(static_code(&cross_scope), "kb_audit_not_found");

    let global_category = fixture.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Audit detail global root"}),
    )["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let global_item = fixture.ok(
        "kb.item.create",
        json!({
            "scope":"global","category_id":global_category,"title":"global audit item",
            "body":"body","process":"p","structure":"s","relation_summary":"r",
            "status":"active"
        }),
    )["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let global_revision =
        fixture.ok("kb.item.get", json!({"scope":"global","id":global_item}))["item"]["revision"]
            .as_u64()
            .unwrap();
    let global_proposal = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope":"global","target_item_id":global_item,"base_revision":global_revision,
            "reason":"global detail","candidate":{"body":"global candidate"}
        }),
    );
    let global_list = fixture.ok(
        "kb.audit.list",
        json!({"scope":"global","action":"proposal.create","limit":100}),
    );
    let global_row = global_list["audits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["item_id"] == json!(global_item))
        .unwrap()
        .clone();
    let global_detail = fixture.ok(
        "kb.audit.get",
        json!({"scope":"global","id":global_row["id"]}),
    );
    assert_eq!(global_detail["scope"], "global");
    assert_eq!(global_detail["audit"]["action"], "proposal.create");
    assert_eq!(
        global_detail["result"]["proposal_id"],
        global_proposal["proposal"]["id"]
    );
    let global_with_workspace = fixture.err(
        "kb.audit.get",
        json!({"scope":"workspace","id":global_row["id"]}),
    );
    assert_eq!(static_code(&global_with_workspace), "kb_audit_not_found");
    fixture.ok("grant.revoke", json!({"grant_id":read_grant}));
    let revoked = fixture.err(
        "kb.audit.get",
        json!({"scope":"global","id":global_row["id"]}),
    );
    assert_eq!(static_code(&revoked), "kb_grant_denied");
}

#[test]
fn audit_get_rejects_unsupported_and_unsafe_rows_without_leaking() {
    let fixture = fixture();
    let export_marker = "SECRET_EXPORT_HANDLE_MARKER";
    let export_id = Uuid::new_v4();
    let export = json!({
        "export_id":export_id,
        "archive":{"sha256":"a".repeat(64),"bytes":32},
        "marker":export_marker
    });
    let export_audit = insert_synthetic_audit(
        &fixture,
        KbScope::Workspace,
        "kb.export",
        &export,
        None,
        None,
        None,
    );
    let unsupported = fixture.err("kb.audit.get", json!({"id":export_audit}));
    assert_eq!(static_code(&unsupported), "kb_audit_detail_unsupported");
    assert!(!format!("{unsupported:?}").contains(export_marker));
    assert!(!format!("{unsupported:?}").contains(&export_id.to_string()));
    for action in [
        "category.create",
        "tag.create",
        "item.create",
        "item.update",
        "evidence.add",
        "relation.create",
        "merge.apply",
        "kb.export",
    ] {
        let id = insert_synthetic_audit(
            &fixture,
            KbScope::Workspace,
            action,
            &json!({"archived":true,"changed":true}),
            None,
            None,
            None,
        );
        let error = fixture.err("kb.audit.get", json!({"id":id}));
        assert_eq!(
            static_code(&error),
            "kb_audit_detail_unsupported",
            "unsupported family {action}"
        );
        assert!(!format!("{error:?}").contains(action));
    }

    let body_marker = "SECRET_CANDIDATE_BODY_MARKER";
    let tampered = json!({
        "proposal_id":Uuid::new_v4(),
        "target_item_id":Uuid::new_v4(),
        "base_revision":1,
        "candidate_digest":"b".repeat(64),
        "status":"pending_review",
        "body":body_marker
    });
    let tampered_audit = insert_synthetic_audit(
        &fixture,
        KbScope::Workspace,
        "proposal.create",
        &tampered,
        None,
        None,
        None,
    );
    let invalid = fixture.err("kb.audit.get", json!({"id":tampered_audit}));
    assert_eq!(static_code(&invalid), "kb_audit_result_invalid");
    assert!(!format!("{invalid:?}").contains(body_marker));

    let archive_marker = "ARCHIVE_HANDLE_MARKER";
    let archive_tamper = json!({
        "proposal_id":Uuid::new_v4(),
        "target_item_id":Uuid::new_v4(),
        "base_revision":null,
        "candidate_digest":"c".repeat(64),
        "status":"pending_review",
        "archive":archive_marker
    });
    let archive_audit = insert_synthetic_audit(
        &fixture,
        KbScope::Workspace,
        "proposal.create",
        &archive_tamper,
        None,
        None,
        None,
    );
    let archive_error = fixture.err("kb.audit.get", json!({"id":archive_audit}));
    assert_eq!(static_code(&archive_error), "kb_audit_result_invalid");
    assert!(!format!("{archive_error:?}").contains(archive_marker));

    let non_object = insert_synthetic_audit(
        &fixture,
        KbScope::Workspace,
        "scope.archive",
        &json!(["NON_OBJECT_MARKER"]),
        None,
        None,
        None,
    );
    assert_eq!(
        static_code(&fixture.err("kb.audit.get", json!({"id":non_object}))),
        "kb_audit_result_invalid"
    );

    let missing = insert_synthetic_audit(
        &fixture,
        KbScope::Workspace,
        "scope.archive",
        &json!({"archived":true}),
        None,
        None,
        None,
    );
    assert_eq!(
        static_code(&fixture.err("kb.audit.get", json!({"id":missing}))),
        "kb_audit_result_invalid"
    );

    let wrong_type = insert_synthetic_audit(
        &fixture,
        KbScope::Workspace,
        "scope.archive",
        &json!({"archived":"true","changed":true}),
        None,
        None,
        None,
    );
    assert_eq!(
        static_code(&fixture.err("kb.audit.get", json!({"id":wrong_type}))),
        "kb_audit_result_invalid"
    );

    let huge_result = json!({"archived":true,"changed":true,"body":"x".repeat(70_000)});
    let huge_raw = huge_result.to_string();
    let huge = insert_synthetic_audit(
        &fixture,
        KbScope::Workspace,
        "scope.archive",
        &huge_result,
        None,
        Some(&huge_raw),
        None,
    );
    assert_eq!(
        static_code(&fixture.err("kb.audit.get", json!({"id":huge}))),
        "kb_audit_result_invalid"
    );

    let mismatch = insert_synthetic_audit(
        &fixture,
        KbScope::Workspace,
        "scope.archive",
        &json!({"archived":true,"changed":true}),
        None,
        None,
        Some(&"0".repeat(64)),
    );
    assert_eq!(
        static_code(&fixture.err("kb.audit.get", json!({"id":mismatch}))),
        "kb_audit_digest_mismatch"
    );

    let metadata = insert_synthetic_audit(
        &fixture,
        KbScope::Workspace,
        "scope.restore",
        &json!({"archived":false,"changed":true}),
        None,
        None,
        None,
    );
    let new_operation = Uuid::new_v4();
    let new_created = "2031-01-01T00:00:00.000000Z";
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_set_audit_metadata(
            KbScope::Workspace,
            metadata,
            Some(new_operation),
            new_created,
        )
        .unwrap();
    let metadata_detail = fixture.ok("kb.audit.get", json!({"id":metadata}));
    assert_eq!(
        metadata_detail["audit"]["operation_id"],
        json!(new_operation)
    );
    assert_eq!(metadata_detail["audit"]["created_at"], new_created);
    assert_eq!(metadata_detail["integrity"], "verified");

    let audits = fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Workspace)
        .unwrap()
        .len();
    let ops = fixture.storage.lock().unwrap().kb_test_ops_count().unwrap();
    let before = (audits, ops);
    for id in [
        export_audit,
        tampered_audit,
        archive_audit,
        non_object,
        missing,
        wrong_type,
        huge,
        mismatch,
    ] {
        let _ = fixture.err("kb.audit.get", json!({"id":id}));
    }
    let after_audits = fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Workspace)
        .unwrap()
        .len();
    let after_ops = fixture.storage.lock().unwrap().kb_test_ops_count().unwrap();
    assert_eq!(
        before,
        (after_audits, after_ops),
        "failed detail reads must not write audits or kb_ops"
    );
}

#[test]
fn audit_get_stays_out_of_the_base_kb_summary() {
    let fixture = fixture();
    let summary = fixture.ok("kb.observe.summary", json!({"scope":"workspace"}));
    let base = summary["capabilities"].as_array().unwrap();
    assert_eq!(base.len(), 13);
    assert!(!base.iter().any(|value| value == "kb.audit.get"));
    assert!(!base.iter().any(|value| value == "kb.audit.list"));
}

fn insert_actor_audit(
    fixture: &Fixture,
    scope: KbScope,
    id: Uuid,
    item_id: Option<Uuid>,
    action: &str,
    actor: &str,
    created_at: &str,
) {
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_insert_audit(
            scope,
            id,
            None,
            item_id,
            action,
            actor,
            "{}",
            "0".repeat(64).as_str(),
            created_at,
        )
        .unwrap();
}

#[test]
fn audit_list_actor_is_presence_preserving_exact_and_bounded() {
    let fixture = fixture();
    // A real operator write: an empty subject maps to actor "operator".
    fixture
        .service
        .handle(
            "kb.category.create",
            json!({"scope":"workspace","name":"Audit actor operator root"}),
            "",
        )
        .unwrap();
    let (category, _) = fixture.category("Audit actor roots", None);
    let (item, revision) = fixture.item(category, "audit actor target", "body", "active");
    let model_created = model_proposal_call(
        &fixture,
        Uuid::new_v4(),
        json!({
            "target_item_id":item,
            "base_revision":revision,
            "candidate":{"title":"audit actor model title"}
        }),
    )
    .unwrap();
    let model_actor = format!("model:session:{}", model_session());
    let model_proposal = model_created["proposal"]["id"].clone();

    insert_actor_audit(
        &fixture,
        KbScope::Workspace,
        Uuid::parse_str("10000000-0000-4000-8000-000000000001").unwrap(),
        Some(item),
        "audit.test",
        "Case",
        "2099-03-01T00:00:00.000000Z",
    );
    insert_actor_audit(
        &fixture,
        KbScope::Workspace,
        Uuid::parse_str("10000000-0000-4000-8000-000000000002").unwrap(),
        Some(item),
        "audit.test",
        "case",
        "2099-03-01T00:00:00.000000Z",
    );
    insert_actor_audit(
        &fixture,
        KbScope::Workspace,
        Uuid::parse_str("10000000-0000-4000-8000-000000000003").unwrap(),
        None,
        "audit.test",
        " space ",
        "2099-03-01T00:00:00.000000Z",
    );
    insert_actor_audit(
        &fixture,
        KbScope::Workspace,
        Uuid::parse_str("10000000-0000-4000-8000-000000000004").unwrap(),
        None,
        "audit.test",
        "space",
        "2099-03-01T00:00:00.000000Z",
    );
    insert_actor_audit(
        &fixture,
        KbScope::Workspace,
        Uuid::parse_str("10000000-0000-4000-8000-000000000005").unwrap(),
        None,
        "audit.test",
        "100%",
        "2099-03-01T00:00:00.000000Z",
    );
    insert_actor_audit(
        &fixture,
        KbScope::Workspace,
        Uuid::parse_str("10000000-0000-4000-8000-000000000006").unwrap(),
        None,
        "audit.test",
        "under_score",
        "2099-03-01T00:00:00.000000Z",
    );
    insert_actor_audit(
        &fixture,
        KbScope::Workspace,
        Uuid::parse_str("10000000-0000-4000-8000-000000000007").unwrap(),
        None,
        "audit.test",
        "世界 actor",
        "2099-03-01T00:00:00.000000Z",
    );
    insert_actor_audit(
        &fixture,
        KbScope::Workspace,
        Uuid::parse_str("10000000-0000-4000-8000-00000000000b").unwrap(),
        None,
        "audit.test",
        "same",
        "2099-03-01T00:00:00.000000Z",
    );
    insert_actor_audit(
        &fixture,
        KbScope::Workspace,
        Uuid::parse_str("10000000-0000-4000-8000-00000000000c").unwrap(),
        None,
        "audit.test",
        "same",
        "2099-03-01T00:00:00.000000Z",
    );

    let absent = fixture.ok("kb.audit.list", json!({"scope":"workspace","limit":100}));
    let mut top_keys = absent
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    top_keys.sort();
    assert_eq!(
        top_keys,
        vec!["audits", "limit", "offset", "scope", "total"]
    );
    assert_eq!(absent["scope"], "workspace");
    assert_eq!(absent["offset"], 0);
    assert_eq!(absent["limit"], 100);
    let absent_rows = absent["audits"].as_array().unwrap();
    assert_eq!(absent["total"], json!(absent_rows.len() as u64));
    for row in absent_rows {
        assert_eq!(audit_keys(row), expected_audit_keys());
    }

    let by_subject = fixture.ok(
        "kb.audit.list",
        json!({"scope":"workspace","actor":SUBJECT,"limit":100}),
    );
    assert!(by_subject["total"].as_u64().unwrap() >= 2);
    assert!(
        by_subject["audits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["actor"] == SUBJECT)
    );

    let model_page = fixture.ok(
        "kb.audit.list",
        json!({"scope":"workspace","actor":model_actor,"limit":100}),
    );
    assert_eq!(model_page["total"], 1);
    assert_eq!(model_page["audits"][0]["actor"], model_actor);
    assert_eq!(model_page["audits"][0]["action"], "proposal.create");
    assert_eq!(model_page["audits"][0]["item_id"], json!(item));
    assert_eq!(model_page["audits"].as_array().unwrap().len(), 1);
    assert!(model_page["audits"][0]["id"].as_str().is_some());
    let _ = model_proposal;

    let operator_page = fixture.ok(
        "kb.audit.list",
        json!({"scope":"workspace","actor":"operator","limit":100}),
    );
    assert_eq!(operator_page["total"], 1);
    assert_eq!(operator_page["audits"][0]["action"], "category.create");

    for (actor, expected_total) in [
        ("Case", 1_u64),
        ("case", 1),
        (" space ", 1),
        ("space", 1),
        ("100%", 1),
        ("under_score", 1),
        ("世界 actor", 1),
        ("same", 2),
    ] {
        let page = fixture.ok(
            "kb.audit.list",
            json!({"scope":"workspace","actor":actor,"limit":100}),
        );
        assert_eq!(page["total"], expected_total, "actor {actor:?}");
        let rows = page["audits"].as_array().unwrap();
        assert_eq!(rows.len() as u64, expected_total);
        assert!(rows.iter().all(|row| row["actor"] == actor));
    }
    for impossible in ["%", "_", "Same", " same", "CASE", " missing "] {
        let page = fixture.ok(
            "kb.audit.list",
            json!({"scope":"workspace","actor":impossible,"limit":100}),
        );
        assert_eq!(page["total"], 0, "actor {impossible:?} must be exact");
        assert!(page["audits"].as_array().unwrap().is_empty());
    }
    let same_page = fixture.ok(
        "kb.audit.list",
        json!({"scope":"workspace","actor":"same","limit":100}),
    );
    let same_rows = same_page["audits"].as_array().unwrap();
    assert!(
        same_rows[0]["id"].as_str().unwrap() > same_rows[1]["id"].as_str().unwrap(),
        "same created_at must still tie-break id DESC under an actor filter"
    );

    let invalid_actors = [
        json!(null),
        json!(true),
        json!(false),
        json!(42),
        json!(4.5),
        json!({}),
        json!({"marker":"SECRET_ACTOR_OBJECT"}),
        json!([]),
        json!(""),
        json!("a".repeat(129)),
        json!("x".repeat(513)),
    ];
    for actor in invalid_actors {
        let error = fixture.err("kb.audit.list", json!({"scope":"workspace","actor":actor}));
        assert_eq!(static_code(&error), "kb_audit_actor_invalid");
        assert_eq!(
            error.data,
            Some(json!({
                "section":"kb","field":"actor",
                "code":"kb_audit_actor_invalid","message":"actor is invalid"
            }))
        );
        let rendered = serde_json::to_string(&error).unwrap();
        assert!(!rendered.contains("SECRET_ACTOR_OBJECT"));
        if let Some(text) = actor.as_str() {
            assert!(text.is_empty() || !rendered.contains(text));
        }
    }

    // Exact boundaries and whitespace-only values are valid non-empty actors.
    for actor in ["b".repeat(128), "😀".repeat(128), "   ".to_owned()] {
        let page = fixture.ok("kb.audit.list", json!({"scope":"workspace","actor":actor}));
        assert_eq!(page["total"], 0);
        assert!(page["audits"].as_array().unwrap().is_empty());
    }

    let before = fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_audits(KbScope::Workspace)
        .unwrap()
        .len();
    let ops_before = fixture.storage.lock().unwrap().kb_test_ops_count().unwrap();
    let _ = fixture.ok(
        "kb.audit.list",
        json!({"scope":"workspace","actor":"same","limit":1,"offset":1}),
    );
    let _ = fixture.err("kb.audit.list", json!({"scope":"workspace","actor":null}));
    assert_eq!(
        fixture
            .storage
            .lock()
            .unwrap()
            .kb_test_audits(KbScope::Workspace)
            .unwrap()
            .len(),
        before
    );
    assert_eq!(
        fixture.storage.lock().unwrap().kb_test_ops_count().unwrap(),
        ops_before
    );
}

#[test]
fn audit_list_actor_validates_after_grant_and_allows_archived_reads() {
    let fixture = fixture();
    insert_actor_audit(
        &fixture,
        KbScope::Workspace,
        Uuid::new_v4(),
        None,
        "audit.test",
        "grant actor",
        "2099-04-01T00:00:00.000000Z",
    );

    // Strict outer parse precedes authorization; actor semantics do not.
    let unknown = fixture.err(
        "kb.audit.list",
        json!({"scope":"global","actor":null,"unexpected":true}),
    );
    assert_eq!(static_code(&unknown), "kb_invalid_params");
    for actor in [
        json!(null),
        json!(""),
        json!({"x":1}),
        json!("x".repeat(129)),
    ] {
        let denied = fixture.err("kb.audit.list", json!({"scope":"global","actor":actor}));
        assert_eq!(
            static_code(&denied),
            "kb_grant_denied",
            "a missing grant must win before actor validation"
        );
    }

    let grants = fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let read_id = grants["grants"][0]["grant_id"].as_str().unwrap().to_owned();
    let actor_invalid = fixture.err("kb.audit.list", json!({"scope":"global","actor":null}));
    assert_eq!(static_code(&actor_invalid), "kb_audit_actor_invalid");
    let global_empty = fixture.ok(
        "kb.audit.list",
        json!({"scope":"global","actor":"grant actor"}),
    );
    assert_eq!(
        global_empty["total"], 0,
        "scope id remains in the AND predicate"
    );

    fixture.ok("grant.revoke", json!({"grant_id":read_id}));
    let revoked = fixture.err("kb.audit.list", json!({"scope":"global","actor":{"x":1}}));
    assert_eq!(static_code(&revoked), "kb_grant_denied");

    fixture.ok(
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true}),
    );
    let archived = fixture.ok(
        "kb.audit.list",
        json!({"scope":"workspace","actor":"grant actor"}),
    );
    assert_eq!(archived["total"], 1);
    assert_eq!(archived["audits"][0]["actor"], "grant actor");
    let archived_invalid = fixture.err("kb.audit.list", json!({"scope":"workspace","actor":""}));
    assert_eq!(static_code(&archived_invalid), "kb_audit_actor_invalid");
    let old = fixture.ok("kb.audit.list", json!({"scope":"workspace"}));
    assert!(old["total"].as_u64().unwrap() >= 2);
    fixture.ok(
        "kb.scope.restore",
        json!({"scope":"workspace","confirm":true}),
    );
}

#[test]
fn record_archive_preserves_history_and_filters_both_scopes() {
    let fixture = fixture();
    fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
    for scope in ["workspace", "global"] {
        let category = fixture.ok(
            "kb.category.create",
            json!({"scope":scope,"name":"Archive"}),
        )["category"]["id"]
            .clone();
        let tag =
            fixture.ok("kb.tag.create", json!({"scope":scope,"name":"archive-tag"}))["tag"]["id"]
                .clone();
        let item = fixture.ok("kb.item.create", json!({"scope":scope,"category_id":category,"title":"archive item",
            "body":"archive body","status":"active","process":"p","structure":"s","relation_summary":"r","tags":[tag]}))["item"].clone();
        let id = &item["id"];
        let revision = &item["revision"];
        let proposal_args = json!({"scope":scope,"target_item_id":id,"base_revision":revision,
            "candidate":{"title":"archive candidate","tags":[tag]},"reason":"preserve evidence"});
        let proposal = fixture.ok("kb.proposal.create", proposal_args.clone())["proposal"].clone();
        let proposal_id = &proposal["id"];
        assert_eq!(
            fixture.ok("kb.proposal.list", json!({"scope":scope,"tag_ids":[tag]}))["total"],
            1
        );
        let read_state = || {
            [
                fixture.ok("kb.item.get", json!({"scope":scope,"id":id})),
                fixture.ok(
                    "kb.proposal.get",
                    json!({"scope":scope,"proposal_id":proposal_id}),
                ),
                fixture.ok("kb.audit.list", json!({"scope":scope})),
            ]
        };
        let before = read_state();
        let blocked = fixture.err(
            "kb.item.archive",
            json!({"scope":scope,"id":id,"expected_revision":revision}),
        );
        assert_eq!(blocked.code, wire::CONFLICT);
        assert_eq!(static_code(&blocked), "kb_proposal_pending");
        assert_eq!(read_state(), before);
        assert_eq!(
            static_code(&fixture.err(
                "kb.proposal.archive",
                json!({"scope":scope,"id":proposal_id,"expected_revision":2})
            )),
            "kb_revision_mismatch"
        );
        let archived = fixture.ok(
            "kb.proposal.archive",
            json!({"scope":scope,"id":proposal_id,"expected_revision":1}),
        );
        assert_eq!(archived["revision"], 2);
        assert_eq!(
            fixture.ok("kb.proposal.list", json!({"scope":scope,"tag_ids":[tag]}))["total"],
            0
        );
        let history = fixture.ok(
            "kb.proposal.list",
            json!({"scope":scope,"tag_ids":[tag],"archived_only":true}),
        );
        assert_eq!(history["total"], 1);
        assert_eq!(history["proposals"][0]["status"], "pending_review");
        fixture.err(
            "kb.proposal.get",
            json!({"scope":scope,"proposal_id":proposal_id}),
        );
        let historical = fixture.ok(
            "kb.proposal.get",
            json!({"scope":scope,"proposal_id":proposal_id,"include_archived":true}),
        );
        assert_eq!(
            historical["proposal"]["candidate_digest"],
            proposal["candidate_digest"]
        );
        fixture.err(
            "kb.proposal.approve",
            json!({"scope":scope,"proposal_id":proposal_id,"expected_revision":2}),
        );
        let replacement = fixture.ok("kb.proposal.create", proposal_args)["proposal"]["id"].clone();
        let approval = fixture.ok(
            "kb.proposal.approve",
            json!({"scope":scope,"proposal_id":replacement,"expected_revision":1}),
        );
        assert_eq!(approval["proposal"]["status"], "approved");
        fixture.ok(
            "kb.item.archive",
            json!({"scope":scope,"id":id,"expected_revision":approval["item"]["revision"]}),
        );
        let replay = fixture.ok(
            "kb.proposal.approve",
            json!({"scope":scope,"proposal_id":replacement,"expected_revision":1}),
        );
        assert_eq!(replay["proposal"], approval["proposal"]);
        assert!(replay.get("item").is_none());
        fixture.ok("kb.proposal.archive",json!({"scope":scope,"id":replacement,"expected_revision":approval["proposal"]["revision"]}));
        fixture.err("kb.item.get", json!({"scope":scope,"id":id}));
        assert_eq!(
            fixture.ok("kb.item.list", json!({"scope":scope,"tag_ids":[tag]}))["total"],
            0
        );
        let mut query = json!({"scope":scope,"query":"archive","tag_ids":[tag]});
        assert_eq!(fixture.ok("kb.search", query.clone())["total"], 0);
        query["archived_only"] = json!(true);
        assert_eq!(fixture.ok("kb.search", query)["hits"][0]["archived"], true);
        let detail = fixture.ok(
            "kb.item.get",
            json!({"scope":scope,"id":id,"include_archived":true}),
        );
        assert_eq!(detail["item"]["body"], "archive body");
        assert_eq!(detail["item"]["archived"], true);
    }
}

#[test]
fn proposal_approval_distinguishes_archived_target_from_deleted() {
    let fixture = fixture();
    let (category, _) = fixture.category("Legacy proposals", None);
    for archived in [true, false] {
        let (target, revision) = fixture.item(category, "Target", "body", "active");
        let created = fixture.ok(
            "kb.proposal.create",
            json!({"target_item_id":target,"base_revision":revision,
                "candidate":{"title":"Pending"},"reason":"before target changed"}),
        );
        let proposal_id = &created["proposal"]["id"];
        let expected_revision = &created["proposal"]["revision"];
        let item_detail =
            || fixture.ok("kb.item.get", json!({"id":target,"include_archived":true}));
        let before_item = if archived {
            // Reproduce a legacy archive which predated the pending-proposal guard.
            let conn =
                rusqlite::Connection::open(fixture._root.path().join("data/storage.sqlite3"))
                    .unwrap();
            assert_eq!(
                conn.execute(
                    "UPDATE kb_items SET archived=1,revision=revision+1 WHERE id=?1",
                    [target.to_string()],
                )
                .unwrap(),
                1
            );
            let item = item_detail();
            assert_eq!(item["item"]["archived"], true);
            Some(item)
        } else {
            fixture.ok(
                "kb.item.delete",
                json!({"id":target,"expected_revision":revision,
                "confirm":true,"operation_id":Uuid::new_v4()}),
            );
            None
        };
        let read_review_state = || {
            [
                fixture.ok("kb.proposal.get", json!({"proposal_id":proposal_id})),
                fixture.ok("kb.audit.list", json!({})),
            ]
        };
        let before = read_review_state();
        let error = fixture.err(
            "kb.proposal.approve",
            json!({"proposal_id":proposal_id,"expected_revision":expected_revision}),
        );
        assert_eq!(error.code, wire::CONFLICT);
        assert_eq!(read_review_state(), before);
        if let Some(item) = before_item {
            assert_eq!(static_code(&error), "kb_item_archived");
            assert_eq!(item_detail(), item);
            let rejected = fixture.ok(
                "kb.proposal.reject",
                json!({"proposal_id":proposal_id,
                "expected_revision":expected_revision,"reason":"Target archived"}),
            );
            assert_eq!(rejected["proposal"]["status"], "rejected");
            assert_eq!(item_detail(), item);
        } else {
            assert_eq!(static_code(&error), "kb_proposal_base_mismatch");
            assert_eq!(error.data.unwrap()["current_revision"], 0);
            let missing = fixture.err("kb.item.get", json!({"id":target,"include_archived":true}));
            assert_eq!(static_code(&missing), "kb_item_not_found");
        }
    }
}

#[test]
fn inactive_workspace_gate_blocks_kb_write_authorization_and_model_proposals() {
    let fixture = fixture_with(KbLimits::default());
    let category = fixture.ok(
        "kb.category.create",
        json!({"scope": "workspace", "name": "GateCat"}),
    )["category"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let item = fixture.ok(
        "kb.item.create",
        json!({
            "scope": "workspace",
            "category_id": category,
            "title": "GateItem",
            "body": "body",
            "process": "p",
            "structure": "s",
            "relation_summary": "r",
            "status": "active",
        }),
    )["item"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let proposal = fixture.ok(
        "kb.proposal.create",
        json!({
            "scope": "workspace",
            "target_item_id": item,
            "base_revision": 1,
            "candidate": {"title": "Pending"},
            "reason": "test",
        }),
    )["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Flip ONLY the in-memory workspace_gate to archived (leaving SQLite
    // lifecycle = 'active') to prove `require_workspace_active()` runs on
    // `with_write_authorization` and all model workspace write entrypoints.
    {
        let gate = fixture.storage.lock().unwrap().workspace_gate();
        let mut change = gate.begin_change().unwrap();
        change.committed(true).unwrap();
        change.finish().unwrap();
    }

    assert!(
        fixture
            .service
            .handle(
                "kb.proposal.create",
                json!({
                    "scope": "workspace",
                    "target_item_id": item,
                    "base_revision": 1,
                    "candidate": {"title": "Blocked"},
                    "reason": "gate",
                }),
                SUBJECT,
            )
            .is_err()
    );
    assert!(
        fixture
            .service
            .handle(
                "kb.proposal.approve",
                json!({"scope": "workspace", "proposal_id": proposal, "expected_revision": 1}),
                SUBJECT,
            )
            .is_err()
    );
    assert!(
        fixture
            .service
            .handle(
                "kb.proposal.reject",
                json!({"scope": "workspace", "proposal_id": proposal, "expected_revision": 1, "reason": "no"}),
                SUBJECT,
            )
            .is_err()
    );
    assert!(
        fixture
            .service
            .handle(
                "kb.item.archive",
                json!({"scope": "workspace", "id": item, "expected_revision": 1}),
                SUBJECT,
            )
            .is_err()
    );
    assert!(
        fixture
            .service
            .model_proposal_create(
                Uuid::new_v4(),
                Uuid::new_v4(),
                json!({
                    "target_item_id": item,
                    "base_revision": 1,
                    "candidate": {"title": "ModelBlocked"},
                    "reason": "gate",
                }),
            )
            .is_err()
    );
    assert!(
        fixture
            .service
            .model_main_proposal_create(
                Uuid::new_v4(),
                Uuid::new_v4(),
                json!({
                    "target_item_id": item,
                    "base_revision": 1,
                    "candidate": {"title": "MainBlocked"},
                    "reason": "gate",
                }),
            )
            .is_err()
    );
    assert!(
        fixture
            .service
            .model_proposal_create_new(
                Uuid::new_v4(),
                Uuid::new_v4(),
                json!({
                    "category_id": category,
                    "candidate": {
                        "title": "NewBlocked",
                        "body": "b",
                        "process": "p",
                        "structure": "s",
                        "relation_summary": "r",
                    },
                    "reason": "gate",
                }),
            )
            .is_err()
    );
}

#[test]
fn oversized_model_proposal_retry_reloads_persisted_proposal_cleanly() {
    let fixture = fixture_with(KbLimits::default());
    let category = fixture.ok(
        "kb.category.create",
        json!({"scope": "workspace", "name": "LargePropCat"}),
    )["category"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let item = fixture.ok(
        "kb.item.create",
        json!({
            "scope": "workspace",
            "category_id": category,
            "title": "LargePropItem",
            "body": "initial",
            "process": "p",
            "structure": "s",
            "relation_summary": "r",
            "status": "active",
        }),
    )["item"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Create a valid model proposal and simulate a >64 KiB truncated `_pa_ledger`
    // marker shell (even with top-level `proposal` stripped, preserving only
    // `_pa_ledger.entity.proposal_id`), then retry with the same operation_id.
    let session = Uuid::new_v4();
    let op = Uuid::new_v4();
    let params = json!({
        "target_item_id": item,
        "base_revision": 1,
        "candidate": {
            "body": "M".repeat(8 * 1024),
            "process": "P".repeat(8 * 1024),
            "structure": "S".repeat(8 * 1024),
            "relation_summary": "R".repeat(8 * 1024),
        },
        "reason": "large update",
    });
    let first = fixture
        .service
        .model_proposal_create(session, op, params.clone())
        .unwrap();
    let proposal_id = first["proposal_id"].as_str().unwrap().to_owned();
    let marker_shell = json!({
        "_pa_ledger": {
            "version": 1,
            "truncated": true,
            "original_bytes": 70_000,
            "original_sha256": "a".repeat(64),
            "max_bytes": 65_536,
            "entity": {
                "proposal_id": proposal_id,
            }
        }
    });
    // Rewrite stored kb_ops row to the worst-case truncated marker shell.
    {
        let db_path = fixture._root.path().join("data/storage.sqlite3");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let changed = conn
            .execute(
                "UPDATE kb_ops SET result_json=?1 WHERE operation_id=?2",
                rusqlite::params![marker_shell.to_string(), op.to_string()],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }

    let retry = fixture
        .service
        .model_proposal_create(session, op, params)
        .unwrap();
    assert_eq!(
        retry, first,
        "idempotent retry of a truncated model proposal receipt must reload persisted metadata cleanly"
    );
}
