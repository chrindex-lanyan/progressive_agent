#![cfg(target_os = "linux")]
//! Real Core RPC vertical slice for proposal evidence candidates.

use progressive_agent::core::Core;
use progressive_agent::storage::Storage;
use progressive_agent::wire::{self, RpcError};
use serde_json::{Value, json};
use uuid::Uuid;

async fn dispatch(
    core: &Core,
    instance: Uuid,
    client_ref: Uuid,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let forwarded = core
        .handle(
            instance,
            "rpc.dispatch",
            json!({
                "client_ref": client_ref,
                "request": wire::request("kb-evidence-vertical", method, params),
            }),
        )
        .await?;
    let response = forwarded["response"].clone();
    if let Some(error) = response.get("error") {
        return Err(serde_json::from_value(error.clone()).unwrap());
    }
    Ok(response["result"].clone())
}

fn evidence_id(value: &Value) -> Uuid {
    value["evidence"]["id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn proposal_evidence_candidate_applies_once_through_real_core_rpc() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    let core = Core::new(storage, 4);
    core.configure_kb(
        workspace,
        progressive_agent::kb::KbLimits::default(),
        vec![data],
    )
    .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let client = core
        .handle(
            instance,
            "client.open",
            json!({"key":"kb-evidence-vertical"}),
        )
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();

    let info = dispatch(&core, instance, client, "system.info", json!({}))
        .await
        .unwrap();
    let capabilities = info["capabilities"].as_array().unwrap();
    assert!(capabilities.iter().any(|value| value == "kb.proposals"));
    assert!(
        capabilities
            .iter()
            .all(|value| value != "kb.proposal.evidence")
    );

    let category = dispatch(
        &core,
        instance,
        client,
        "kb.category.create",
        json!({"scope":"workspace","name":"Evidence vertical root"}),
    )
    .await
    .unwrap()["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let item = dispatch(
        &core,
        instance,
        client,
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"vertical evidence",
            "body":"body","process":"p","structure":"s","relation_summary":"r",
            "status":"active"
        }),
    )
    .await
    .unwrap();
    let item_id = item["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let first = dispatch(
        &core,
        instance,
        client,
        "kb.evidence.add",
        json!({
            "scope":"workspace","item_id":item_id,"kind":"file",
            "locator":"docs/vertical-a.md","excerpt":"a",
            "captured_at":"2026-07-01T00:00:00Z"
        }),
    )
    .await
    .unwrap();
    let first_id = evidence_id(&first);
    let second = dispatch(
        &core,
        instance,
        client,
        "kb.evidence.add",
        json!({
            "scope":"workspace","item_id":item_id,"kind":"manual",
            "locator":"note/vertical-b","excerpt":"b",
            "captured_at":"2026-07-02T00:00:00Z"
        }),
    )
    .await
    .unwrap();
    let second_id = evidence_id(&second);
    let before = dispatch(
        &core,
        instance,
        client,
        "kb.item.get",
        json!({"scope":"workspace","id":item_id}),
    )
    .await
    .unwrap();
    let base = before["item"]["revision"].as_u64().unwrap();
    let first_created_at = before["item"]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|evidence| evidence["id"] == json!(first_id))
        .unwrap()["created_at"]
        .clone();

    let created = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item_id,"base_revision":base,
            "candidate":{
                "title":"vertical evidence reviewed",
                "evidence":[
                    {"id":first_id,"kind":"url","locator":"https://example.invalid/vertical-a","excerpt":"a2"},
                    {"kind":"session","locator":"session/vertical-new","excerpt":"new"}
                ]
            },
            "reason":"vertical evidence"
        }),
    )
    .await
    .unwrap();
    let proposal_id = created["proposal"]["id"].as_str().unwrap().to_owned();
    let approved = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    )
    .await
    .unwrap();
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["proposal"]["revision"], 2);
    assert_eq!(approved["item"]["revision"], base + 1);
    assert_eq!(approved["item"]["title"], "vertical evidence reviewed");
    assert_eq!(approved["item"]["evidence"].as_array().unwrap().len(), 2);
    let first_after = approved["item"]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|evidence| evidence["id"] == json!(first_id))
        .unwrap();
    assert_eq!(first_after["kind"], "url");
    assert_eq!(first_after["created_at"], first_created_at);
    assert!(
        approved["item"]["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .all(|evidence| evidence["id"] != json!(second_id))
    );
    let new_id = approved["item"]["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .find(|evidence| evidence["id"] != json!(first_id) && evidence["id"] != json!(second_id))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let repeated = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    )
    .await
    .unwrap();
    assert_eq!(repeated["item"]["revision"], base + 1);
    assert!(
        repeated["item"]["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .any(|evidence| evidence["id"] == json!(new_id))
    );
    let summary = dispatch(
        &core,
        instance,
        client,
        "kb.observe.summary",
        json!({"scope":"workspace"}),
    )
    .await
    .unwrap();
    assert_eq!(
        summary["proposal_candidate_fields"],
        json!(["evidence", "relations"])
    );
    assert_eq!(summary["counts"]["evidence"], 2);
}

#[tokio::test]
async fn proposal_relation_candidate_applies_once_through_real_core_rpc() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    let core = Core::new(storage, 4);
    core.configure_kb(
        workspace,
        progressive_agent::kb::KbLimits::default(),
        vec![data],
    )
    .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let client = core
        .handle(
            instance,
            "client.open",
            json!({"key":"kb-relation-vertical"}),
        )
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let info = dispatch(&core, instance, client, "system.info", json!({}))
        .await
        .unwrap();
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .all(|value| value != "kb.proposal.relations")
    );
    let category = dispatch(
        &core,
        instance,
        client,
        "kb.category.create",
        json!({"scope":"workspace","name":"Relation vertical root"}),
    )
    .await
    .unwrap()["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let mut items = Vec::new();
    for title in ["A", "B", "C", "E"] {
        let item = dispatch(
            &core,
            instance,
            client,
            "kb.item.create",
            json!({
                "scope":"workspace","category_id":category,"title":title,
                "body":"body","process":"p","structure":"s","relation_summary":"r",
                "status":"active"
            }),
        )
        .await
        .unwrap();
        items.push(
            item["item"]["id"]
                .as_str()
                .unwrap()
                .parse::<Uuid>()
                .unwrap(),
        );
    }
    let (a, b, c, e) = (items[0], items[1], items[2], items[3]);
    let ab = dispatch(
        &core,
        instance,
        client,
        "kb.relation.create",
        json!({
            "scope":"workspace","from_item_id":a,"to_item_id":b,
            "relation_type":"association","direction":"forward",
            "process_note":"ab p","structure_note":"ab s","confidence":0.5
        }),
    )
    .await
    .unwrap();
    let ab_id = ab["relation"]["id"].as_str().unwrap().to_owned();
    let ab_created_at = ab["relation"]["created_at"].clone();
    let incoming = dispatch(
        &core,
        instance,
        client,
        "kb.relation.create",
        json!({
            "scope":"workspace","from_item_id":e,"to_item_id":a,
            "relation_type":"association","process_note":"in p","structure_note":"in s"
        }),
    )
    .await
    .unwrap();
    let incoming_id = incoming["relation"]["id"].as_str().unwrap().to_owned();
    let base = dispatch(
        &core,
        instance,
        client,
        "kb.item.get",
        json!({"scope":"workspace","id":a}),
    )
    .await
    .unwrap()["item"]["revision"]
        .as_u64()
        .unwrap();
    let b_revision = dispatch(
        &core,
        instance,
        client,
        "kb.item.get",
        json!({"scope":"workspace","id":b}),
    )
    .await
    .unwrap()["item"]["revision"]
        .as_u64()
        .unwrap();
    let c_revision = dispatch(
        &core,
        instance,
        client,
        "kb.item.get",
        json!({"scope":"workspace","id":c}),
    )
    .await
    .unwrap()["item"]["revision"]
        .as_u64()
        .unwrap();
    let e_revision = dispatch(
        &core,
        instance,
        client,
        "kb.item.get",
        json!({"scope":"workspace","id":e}),
    )
    .await
    .unwrap()["item"]["revision"]
        .as_u64()
        .unwrap();
    let created = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":a,"base_revision":base,
            "candidate":{
                "relations":[
                    {"id":ab_id,"to_item_id":b,"relation_type":"association",
                     "direction":"forward","process_note":"ab changed","structure_note":"ab s",
                     "confidence":0.6},
                    {"to_item_id":c,"relation_type":"association","direction":"forward",
                     "process_note":"new p","structure_note":"new s","confidence":0.7}
                ],
                "relation_endpoint_revisions":[
                    {"item_id":b,"revision":b_revision},
                    {"item_id":c,"revision":c_revision}
                ]
            },
            "reason":"vertical relations"
        }),
    )
    .await
    .unwrap();
    let proposal_id = created["proposal"]["id"].as_str().unwrap().to_owned();
    let approved = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    )
    .await
    .unwrap();
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["item"]["revision"], base + 1);
    let outgoing = approved["item"]["relations"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|relation| relation["from_item_id"] == json!(a))
        .collect::<Vec<_>>();
    assert_eq!(outgoing.len(), 2);
    let ab_after = outgoing
        .iter()
        .find(|relation| relation["id"] == json!(ab_id))
        .unwrap();
    assert_eq!(ab_after["process_note"], "ab changed");
    assert_eq!(ab_after["created_at"], ab_created_at);
    let new_relation_id = outgoing
        .iter()
        .find(|relation| relation["to_item_id"] == json!(c))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        approved["item"]["relations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|relation| relation["id"] == json!(incoming_id))
    );
    let b_after = dispatch(
        &core,
        instance,
        client,
        "kb.item.get",
        json!({"scope":"workspace","id":b}),
    )
    .await
    .unwrap();
    assert_eq!(b_after["item"]["revision"], b_revision + 1);
    let c_after = dispatch(
        &core,
        instance,
        client,
        "kb.item.get",
        json!({"scope":"workspace","id":c}),
    )
    .await
    .unwrap();
    assert_eq!(c_after["item"]["revision"], c_revision + 1);
    let e_after = dispatch(
        &core,
        instance,
        client,
        "kb.item.get",
        json!({"scope":"workspace","id":e}),
    )
    .await
    .unwrap();
    assert_eq!(e_after["item"]["revision"], e_revision);
    let repeated = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":2}),
    )
    .await
    .unwrap();
    assert_eq!(repeated["item"]["revision"], base + 1);
    assert!(
        repeated["item"]["relations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|relation| relation["id"] == json!(new_relation_id))
    );
    let summary = dispatch(
        &core,
        instance,
        client,
        "kb.observe.summary",
        json!({"scope":"workspace"}),
    )
    .await
    .unwrap();
    assert_eq!(summary["counts"]["relations"], 3);
}

