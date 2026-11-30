#![cfg(target_os = "linux")]
//! Real Core RPC coverage for the read-only kb-export-v1 slice.

use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::path::PathBuf;

use base64::Engine;
use progressive_agent::core::Core;
use progressive_agent::exports::ExportSettings;
use progressive_agent::storage::{DATABASE_SCHEMA_VERSION, Storage};
use progressive_agent::wire::{self, RpcError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

struct Fixture {
    core: std::sync::Arc<Core>,
    owner: Uuid,
    client_ref: Uuid,
    data: PathBuf,
    _temp: tempfile::TempDir,
}

async fn fixture_with(settings: ExportSettings) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    let core = Core::new(storage, 4);
    core.configure_kb(
        workspace,
        progressive_agent::kb::KbLimits::default(),
        vec![data.clone()],
    )
    .unwrap();
    core.configure_exports(data.clone(), settings)
        .await
        .unwrap();
    core.initialized();
    let owner = Uuid::new_v4();
    let client_ref = core
        .handle(owner, "client.open", json!({"key":"kb-export-vertical"}))
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    Fixture {
        core,
        owner,
        client_ref,
        data,
        _temp: temp,
    }
}

async fn fixture() -> Fixture {
    fixture_with(ExportSettings::default()).await
}

async fn dispatch(fixture: &Fixture, method: &str, params: Value) -> Result<Value, RpcError> {
    dispatch_as(fixture, fixture.client_ref, method, params).await
}

async fn dispatch_as(
    fixture: &Fixture,
    client_ref: Uuid,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let forwarded = fixture
        .core
        .handle(
            fixture.owner,
            "rpc.dispatch",
            json!({
                "client_ref": client_ref,
                "request": wire::request("kb-export-vertical", method, params),
            }),
        )
        .await?;
    let response = forwarded["response"].clone();
    if let Some(error) = response.get("error") {
        return Err(serde_json::from_value(error.clone()).unwrap());
    }
    Ok(response["result"].clone())
}

fn id(value: &Value) -> Uuid {
    value.as_str().unwrap().parse().unwrap()
}

fn item_id(value: &Value) -> Uuid {
    id(&value["item"]["id"])
}

fn proposal_id(value: &Value) -> Uuid {
    id(&value["proposal"]["id"])
}

async fn seed_workspace(fixture: &Fixture) -> (Uuid, Uuid, Uuid, Uuid, Uuid) {
    let category = dispatch(
        fixture,
        "kb.category.create",
        json!({"scope":"workspace","name":"Export Root"}),
    )
    .await
    .unwrap()["category"]["id"]
        .clone();
    let category_id = id(&category);
    let tag = dispatch(
        fixture,
        "kb.tag.create",
        json!({"scope":"workspace","name":"shared-tag"}),
    )
    .await
    .unwrap()["tag"]["id"]
        .clone();
    let tag_id = id(&tag);
    let active = dispatch(
        fixture,
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category_id,
            "title":"Active \"quoted\" <tag> & 中文",
            "body":"line one\nline two \"quoted\" \\ backslash 中文\n<not markup>",
            "process":"process text","structure":"structure text",
            "relation_summary":"relation summary","confidence":0.7,"status":"active",
            "tags":[tag_id],"related_labels":["Alpha","中文标签"]
        }),
    )
    .await
    .unwrap();
    let active_id = item_id(&active);
    let draft = dispatch(
        fixture,
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category_id,
            "title":"Draft candidate","body":"draft body","status":"draft"
        }),
    )
    .await
    .unwrap();
    let draft_id = item_id(&draft);
    let evidence = dispatch(
        fixture,
        "kb.evidence.add",
        json!({
            "scope":"workspace","item_id":active_id,"kind":"file",
            "locator":"notes/敏感 空格.md","excerpt":"evidence quote \"x\"\nsecond",
            "captured_at":"2026-11-01T00:00:00Z"
        }),
    )
    .await
    .unwrap();
    let evidence_id = id(&evidence["evidence"]["id"]);
    let relation = dispatch(
        fixture,
        "kb.relation.create",
        json!({
            "scope":"workspace","from_item_id":active_id,"to_item_id":draft_id,
            "relation_type":"association","direction":"forward",
            "process_note":"relation process","structure_note":"relation structure",
            "confidence":0.4,"evidence_ids":[evidence_id]
        }),
    )
    .await
    .unwrap();
    let relation_id = id(&relation["relation"]["id"]);

    let active_revision = dispatch(
        fixture,
        "kb.item.get",
        json!({"scope":"workspace","id":active_id}),
    )
    .await
    .unwrap()["item"]["revision"]
        .as_u64()
        .unwrap();
    let rejected = dispatch(
        fixture,
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":active_id,
            "base_revision":active_revision,
            "candidate":{"title":"rejected candidate"},
            "reason":"first proposal"
        }),
    )
    .await
    .unwrap();
    let rejected_id = proposal_id(&rejected);
    dispatch(
        fixture,
        "kb.proposal.reject",
        json!({"scope":"workspace","proposal_id":rejected_id,"reason":"not wanted","expected_revision":1}),
    )
    .await
    .unwrap();
    let approved = dispatch(
        fixture,
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":active_id,
            "base_revision":active_revision,
            "candidate":{"relation_summary":"approved relation summary"},
            "reason":"approval"
        }),
    )
    .await
    .unwrap();
    let approved_id = proposal_id(&approved);
    let approved = dispatch(
        fixture,
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":approved_id,"expected_revision":1}),
    )
    .await
    .unwrap();
    assert_eq!(approved["proposal"]["status"], "approved");
    let active_revision = dispatch(
        fixture,
        "kb.item.get",
        json!({"scope":"workspace","id":active_id}),
    )
    .await
    .unwrap()["item"]["revision"]
        .as_u64()
        .unwrap();
    let draft_revision = dispatch(
        fixture,
        "kb.item.get",
        json!({"scope":"workspace","id":draft_id}),
    )
    .await
    .unwrap()["item"]["revision"]
        .as_u64()
        .unwrap();
    let pending = dispatch(
        fixture,
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":active_id,
            "base_revision":active_revision,
            "candidate":{
                "title":"pending candidate",
                "evidence":[{
                    "kind":"manual","locator":"candidate-evidence",
                    "excerpt":"candidate excerpt"
                }],
                "relations":[{
                    "to_item_id":draft_id,"relation_type":"evolution",
                    "process_note":"candidate process","structure_note":"candidate structure"
                }],
                "relation_endpoint_revisions":[
                    {"item_id":draft_id,"revision":draft_revision}
                ]
            },
            "reason":"pending review"
        }),
    )
    .await
    .unwrap();
    assert_eq!(pending["proposal"]["status"], "pending_review");
    (category_id, active_id, draft_id, evidence_id, relation_id)
}

