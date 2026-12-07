#[path = "kb_evidence_endpoints.rs"]
mod evidence_endpoint_tests;
#[path = "kb_item_delete.rs"]
mod item_delete_tests;
use super::*;
use crate::kb::{
    ItemCreateArgs, KbDirection, KbItemStatus, KbLimits, KbOperation, KbRelationType, KbScope,
    RelationCreateArgs,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[path = "kb_merge_admission.rs"]
mod merge_admission_tests;

fn setup(limits: KbLimits) -> (tempfile::TempDir, Storage, Uuid, Uuid) {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    fs::create_dir(&data).unwrap();
    fs::create_dir(&workspace).unwrap();
    for path in [&data, &workspace] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut store = Storage::open(&data, &workspace).unwrap();
    store.kb_ensure_schema().unwrap();
    let scope = store.kb_ensure_scope(KbScope::Workspace).unwrap();
    store.kb_ensure_scope(KbScope::Global).unwrap();
    store.kb_refresh_index(KbScope::Workspace).unwrap();
    store.kb_refresh_index(KbScope::Global).unwrap();
    let value = store
        .kb_create_category(KbScope::Workspace, None, "Root", "actor", &limits, None)
        .unwrap();
    let category = value["category"]["id"].as_str().unwrap().parse().unwrap();
    (root, store, scope, category)
}

fn item_args(
    scope: KbScope,
    category: Uuid,
    title: &str,
    body: &str,
    status: KbItemStatus,
) -> ItemCreateArgs {
    ItemCreateArgs::new(
        scope,
        category,
        title.to_owned(),
        body.to_owned(),
        "process".to_owned(),
        "structure".to_owned(),
        "relation".to_owned(),
        0.5,
        status,
        Vec::new(),
        Vec::new(),
    )
}

fn item_id(value: &Value) -> Uuid {
    value["item"]["id"].as_str().unwrap().parse().unwrap()
}

#[test]
fn schema_is_idempotent_and_trigram_search_works() {
    let (_root, mut store, _scope, category) = setup(KbLimits::default());
    // Applying the schema again must be a no-op, not an error.
    store.kb_ensure_schema().unwrap();

    let value = store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "标题",
                "智能体系统知识库",
                KbItemStatus::Active,
            ),
            "actor",
            &KbLimits::default(),
            None,
        )
        .unwrap();
    assert_eq!(value["item"]["status"], "active");

    let page = store
        .kb_search(KbScope::Workspace, "智能体", None, &[], Some(false), 0, 20)
        .unwrap();
    assert_eq!(page.total, 1);
    assert!(!page.hits[0].snippet.is_empty());
    let page = store
        .kb_search(KbScope::Workspace, "智能", None, &[], Some(false), 0, 20)
        .unwrap();
    assert_eq!(page.total, 1, "two-character query uses LIKE");

    let fts_rows: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_fts WHERE kb_fts MATCH '\"智能体\"'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fts_rows, 1);
}

#[test]
fn utf8_capacity_and_revision_retention_are_enforced() {
    let limits = KbLimits {
        max_total_bytes: 1_000_000,
        max_item_bytes: 100_000,
        evidence_max_bytes: 1024,
        revision_retention: 2,
    };
    let (_root, mut store, scope, category) = setup(limits);
    let value = store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "utf8",
                &"中".repeat(20),
                KbItemStatus::Draft,
            ),
            "actor",
            &limits,
            None,
        )
        .unwrap();
    let id = item_id(&value);
    let scope_text = scope.to_string();
    let used = super::usage_bytes(&store.db, &scope_text).unwrap();
    assert!(
        used >= 60,
        "20 CJK characters are at least 60 UTF-8 bytes, got {used}"
    );
    let size = super::item_bytes(&store.db, &scope_text, &id.to_string()).unwrap();
    assert!(size >= 60);

    // Revision retention keeps only the newest two snapshots.
    let mut revision = 1;
    for _ in 0..4 {
        let args = crate::kb::ItemUpdateArgs {
            scope: KbScope::Workspace,
            id,
            expected_revision: revision,
            title: Some(format!("v{revision}")),
            body: None,
            process: None,
            structure: None,
            relation_summary: None,
            confidence: None,
            status: None,
            category_id: None,
            tags: None,
            related_labels: None,
        };
        let value = store
            .kb_update_item(KbScope::Workspace, &args, None, None, "actor", &limits)
            .unwrap();
        revision = value["item"]["revision"].as_u64().unwrap();
    }
    assert_eq!(revision, 5);
    let count: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_revisions WHERE item_id=?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 2);
    let newest: i64 = store
        .db
        .query_row(
            "SELECT MAX(seq) FROM kb_revisions WHERE item_id=?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(newest, 5);
}

#[test]
fn operation_replay_is_exactly_once_at_storage_level() {
    let limits = KbLimits::default();
    let (_root, mut store, _scope, category) = setup(limits);
    let operation = KbOperation {
        id: Uuid::new_v4(),
        kind: "kb.item.create",
        digest: "digest-a".to_owned(),
    };
    let args = item_args(
        KbScope::Workspace,
        category,
        "once",
        "body",
        KbItemStatus::Draft,
    );
    let first = store
        .kb_create_item(
            KbScope::Workspace,
            &args,
            "actor",
            &limits,
            Some(&operation),
        )
        .unwrap();
    let second = store
        .kb_create_item(
            KbScope::Workspace,
            &args,
            "actor",
            &limits,
            Some(&operation),
        )
        .unwrap();
    assert_eq!(first["item"]["id"], second["item"]["id"]);
    let items: i64 = store
        .db
        .query_row("SELECT COUNT(*) FROM kb_items", [], |row| row.get(0))
        .unwrap();
    assert_eq!(items, 1);

    let other = KbOperation {
        id: operation.id,
        kind: "kb.item.create",
        digest: "digest-b".to_owned(),
    };
    let error = store
        .kb_create_item(KbScope::Workspace, &args, "actor", &limits, Some(&other))
        .unwrap_err();
    assert_eq!(error.data.as_ref().unwrap()["code"], "kb_operation_reused");
}

#[test]
fn workspace_and_global_scopes_do_not_leak_into_each_other() {
    let limits = KbLimits::default();
    let (_root, mut store, _scope, category) = setup(limits);
    store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "workspace only",
                "WORKSPACE_TOKEN",
                KbItemStatus::Active,
            ),
            "actor",
            &limits,
            None,
        )
        .unwrap();

    let global_category_value = store
        .kb_create_category(KbScope::Global, None, "Global root", "actor", &limits, None)
        .unwrap();
    let global_category = global_category_value["category"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    store
        .kb_create_item(
            KbScope::Global,
            &item_args(
                KbScope::Global,
                global_category,
                "global only",
                "GLOBAL_TOKEN",
                KbItemStatus::Active,
            ),
            "actor",
            &limits,
            None,
        )
        .unwrap();

    let workspace = store
        .kb_search(
            KbScope::Workspace,
            "GLOBAL_TOKEN",
            None,
            &[],
            Some(false),
            0,
            20,
        )
        .unwrap();
    assert_eq!(workspace.total, 0);
    let global = store
        .kb_search(
            KbScope::Global,
            "GLOBAL_TOKEN",
            None,
            &[],
            Some(false),
            0,
            20,
        )
        .unwrap();
    assert_eq!(global.total, 1);
    let workspace_items = store
        .kb_list_items(KbScope::Workspace, None, &[], None, Some(false), 0, 20)
        .unwrap();
    assert_eq!(workspace_items.1, 1);
    let global_items = store
        .kb_list_items(KbScope::Global, None, &[], None, Some(false), 0, 20)
        .unwrap();
    assert_eq!(global_items.1, 1);

    let summary = store.kb_summary(KbScope::Workspace, &limits).unwrap();
    assert_eq!(summary.counts.items, 1);
    let summary = store.kb_summary(KbScope::Global, &limits).unwrap();
    assert_eq!(summary.counts.items, 1);
}