#[tokio::test]
async fn relation_incidents_capability_is_system_info_only_and_pages_real_core() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    let core = Core::new(storage, 4);
    core.configure_kb(
        workspace,
        progressive_agent::kb::KbLimits::default(),
        vec![data],
    )
    .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let client = core
        .handle(
            instance,
            "client.open",
            json!({"key":"kb-relation-incidents-vertical"}),
        )
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();

    let info = dispatch(&core, instance, client, "system.info", json!({}))
        .await
        .unwrap();
    let capabilities = info["capabilities"].as_array().unwrap();
    assert!(
        capabilities
            .iter()
            .any(|value| value == "kb.relation.incidents")
    );
    assert!(capabilities.iter().any(|value| value == "kb.relations"));

    let summary = dispatch(
        &core,
        instance,
        client,
        "kb.observe.summary",
        json!({"scope":"workspace"}),
    )
    .await
    .unwrap();
    let summary_capabilities = summary["capabilities"].as_array().unwrap();
    assert!(
        summary_capabilities
            .iter()
            .any(|value| value == "kb.relations")
    );
    assert!(
        !summary_capabilities
            .iter()
            .any(|value| value == "kb.relation.incidents"),
        "the new capability is system.info-only; the base KB group stays unchanged"
    );

    let category = dispatch(
        &core,
        instance,
        client,
        "kb.category.create",
        json!({"scope":"workspace","name":"Incident pager vertical root"}),
    )
    .await
    .unwrap()["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let selected = dispatch(
        &core,
        instance,
        client,
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"incident pager selected",
            "body":"body","process":"p","structure":"s","relation_summary":"r",
            "status":"active"
        }),
    )
    .await
    .unwrap()["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let other = dispatch(
        &core,
        instance,
        client,
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"incident pager draft",
            "body":"body","process":"p","structure":"s","relation_summary":"r",
            "status":"draft"
        }),
    )
    .await
    .unwrap()["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    dispatch(
        &core,
        instance,
        client,
        "kb.relation.create",
        json!({
            "scope":"workspace","from_item_id":selected,"to_item_id":other,
            "relation_type":"association",
            "process_note":"vertical p","structure_note":"vertical s"
        }),
    )
    .await
    .unwrap();

    let page = dispatch(
        &core,
        instance,
        client,
        "kb.relation.incidents",
        json!({"scope":"workspace","item_id":selected}),
    )
    .await
    .unwrap();
    assert_eq!(page["scope"], "workspace");
    assert_eq!(page["item_id"], json!(selected));
    assert_eq!(page["offset"], 0);
    assert_eq!(page["limit"], 50);
    assert_eq!(page["total"], 1);
    assert_eq!(page["relations"].as_array().unwrap().len(), 1);
    assert_eq!(page["relations"][0]["to_item_id"], json!(other));

    let beyond = dispatch(
        &core,
        instance,
        client,
        "kb.relation.incidents",
        json!({"scope":"workspace","item_id":selected,"offset":1,"limit":100}),
    )
    .await
    .unwrap();
    assert_eq!(beyond["total"], 1);
    assert!(beyond["relations"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn audit_list_capability_is_system_info_only_and_pages_real_core() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    let core = Core::new(storage, 4);
    core.configure_kb(
        workspace,
        progressive_agent::kb::KbLimits::default(),
        vec![data],
    )
    .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let client = core
        .handle(
            instance,
            "client.open",
            json!({"key":"kb-audit-list-vertical"}),
        )
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();

    let info = dispatch(&core, instance, client, "system.info", json!({}))
        .await
        .unwrap();
    let capabilities = info["capabilities"].as_array().unwrap();
    assert!(
        capabilities.iter().any(|value| value == "kb.audit.list"),
        "a configured KB service must advertise kb.audit.list in system.info"
    );
    assert!(capabilities.iter().any(|value| value == "kb.relations"));

    let summary = dispatch(
        &core,
        instance,
        client,
        "kb.observe.summary",
        json!({"scope":"workspace"}),
    )
    .await
    .unwrap();
    let summary_capabilities = summary["capabilities"].as_array().unwrap();
    assert_eq!(
        summary_capabilities.len(),
        13,
        "the base KB feature groups must remain unchanged"
    );
    assert!(
        !summary_capabilities
            .iter()
            .any(|value| value == "kb.audit.list"),
        "kb.audit.list must stay a system.info-only capability"
    );

    let category = dispatch(
        &core,
        instance,
        client,
        "kb.category.create",
        json!({"scope":"workspace","name":"Audit pager vertical root"}),
    )
    .await
    .unwrap()["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let mut created = Vec::new();
    for index in 0..25 {
        let item = dispatch(
            &core,
            instance,
            client,
            "kb.item.create",
            json!({
                "scope":"workspace","category_id":category,
                "title":format!("audit pager item {index}"),
                "body":"body","process":"p","structure":"s","relation_summary":"r",
                "status":"active"
            }),
        )
        .await
        .unwrap()["item"]["id"]
            .as_str()
            .unwrap()
            .parse::<Uuid>()
            .unwrap();
        created.push(item);
    }
    let expected_total = 26_u64; // 1 category.create + 25 item.create

    let first_page = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","offset":0,"limit":20}),
    )
    .await
    .unwrap();
    assert_eq!(first_page["scope"], "workspace");
    assert_eq!(first_page["total"], expected_total);
    assert_eq!(first_page["offset"], 0);
    assert_eq!(first_page["limit"], 20);
    let first_rows = first_page["audits"].as_array().unwrap();
    assert_eq!(first_rows.len(), 20);

    let second_page = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","offset":20,"limit":20}),
    )
    .await
    .unwrap();
    assert_eq!(second_page["total"], expected_total);
    assert_eq!(second_page["offset"], 20);
    let second_rows = second_page["audits"].as_array().unwrap();
    assert_eq!(second_rows.len(), 6);

    let mut seen = Vec::new();
    let mut previous: Option<(String, String)> = None;
    for row in first_rows.iter().chain(second_rows.iter()) {
        let keys = row.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(keys.len(), 6, "rows must expose exactly six fields");
        for key in [
            "id",
            "operation_id",
            "item_id",
            "action",
            "actor",
            "created_at",
        ] {
            assert!(row.get(key).is_some(), "missing audit field {key}");
        }
        let id = row["id"].as_str().unwrap().to_owned();
        assert!(!seen.contains(&id), "duplicate audit id across pages");
        seen.push(id.clone());
        let key = (row["created_at"].as_str().unwrap().to_owned(), id);
        if let Some(previous) = &previous {
            assert!(
                previous > &key,
                "the real page must order by created_at DESC then id DESC"
            );
        }
        previous = Some(key);
    }
    assert_eq!(seen.len(), 26);

    let item_page = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","item_id":created[0],"limit":100}),
    )
    .await
    .unwrap();
    assert_eq!(item_page["total"], 1);
    assert_eq!(item_page["audits"][0]["action"], "item.create");
    assert_eq!(item_page["audits"][0]["item_id"], json!(created[0]));

    let unknown_action = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","action":"item.unknown"}),
    )
    .await
    .unwrap();
    assert_eq!(unknown_action["total"], 0);
    assert!(unknown_action["audits"].as_array().unwrap().is_empty());

    let invalid_action = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","action":"Item.Create"}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        invalid_action.data.as_ref().unwrap()["code"],
        "kb_audit_action_invalid"
    );

    // A deleted item id remains a valid filter because the query never
    // requires the item to exist.
    dispatch(
        &core,
        instance,
        client,
        "kb.item.delete",
        json!({
            "scope":"workspace","id":created[0],"expected_revision":1,"confirm":true
        }),
    )
    .await
    .unwrap();
    let deleted_page = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","item_id":created[0],"limit":100}),
    )
    .await
    .unwrap();
    assert_eq!(deleted_page["total"], 2, "create and delete audits remain");
    let mut deleted_actions = deleted_page["audits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["action"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    deleted_actions.sort();
    assert_eq!(deleted_actions, vec!["item.create", "item.delete"]);

    let workspace_after_read = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","limit":100}),
    )
    .await
    .unwrap();
    assert_eq!(
        workspace_after_read["total"],
        expected_total + 1,
        "kb.audit.list must not append an audit row of its own"
    );

    let denied = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"global"}),
    )
    .await
    .unwrap_err();
    assert_eq!(denied.data.as_ref().unwrap()["code"], "kb_grant_denied");

    let grants = dispatch(
        &core,
        instance,
        client,
        "grant.grant",
        json!({"scopes":["read","write"]}),
    )
    .await
    .unwrap();
    let read_id = grants["grants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|grant| grant["scope"] == "read")
        .unwrap()["grant_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let global_category = dispatch(
        &core,
        instance,
        client,
        "kb.category.create",
        json!({"scope":"global","name":"Audit pager global root"}),
    )
    .await
    .unwrap()["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let global_item = dispatch(
        &core,
        instance,
        client,
        "kb.item.create",
        json!({
            "scope":"global","category_id":global_category,
            "title":"audit pager global item","body":"body","process":"p",
            "structure":"s","relation_summary":"r","status":"active"
        }),
    )
    .await
    .unwrap()["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let global_page = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"global","limit":100}),
    )
    .await
    .unwrap();
    assert_eq!(global_page["total"], 2);
    let global_rows = global_page["audits"].as_array().unwrap();
    let workspace_ids = workspace_after_read["audits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    for row in global_rows {
        assert!(
            !workspace_ids
                .iter()
                .any(|id| id == row["id"].as_str().unwrap()),
            "global audit page must not leak workspace rows"
        );
        assert_ne!(row["item_id"], json!(created[1]));
    }
    let global_filtered = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"global","item_id":global_item,"action":"item.create"}),
    )
    .await
    .unwrap();
    assert_eq!(global_filtered["total"], 1);
    assert_eq!(global_filtered["audits"][0]["item_id"], json!(global_item));

    dispatch(
        &core,
        instance,
        client,
        "grant.revoke",
        json!({"grant_id":read_id}),
    )
    .await
    .unwrap();
    let denied_after_revoke = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"global"}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        denied_after_revoke.data.as_ref().unwrap()["code"],
        "kb_grant_denied"
    );
}