async fn wait_ready(fixture: &Fixture, export_id: Uuid, scope: &str) -> Value {
    for _ in 0..400 {
        let status = dispatch(
            fixture,
            "kb.export.status",
            json!({"scope":scope,"export_id":export_id}),
        )
        .await
        .unwrap();
        match status["state"].as_str() {
            Some("ready") => return status,
            Some("failed" | "cancelled" | "timed_out" | "expired") => {
                panic!("export did not become ready: {status}")
            }
            _ => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
        }
    }
    panic!("export did not become ready in time");
}

async fn export_ready(fixture: &Fixture, scope: &str) -> (Uuid, Value) {
    let operation = Uuid::new_v4();
    dispatch(
        fixture,
        "kb.export",
        json!({"scope":scope,"confirm":true,"operation_id":operation}),
    )
    .await
    .unwrap();
    let status = wait_ready(fixture, operation, scope).await;
    (operation, status)
}

async fn storage_usage(fixture: &Fixture) -> (i64, i64) {
    let summary = dispatch(fixture, "kb.observe.summary", json!({"scope":"workspace"}))
        .await
        .unwrap();
    (
        summary["storage"]["estimated_bytes"].as_i64().unwrap(),
        summary["storage"]["limit_bytes"].as_i64().unwrap(),
    )
}

/// Attributed bytes of the bounded operational ledgers. Reported apart from the
/// content quota so bookkeeping can neither block content writes nor be mistaken
/// for library content.
async fn storage_ledger(fixture: &Fixture) -> i64 {
    let summary = dispatch(fixture, "kb.observe.summary", json!({"scope":"workspace"}))
        .await
        .unwrap();
    summary["storage"]["ledger_bytes"].as_i64().unwrap()
}

fn workspace_scope_id(fixture: &Fixture) -> String {
    let connection = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    connection
        .query_row(
            "SELECT scope_id FROM kb_scopes WHERE kind='workspace'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn set_storage_limit(fixture: &Fixture, bytes: i64) {
    let connection = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    let scope_id: String = connection
        .query_row(
            "SELECT scope_id FROM kb_scopes WHERE kind='workspace'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO kb_quota_limits(scope_id,bytes) VALUES(?1,?2)
             ON CONFLICT(scope_id) DO UPDATE SET bytes=excluded.bytes",
            rusqlite::params![scope_id, bytes],
        )
        .unwrap();
}

fn quota_total(fixture: &Fixture) -> i64 {
    let connection = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    let scope_id: String = connection
        .query_row(
            "SELECT scope_id FROM kb_scopes WHERE kind='workspace'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    connection
        .query_row(
            "SELECT bytes FROM kb_quota_totals WHERE scope_id=?1",
            [&scope_id],
            |row| row.get(0),
        )
        .unwrap()
}

fn export_audit_rows(fixture: &Fixture) -> Vec<(Option<String>, Value)> {
    let connection = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    let mut statement = connection
        .prepare(
            "SELECT operation_id,result_json FROM kb_audits
             WHERE action='kb.export' ORDER BY created_at,id",
        )
        .unwrap();
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    rows.into_iter()
        .map(|(operation, raw)| (operation, serde_json::from_str(&raw).unwrap()))
        .collect()
}

fn unzip(bytes: &[u8]) -> BTreeMap<String, Vec<u8>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut files = BTreeMap::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).unwrap();
        let name = entry.name().to_owned();
        let mut data = Vec::new();
        entry.read_to_end(&mut data).unwrap();
        files.insert(name, data);
    }
    files
}

fn lines(files: &BTreeMap<String, Vec<u8>>, name: &str) -> Vec<Value> {
    let bytes = files.get(name).unwrap_or_else(|| panic!("missing {name}"));
    if bytes.is_empty() {
        return Vec::new();
    }
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

async fn read_all_asset(
    fixture: &Fixture,
    export_id: Uuid,
    scope: &str,
    reference: &Value,
) -> Vec<u8> {
    {
        let mut offset = 0_u64;
        let mut bytes = Vec::new();
        loop {
            let page = dispatch(
                fixture,
                "kb.export.asset",
                json!({
                    "scope":scope,"export_id":export_id,"reference":reference,
                    "offset":offset,"limit":4096
                }),
            )
            .await
            .unwrap();
            bytes.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(page["data_base64"].as_str().unwrap())
                    .unwrap(),
            );
            if page["eof"].as_bool().unwrap() {
                break;
            }
            offset = page["next_offset"].as_u64().unwrap();
        }
        bytes
    }
}