#[test]
fn audits_are_appended_without_item_payload() {
    let limits = KbLimits::default();
    let (_root, mut store, scope, category) = setup(limits);
    store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "audited",
                "AUDIT_BODY_MARKER",
                KbItemStatus::Draft,
            ),
            "actor",
            &limits,
            None,
        )
        .unwrap();
    let count: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_audits WHERE scope_id=?1",
            [scope.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(count >= 1);
    let (digest, result_json): (String, String) = store
        .db
        .query_row(
            "SELECT digest,result_json FROM kb_audits ORDER BY created_at,id LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(digest.len(), 64);
    assert!(!result_json.contains("AUDIT_BODY_MARKER"));
}

#[test]
fn item_limit_failure_rolls_back_every_row() {
    let limits = KbLimits {
        max_total_bytes: 100_000,
        max_item_bytes: 64,
        evidence_max_bytes: 64,
        revision_retention: 10,
    };
    let (_root, mut store, _scope, category) = setup(limits);
    let error = store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "too big",
                &"x".repeat(300),
                KbItemStatus::Draft,
            ),
            "actor",
            &limits,
            None,
        )
        .unwrap_err();
    assert_eq!(error.data.as_ref().unwrap()["code"], "kb_item_too_large");
    let items: i64 = store
        .db
        .query_row("SELECT COUNT(*) FROM kb_items", [], |row| row.get(0))
        .unwrap();
    assert_eq!(items, 0, "failed create must not leave a partial item");
    let tags: i64 = store
        .db
        .query_row("SELECT COUNT(*) FROM kb_item_tags", [], |row| row.get(0))
        .unwrap();
    assert_eq!(tags, 0);
}

#[test]
fn rebuild_index_only_includes_active_items() {
    let limits = KbLimits::default();
    let (_root, mut store, _scope, category) = setup(limits);
    store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "active",
                "ACTIVE_TOKEN",
                KbItemStatus::Active,
            ),
            "actor",
            &limits,
            None,
        )
        .unwrap();
    store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "draft",
                "DRAFT_TOKEN",
                KbItemStatus::Draft,
            ),
            "actor",
            &limits,
            None,
        )
        .unwrap();
    store.kb_rebuild_index(KbScope::Workspace).unwrap();
    let active: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_fts WHERE kb_fts MATCH '\"ACTIVE_TOKEN\"'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(active, 1);
    let draft: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_fts WHERE kb_fts MATCH '\"DRAFT_TOKEN\"'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(draft, 0);
}

#[test]
fn archived_scope_allows_reads_but_rejects_writes() {
    let limits = KbLimits::default();
    let (_root, mut store, scope, _category) = setup(limits);
    let value = store
        .kb_create_category(
            KbScope::Workspace,
            None,
            "Before archive",
            "actor",
            &limits,
            None,
        )
        .unwrap();
    assert_eq!(value["category"]["name"], "Before archive");
    store
        .db
        .execute(
            "UPDATE kb_scopes SET archived=1 WHERE scope_id=?1",
            [scope.to_string()],
        )
        .unwrap();
    let read = store.kb_list_categories(KbScope::Workspace).unwrap();
    assert_eq!(read.len(), 2);
    let denied = store
        .kb_create_category(
            KbScope::Workspace,
            None,
            "After archive",
            "actor",
            &limits,
            None,
        )
        .unwrap_err();
    assert_eq!(denied.data.as_ref().unwrap()["code"], "kb_scope_archived");
    store
        .db
        .execute(
            "UPDATE kb_scopes SET archived=0 WHERE scope_id=?1",
            [scope.to_string()],
        )
        .unwrap();
    store
        .kb_create_category(
            KbScope::Workspace,
            None,
            "Unarchived",
            "actor",
            &limits,
            None,
        )
        .unwrap();
}

#[test]
fn summary_usage_is_visible_and_consistent() {
    let limits = KbLimits {
        max_total_bytes: 4096,
        max_item_bytes: 2048,
        evidence_max_bytes: 256,
        revision_retention: 5,
    };
    let (_root, mut store, _scope, category) = setup(limits);
    let before = store.kb_summary(KbScope::Workspace, &limits).unwrap();
    assert!(before.counts.categories >= 1);
    assert_eq!(before.counts.items, 0);
    store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "visible",
                "中".repeat(10).as_str(),
                KbItemStatus::Draft,
            ),
            "actor",
            &limits,
            None,
        )
        .unwrap();
    let after = store.kb_summary(KbScope::Workspace, &limits).unwrap();
    assert!(after.usage.used_bytes > before.usage.used_bytes);
    assert_eq!(after.usage.limit_bytes, 4096);
    assert!(!after.usage.full);
    assert!((after.usage.percent - (after.usage.used_bytes as f64 * 100.0 / 4096.0)).abs() < 0.001);
}

#[test]
fn file_evidence_metadata_is_stored_without_fetching() {
    let limits = KbLimits::default();
    let (_root, mut store, _scope, category) = setup(limits);
    let value = store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "evidence",
                "body",
                KbItemStatus::Draft,
            ),
            "actor",
            &limits,
            None,
        )
        .unwrap();
    let id = item_id(&value);
    let evidence = store
        .kb_add_evidence(
            KbScope::Workspace,
            id,
            crate::kb::NewEvidence {
                kind: crate::kb::KbEvidenceKind::Url,
                locator: "https://example.invalid/page".to_owned(),
                excerpt: "quoted text".to_owned(),
                captured_at: "2026-11-02T00:00:00Z".to_owned(),
            },
            Some(0.75),
            "actor",
            &limits,
            None,
        )
        .unwrap();
    assert_eq!(evidence["evidence"]["kind"], "url");
    assert_eq!(evidence["confidence"], 0.75);
    let detail = store.kb_get_item(KbScope::Workspace, id, false).unwrap();
    assert_eq!(detail.evidence.len(), 1);
    assert_eq!(detail.evidence[0].locator, "https://example.invalid/page");
    assert_eq!(detail.summary.confidence, 0.75);
    assert_eq!(
        detail.revisions.first().unwrap().change_summary,
        "evidence.added"
    );
}

fn storage_add_relation(store: &mut Storage, scope: KbScope, from: Uuid, to: Uuid) {
    store
        .kb_create_relation(
            scope,
            &RelationCreateArgs {
                scope,
                from_item_id: from,
                to_item_id: to,
                relation_type: KbRelationType::Association,
                direction: KbDirection::Forward,
                process_note: "p".to_owned(),
                structure_note: "s".to_owned(),
                confidence: 0.5,
                evidence_ids: Vec::new(),
                operation_id: None,
            },
            "actor",
            &KbLimits::default(),
            None,
        )
        .unwrap();
}

fn insert_raw_relation(store: &Storage, scope: Uuid, from: Uuid, to: Uuid) {
    store
        .db
        .execute(
            "INSERT INTO kb_relations(id,scope_id,from_item_id,to_item_id,relation_type,direction,
                    process_note,structure_note,confidence,created_at,updated_at)
             VALUES (?1,?2,?3,?4,'association','forward','raw p','raw s',0.5,?5,?5)",
            rusqlite::params![
                Uuid::new_v4().to_string(),
                scope.to_string(),
                from.to_string(),
                to.to_string(),
                "2026-01-01T00:00:00Z"
            ],
        )
        .unwrap();
}