#[tokio::test]
async fn workspace_archive_restore_seam_is_capability_gated_and_state_preserving() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    let core = Core::new(storage, 4);
    core.configure_exports(
        data.clone(),
        progressive_agent::exports::ExportSettings::default(),
    )
    .await
    .unwrap();
    core.configure_kb(
        workspace,
        progressive_agent::kb::KbLimits::default(),
        vec![data],
    )
    .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let client = core
        .handle(
            instance,
            "client.open",
            json!({"key":"kb-archive-vertical"}),
        )
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();

    let info = dispatch(&core, instance, client, "system.info", json!({}))
        .await
        .unwrap();
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "kb.scope.archive")
    );
    let summary = dispatch(
        &core,
        instance,
        client,
        "kb.observe.summary",
        json!({"scope":"workspace"}),
    )
    .await
    .unwrap();
    assert_eq!(summary["archived"], false);
    assert_eq!(summary["capabilities"].as_array().unwrap().len(), 13);

    let category = dispatch(
        &core,
        instance,
        client,
        "kb.category.create",
        json!({"scope":"workspace","name":"Archive vertical root"}),
    )
    .await
    .unwrap()["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let created = dispatch(
        &core,
        instance,
        client,
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"archive vertical item",
            "body":"body","process":"p","structure":"s","relation_summary":"r",
            "status":"active"
        }),
    )
    .await
    .unwrap();
    let item = created["item"]["id"].as_str().unwrap().to_owned();
    let revision = created["item"]["revision"].as_u64().unwrap();
    let proposal = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":revision,
            "candidate":{"title":"archive vertical reviewed"},"reason":"archive vertical"
        }),
    )
    .await
    .unwrap()["proposal"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let operation = Uuid::new_v4();
    let archived = dispatch(
        &core,
        instance,
        client,
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true,"operation_id":operation}),
    )
    .await
    .unwrap();
    assert_eq!(
        archived,
        json!({
            "scope":"workspace","archived":true,"changed":true,
            "operation_id":operation.to_string()
        })
    );
    assert_eq!(
        dispatch(
            &core,
            instance,
            client,
            "kb.observe.summary",
            json!({"scope":"workspace"}),
        )
        .await
        .unwrap()["archived"],
        true
    );
    let write_error = dispatch(
        &core,
        instance,
        client,
        "kb.category.create",
        json!({"scope":"workspace","name":"blocked"}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        write_error.data.as_ref().unwrap()["code"],
        "kb_scope_archived"
    );
    assert_eq!(
        dispatch(
            &core,
            instance,
            client,
            "kb.search",
            json!({"scope":"workspace","query":"archive vertical item"}),
        )
        .await
        .unwrap()["total"],
        1
    );
    assert_eq!(
        dispatch(
            &core,
            instance,
            client,
            "kb.proposal.get",
            json!({"scope":"workspace","proposal_id":proposal}),
        )
        .await
        .unwrap()["proposal"]["status"],
        "pending_review"
    );
    let audits = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","action":"scope.archive"}),
    )
    .await
    .unwrap();
    assert_eq!(audits["total"], 1);
    assert_eq!(audits["audits"][0]["item_id"], Value::Null);
    assert_eq!(audits["audits"][0]["operation_id"], json!(operation));
    assert!(audits["audits"][0].get("result_json").is_none());
    assert!(audits["audits"][0].get("digest").is_none());

    let options = dispatch(
        &core,
        instance,
        client,
        "kb.export.options",
        json!({"scope":"workspace"}),
    )
    .await
    .unwrap();
    assert!(options.is_object());

    let replay = dispatch(
        &core,
        instance,
        client,
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true,"operation_id":operation}),
    )
    .await
    .unwrap();
    assert_eq!(replay, archived);
    let global = dispatch(
        &core,
        instance,
        client,
        "kb.scope.archive",
        json!({"scope":"global","confirm":true}),
    )
    .await
    .unwrap_err();
    assert_eq!(global.data.as_ref().unwrap()["code"], "kb_scope_denied");
    let confirm = dispatch(
        &core,
        instance,
        client,
        "kb.scope.restore",
        json!({"scope":"workspace","confirm":false}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        confirm.data.as_ref().unwrap()["code"],
        "kb_confirm_required"
    );

    let restored = dispatch(
        &core,
        instance,
        client,
        "kb.scope.restore",
        json!({"scope":"workspace","confirm":true}),
    )
    .await
    .unwrap();
    assert_eq!(restored["archived"], false);
    assert_eq!(restored["changed"], true);
    let approved = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal,"expected_revision":1}),
    )
    .await
    .unwrap();
    assert_eq!(approved["proposal"]["id"], json!(proposal));
    assert_eq!(approved["proposal"]["status"], "approved");
    assert_eq!(approved["item"]["id"], json!(item));
    assert_eq!(approved["item"]["revision"], revision + 1);
}