#[tokio::test]
async fn kb_export_format_counts_stability_and_scope_isolation() {
    let fixture = fixture().await;
    let (_category, active_id, draft_id, evidence_id, relation_id) = seed_workspace(&fixture).await;

    let info = dispatch(&fixture, "system.info", json!({})).await.unwrap();
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "kb.export")
    );

    let (first_id, first) = export_ready(&fixture, "workspace").await;
    assert_eq!(first["format"], "kb-export-v1");
    assert_eq!(first["scope"], "workspace");
    assert_eq!(first["temporary"], true);
    assert_eq!(first["not_full_backup"], true);
    assert_eq!(first["sensitive"], true);
    let reference = first["archive"].clone();
    let bytes = read_all_asset(&fixture, first_id, "workspace", &reference).await;
    assert_eq!(
        format!("{:x}", Sha256::digest(&bytes)),
        reference["sha256"].as_str().unwrap()
    );
    {
        let connection = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
        let (audit, operation_id): (String, Option<String>) = connection
            .query_row(
                "SELECT result_json,operation_id FROM kb_audits WHERE action='kb.export'
                 ORDER BY created_at DESC,id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(operation_id, Some(first_id.to_string()));
        let audit: Value = serde_json::from_str(&audit).unwrap();
        assert_eq!(audit["outcome"], "ready");
        assert_eq!(audit["archive"], reference);
        assert_eq!(audit["temporary"], true);
    }
    let files = unzip(&bytes);
    assert_eq!(
        files.keys().cloned().collect::<Vec<_>>(),
        vec![
            "categories.jsonl",
            "evidence.jsonl",
            "items.jsonl",
            "manifest.json",
            "proposals.jsonl",
            "relations.jsonl",
            "revisions.jsonl",
            "tags.jsonl",
        ]
    );
    let manifest: Value = serde_json::from_slice(files.get("manifest.json").unwrap()).unwrap();
    assert_eq!(manifest["format"], "kb-export-v1");
    assert_eq!(manifest["schema_version"], DATABASE_SCHEMA_VERSION);
    assert_ne!(manifest["schema_version"], 6);
    assert_eq!(manifest["scope"], "workspace");
    assert_eq!(manifest["temporary"], true);
    assert_eq!(manifest["not_full_backup"], true);
    assert_eq!(manifest["sensitive"], true);
    assert_eq!(manifest["counts"]["items"], 2);
    assert_eq!(manifest["counts"]["evidence"], 1);
    assert_eq!(manifest["counts"]["relations"], 1);
    assert_eq!(manifest["counts"]["proposals"], 3);
    for name in [
        "categories.jsonl",
        "tags.jsonl",
        "items.jsonl",
        "evidence.jsonl",
        "relations.jsonl",
        "revisions.jsonl",
        "proposals.jsonl",
    ] {
        let data = files.get(name).unwrap();
        assert_eq!(manifest["files"][name]["bytes"], data.len());
        assert_eq!(
            manifest["files"][name]["sha256"],
            format!("{:x}", Sha256::digest(data))
        );
    }

    let categories = lines(&files, "categories.jsonl");
    assert_eq!(categories.len(), 1);
    assert_eq!(categories[0]["scope"], "workspace");
    assert_eq!(categories[0]["depth"], 1);
    assert!(categories[0]["updated_at"].is_string());

    let items = lines(&files, "items.jsonl");
    assert_eq!(items.len(), 2);
    let active = items
        .iter()
        .find(|item| item["id"] == active_id.to_string())
        .unwrap();
    assert_eq!(active["status"], "active");
    assert_eq!(active["title"], "Active \"quoted\" <tag> & 中文");
    assert!(
        active["body"]
            .as_str()
            .unwrap()
            .contains("line two \"quoted\"")
    );
    assert!(active["created_by"].is_string());
    assert_eq!(active["related_labels"], json!(["Alpha", "中文标签"]));
    assert_eq!(active["tags"], json!(["shared-tag"]));
    assert_eq!(active["tag_ids"].as_array().unwrap().len(), 1);
    let draft = items
        .iter()
        .find(|item| item["id"] == draft_id.to_string())
        .unwrap();
    assert_eq!(draft["status"], "draft");

    let evidence = lines(&files, "evidence.jsonl");
    assert_eq!(evidence.len(), 1);
    assert_eq!(evidence[0]["item_id"], active_id.to_string());
    assert_eq!(
        evidence[0]["relation_ids"],
        json!([relation_id.to_string()])
    );
    assert_eq!(evidence[0]["excerpt"], "evidence quote \"x\"\nsecond");

    let relations = lines(&files, "relations.jsonl");
    assert_eq!(relations.len(), 1);
    assert_eq!(relations[0]["from_item_id"], active_id.to_string());
    assert_eq!(
        relations[0]["evidence_ids"],
        json!([evidence_id.to_string()])
    );

    let revisions = lines(&files, "revisions.jsonl");
    assert!(!revisions.is_empty());
    assert!(
        revisions
            .iter()
            .all(|revision| revision["changed"].is_object())
    );

    let proposals = lines(&files, "proposals.jsonl");
    let statuses: Vec<_> = proposals
        .iter()
        .map(|proposal| proposal["status"].as_str().unwrap())
        .collect();
    assert!(statuses.contains(&"pending_review"));
    assert!(statuses.contains(&"approved"));
    assert!(statuses.contains(&"rejected"));
    let pending = proposals
        .iter()
        .find(|proposal| proposal["status"] == "pending_review")
        .unwrap();
    assert_eq!(
        pending["candidate"]["evidence"][0]["locator"],
        "candidate-evidence"
    );
    assert_eq!(
        pending["candidate"]["relations"][0]["to_item_id"],
        draft_id.to_string()
    );
    assert!(
        !pending["candidate"]["relation_endpoint_revisions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        proposals
            .iter()
            .all(|proposal| proposal["record_type"] == "proposal"
                && proposal["scope"] == "workspace"
                && proposal["candidate"].is_object())
    );

    // Source data is untouched by export, and a repeated export is byte-stable
    // for every JSONL entry (only manifest.exported_at may differ).
    let before = dispatch(
        &fixture,
        "kb.item.get",
        json!({"scope":"workspace","id":active_id}),
    )
    .await
    .unwrap();
    let (second_id, second) = export_ready(&fixture, "workspace").await;
    let second_bytes = read_all_asset(&fixture, second_id, "workspace", &second["archive"]).await;
    let second_files = unzip(&second_bytes);
    for name in [
        "categories.jsonl",
        "tags.jsonl",
        "items.jsonl",
        "evidence.jsonl",
        "relations.jsonl",
        "revisions.jsonl",
        "proposals.jsonl",
    ] {
        assert_eq!(
            files.get(name),
            second_files.get(name),
            "{name} changed between exports"
        );
    }
    let after = dispatch(
        &fixture,
        "kb.item.get",
        json!({"scope":"workspace","id":active_id}),
    )
    .await
    .unwrap();
    assert_eq!(before["item"]["revision"], after["item"]["revision"]);
    assert_eq!(before["item"]["title"], after["item"]["title"]);
    assert_eq!(before["item"]["body"], after["item"]["body"]);

    // Global scope is unavailable without a read Grant.
    assert_eq!(
        dispatch(&fixture, "kb.export.options", json!({"scope":"global"}))
            .await
            .unwrap_err()
            .data
            .unwrap()["code"],
        "kb_grant_denied"
    );
    dispatch(&fixture, "grant.grant", json!({"scopes":["read","write"]}))
        .await
        .unwrap();
    let global_category = dispatch(
        &fixture,
        "kb.category.create",
        json!({"scope":"global","name":"Global Root"}),
    )
    .await
    .unwrap()["category"]["id"]
        .clone();
    let global_item = dispatch(
        &fixture,
        "kb.item.create",
        json!({
            "scope":"global","category_id":id(&global_category),
            "title":"Global only title","body":"global","process":"p",
            "structure":"s","relation_summary":"r","status":"active"
        }),
    )
    .await
    .unwrap();
    let global_item_id = item_id(&global_item);
    let (_, global_status) = export_ready(&fixture, "global").await;
    let global_bytes = read_all_asset(
        &fixture,
        Uuid::parse_str(global_status["export_id"].as_str().unwrap()).unwrap(),
        "global",
        &global_status["archive"],
    )
    .await;
    let global_files = unzip(&global_bytes);
    let global_items = lines(&global_files, "items.jsonl");
    assert_eq!(global_items.len(), 1);
    assert_eq!(global_items[0]["id"], global_item_id.to_string());
    assert!(
        global_items
            .iter()
            .all(|item| item["title"] != "Active \"quoted\" <tag> & 中文")
    );
    assert!(
        items
            .iter()
            .all(|item| item["title"] != "Global only title")
    );

    let grants = dispatch(&fixture, "grant.list", json!({})).await.unwrap();
    let read_grant = grants["grants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|grant| grant["scope"] == "read")
        .unwrap()["grant_id"]
        .clone();
    dispatch(&fixture, "grant.revoke", json!({"grant_id":read_grant}))
        .await
        .unwrap();
    assert_eq!(
        dispatch(
            &fixture,
            "kb.export.status",
            json!({"scope":"global","export_id":global_status["export_id"]}),
        )
        .await
        .unwrap_err()
        .data
        .unwrap()["code"],
        "kb_grant_denied"
    );
    let options = dispatch(&fixture, "kb.export.options", json!({"scope":"workspace"}))
        .await
        .unwrap();
    assert_eq!(options["temporary"], true);
    assert_eq!(options["not_full_backup"], true);
    assert_eq!(options["sensitive"], true);
    assert!(options["max_archive_bytes"].as_u64().unwrap() > 0);
    assert_eq!(options["settings"]["ttl_seconds"], 3600);
    assert!(options["notice"].as_str().unwrap().contains("sensitive"));
}

#[tokio::test]
async fn kb_export_preserves_archived_flags() {
    let fixture = fixture().await;
    let category = dispatch(
        &fixture,
        "kb.category.create",
        json!({"scope":"workspace","name":"Archive export"}),
    )
    .await
    .unwrap();
    let category_id = &category["category"]["id"];
    let item = dispatch(
        &fixture,
        "kb.item.create",
        json!({"scope":"workspace","category_id":category_id,
            "title":"Exported draft","body":"Keep the original text","status":"draft"}),
    )
    .await
    .unwrap();
    let proposal = dispatch(
        &fixture,
        "kb.proposal.create",
        json!({"scope":"workspace","candidate":{"category_id":category_id,
            "title":"Exported proposal"},"reason":"Keep the review record"}),
    )
    .await
    .unwrap();
    let records = [
        ("items.jsonl", "kb.item.archive", &item["item"]),
        (
            "proposals.jsonl",
            "kb.proposal.archive",
            &proposal["proposal"],
        ),
    ];

    for archived in [false, true] {
        let (export_id, export) = export_ready(&fixture, "workspace").await;
        let bytes = read_all_asset(&fixture, export_id, "workspace", &export["archive"]).await;
        let files = unzip(&bytes);
        for (name, method, original) in records {
            let rows = lines(&files, name);
            assert_eq!(rows.len(), 1, "{name}");
            assert_eq!(rows[0]["id"], original["id"], "{name}");
            assert_eq!(rows[0]["status"], original["status"], "{name}");
            assert_eq!(rows[0]["archived"], archived, "{name}");
            if !archived {
                let result = dispatch(
                    &fixture,
                    method,
                    json!({"scope":"workspace","id":original["id"],
                        "expected_revision":original["revision"]}),
                )
                .await
                .unwrap();
                assert_eq!(result["archived"], true);
            }
        }
    }
}

#[tokio::test]
async fn kb_export_is_strict_binds_scope_subject_and_pages_assets() {
    let fixture = fixture().await;
    let category = dispatch(
        &fixture,
        "kb.category.create",
        json!({"scope":"workspace","name":"Strict Root"}),
    )
    .await
    .unwrap()["category"]["id"]
        .clone();
    let item = dispatch(
        &fixture,
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":id(&category),
            "title":"strict item","body":"strict body","process":"p",
            "structure":"s","relation_summary":"r","status":"active"
        }),
    )
    .await
    .unwrap();

    for body in [
        json!({"scope":"workspace","unknown":true}),
        json!({"scope":"global","unknown":true}),
    ] {
        assert_eq!(
            dispatch(&fixture, "kb.export.options", body)
                .await
                .unwrap_err()
                .code,
            -32602
        );
    }
    for body in [
        json!({"scope":"workspace","confirm":false}),
        json!({"scope":"workspace"}),
        json!({"scope":"workspace","confirm":true,"workspace_id":Uuid::new_v4()}),
        json!({"scope":"workspace","confirm":true,"operation_id":Uuid::nil()}),
        json!({"scope":"workspace","confirm":true,"operation_id":"not-a-uuid"}),
    ] {
        assert_eq!(
            dispatch(&fixture, "kb.export", body)
                .await
                .unwrap_err()
                .code,
            -32602
        );
    }
    assert_eq!(
        dispatch(
            &fixture,
            "kb.export.status",
            json!({"scope":"workspace","export_id":Uuid::nil()})
        )
        .await
        .unwrap_err()
        .code,
        -32602
    );
    assert_eq!(
        dispatch(
            &fixture,
            "kb.export.cancel",
            json!({"scope":"workspace","export_id":Uuid::nil()})
        )
        .await
        .unwrap_err()
        .code,
        -32602
    );

    // Every global RPC is denied before any state lookup.
    for (method, body) in [
        ("kb.export.options", json!({"scope":"global"})),
        (
            "kb.export",
            json!({"scope":"global","confirm":true,"operation_id":Uuid::new_v4()}),
        ),
        (
            "kb.export.status",
            json!({"scope":"global","export_id":Uuid::new_v4()}),
        ),
        (
            "kb.export.cancel",
            json!({"scope":"global","export_id":Uuid::new_v4()}),
        ),
        (
            "kb.export.asset",
            json!({
                "scope":"global","export_id":Uuid::new_v4(),
                "reference":{"sha256":"0".repeat(64),"bytes":1}
            }),
        ),
    ] {
        let error = dispatch(&fixture, method, body).await.unwrap_err();
        assert_eq!(
            error.data.as_ref().unwrap()["code"],
            "kb_grant_denied",
            "{method}"
        );
    }
    dispatch(&fixture, "grant.grant", json!({"scopes":["read","write"]}))
        .await
        .unwrap();

    let generated = dispatch(
        &fixture,
        "kb.export",
        json!({"scope":"workspace","confirm":true}),
    )
    .await
    .unwrap();
    let generated_id = id(&generated["export_id"]);
    assert_eq!(generated["operation_id"], generated_id.to_string());
    let generated_ready = wait_ready(&fixture, generated_id, "workspace").await;
    assert_eq!(generated_ready["state"], "ready");

    let operation = Uuid::new_v4();
    let admitted = dispatch(
        &fixture,
        "kb.export",
        json!({"scope":"workspace","confirm":true,"operation_id":operation}),
    )
    .await
    .unwrap();
    assert_eq!(admitted["export_id"], operation.to_string());
    assert_eq!(admitted["scope"], "workspace");
    let ready = wait_ready(&fixture, operation, "workspace").await;
    let reference = ready["archive"].clone();
    assert!(reference["bytes"].as_u64().unwrap() > 0);

    // Same operation/subject/scope reuses the finished result; another
    // subject or scope cannot borrow it.
    let repeated = dispatch(
        &fixture,
        "kb.export",
        json!({"scope":"workspace","confirm":true,"operation_id":operation}),
    )
    .await
    .unwrap();
    assert_eq!(repeated["state"], "ready");
    assert_eq!(repeated["archive"], reference);
    let second_client = fixture
        .core
        .handle(
            fixture.owner,
            "client.open",
            json!({"key":"kb-export-other-client"}),
        )
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let foreign = dispatch_as(
        &fixture,
        second_client,
        "kb.export",
        json!({"scope":"workspace","confirm":true,"operation_id":operation}),
    )
    .await
    .unwrap_err();
    assert_eq!(foreign.code, wire::CONFLICT);
    for (method, body) in [
        (
            "kb.export.status",
            json!({"scope":"workspace","export_id":operation}),
        ),
        (
            "kb.export.cancel",
            json!({"scope":"workspace","export_id":operation}),
        ),
        (
            "kb.export.asset",
            json!({
                "scope":"workspace","export_id":operation,
                "reference":ready["archive"]
            }),
        ),
    ] {
        assert_eq!(
            dispatch_as(&fixture, second_client, method, body)
                .await
                .unwrap_err()
                .code,
            wire::CONFLICT,
            "{method}"
        );
    }
    assert_eq!(
        dispatch(
            &fixture,
            "kb.export",
            json!({"scope":"global","confirm":true,"operation_id":operation}),
        )
        .await
        .unwrap_err()
        .code,
        wire::CONFLICT
    );
    for (method, body) in [
        (
            "kb.export.status",
            json!({"scope":"global","export_id":operation}),
        ),
        (
            "kb.export.cancel",
            json!({"scope":"global","export_id":operation}),
        ),
        (
            "kb.export.asset",
            json!({
                "scope":"global","export_id":operation,"reference":reference
            }),
        ),
    ] {
        assert_eq!(
            dispatch(&fixture, method, body).await.unwrap_err().code,
            wire::CONFLICT,
            "{method}"
        );
    }

    // Asset pages are reference-bound and bounded.
    let full = read_all_asset(&fixture, operation, "workspace", &reference).await;
    let first = dispatch(
        &fixture,
        "kb.export.asset",
        json!({
            "scope":"workspace","export_id":operation,"reference":reference,
            "offset":0,"limit":1
        }),
    )
    .await
    .unwrap();
    assert_eq!(first["bytes"], full.len());
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(first["data_base64"].as_str().unwrap())
            .unwrap(),
        full[..1]
    );
    assert_eq!(first["next_offset"], 1);
    assert_eq!(first["eof"], false);
    let tail_offset = full.len() as u64 - 2;
    let tail = dispatch(
        &fixture,
        "kb.export.asset",
        json!({
            "scope":"workspace","export_id":operation,"reference":reference,
            "offset":tail_offset,"limit":2
        }),
    )
    .await
    .unwrap();
    assert_eq!(tail["eof"], true);
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(tail["data_base64"].as_str().unwrap())
            .unwrap(),
        full[full.len() - 2..]
    );
    let mut wrong_reference = reference.clone();
    wrong_reference["sha256"] = json!("0".repeat(64));
    assert_eq!(
        dispatch(
            &fixture,
            "kb.export.asset",
            json!({
                "scope":"workspace","export_id":operation,"reference":wrong_reference
            }),
        )
        .await
        .unwrap_err()
        .code,
        wire::CONFLICT
    );
    for body in [
        json!({
            "scope":"workspace","export_id":operation,"reference":reference,
            "limit":0
        }),
        json!({
            "scope":"workspace","export_id":operation,"reference":reference,
            "limit":65537
        }),
        json!({
            "scope":"workspace","export_id":operation,
            "reference":{"sha256":reference["sha256"],"bytes":reference["bytes"],"extra":1}
        }),
        json!({
            "scope":"workspace","export_id":operation,
            "reference":{"sha256":"ZZ","bytes":1}
        }),
    ] {
        assert_eq!(
            dispatch(&fixture, "kb.export.asset", body)
                .await
                .unwrap_err()
                .code,
            -32602
        );
    }

    let cancelled = dispatch(
        &fixture,
        "kb.export.cancel",
        json!({"scope":"workspace","export_id":operation}),
    )
    .await
    .unwrap();
    assert_eq!(cancelled["effective"], false);
    assert_eq!(cancelled["cancellation_requested"], false);
    assert_eq!(cancelled["temporary"], true);
    assert!(matches!(
        cancelled["state"].as_str(),
        Some("ready" | "finishing")
    ));

    // Exporting is read-only for the source KB.
    let after = dispatch(
        &fixture,
        "kb.item.get",
        json!({"scope":"workspace","id":item["item"]["id"].as_str().unwrap()}),
    )
    .await
    .unwrap();
    assert_eq!(after["item"]["revision"], 1);
    assert_eq!(after["item"]["body"], "strict body");
}