fn storage_code(error: &RpcError) -> String {
    error.data.as_ref().unwrap()["code"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn proposal_approve_relation_endpoint_set_mismatch_is_conflict_without_writes() {
    let (_root, mut store, scope, category) = setup(KbLimits::default());
    let limits = KbLimits::default();
    let a = item_id(
        &store
            .kb_create_item(
                KbScope::Workspace,
                &item_args(KbScope::Workspace, category, "A", "a", KbItemStatus::Active),
                "actor",
                &limits,
                None,
            )
            .unwrap(),
    );
    let b = item_id(
        &store
            .kb_create_item(
                KbScope::Workspace,
                &item_args(KbScope::Workspace, category, "B", "b", KbItemStatus::Active),
                "actor",
                &limits,
                None,
            )
            .unwrap(),
    );
    let c = item_id(
        &store
            .kb_create_item(
                KbScope::Workspace,
                &item_args(KbScope::Workspace, category, "C", "c", KbItemStatus::Active),
                "actor",
                &limits,
                None,
            )
            .unwrap(),
    );
    storage_add_relation(&mut store, KbScope::Workspace, a, b);
    let a_revision = store
        .kb_get_item(KbScope::Workspace, a, false)
        .unwrap()
        .summary
        .revision;
    let b_revision = store
        .kb_get_item(KbScope::Workspace, b, false)
        .unwrap()
        .summary
        .revision;
    let candidate = json!({
        "relations": [],
        "relation_endpoint_revisions": [
            {"item_id": b, "revision": b_revision}
        ]
    });
    let digest = value_digest(&candidate).unwrap();
    let created = store
        .kb_create_proposal(
            KbScope::Workspace,
            Some(a),
            Some(a_revision),
            &candidate,
            &digest,
            "missing endpoint approval",
            "actor",
            &limits,
            None,
        )
        .unwrap();
    let proposal_id = created["proposal"]["id"].as_str().unwrap().parse().unwrap();
    insert_raw_relation(&store, scope, a, c);
    let error = store
        .kb_approve_proposal(KbScope::Workspace, proposal_id, 1, "actor", &limits)
        .expect_err("missing endpoint key must conflict at approval");
    assert_eq!(storage_code(&error), "kb_proposal_endpoint_conflict");
    assert_eq!(
        store
            .kb_get_item(KbScope::Workspace, a, false)
            .unwrap()
            .summary
            .revision,
        a_revision
    );
    assert_eq!(
        store
            .kb_get_item(KbScope::Workspace, a, false)
            .unwrap()
            .relations
            .len(),
        2
    );

    let (_root, mut store, scope, category) = setup(KbLimits::default());
    let a = item_id(
        &store
            .kb_create_item(
                KbScope::Workspace,
                &item_args(
                    KbScope::Workspace,
                    category,
                    "A2",
                    "a",
                    KbItemStatus::Active,
                ),
                "actor",
                &limits,
                None,
            )
            .unwrap(),
    );
    let b = item_id(
        &store
            .kb_create_item(
                KbScope::Workspace,
                &item_args(
                    KbScope::Workspace,
                    category,
                    "B2",
                    "b",
                    KbItemStatus::Active,
                ),
                "actor",
                &limits,
                None,
            )
            .unwrap(),
    );
    storage_add_relation(&mut store, KbScope::Workspace, a, b);
    let a_revision = store
        .kb_get_item(KbScope::Workspace, a, false)
        .unwrap()
        .summary
        .revision;
    let b_revision = store
        .kb_get_item(KbScope::Workspace, b, false)
        .unwrap()
        .summary
        .revision;
    let candidate = json!({
        "relations": [],
        "relation_endpoint_revisions": [
            {"item_id": b, "revision": b_revision}
        ]
    });
    let digest = value_digest(&candidate).unwrap();
    let created = store
        .kb_create_proposal(
            KbScope::Workspace,
            Some(a),
            Some(a_revision),
            &candidate,
            &digest,
            "extra endpoint approval",
            "actor",
            &limits,
            None,
        )
        .unwrap();
    let proposal_id = created["proposal"]["id"].as_str().unwrap().parse().unwrap();
    store
        .db
        .execute(
            "DELETE FROM kb_relations WHERE scope_id=?1 AND from_item_id=?2",
            rusqlite::params![scope.to_string(), a.to_string()],
        )
        .unwrap();
    let error = store
        .kb_approve_proposal(KbScope::Workspace, proposal_id, 1, "actor", &limits)
        .expect_err("extra endpoint key must conflict at approval");
    assert_eq!(storage_code(&error), "kb_proposal_endpoint_conflict");
    assert_eq!(
        store
            .kb_get_item(KbScope::Workspace, a, false)
            .unwrap()
            .summary
            .revision,
        a_revision
    );
    assert!(
        store
            .kb_get_item(KbScope::Workspace, a, false)
            .unwrap()
            .relations
            .is_empty()
    );
}

fn audit_row_keys(value: &Value) -> Vec<String> {
    let mut keys = value
        .as_object()
        .expect("audit row must be an object")
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    keys.sort();
    keys
}

#[test]
fn audit_page_selects_only_six_columns_filters_and_ties_by_id_desc() {
    let (_root, store, _scope, _category) = setup(KbLimits::default());
    let scope_id = store.kb_scope_id(KbScope::Workspace).unwrap();
    let global_scope_id = store.kb_scope_id(KbScope::Global).unwrap();
    assert_ne!(scope_id, global_scope_id);

    let item = Uuid::parse_str("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa").unwrap();
    let operation = Uuid::parse_str("cccccccc-cccc-4ccc-8ccc-cccccccccccc").unwrap();
    let first = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
    let second = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
    let third = Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap();
    let same_timestamp = "2099-01-01T00:00:00.000000Z";
    let result_marker = "SECRET_RESULT_JSON_MARKER";
    let digest_marker = "SECRET_DIGEST_MARKER";
    let secret_json = format!(r#"{{"body":"{result_marker}","raw":"SECRET_RAW_RESULT"}}"#);
    for (id, operation_id, item_id) in [
        (first, None, Some(item)),
        (second, Some(operation), Some(item)),
        (third, None, None),
    ] {
        store
            .db
            .execute(
                "INSERT INTO kb_audits(id,operation_id,scope_id,item_id,action,actor,result_json,digest,created_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                rusqlite::params![
                    id.to_string(),
                    operation_id.map(|value| value.to_string()),
                    scope_id.to_string(),
                    item_id.map(|value| value.to_string()),
                    "audit.test",
                    "tester",
                    secret_json.as_str(),
                    digest_marker,
                    same_timestamp,
                ],
            )
            .unwrap();
    }
    // Same action in the other scope must never appear in a workspace page.
    store
        .db
        .execute(
            "INSERT INTO kb_audits(id,operation_id,scope_id,item_id,action,actor,result_json,digest,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            rusqlite::params![
                Uuid::parse_str("44444444-4444-4444-8444-444444444444")
                    .unwrap()
                    .to_string(),
                Option::<String>::None,
                global_scope_id.to_string(),
                Option::<String>::None,
                "audit.test",
                "other scope",
                result_marker,
                digest_marker,
                same_timestamp,
            ],
        )
        .unwrap();

    let before = store.kb_test_audits(KbScope::Workspace).unwrap().len();
    let (audits, total) = store
        .kb_list_audits(KbScope::Workspace, None, Some("audit.test"), None, 0, 20)
        .unwrap();
    let after = store.kb_test_audits(KbScope::Workspace).unwrap().len();
    assert_eq!(before, after, "the audit read must not append audit rows");
    assert_eq!(total, 3);
    assert_eq!(
        audits.iter().map(|audit| audit.id).collect::<Vec<_>>(),
        vec![third, second, first],
        "same created_at must tie-break by id descending"
    );
    assert_eq!(audits[0].operation_id, None);
    assert_eq!(audits[0].item_id, None);
    assert_eq!(audits[1].operation_id, Some(operation));
    assert_eq!(audits[1].item_id, Some(item));
    assert_eq!(audits[0].action, "audit.test");
    assert_eq!(audits[0].actor, "tester");
    assert_eq!(audits[0].created_at, same_timestamp);

    let rendered = serde_json::to_string(&audits).unwrap();
    for marker in [result_marker, digest_marker, "SECRET_RAW_RESULT"] {
        assert!(
            !rendered.contains(marker),
            "sanitized projection leaked {marker}"
        );
    }
    assert!(!rendered.contains("result_json"));
    assert!(!rendered.contains("digest"));
    assert!(!rendered.contains("scope_id"));
    let expected_keys = vec![
        "action".to_owned(),
        "actor".to_owned(),
        "created_at".to_owned(),
        "id".to_owned(),
        "item_id".to_owned(),
        "operation_id".to_owned(),
    ];
    for audit in &audits {
        let value = serde_json::to_value(audit).unwrap();
        assert_eq!(audit_row_keys(&value), expected_keys);
    }

    let (item_rows, item_total) = store
        .kb_list_audits(
            KbScope::Workspace,
            Some(item),
            Some("audit.test"),
            None,
            0,
            20,
        )
        .unwrap();
    assert_eq!(item_total, 2);
    assert_eq!(
        item_rows.iter().map(|audit| audit.id).collect::<Vec<_>>(),
        vec![second, first]
    );
    assert!(item_rows.iter().all(|audit| audit.item_id == Some(item)));

    // A missing/deleted item id is a filter value, not an existence check.
    let (missing_rows, missing_total) = store
        .kb_list_audits(
            KbScope::Workspace,
            Some(Uuid::new_v4()),
            Some("audit.test"),
            None,
            0,
            20,
        )
        .unwrap();
    assert_eq!(missing_total, 0);
    assert!(missing_rows.is_empty());

    let (unknown_action, unknown_total) = store
        .kb_list_audits(KbScope::Workspace, None, Some("audit.unknown"), None, 0, 20)
        .unwrap();
    assert_eq!(unknown_total, 0);
    assert!(unknown_action.is_empty());

    let (middle_page, middle_total) = store
        .kb_list_audits(KbScope::Workspace, None, Some("audit.test"), None, 1, 1)
        .unwrap();
    assert_eq!(middle_total, 3);
    assert_eq!(middle_page.len(), 1);
    assert_eq!(middle_page[0].id, second);

    let (empty_page, empty_total) = store
        .kb_list_audits(KbScope::Workspace, None, Some("audit.test"), None, 3, 20)
        .unwrap();
    assert_eq!(empty_total, 3);
    assert!(empty_page.is_empty());

    let (global_rows, global_total) = store
        .kb_list_audits(KbScope::Global, None, Some("audit.test"), None, 0, 20)
        .unwrap();
    assert_eq!(global_total, 1);
    assert_eq!(global_rows.len(), 1);
    assert_ne!(global_rows[0].id, first);
    assert_eq!(global_rows[0].actor, "other scope");

    let (all_rows, all_total) = store
        .kb_list_audits(KbScope::Workspace, None, Some("audit.test"), None, 0, 100)
        .unwrap();
    assert_eq!(all_total, 3);
    assert_eq!(all_rows.len(), 3);
}

fn archive_operation(kind: &'static str, id: Uuid) -> KbOperation {
    KbOperation {
        id,
        kind,
        digest: "a".repeat(64),
    }
}

#[test]
fn workspace_archive_restore_are_idempotent_audited_and_replayable() {
    let limits = KbLimits::default();
    let (_root, mut store, _scope, category) = setup(limits);
    let created = store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "archive retained item",
                "body",
                KbItemStatus::Active,
            ),
            "actor",
            &limits,
            None,
        )
        .unwrap();
    let item = item_id(&created);
    let revision = created["item"]["revision"].as_u64().unwrap();

    let op = archive_operation("kb.scope.archive", Uuid::new_v4());
    let archived = store
        .kb_archive_scope(KbScope::Workspace, "operator", Some(&op))
        .unwrap();
    assert_eq!(
        archived,
        json!({"scope":"workspace","archived":true,"changed":true,"operation_id":op.id})
    );
    assert!(
        store
            .kb_summary(KbScope::Workspace, &limits)
            .unwrap()
            .archived
    );
    assert_eq!(
        store
            .kb_create_category(KbScope::Workspace, None, "blocked", "actor", &limits, None)
            .unwrap_err()
            .data
            .as_ref()
            .unwrap()["code"],
        "kb_scope_archived"
    );
    // Reads and export snapshots remain available while archived.
    assert!(
        !store
            .kb_list_categories(KbScope::Workspace)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .kb_search(KbScope::Workspace, "archive", None, &[], Some(false), 0, 20)
            .unwrap()
            .total,
        1
    );
    let snapshot = store.kb_export_snapshot(KbScope::Workspace).unwrap();
    assert_eq!(snapshot.items.len(), 1);
    assert_eq!(snapshot.items[0]["id"], json!(item.to_string()));
    assert_eq!(snapshot.items[0]["revision"], json!(revision));

    // Replaying the exact operation returns the stored response without a
    // second transition audit; a fresh operation on the same state is a no-op.
    let replay = store
        .kb_archive_scope(KbScope::Workspace, "other actor", Some(&op))
        .unwrap();
    assert_eq!(replay, archived);
    let noop = store
        .kb_archive_scope(
            KbScope::Workspace,
            "operator",
            Some(&archive_operation("kb.scope.archive", Uuid::new_v4())),
        )
        .unwrap();
    assert_eq!(noop["changed"], false);
    assert_eq!(noop["archived"], true);
    let audits = store.kb_test_audits(KbScope::Workspace).unwrap();
    let scope_audits: Vec<_> = audits
        .iter()
        .filter(|(action, _)| action.starts_with("scope."))
        .collect();
    assert_eq!(scope_audits.len(), 1);
    assert_eq!(scope_audits[0].0, "scope.archive");
    assert_eq!(scope_audits[0].1, json!({"archived":true,"changed":true}));
    let listed = store
        .kb_list_audits(
            KbScope::Workspace,
            None,
            Some("scope.archive"),
            None,
            0,
            100,
        )
        .unwrap()
        .0;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].item_id, None);
    assert_eq!(listed[0].action, "scope.archive");
    assert_eq!(listed[0].operation_id, Some(op.id));

    let reused = store
        .kb_archive_scope(
            KbScope::Workspace,
            "operator",
            Some(&archive_operation("kb.scope.restore", op.id)),
        )
        .unwrap_err();
    assert_eq!(
        reused.data.as_ref().unwrap()["code"],
        json!("kb_operation_reused")
    );

    let restore = archive_operation("kb.scope.restore", Uuid::new_v4());
    let restored = store
        .kb_restore_scope(KbScope::Workspace, "operator", Some(&restore))
        .unwrap();
    assert_eq!(
        restored,
        json!({"scope":"workspace","archived":false,"changed":true,"operation_id":restore.id})
    );
    assert!(
        !store
            .kb_summary(KbScope::Workspace, &limits)
            .unwrap()
            .archived
    );
    let item_after = store.kb_get_item(KbScope::Workspace, item, false).unwrap();
    assert_eq!(item_after.summary.id, item);
    assert_eq!(item_after.summary.revision, revision);
    let scope_audits: Vec<_> = store
        .kb_test_audits(KbScope::Workspace)
        .unwrap()
        .into_iter()
        .filter(|(action, _)| action.starts_with("scope."))
        .collect();
    assert_eq!(scope_audits.len(), 2);
    assert_eq!(scope_audits[1].0, "scope.restore");
    assert_eq!(scope_audits[1].1, json!({"archived":false,"changed":true}));
    let restored_again = store
        .kb_restore_scope(KbScope::Workspace, "operator", None)
        .unwrap();
    assert_eq!(restored_again["changed"], false);
    assert_eq!(
        store
            .kb_test_audits(KbScope::Workspace)
            .unwrap()
            .into_iter()
            .filter(|(action, _)| action.starts_with("scope."))
            .count(),
        2
    );
}