#[tokio::test]
async fn audit_get_vertical_returns_only_supported_real_rows_and_keeps_list_stable() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    let core = Core::new(storage, 4);
    core.configure_kb(
        workspace,
        progressive_agent::kb::KbLimits::default(),
        vec![data],
    )
    .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let client = core
        .handle(
            instance,
            "client.open",
            json!({"key":"kb-audit-detail-vertical"}),
        )
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let info = dispatch(&core, instance, client, "system.info", json!({}))
        .await
        .unwrap();
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "kb.audit.get")
    );

    let category = dispatch(
        &core,
        instance,
        client,
        "kb.category.create",
        json!({"scope":"workspace","name":"Audit detail vertical root"}),
    )
    .await
    .unwrap()["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let first = dispatch(
        &core,
        instance,
        client,
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"audit detail vertical a",
            "body":"body a","process":"p","structure":"s","relation_summary":"r",
            "status":"active"
        }),
    )
    .await
    .unwrap();
    let first_id = first["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let first_revision = first["item"]["revision"].as_u64().unwrap();
    let first_proposal = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":first_id,"base_revision":first_revision,
            "reason":"vertical create","candidate":{"body":"vertical candidate"}
        }),
    )
    .await
    .unwrap();
    dispatch(
        &core,
        instance,
        client,
        "kb.proposal.approve",
        json!({
            "scope":"workspace",
            "proposal_id":first_proposal["proposal"]["id"],
            "expected_revision":first_proposal["proposal"]["revision"]
        }),
    )
    .await
    .unwrap();
    let second = dispatch(
        &core,
        instance,
        client,
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"audit detail vertical b",
            "body":"body b","process":"p","structure":"s","relation_summary":"r",
            "status":"active"
        }),
    )
    .await
    .unwrap();
    let second_id = second["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let second_revision = second["item"]["revision"].as_u64().unwrap();
    let second_proposal = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":second_id,"base_revision":second_revision,
            "reason":"vertical reject","candidate":{"body":"vertical reject candidate"}
        }),
    )
    .await
    .unwrap();
    dispatch(
        &core,
        instance,
        client,
        "kb.proposal.reject",
        json!({
            "scope":"workspace",
            "proposal_id":second_proposal["proposal"]["id"],
            "reason":"vertical reject",
            "expected_revision":second_proposal["proposal"]["revision"]
        }),
    )
    .await
    .unwrap();
    dispatch(
        &core,
        instance,
        client,
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true,"operation_id":Uuid::new_v4()}),
    )
    .await
    .unwrap();

    let before = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","limit":100}),
    )
    .await
    .unwrap();
    let before_total = before["total"].as_u64().unwrap();
    let rows = before["audits"].as_array().unwrap().clone();
    for row in &rows {
        let action = row["action"].as_str().unwrap();
        let result = dispatch(
            &core,
            instance,
            client,
            "kb.audit.get",
            json!({"scope":"workspace","id":row["id"]}),
        )
        .await;
        match action {
            "proposal.create" | "proposal.approve" | "proposal.reject" | "scope.archive" => {
                let detail = result.unwrap();
                let keys = detail
                    .as_object()
                    .unwrap()
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>();
                assert_eq!(keys.len(), 6);
                for key in [
                    "scope",
                    "audit",
                    "result",
                    "digest",
                    "integrity",
                    "digest_coverage",
                ] {
                    assert!(detail.get(key).is_some(), "missing {key}");
                }
                assert_eq!(detail["scope"], "workspace");
                assert_eq!(detail["audit"]["action"], action);
                assert_eq!(detail["audit"]["id"], row["id"]);
                assert_eq!(detail["integrity"], "verified");
                assert_eq!(
                    detail["digest_coverage"],
                    json!(["action", "scope_id", "item_id", "actor", "result", "scope"])
                );
                assert_eq!(detail["digest"].as_str().unwrap().len(), 64);
                assert!(detail["result"].is_object());
            }
            _ => {
                let error = result.unwrap_err();
                assert_eq!(
                    error.data.as_ref().unwrap()["code"],
                    "kb_audit_detail_unsupported"
                );
            }
        }
    }
    let after = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","limit":100}),
    )
    .await
    .unwrap();
    assert_eq!(
        after["total"], before_total,
        "audit.get must not append audits"
    );
    assert_eq!(after["audits"], Value::Array(rows));

    let restore = dispatch(
        &core,
        instance,
        client,
        "kb.scope.restore",
        json!({"scope":"workspace","confirm":true,"operation_id":Uuid::new_v4()}),
    )
    .await
    .unwrap();
    assert_eq!(restore["archived"], false);
    let restored = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","action":"scope.restore","limit":100}),
    )
    .await
    .unwrap();
    let restored_row = &restored["audits"][0];
    let detail = dispatch(
        &core,
        instance,
        client,
        "kb.audit.get",
        json!({"scope":"workspace","id":restored_row["id"]}),
    )
    .await
    .unwrap();
    assert_eq!(detail["audit"]["action"], "scope.restore");
    assert_eq!(detail["result"]["archived"], false);
    assert_eq!(detail["result"]["changed"], true);
}