#[tokio::test]
async fn kb_export_empty_library_ttl_mode_and_expiry_are_honest() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = fixture_with(ExportSettings {
        ttl_seconds: 1,
        ..ExportSettings::default()
    })
    .await;
    let (export_id, ready) = export_ready(&fixture, "workspace").await;
    assert_eq!(ready["counts"]["items"], 0);
    assert_eq!(ready["counts"]["proposals"], 0);
    let bytes = read_all_asset(&fixture, export_id, "workspace", &ready["archive"]).await;
    let files = unzip(&bytes);
    let manifest: Value = serde_json::from_slice(files.get("manifest.json").unwrap()).unwrap();
    assert_eq!(manifest["counts"]["items"], 0);
    assert_eq!(manifest["counts"]["evidence"], 0);
    for name in [
        "categories.jsonl",
        "tags.jsonl",
        "items.jsonl",
        "evidence.jsonl",
        "relations.jsonl",
        "revisions.jsonl",
        "proposals.jsonl",
    ] {
        assert!(files.get(name).unwrap().is_empty(), "{name}");
        assert_eq!(
            manifest["files"][name]["sha256"],
            format!("{:x}", Sha256::digest([]))
        );
    }
    let export_dir = fixture.data.join("exports");
    assert_eq!(
        std::fs::metadata(&export_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let archive_path = export_dir.join(format!("{export_id}.zip"));
    assert_eq!(
        std::fs::metadata(&archive_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&archive_path).unwrap().len() as u64,
        ready["archive"]["bytes"].as_u64().unwrap()
    );

    tokio::time::sleep(std::time::Duration::from_millis(1_250)).await;
    let expired = dispatch(
        &fixture,
        "kb.export.status",
        json!({"scope":"workspace","export_id":export_id}),
    )
    .await
    .unwrap();
    assert_eq!(expired["state"], "expired");
    assert!(expired.get("archive").is_none());
    let denied = dispatch(
        &fixture,
        "kb.export.asset",
        json!({
            "scope":"workspace","export_id":export_id,"reference":ready["archive"]
        }),
    )
    .await
    .unwrap_err();
    assert_eq!(denied.code, wire::NOT_FOUND);
    assert_eq!(
        dispatch(
            &fixture,
            "kb.export.status",
            json!({"scope":"workspace","export_id":Uuid::new_v4()}),
        )
        .await
        .unwrap()["state"],
        "expired"
    );
}

#[tokio::test]
async fn kb_export_tampered_json_fails_closed_without_ready_artifact() {
    use rusqlite::Connection;

    for (label, sql) in [
        (
            "candidate_json",
            "UPDATE kb_change_proposals SET candidate_json='{' WHERE id=?1",
        ),
        (
            "changed_json",
            "UPDATE kb_revisions SET changed_json='{' WHERE id=?1",
        ),
        (
            "result_json",
            "UPDATE kb_change_proposals SET result_json='{' WHERE id=?1",
        ),
        (
            "error_json",
            "UPDATE kb_change_proposals SET error_json='{' WHERE id=?1",
        ),
    ] {
        let fixture = fixture().await;
        let (_category, _active, _draft, _evidence, _relation) = seed_workspace(&fixture).await;
        let connection = Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
        let target: String = match label {
            "candidate_json" => connection
                .query_row(
                    "SELECT id FROM kb_change_proposals WHERE status='pending_review' LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap(),
            "changed_json" => connection
                .query_row("SELECT id FROM kb_revisions LIMIT 1", [], |row| row.get(0))
                .unwrap(),
            "result_json" => connection
                .query_row(
                    "SELECT id FROM kb_change_proposals WHERE status='approved' LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap(),
            "error_json" => connection
                .query_row(
                    "SELECT id FROM kb_change_proposals WHERE status='rejected' LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap(),
            _ => unreachable!(),
        };
        connection.execute(sql, [&target]).unwrap();
        drop(connection);

        let operation = Uuid::new_v4();
        let admitted = dispatch(
            &fixture,
            "kb.export",
            json!({"scope":"workspace","confirm":true,"operation_id":operation}),
        )
        .await
        .unwrap();
        assert_eq!(admitted["state"], "building", "{label}");
        let mut failed = None;
        for _ in 0..400 {
            let status = dispatch(
                &fixture,
                "kb.export.status",
                json!({"scope":"workspace","export_id":operation}),
            )
            .await
            .unwrap();
            match status["state"].as_str() {
                Some("failed") => {
                    failed = Some(status);
                    break;
                }
                Some("ready") => panic!("{label}: corrupt JSON produced a ready export"),
                Some("cancelled" | "timed_out" | "expired") => {
                    panic!("{label}: unexpected terminal state {status}")
                }
                _ => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
            }
        }
        let failed = failed.unwrap_or_else(|| panic!("{label}: export did not fail"));
        assert!(failed.get("archive").is_none(), "{label}");
        assert!(
            failed.get("filename").is_none(),
            "{label}: no product on failure"
        );

        let connection = Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
        let (outcome, code): (String, String) = connection
            .query_row(
                "SELECT result_json, result_json FROM kb_audits
                 WHERE action='kb.export' ORDER BY created_at DESC,id DESC LIMIT 1",
                [],
                |row| {
                    let text: String = row.get(0)?;
                    let value: Value = serde_json::from_str(&text).unwrap();
                    Ok((
                        value["outcome"].as_str().unwrap().to_owned(),
                        value["code"].as_str().unwrap_or("").to_owned(),
                    ))
                },
            )
            .unwrap();
        assert_eq!(outcome, "failed", "{label}");
        assert_eq!(code, "kb_export_failed", "{label}");
    }
}

#[tokio::test]
async fn kb_export_wiring_converges_when_exports_are_configured_first() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let core = Core::new(Storage::open(&data, &workspace).unwrap(), 4);
    core.configure_exports(data.clone(), ExportSettings::default())
        .await
        .unwrap();
    core.configure_kb(
        workspace,
        progressive_agent::kb::KbLimits::default(),
        vec![data],
    )
    .unwrap();
    core.initialized();
    let owner = Uuid::new_v4();
    let client = core
        .handle(owner, "client.open", json!({"key":"kb-export-reverse"}))
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let dispatch = |method: &'static str, params: Value| {
        let core = core.clone();
        async move {
            let forwarded = core
                .handle(
                    owner,
                    "rpc.dispatch",
                    json!({
                        "client_ref":client,
                        "request":wire::request("kb-export-reverse", method, params),
                    }),
                )
                .await?;
            let response = forwarded["response"].clone();
            if let Some(error) = response.get("error") {
                return Err(serde_json::from_value(error.clone()).unwrap());
            }
            Ok::<Value, RpcError>(response["result"].clone())
        }
    };
    let info = dispatch("system.info", json!({})).await.unwrap();
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "kb.export")
    );
    let options = dispatch("kb.export.options", json!({"scope":"workspace"}))
        .await
        .unwrap();
    assert_eq!(options["scope"], "workspace");
}