#[test]
fn workspace_archive_busy_is_best_effort_and_replay_skips_busy() {
    let limits = KbLimits::default();
    let (_root, mut store, _scope, _category) = setup(limits);
    let session = store
        .create_session(Uuid::new_v4(), "archive busy")
        .unwrap();
    let run = store.create_run(session.id, Uuid::new_v4()).unwrap();
    let busy = store
        .kb_archive_scope(KbScope::Workspace, "operator", None)
        .unwrap_err();
    assert_eq!(busy.data.as_ref().unwrap()["code"], "workspace_busy");
    assert_eq!(busy.data.as_ref().unwrap()["active_runs"], 1);
    assert_eq!(busy.data.as_ref().unwrap()["authoritative"], false);
    assert!(
        !store
            .kb_summary(KbScope::Workspace, &limits)
            .unwrap()
            .archived
    );
    assert!(
        store
            .kb_test_audits(KbScope::Workspace)
            .unwrap()
            .iter()
            .all(|(action, _)| !action.starts_with("scope."))
    );
    store.update_run(run.id, "completed", 0, 0, None).unwrap();

    store
        .kb_archive_scope(KbScope::Workspace, "operator", None)
        .unwrap();
    let restore_op = archive_operation("kb.scope.restore", Uuid::new_v4());
    let restored = store
        .kb_restore_scope(KbScope::Workspace, "operator", Some(&restore_op))
        .unwrap();
    assert_eq!(restored["changed"], true);
    let busy_again = store.create_run(session.id, Uuid::new_v4()).unwrap();
    // The recorded response wins even while the workspace is busy.
    let replay = store
        .kb_restore_scope(KbScope::Workspace, "operator", Some(&restore_op))
        .unwrap();
    assert_eq!(replay, restored);
    assert!(
        !store
            .kb_summary(KbScope::Workspace, &limits)
            .unwrap()
            .archived
    );
    let _ = busy_again;
}