#[tokio::test]
async fn audit_actor_filter_vertical_is_exact_read_only_and_wired_once() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let storage = Storage::open(&data, &workspace).unwrap();
    let core = Core::new(storage, 4);
    core.configure_kb(
        workspace,
        progressive_agent::kb::KbLimits::default(),
        vec![data],
    )
    .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let client = core
        .handle(
            instance,
            "client.open",
            json!({"key":"kb-audit-actor-filter-vertical"}),
        )
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();

    let info = dispatch(&core, instance, client, "system.info", json!({}))
        .await
        .unwrap();
    let capabilities = info["capabilities"].as_array().unwrap();
    assert!(
        capabilities
            .iter()
            .any(|value| value == "kb.audit.actor_filter")
    );
    assert!(capabilities.iter().any(|value| value == "kb.audit.list"));
    assert!(capabilities.iter().any(|value| value == "kb.audit.get"));
    let summary = dispatch(
        &core,
        instance,
        client,
        "kb.observe.summary",
        json!({"scope":"workspace"}),
    )
    .await
    .unwrap();
    let base = summary["capabilities"].as_array().unwrap();
    assert_eq!(base.len(), 13);
    assert!(!base.iter().any(|value| value == "kb.audit.actor_filter"));

    let category = dispatch(
        &core,
        instance,
        client,
        "kb.category.create",
        json!({"scope":"workspace","name":"Audit actor filter vertical root"}),
    )
    .await
    .unwrap()["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let item = dispatch(
        &core,
        instance,
        client,
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"actor filter vertical item",
            "body":"body","process":"p","structure":"s","relation_summary":"r",
            "status":"active"
        }),
    )
    .await
    .unwrap()["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let revision = dispatch(
        &core,
        instance,
        client,
        "kb.item.get",
        json!({"scope":"workspace","id":item}),
    )
    .await
    .unwrap()["item"]["revision"]
        .as_u64()
        .unwrap();
    let proposal = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item,"base_revision":revision,
            "reason":"actor filter vertical proposal",
            "candidate":{"title":"actor filter candidate"}
        }),
    )
    .await
    .unwrap();

    let all = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","limit":100}),
    )
    .await
    .unwrap();
    let all_rows = all["audits"].as_array().unwrap();
    assert_eq!(all["total"], json!(all_rows.len() as u64));
    let actor = all_rows[0]["actor"].as_str().unwrap().to_owned();
    assert!(
        all_rows.iter().all(|row| row["actor"] == actor),
        "all writes in this vertical use the same exact actor"
    );
    assert!(!actor.is_empty());

    let mut top_keys = all.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    top_keys.sort();
    assert_eq!(
        top_keys,
        vec!["audits", "limit", "offset", "scope", "total"]
    );
    for row in all_rows {
        let mut keys = row.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "action",
                "actor",
                "created_at",
                "id",
                "item_id",
                "operation_id"
            ]
        );
    }

    let filtered = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","actor":actor,"limit":100}),
    )
    .await
    .unwrap();
    assert_eq!(filtered["total"], all["total"]);
    assert_eq!(
        filtered["audits"].as_array().unwrap().len(),
        all_rows_len(&all)
    );
    assert!(
        filtered["audits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["actor"] == actor)
    );

    let proposal_page = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","actor":actor,"action":"proposal.create","limit":100}),
    )
    .await
    .unwrap();
    assert_eq!(proposal_page["total"], 1);
    assert_eq!(proposal_page["audits"][0]["action"], "proposal.create");
    assert_eq!(proposal_page["audits"][0]["actor"], actor);
    assert_eq!(proposal_page["audits"][0]["item_id"], json!(item));
    assert!(proposal_page["audits"][0]["id"].as_str().is_some());
    let _ = proposal;

    for unknown in [
        actor.to_uppercase(),
        format!(" {actor}"),
        format!("{actor} "),
        "%".to_owned(),
        "_".to_owned(),
    ] {
        let page = dispatch(
            &core,
            instance,
            client,
            "kb.audit.list",
            json!({"scope":"workspace","actor":unknown,"limit":100}),
        )
        .await
        .unwrap();
        assert_eq!(
            page["total"], 0,
            "unknown actor must be an exact empty page"
        );
        assert!(page["audits"].as_array().unwrap().is_empty());
    }

    for actor in [json!(null), json!(""), json!(42), json!({"x":1})] {
        let error = dispatch(
            &core,
            instance,
            client,
            "kb.audit.list",
            json!({"scope":"workspace","actor":actor}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.data.as_ref().unwrap(),
            &json!({
                "section":"kb","field":"actor",
                "code":"kb_audit_actor_invalid","message":"actor is invalid"
            })
        );
    }

    let detail = dispatch(
        &core,
        instance,
        client,
        "kb.audit.get",
        json!({"scope":"workspace","id":proposal_page["audits"][0]["id"]}),
    )
    .await
    .unwrap();
    assert_eq!(detail["audit"]["actor"], actor);
    assert_eq!(detail["audit"]["action"], "proposal.create");
    assert_eq!(detail["integrity"], "verified");

    let total_before = filtered["total"].as_u64().unwrap();
    dispatch(
        &core,
        instance,
        client,
        "kb.scope.archive",
        json!({"scope":"workspace","confirm":true}),
    )
    .await
    .unwrap();
    let archived = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","actor":actor,"limit":100}),
    )
    .await
    .unwrap();
    assert_eq!(archived["total"], json!(total_before + 1));
    assert!(
        archived["audits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["actor"] == actor)
    );
    let archived_invalid = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","actor":null}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        archived_invalid.data.as_ref().unwrap()["code"],
        "kb_audit_actor_invalid"
    );
    dispatch(
        &core,
        instance,
        client,
        "kb.scope.restore",
        json!({"scope":"workspace","confirm":true}),
    )
    .await
    .unwrap();
    let after = dispatch(
        &core,
        instance,
        client,
        "kb.audit.list",
        json!({"scope":"workspace","limit":100}),
    )
    .await
    .unwrap();
    assert_eq!(after["total"], json!(total_before + 2));
}

fn all_rows_len(page: &Value) -> usize {
    page["audits"].as_array().unwrap().len()
}