#[tokio::test]
async fn kb_export_stays_available_when_scope_is_over_quota() {
    let fixture = fixture().await;
    let (category, _active, _draft, _evidence, _relation) = seed_workspace(&fixture).await;
    let draft_item = |title: &str| {
        json!({
            "scope":"workspace","category_id":category,
            "title":title,"body":"over quota body","process":"p",
            "structure":"s","relation_summary":"r","status":"draft"
        })
    };

    let (used, default_limit) = storage_usage(&fixture).await;
    assert_eq!(default_limit, 100 * 1024 * 1024);
    assert!(used > 0 && used < default_limit);

    // A lowered cap (or an older build) leaves the scope over budget without
    // dropping rows: the documented over-limit state that still allows reading
    // and necessary repair/export work.
    let over_limit = used - 1;
    set_storage_limit(&fixture, over_limit);
    assert_eq!(storage_usage(&fixture).await, (used, over_limit));

    let rejected = dispatch(
        &fixture,
        "kb.item.create",
        draft_item("blocked while over quota"),
    )
    .await
    .unwrap_err();
    assert_eq!(
        rejected.data.unwrap()["code"],
        "kb_storage_quota_exceeded",
        "content writes must still be checked against the quota"
    );

    // The offline inventory export must still complete and keep its artifact.
    let (export_id, ready) = export_ready(&fixture, "workspace").await;
    assert_eq!(ready["state"], "ready");
    assert_eq!(ready["scope"], "workspace");
    assert_eq!(ready["counts"]["items"], 2);
    let reference = ready["archive"].clone();
    let bytes = read_all_asset(&fixture, export_id, "workspace", &reference).await;
    assert_eq!(
        format!("{:x}", Sha256::digest(&bytes)),
        reference["sha256"].as_str().unwrap()
    );
    let archive_path = fixture
        .data
        .join("exports")
        .join(format!("{export_id}.zip"));
    assert!(
        archive_path.is_file(),
        "a successful over-quota export must not delete its ZIP"
    );
    assert_eq!(
        std::fs::metadata(&archive_path).unwrap().len(),
        reference["bytes"].as_u64().unwrap()
    );
    let files = unzip(&bytes);
    assert_eq!(lines(&files, "items.jsonl").len(), 2);
    let manifest: Value = serde_json::from_slice(files.get("manifest.json").unwrap()).unwrap();
    assert_eq!(manifest["counts"]["items"], 2);
    assert_eq!(manifest["counts"]["proposals"], 3);

    // The export stays auditable, but the audit row is bounded ledger
    // bookkeeping, not content: it must not consume the content quota.
    let audits = export_audit_rows(&fixture);
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].0, Some(export_id.to_string()));
    assert_eq!(audits[0].1["outcome"], "ready");
    assert_eq!(audits[0].1["archive"], reference);
    assert_eq!(audits[0].1["temporary"], true);

    let (after, after_limit) = storage_usage(&fixture).await;
    let ledger = storage_ledger(&fixture).await;
    assert_eq!(after_limit, over_limit);
    assert_eq!(
        after, used,
        "the export audit is ledger bookkeeping, not content"
    );
    assert!(
        ledger > 0,
        "the audit must still be recorded and attributed to the scope"
    );
    assert_eq!(
        quota_total(&fixture),
        after + ledger,
        "the raw total keeps content and ledger apart"
    );
    assert!(after > after_limit);
    // The ledger exemption must not reset usage or raise the configured limit.
    let still_rejected = dispatch(&fixture, "kb.item.create", draft_item("still blocked"))
        .await
        .unwrap_err();
    assert_eq!(
        still_rejected.data.unwrap()["code"],
        "kb_storage_quota_exceeded"
    );
    assert_eq!(storage_usage(&fixture).await, (after, over_limit));

    // Normal admission is unchanged once the operator raises the limit again.
    let restored = after + 1024 * 1024;
    set_storage_limit(&fixture, restored);
    dispatch(
        &fixture,
        "kb.item.create",
        draft_item("fits after recovery"),
    )
    .await
    .unwrap();
    let (normal, normal_limit) = storage_usage(&fixture).await;
    assert_eq!(normal_limit, restored);
    assert!(normal > after);
    let (second_id, second) = export_ready(&fixture, "workspace").await;
    assert_eq!(second["state"], "ready");
    assert_eq!(second["counts"]["items"], 3);
    let second_files =
        unzip(&read_all_asset(&fixture, second_id, "workspace", &second["archive"]).await);
    assert_eq!(lines(&second_files, "items.jsonl").len(), 3);
    let audits = export_audit_rows(&fixture);
    assert_eq!(audits.len(), 2);
    assert!(
        audits
            .iter()
            .any(|(operation, _)| operation.as_deref() == Some(second_id.to_string().as_str()))
    );
}