#[test]
fn workspace_archive_counts_unconsumed_inputs_and_merge_jobs() {
    let limits = KbLimits::default();
    let (_root, mut store, _scope, category) = setup(limits);
    let session = store
        .create_session(Uuid::new_v4(), "archive inputs")
        .unwrap();
    store
        .db
        .execute(
            "INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin)
             VALUES (?1,?2,?3,?4,?5,'operator_verification')",
            rusqlite::params![
                Uuid::new_v4().to_string(),
                session.id.to_string(),
                Uuid::new_v4().to_string(),
                "{}",
                "2026-07-01T00:00:00Z"
            ],
        )
        .unwrap();
    let busy = store
        .kb_archive_scope(KbScope::Workspace, "operator", None)
        .unwrap_err();
    assert_eq!(busy.data.as_ref().unwrap()["code"], "workspace_busy");
    assert_eq!(busy.data.as_ref().unwrap()["unconsumed_inputs"], 1);
    store.db.execute("DELETE FROM inputs", []).unwrap();

    store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "merge busy item",
                "body",
                KbItemStatus::Active,
            ),
            "actor",
            &limits,
            None,
        )
        .unwrap();
    let plan = store
        .kb_merge_plan(
            KbScope::Workspace,
            KbScope::Global,
            None,
            None,
            None,
            "actor",
            &limits,
            None,
        )
        .unwrap();
    assert_eq!(plan["job"]["status"], "planned");
    let busy = store
        .kb_archive_scope(KbScope::Workspace, "operator", None)
        .unwrap_err();
    assert_eq!(busy.data.as_ref().unwrap()["code"], "workspace_busy");
    assert_eq!(busy.data.as_ref().unwrap()["active_merge_jobs"], 1);
}

fn audit_digest_for(
    store: &Storage,
    scope: KbScope,
    item_id: Option<&str>,
    action: &str,
    actor: &str,
    result: &Value,
) -> String {
    let scope_id = store.kb_scope_id(scope).unwrap().to_string();
    value_digest(&json!({
        "action": action,
        "scope_id": scope_id,
        "item_id": item_id,
        "actor": actor,
        "result": result,
        "scope": scope.as_str(),
    }))
    .unwrap()
}

#[allow(clippy::too_many_arguments)]
fn insert_audit_with_digest(
    store: &mut Storage,
    scope: KbScope,
    id: Uuid,
    operation_id: Option<Uuid>,
    item_id: Option<Uuid>,
    action: &str,
    actor: &str,
    result: &Value,
    digest: &str,
) {
    store
        .kb_test_insert_audit(
            scope,
            id,
            operation_id,
            item_id,
            action,
            actor,
            &result.to_string(),
            digest,
            "2026-08-01T00:00:00.000000Z",
        )
        .unwrap();
}

fn assert_audit_code(error: RpcError, code: &str) {
    assert_eq!(
        error.data.as_ref().unwrap()["code"],
        code,
        "unexpected audit detail error: {error:?}"
    );
}

#[test]
fn audit_get_returns_all_five_exact_whitelists_and_ignores_uncovered_metadata() {
    let (_root, mut store, _scope, _category) = setup(KbLimits::default());
    let scope = KbScope::Workspace;
    let target = Uuid::new_v4();
    let proposal = Uuid::new_v4();
    let operation = Uuid::new_v4();
    let rows = [
        (
            "proposal.create",
            json!({
                "proposal_id":proposal,
                "target_item_id":target,
                "base_revision":1,
                "candidate_digest":"a".repeat(64),
                "status":"pending_review"
            }),
        ),
        (
            "proposal.approve",
            json!({
                "proposal_id":proposal,
                "target_item_id":target,
                "proposal_revision":2,
                "applied_revision":3
            }),
        ),
        (
            "proposal.reject",
            json!({
                "proposal_id":proposal,
                "target_item_id":target,
                "revision":2
            }),
        ),
        ("scope.archive", json!({"archived":true,"changed":true})),
        ("scope.restore", json!({"archived":false,"changed":true})),
    ];
    let mut ids = Vec::new();
    for (action, result) in &rows {
        let id = Uuid::new_v4();
        ids.push(id);
        let item = target.to_string();
        let digest = audit_digest_for(&store, scope, Some(&item), action, "auditor", result);
        insert_audit_with_digest(
            &mut store,
            scope,
            id,
            Some(operation),
            Some(target),
            action,
            "auditor",
            result,
            &digest,
        );
    }
    for (index, (action, result)) in rows.iter().enumerate() {
        let detail = store.kb_get_audit(scope, ids[index]).unwrap();
        assert_eq!(detail.audit.id, ids[index]);
        assert_eq!(detail.audit.operation_id, Some(operation));
        assert_eq!(detail.audit.item_id, Some(target));
        assert_eq!(detail.audit.action, *action);
        assert_eq!(detail.audit.actor, "auditor");
        assert_eq!(detail.result, *result);
        assert_eq!(detail.digest.len(), 64);
        assert!(detail.digest.bytes().all(|b| b.is_ascii_hexdigit()));
        let id_text = ids[index].to_string();
        let expected = audit_digest_for(
            &store,
            scope,
            Some(&target.to_string()),
            action,
            "auditor",
            result,
        );
        assert_eq!(detail.digest, expected);
        let _ = id_text;
    }

    let changed = Uuid::new_v4();
    let result = json!({"archived":false,"changed":false});
    let digest = audit_digest_for(&store, scope, None, "scope.restore", "auditor", &result);
    insert_audit_with_digest(
        &mut store,
        scope,
        changed,
        None,
        None,
        "scope.restore",
        "auditor",
        &result,
        &digest,
    );
    let new_operation = Uuid::new_v4();
    store
        .kb_test_set_audit_metadata(
            scope,
            changed,
            Some(new_operation),
            "2030-01-01T00:00:00.000000Z",
        )
        .unwrap();
    let detail = store.kb_get_audit(scope, changed).unwrap();
    assert_eq!(detail.digest, digest);
    assert_eq!(detail.audit.operation_id, Some(new_operation));
    assert_eq!(detail.audit.created_at, "2030-01-01T00:00:00.000000Z");
}

#[test]
fn audit_get_rejects_unsupported_malformed_tampered_and_mismatched_rows() {
    let (_root, mut store, _scope, _category) = setup(KbLimits::default());
    let scope = KbScope::Workspace;
    let target = Uuid::new_v4();

    let unsupported = Uuid::new_v4();
    let export = json!({
        "export_id":Uuid::new_v4(),
        "archive":{"sha256":"a".repeat(64),"bytes":16},
        "SECRET_EXPORT_MARKER":true
    });
    let digest = audit_digest_for(&store, scope, None, "kb.export", "auditor", &export);
    insert_audit_with_digest(
        &mut store,
        scope,
        unsupported,
        None,
        None,
        "kb.export",
        "auditor",
        &export,
        &digest,
    );
    let error = store.kb_get_audit(scope, unsupported).unwrap_err();
    assert_audit_code(error.clone(), "kb_audit_detail_unsupported");
    assert!(!format!("{error:?}").contains("SECRET_EXPORT_MARKER"));

    let extra = Uuid::new_v4();
    let tampered = json!({
        "proposal_id":Uuid::new_v4(),
        "target_item_id":target,
        "base_revision":1,
        "candidate_digest":"b".repeat(64),
        "status":"pending_review",
        "body":"SECRET_BODY_MARKER"
    });
    let digest = audit_digest_for(
        &store,
        scope,
        Some(&target.to_string()),
        "proposal.create",
        "auditor",
        &tampered,
    );
    insert_audit_with_digest(
        &mut store,
        scope,
        extra,
        None,
        Some(target),
        "proposal.create",
        "auditor",
        &tampered,
        &digest,
    );
    let error = store.kb_get_audit(scope, extra).unwrap_err();
    assert_audit_code(error.clone(), "kb_audit_result_invalid");
    assert!(!format!("{error:?}").contains("SECRET_BODY_MARKER"));

    let archive_tamper = Uuid::new_v4();
    let archive = json!({
        "proposal_id":Uuid::new_v4(),
        "target_item_id":target,
        "base_revision":null,
        "candidate_digest":"c".repeat(64),
        "status":"pending_review",
        "archive":"ARCHIVE_HANDLE_MARKER"
    });
    let digest = audit_digest_for(
        &store,
        scope,
        Some(&target.to_string()),
        "proposal.create",
        "auditor",
        &archive,
    );
    insert_audit_with_digest(
        &mut store,
        scope,
        archive_tamper,
        None,
        Some(target),
        "proposal.create",
        "auditor",
        &archive,
        &digest,
    );
    assert_audit_code(
        store.kb_get_audit(scope, archive_tamper).unwrap_err(),
        "kb_audit_result_invalid",
    );

    let missing_field = Uuid::new_v4();
    let missing = json!({"proposal_id":Uuid::new_v4(),"target_item_id":target});
    let digest = audit_digest_for(
        &store,
        scope,
        Some(&target.to_string()),
        "proposal.approve",
        "auditor",
        &missing,
    );
    insert_audit_with_digest(
        &mut store,
        scope,
        missing_field,
        None,
        Some(target),
        "proposal.approve",
        "auditor",
        &missing,
        &digest,
    );
    assert_audit_code(
        store.kb_get_audit(scope, missing_field).unwrap_err(),
        "kb_audit_result_invalid",
    );

    let wrong_type = Uuid::new_v4();
    let wrong = json!({"archived":"true","changed":true});
    let digest = audit_digest_for(&store, scope, None, "scope.archive", "auditor", &wrong);
    insert_audit_with_digest(
        &mut store,
        scope,
        wrong_type,
        None,
        None,
        "scope.archive",
        "auditor",
        &wrong,
        &digest,
    );
    assert_audit_code(
        store.kb_get_audit(scope, wrong_type).unwrap_err(),
        "kb_audit_result_invalid",
    );

    let non_object = Uuid::new_v4();
    let value = json!(["SECRET_ARRAY_MARKER"]);
    let digest = audit_digest_for(&store, scope, None, "scope.archive", "auditor", &value);
    insert_audit_with_digest(
        &mut store,
        scope,
        non_object,
        None,
        None,
        "scope.archive",
        "auditor",
        &value,
        &digest,
    );
    assert_audit_code(
        store.kb_get_audit(scope, non_object).unwrap_err(),
        "kb_audit_result_invalid",
    );

    let oversized = Uuid::new_v4();
    let huge = json!({"archived":true,"changed":true,"body":"x".repeat(65_500)});
    let digest = audit_digest_for(&store, scope, None, "scope.archive", "auditor", &huge);
    insert_audit_with_digest(
        &mut store,
        scope,
        oversized,
        None,
        None,
        "scope.archive",
        "auditor",
        &huge,
        &digest,
    );
    assert_audit_code(
        store.kb_get_audit(scope, oversized).unwrap_err(),
        "kb_audit_result_invalid",
    );

    let mismatch = Uuid::new_v4();
    let valid = json!({"archived":true,"changed":true});
    insert_audit_with_digest(
        &mut store,
        scope,
        mismatch,
        None,
        None,
        "scope.archive",
        "auditor",
        &valid,
        &"0".repeat(64),
    );
    assert_audit_code(
        store.kb_get_audit(scope, mismatch).unwrap_err(),
        "kb_audit_digest_mismatch",
    );
    let uppercase_digest =
        audit_digest_for(&store, scope, None, "scope.archive", "auditor", &valid)
            .to_ascii_uppercase();
    let uppercase = Uuid::new_v4();
    insert_audit_with_digest(
        &mut store,
        scope,
        uppercase,
        None,
        None,
        "scope.archive",
        "auditor",
        &valid,
        &uppercase_digest,
    );
    assert_audit_code(
        store.kb_get_audit(scope, uppercase).unwrap_err(),
        "kb_audit_digest_mismatch",
    );

    assert_audit_code(
        store.kb_get_audit(scope, Uuid::new_v4()).unwrap_err(),
        "kb_audit_not_found",
    );
    assert_audit_code(
        store
            .kb_get_audit(KbScope::Global, unsupported)
            .unwrap_err(),
        "kb_audit_not_found",
    );
}

#[test]
fn audit_actor_filter_is_exact_binary_and_shares_count_page_predicates() {
    let (_root, mut store, _scope, _category) = setup(KbLimits::default());
    let workspace = KbScope::Workspace;
    let global = KbScope::Global;
    let item_a = Uuid::parse_str("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa").unwrap();
    let item_b = Uuid::parse_str("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb").unwrap();
    let created = "2099-02-02T00:00:00.000000Z";
    let rows = [
        (
            Uuid::parse_str("10000000-0000-4000-8000-000000000001").unwrap(),
            Some(item_a),
            "audit.test",
            "Case",
        ),
        (
            Uuid::parse_str("10000000-0000-4000-8000-000000000002").unwrap(),
            Some(item_a),
            "audit.test",
            "case",
        ),
        (
            Uuid::parse_str("10000000-0000-4000-8000-000000000003").unwrap(),
            Some(item_b),
            "audit.test",
            " space ",
        ),
        (
            Uuid::parse_str("10000000-0000-4000-8000-000000000004").unwrap(),
            Some(item_b),
            "audit.test",
            "space",
        ),
        (
            Uuid::parse_str("10000000-0000-4000-8000-000000000005").unwrap(),
            None,
            "audit.test",
            "100%",
        ),
        (
            Uuid::parse_str("10000000-0000-4000-8000-000000000006").unwrap(),
            None,
            "audit.test",
            "under_score",
        ),
        (
            Uuid::parse_str("10000000-0000-4000-8000-000000000007").unwrap(),
            None,
            "audit.test",
            "世界 actor",
        ),
        (
            Uuid::parse_str("10000000-0000-4000-8000-000000000008").unwrap(),
            Some(item_a),
            "other.action",
            "same",
        ),
        (
            Uuid::parse_str("10000000-0000-4000-8000-000000000009").unwrap(),
            Some(item_a),
            "audit.test",
            "same",
        ),
        (
            Uuid::parse_str("10000000-0000-4000-8000-00000000000a").unwrap(),
            Some(item_b),
            "audit.test",
            "same",
        ),
    ];
    for (id, item, action, actor) in rows {
        store
            .kb_test_insert_audit(
                workspace,
                id,
                None,
                item,
                action,
                actor,
                "{}",
                "0".repeat(64).as_str(),
                created,
            )
            .unwrap();
    }
    store
        .kb_test_insert_audit(
            global,
            Uuid::parse_str("20000000-0000-4000-8000-000000000001").unwrap(),
            None,
            Some(item_a),
            "audit.test",
            "same",
            "{}",
            "0".repeat(64).as_str(),
            created,
        )
        .unwrap();

    let actor = |name: &str| {
        store
            .kb_list_audits(workspace, None, Some("audit.test"), Some(name), 0, 100)
            .unwrap()
    };
    let (exact_case, total_case) = actor("Case");
    assert_eq!(total_case, 1);
    assert_eq!(exact_case[0].actor, "Case");
    let (exact_lower, total_lower) = actor("case");
    assert_eq!(total_lower, 1);
    assert_eq!(exact_lower[0].actor, "case");
    let (spaced, total_spaced) = actor(" space ");
    assert_eq!(total_spaced, 1);
    assert_eq!(spaced[0].actor, " space ");
    let (unspaced, total_unspaced) = actor("space");
    assert_eq!(total_unspaced, 1);
    assert_eq!(unspaced[0].actor, "space");
    let (percent, total_percent) = actor("100%");
    assert_eq!(total_percent, 1);
    assert_eq!(percent[0].actor, "100%");
    let (underscore, total_underscore) = actor("under_score");
    assert_eq!(total_underscore, 1);
    assert_eq!(underscore[0].actor, "under_score");
    let (unicode, total_unicode) = actor("世界 actor");
    assert_eq!(total_unicode, 1);
    assert_eq!(unicode[0].actor, "世界 actor");
    let (wildcard, wildcard_total) = actor("%");
    assert_eq!(wildcard_total, 0);
    assert!(wildcard.is_empty());
    let (underscore_only, underscore_total) = actor("_");
    assert_eq!(underscore_total, 0);
    assert!(underscore_only.is_empty());
    let (missing, missing_total) = actor("missing actor");
    assert_eq!(missing_total, 0);
    assert!(missing.is_empty());

    // actor AND item_id AND action, with COUNT and page using one predicate.
    let combined = store
        .kb_list_audits(
            workspace,
            Some(item_a),
            Some("audit.test"),
            Some("same"),
            0,
            100,
        )
        .unwrap();
    assert_eq!(combined.1, 1);
    assert_eq!(combined.0.len(), 1);
    assert_eq!(combined.0[0].actor, "same");
    let combined_empty = store
        .kb_list_audits(
            workspace,
            Some(item_b),
            Some("other.action"),
            Some("same"),
            0,
            100,
        )
        .unwrap();
    assert_eq!(combined_empty.1, 0);
    assert!(combined_empty.0.is_empty());

    // COUNT stays 2 while the page is one row; order remains id DESC on ties.
    let (first_page, same_total) = actor("same");
    assert_eq!(same_total, 2);
    assert_eq!(first_page.len(), 2);
    let (middle, middle_total) = store
        .kb_list_audits(workspace, None, Some("audit.test"), Some("same"), 1, 1)
        .unwrap();
    assert_eq!(middle_total, 2);
    assert_eq!(middle.len(), 1);
    assert_eq!(middle[0].id, first_page[1].id);
    let (empty, empty_total) = store
        .kb_list_audits(workspace, None, Some("audit.test"), Some("same"), 2, 1)
        .unwrap();
    assert_eq!(empty_total, 2);
    assert!(empty.is_empty());

    // Same actor in the global scope is isolated; absent actor keeps old count.
    let (global_rows, global_total) = store
        .kb_list_audits(global, None, Some("audit.test"), Some("same"), 0, 100)
        .unwrap();
    assert_eq!(global_total, 1);
    assert_eq!(global_rows.len(), 1);
    assert_eq!(global_rows[0].actor, "same");
    let (old_rows, old_total) = store
        .kb_list_audits(workspace, None, None, None, 0, 100)
        .unwrap();
    assert_eq!(old_total, 11);
    assert_eq!(old_rows.len(), 11);
    let before_audits = store.kb_test_audits(workspace).unwrap().len();
    let before_ops = store.kb_test_ops_count().unwrap();
    let _ = store
        .kb_list_audits(workspace, None, Some("audit.test"), Some("Case"), 0, 100)
        .unwrap();
    assert_eq!(
        store.kb_test_audits(workspace).unwrap().len(),
        before_audits
    );
    assert_eq!(store.kb_test_ops_count().unwrap(), before_ops);
}