#[tokio::test]
async fn kb_export_failure_audit_survives_over_quota() {
    let fixture = fixture().await;
    let (_category, _active, _draft, _evidence, _relation) = seed_workspace(&fixture).await;

    let (used, _) = storage_usage(&fixture).await;
    set_storage_limit(&fixture, used - 1);

    // Force the build to fail after the scope is already over budget.
    let connection = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    connection
        .execute(
            "UPDATE kb_revisions SET changed_json='{' WHERE id=(SELECT id FROM kb_revisions LIMIT 1)",
            [],
        )
        .unwrap();
    drop(connection);

    let operation = Uuid::new_v4();
    dispatch(
        &fixture,
        "kb.export",
        json!({"scope":"workspace","confirm":true,"operation_id":operation}),
    )
    .await
    .unwrap();
    let mut failed = None;
    for _ in 0..400 {
        let status = dispatch(
            &fixture,
            "kb.export.status",
            json!({"scope":"workspace","export_id":operation}),
        )
        .await
        .unwrap();
        match status["state"].as_str() {
            Some("failed") => {
                failed = Some(status);
                break;
            }
            Some("ready" | "cancelled" | "timed_out" | "expired") => {
                panic!("unexpected export state {status}")
            }
            _ => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
        }
    }
    let failed = failed.expect("failed export did not reach a terminal state");
    assert!(failed.get("archive").is_none());

    // The failure audit must be recorded instead of being masked by the quota
    // error. It is bounded ledger bookkeeping, so it leaves content usage (and
    // the over-limit state) untouched.
    let audits = export_audit_rows(&fixture);
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].0, Some(operation.to_string()));
    assert_eq!(audits[0].1["outcome"], "failed");
    assert_eq!(audits[0].1["code"], "kb_export_failed");
    let (after, after_limit) = storage_usage(&fixture).await;
    let ledger = storage_ledger(&fixture).await;
    assert_eq!(after_limit, used - 1);
    // The test itself shortens one revision payload to force the failure, so
    // content usage may shrink; it must never grow because of the audit.
    assert!(
        after <= used,
        "the failure audit must not consume content quota: {after} > {used}"
    );
    assert!(ledger > 0, "the failure audit must still be recorded");
    assert_eq!(quota_total(&fixture), after + ledger);
}