#[test]
fn audit_ledger_keeps_recent_rows_and_prunes_the_oldest() {
    let limits = KbLimits::default();
    let (_root, mut store, scope, category) = setup(limits);
    let workspace = scope.to_string();
    let global = store.kb_scope_id(KbScope::Global).unwrap().to_string();
    let retention = super::ledger::AUDIT_RETENTION_ROWS;
    for index in 0..(retention + 2) {
        store
            .db
            .execute(
                "INSERT INTO kb_audits(id,operation_id,scope_id,item_id,action,actor,result_json,digest,created_at)
                 VALUES(?1,NULL,?2,NULL,'item.create','actor','{}','digest',?3)",
                rusqlite::params![
                    format!("audit-{index:05}"),
                    workspace,
                    format!("2020-01-01T00:{:02}:{:02}.000Z", index / 60, index % 60)
                ],
            )
            .unwrap();
    }
    store
        .db
        .execute(
            "INSERT INTO kb_audits(id,operation_id,scope_id,item_id,action,actor,result_json,digest,created_at)
             VALUES('global-audit',NULL,?1,NULL,'item.create','actor','{}','digest','2020-01-01T00:00:00.000Z')",
            [&global],
        )
        .unwrap();

    // One real write appends an audit and prunes the overflow in the same
    // transaction, so no reader observes an unbounded ledger between writes.
    let created = store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "audited",
                "body",
                KbItemStatus::Draft,
            ),
            "actor",
            &limits,
            None,
        )
        .unwrap();
    let item_id = created["item"]["id"].as_str().unwrap().to_owned();
    let count: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_audits WHERE scope_id=?1",
            [&workspace],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, retention);
    let oldest: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_audits WHERE id='audit-00000'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(oldest, 0, "the oldest audit must be dropped first");
    let kept: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_audits WHERE id='audit-00010'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept, 1, "recent audits survive the prune");
    let newest: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_audits WHERE scope_id=?1 AND item_id=?2 AND action='item.create'",
            rusqlite::params![workspace, item_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(newest, 1, "the write that triggered the prune is kept");
    let global_rows: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_audits WHERE scope_id=?1",
            [&global],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(global_rows, 1, "retention is per scope");
}

#[test]
fn operation_ledger_prunes_receipts_and_keeps_organization_state() {
    let limits = KbLimits::default();
    let (_root, mut store, scope, category) = setup(limits);
    let workspace = scope.to_string();
    let pending_operation = Uuid::new_v4();
    let candidate_operation = Uuid::new_v4();
    store
        .db
        .execute(
            "INSERT INTO kb_ops VALUES(?1,?2,'kb.merge.candidate.organize','digest',?3,'2020-01-01T00:00:00.000Z')",
            rusqlite::params![
                pending_operation.to_string(),
                workspace,
                json!({
                    "state":"prepared",
                    "candidate_operation_id":candidate_operation.to_string(),
                })
                .to_string()
            ],
        )
        .unwrap();
    store
        .db
        .execute(
            "INSERT INTO kb_ops VALUES(?1,?2,'kb.merge.candidate.plan','digest','{}','2020-01-01T00:00:00.001Z')",
            rusqlite::params![candidate_operation.to_string(), workspace],
        )
        .unwrap();
    let retention = super::ledger::OPERATION_RETENTION_ROWS;
    for index in 0..(retention + 2) {
        store
            .db
            .execute(
                "INSERT INTO kb_ops VALUES(?1,?2,'kb.tag.create','digest','{}',?3)",
                rusqlite::params![
                    format!("receipt-{index:05}"),
                    workspace,
                    format!("2021-01-01T00:{:02}:{:02}.000Z", index / 60, index % 60)
                ],
            )
            .unwrap();
    }

    let operation = KbOperation {
        id: Uuid::new_v4(),
        kind: "kb.item.create",
        digest: "digest".to_owned(),
    };
    store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "receipt",
                "body",
                KbItemStatus::Draft,
            ),
            "actor",
            &limits,
            Some(&operation),
        )
        .unwrap();

    let non_organization: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_ops WHERE scope_id=?1 AND kind<>'kb.merge.candidate.organize'",
            [&workspace],
            |row| row.get(0),
        )
        .unwrap();
    // The retention count plus the one candidate receipt that a still pending
    // organization record needs to recover after a crash.
    assert_eq!(non_organization, retention + 1);
    let oldest: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_ops WHERE operation_id='receipt-00000'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(oldest, 0, "the oldest receipt must be dropped first");
    let pending: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_ops WHERE operation_id=?1 AND kind='kb.merge.candidate.organize'",
            [pending_operation.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending, 1, "organization records are state, not receipts");
    let candidate: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_ops WHERE operation_id=?1",
            [candidate_operation.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        candidate, 1,
        "a pending organization request keeps its candidate receipt"
    );
    let newest: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_ops WHERE operation_id=?1",
            [operation.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(newest, 1);
}

#[test]
fn oversized_operation_receipts_are_bounded_projections() {
    let limits = KbLimits::default();
    let (_root, mut store, _scope, category) = setup(limits);
    let body = "x".repeat(512 * 1024);
    let operation = KbOperation {
        id: Uuid::new_v4(),
        kind: "kb.item.create",
        digest: "digest".to_owned(),
    };
    let created = store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "large",
                &body,
                KbItemStatus::Draft,
            ),
            "actor",
            &limits,
            Some(&operation),
        )
        .unwrap();
    let stored: String = store
        .db
        .query_row(
            "SELECT result_json FROM kb_ops WHERE operation_id=?1",
            [operation.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let cap = super::ledger::OPERATION_RESULT_MAX_BYTES;
    assert!(
        stored.len() <= cap,
        "an oversized receipt must stay bounded: {} > {cap}",
        stored.len()
    );
    let value: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(value["_pa_ledger"]["truncated"], json!(true));
    assert!(
        value["_pa_ledger"]["original_bytes"].as_u64().unwrap() > cap as u64,
        "the marker records the original response size"
    );
    assert_eq!(
        value["_pa_ledger"]["original_sha256"]
            .as_str()
            .unwrap()
            .len(),
        64
    );
    // Identifiers and short fields survive the projection; only long text is
    // elided, so a replay still tells the caller what was created.
    assert_eq!(value["scope"], created["scope"]);
    assert_eq!(value["item"]["id"], created["item"]["id"]);
    assert_eq!(value["item"]["revision"], created["item"]["revision"]);
    assert!(
        value["item"]["body"].as_str().unwrap().len() <= 1024 + "…".len(),
        "long text is truncated at a character boundary"
    );

    // A response within the cap is stored verbatim, so replay stays exact.
    let small_operation = KbOperation {
        id: Uuid::new_v4(),
        kind: "kb.item.create",
        digest: "digest".to_owned(),
    };
    let small = store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "small",
                "body",
                KbItemStatus::Draft,
            ),
            "actor",
            &limits,
            Some(&small_operation),
        )
        .unwrap();
    let stored: String = store
        .db
        .query_row(
            "SELECT result_json FROM kb_ops WHERE operation_id=?1",
            [small_operation.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&stored).unwrap(), small);
}