/// A long-lived library can carry bookkeeping older than any retention bound.
/// Export must stay available at the content limit, and the append it makes must
/// itself prune that backlog instead of adding to it.
#[tokio::test]
async fn kb_export_prunes_an_oversized_audit_backlog_and_still_succeeds() {
    let fixture = fixture().await;
    let (_category, _active, _draft, _evidence, _relation) = seed_workspace(&fixture).await;
    let scope_id = workspace_scope_id(&fixture);
    let (used, default_limit) = storage_usage(&fixture).await;
    assert!(used > 0 && used < default_limit);

    // Seed 2048 audits, twice the retention bound, as "old" rows.
    let connection = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    for index in 0..2048 {
        connection
            .execute(
                "INSERT INTO kb_audits(id,operation_id,scope_id,item_id,action,actor,result_json,digest,created_at)
                 VALUES(?1,NULL,?2,NULL,'item.create','actor','{}','digest',?3)",
                rusqlite::params![
                    format!("backlog-{index:05}"),
                    scope_id,
                    format!("2019-01-01T00:{:02}:{:02}.000Z", index / 60, index % 60)
                ],
            )
            .unwrap();
    }
    connection.execute_batch("COMMIT").unwrap();

    // The backlog is ledger only: content usage is unchanged, and the charged
    // total exposes it separately.
    let (content, _) = storage_usage(&fixture).await;
    assert_eq!(content, used, "backlog audits must not be content");
    let backlog_ledger = storage_ledger(&fixture).await;
    assert!(backlog_ledger > 0);
    assert_eq!(quota_total(&fixture), content + backlog_ledger);

    // Put the scope over its content limit and export anyway.
    set_storage_limit(&fixture, used - 1);
    let (export_id, ready) = export_ready(&fixture, "workspace").await;
    assert_eq!(ready["state"], "ready");
    let reference = ready["archive"].clone();
    let bytes = read_all_asset(&fixture, export_id, "workspace", &reference).await;
    assert_eq!(
        format!("{:x}", Sha256::digest(&bytes)),
        reference["sha256"].as_str().unwrap()
    );

    // The export audit is the newest row and the append pruned the backlog to
    // the documented retention bound, dropping the oldest rows first.
    let audits = export_audit_rows(&fixture);
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].0, Some(export_id.to_string()));
    let connection = rusqlite::Connection::open(fixture.data.join("storage.sqlite3")).unwrap();
    let retained: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM kb_audits WHERE scope_id=?1",
            [&scope_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(retained, 1024, "the audit backlog is bounded on append");
    let oldest: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM kb_audits WHERE id='backlog-00000'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(oldest, 0);
    let newest_backlog: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM kb_audits WHERE id='backlog-02047'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(newest_backlog, 1, "recent audits are kept");
    drop(connection);

    // The export neither consumed content nor lifted the over-limit state; the
    // pruned ledger is at or below the backlog it replaced.
    let (after, after_limit) = storage_usage(&fixture).await;
    assert_eq!(after, used);
    assert_eq!(after_limit, used - 1);
    let pruned_ledger = storage_ledger(&fixture).await;
    assert!(pruned_ledger > 0);
    assert!(pruned_ledger <= backlog_ledger);
    assert_eq!(quota_total(&fixture), after + pruned_ledger);
}