#[test]
fn operation_ledger_byte_budget_bounds_large_receipts() {
    let limits = KbLimits::default();
    let (_root, mut store, scope, category) = setup(limits);
    let workspace = scope.to_string();
    let large = "y".repeat(200 * 1024);
    for index in 0..40 {
        store
            .db
            .execute(
                "INSERT INTO kb_ops VALUES(?1,?2,'kb.merge.plan','digest',?3,?4)",
                rusqlite::params![
                    format!("big-{index:05}"),
                    workspace,
                    large,
                    format!("2022-01-01T00:00:{:02}.000Z", index)
                ],
            )
            .unwrap();
    }
    let operation = KbOperation {
        id: Uuid::new_v4(),
        kind: "kb.item.create",
        digest: "digest".to_owned(),
    };
    store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "budget",
                "body",
                KbItemStatus::Draft,
            ),
            "actor",
            &limits,
            Some(&operation),
        )
        .unwrap();
    let bytes: i64 = store
        .db
        .query_row(
            "SELECT COALESCE(SUM(96+length(CAST(result_json AS BLOB))),0)
             FROM kb_ops WHERE scope_id=?1 AND kind<>'kb.merge.candidate.organize'",
            [&workspace],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        bytes <= super::ledger::OPERATION_RETENTION_BYTES,
        "the receipt byte budget must bound large responses: {bytes}"
    );
    let oldest: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_ops WHERE operation_id='big-00000'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(oldest, 0, "the oldest large receipt is evicted first");
    let newest: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_ops WHERE operation_id='big-00039'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(newest, 1, "the newest large receipt is kept");
    let current: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_ops WHERE operation_id=?1",
            [operation.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(current, 1);
}

#[test]
fn oversized_operation_retry_never_returns_truncated_projection_as_business_response() {
    let limits = KbLimits::default();
    let (_root, mut store, scope, category) = setup(limits);
    let body = "x".repeat(512 * 1024);
    let operation = KbOperation {
        id: Uuid::new_v4(),
        kind: "kb.item.create",
        digest: "oversized-retry-digest".to_owned(),
    };
    let args = item_args(
        KbScope::Workspace,
        category,
        "large-retry",
        &body,
        KbItemStatus::Draft,
    );
    let created = store
        .kb_create_item(
            KbScope::Workspace,
            &args,
            "actor",
            &limits,
            Some(&operation),
        )
        .unwrap();
    let item_id = created["item"]["id"].as_str().unwrap().to_owned();

    // Idempotent retry with the same operation_id and same digest must NOT
    // silently return a truncated `_pa_ledger` projection pretending to be the
    // full item response, and must NOT insert a duplicate item.
    let retry_err = store
        .kb_create_item(
            KbScope::Workspace,
            &args,
            "actor",
            &limits,
            Some(&operation),
        )
        .unwrap_err();
    assert_eq!(retry_err.code, wire::CONFLICT);
    let data = retry_err.data.expect("truncated receipt metadata");
    assert_eq!(data["code"], "kb_operation_receipt_truncated");
    assert_eq!(data["already_applied"], true);
    assert_eq!(data["item_id"], item_id);
    assert_eq!(data["ledger"]["truncated"], true);

    let count: i64 = store
        .db
        .query_row(
            "SELECT COUNT(*) FROM kb_items WHERE scope_id=?1 AND title='large-retry'",
            [scope.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1, "retry must not create a duplicate item");

    // `kb.merge.candidate.organize.plan` persists its exact minimal recovery
    // receipt (`job.id`, etc.) even when the full plan response exceeds 64 KiB.
    let plan_op = KbOperation {
        id: Uuid::new_v4(),
        kind: crate::kb::ORGANIZATION_PLAN_KIND,
        digest: "org-plan-oversized".to_owned(),
    };
    let job_id = Uuid::new_v4();
    let huge_plan = json!({
        "job": {
            "id": job_id,
            "status": "planned",
            "plan_digest": "a".repeat(64),
            "revision": 1,
        },
        "units": (0..120).map(|i| json!({"index": i, "blob": "z".repeat(1200)})).collect::<Vec<_>>(),
    });
    assert!(
        serde_json::to_vec(&huge_plan).unwrap().len() > super::ledger::OPERATION_RESULT_MAX_BYTES
    );
    let scope_text = scope.to_string();
    let tx = store.db.transaction().unwrap();
    super::record_operation(&tx, Some(&plan_op), &scope_text, &huge_plan).unwrap();
    let replayed = super::operation_check(&tx, KbScope::Workspace, &scope_text, Some(&plan_op))
        .unwrap()
        .expect("organization plan receipt must remain replayable");
    tx.commit().unwrap();
    assert_eq!(replayed["job"]["id"], json!(job_id));
    assert!(replayed.get("_pa_ledger").is_none());
}

#[test]
fn deleted_workspace_lifecycle_blocks_kb_writes() {
    let limits = KbLimits::default();
    let (_root, mut store, _scope, category) = setup(limits);
    let created = store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "active item",
                "body",
                KbItemStatus::Active,
            ),
            "actor",
            &limits,
            None,
        )
        .unwrap();
    let item_id = Uuid::parse_str(created["item"]["id"].as_str().unwrap()).unwrap();
    let candidate = json!({"title": "proposed"});
    let digest = super::value_digest(&candidate).unwrap();
    let proposal = store
        .kb_create_proposal(
            KbScope::Workspace,
            Some(item_id),
            Some(1),
            &candidate,
            &digest,
            "reason",
            "actor",
            &limits,
            None,
        )
        .unwrap();
    let proposal_id = Uuid::parse_str(proposal["proposal"]["id"].as_str().unwrap()).unwrap();

    // Bypass the schema CHECK constraint in this unit fixture to prove
    // `scope_readonly` (`w.lifecycle != 'active'`) blocks non-active lifecycles
    // such as `'deleted'` as well as `'archived'`.
    store
        .db
        .execute_batch("PRAGMA ignore_check_constraints = ON;")
        .unwrap();
    store
        .db
        .execute(
            "UPDATE workspaces SET lifecycle='deleted' WHERE id=?1",
            [store.workspace_id.to_string()],
        )
        .unwrap();
    store
        .db
        .execute_batch("PRAGMA ignore_check_constraints = OFF;")
        .unwrap();

    let create_err = store
        .kb_create_item(
            KbScope::Workspace,
            &item_args(
                KbScope::Workspace,
                category,
                "blocked",
                "body",
                KbItemStatus::Draft,
            ),
            "actor",
            &limits,
            None,
        )
        .unwrap_err();
    assert_eq!(create_err.data.unwrap()["code"], "kb_scope_archived");

    let approve_err = store
        .kb_approve_proposal(KbScope::Workspace, proposal_id, 1, "actor", &limits)
        .unwrap_err();
    assert_eq!(approve_err.data.unwrap()["code"], "kb_scope_archived");

    let reject_err = store
        .kb_reject_proposal(KbScope::Workspace, proposal_id, 1, "nope", "actor", &limits)
        .unwrap_err();
    assert_eq!(reject_err.data.unwrap()["code"], "kb_scope_archived");

    let archive_err = store
        .kb_archive_record(
            KbScope::Workspace,
            item_id,
            1,
            false,
            "actor",
            limits.revision_retention,
        )
        .unwrap_err();
    assert_eq!(archive_err.data.unwrap()["code"], "kb_scope_archived");
}
