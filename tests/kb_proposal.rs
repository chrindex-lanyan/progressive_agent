#![cfg(target_os = "linux")]
//! End-to-end Core RPC coverage for the item-level KB review proposal slice.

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
                "request": wire::request("proposal-test", method, params),
            }),
        )
        .await?;
    let response = forwarded["response"].clone();
    if let Some(error) = response.get("error") {
        return Err(serde_json::from_value(error.clone()).unwrap());
    }
    Ok(response["result"].clone())
}

fn code(error: &RpcError) -> &str {
    error.data.as_ref().unwrap()["code"].as_str().unwrap()
}

fn grant_id(value: &Value, scope: &str) -> Uuid {
    value["grants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|grant| grant["scope"] == scope)
        .unwrap()["grant_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn kb_proposal_capabilities_and_errors_cross_real_core_rpc() {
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
        .handle(instance, "client.open", json!({"key":"proposal"}))
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let info = dispatch(&core, instance, client, "system.info", json!({}))
        .await
        .unwrap();
    let capabilities = info["capabilities"].as_array().unwrap();
    assert!(capabilities.iter().any(|value| value == "kb.proposals"));
    assert!(capabilities.iter().any(|value| value == "kb.review"));
    assert_eq!(
        info["team"]["persistence"],
        format!(
            "sqlite_v{}",
            progressive_agent::storage::DATABASE_SCHEMA_VERSION
        )
    );

    let category = dispatch(
        &core,
        instance,
        client,
        "kb.category.create",
        json!({"scope":"workspace","name":"RPC proposal root"}),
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
            "scope":"workspace","category_id":category,"title":"rpc item",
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
    let revision = item["item"]["revision"].as_u64().unwrap();

    let empty = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.create",
        json!({"scope":"workspace","candidate":{},"reason":"empty"}),
    )
    .await
    .unwrap_err();
    assert_eq!(empty.data.as_ref().unwrap()["section"], "kb");
    assert_eq!(code(&empty), "kb_proposal_candidate_empty");

    let created = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item_id,"base_revision":revision,
            "candidate":{"title":"rpc reviewed item"},"reason":"rpc review"
        }),
    )
    .await
    .unwrap();
    assert_eq!(created["scope"], "workspace");
    assert_eq!(created["proposal"]["scope"], "workspace");
    let proposal_id = created["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let listed = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.list",
        json!({"scope":"workspace"}),
    )
    .await
    .unwrap();
    assert_eq!(listed["total"], 1);
    let wrong = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":9}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&wrong), "kb_proposal_conflict");
    assert_eq!(wrong.data.as_ref().unwrap()["current_revision"], 1);
    let approved = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    )
    .await
    .unwrap();
    assert_eq!(approved["proposal"]["scope"], "workspace");
    assert_eq!(approved["item"]["status"], "active");
    assert_eq!(approved["item"]["title"], "rpc reviewed item");

    let fetched = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.get",
        json!({"scope":"workspace","proposal_id":proposal_id}),
    )
    .await
    .unwrap();
    assert_eq!(fetched["proposal"]["scope"], "workspace");
    assert_eq!(fetched["proposal"]["status"], "approved");
    let repeated = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":proposal_id,"expected_revision":1}),
    )
    .await
    .unwrap();
    assert_eq!(repeated["proposal"]["revision"], 2);
    assert_eq!(repeated["item"]["revision"], approved["item"]["revision"]);

    let rejected_created = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.create",
        json!({
            "scope":"workspace","target_item_id":item_id,
            "base_revision":approved["item"]["revision"],
            "candidate":{"title":"rpc rejected item"},"reason":"rpc reject review"
        }),
    )
    .await
    .unwrap();
    let rejected_id = rejected_created["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let rejected = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.reject",
        json!({
            "scope":"workspace","proposal_id":rejected_id,
            "reason":"not accepted","expected_revision":1
        }),
    )
    .await
    .unwrap();
    assert_eq!(rejected["proposal"]["scope"], "workspace");
    assert_eq!(rejected["proposal"]["status"], "rejected");
    let repeated_reject = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.reject",
        json!({
            "scope":"workspace","proposal_id":rejected_id,
            "reason":"retry does not replace","expected_revision":1
        }),
    )
    .await
    .unwrap();
    assert_eq!(repeated_reject["proposal"]["revision"], 2);
    assert_eq!(repeated_reject["proposal"]["review_note"], "not accepted");
    let after_reject = dispatch(
        &core,
        instance,
        client,
        "kb.item.get",
        json!({"scope":"workspace","id":item_id}),
    )
    .await
    .unwrap();
    assert_eq!(after_reject["item"]["title"], "rpc reviewed item");
    assert_eq!(
        after_reject["item"]["revision"],
        approved["item"]["revision"]
    );
    let approve_rejected = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.approve",
        json!({"scope":"workspace","proposal_id":rejected_id,"expected_revision":2}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&approve_rejected), "kb_proposal_not_pending");

    // Cross-scope identity isolation: the same proposal id is not addressable
    // from the other scope, even when the caller already has a global read grant.
    let read_grant = dispatch(
        &core,
        instance,
        client,
        "grant.grant",
        json!({"scopes":["read"]}),
    )
    .await
    .unwrap();
    let read_grant_id = grant_id(&read_grant, "read");
    let workspace_from_global = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.get",
        json!({"scope":"global","proposal_id":proposal_id}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&workspace_from_global), "kb_proposal_not_found");

    let write_grant = dispatch(
        &core,
        instance,
        client,
        "grant.grant",
        json!({"scopes":["write"]}),
    )
    .await
    .unwrap();
    let write_grant_id = grant_id(&write_grant, "write");
    let global_category = dispatch(
        &core,
        instance,
        client,
        "kb.category.create",
        json!({"scope":"global","name":"RPC global root"}),
    )
    .await
    .unwrap()["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let global_created = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.create",
        json!({
            "scope":"global",
            "candidate":{
                "title":"global rpc candidate","body":"body",
                "process":"p","structure":"s","relation_summary":"r",
                "category_id":global_category
            },
            "reason":"global rpc review"
        }),
    )
    .await
    .unwrap();
    assert_eq!(global_created["proposal"]["scope"], "global");
    let global_id = global_created["proposal"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let global_from_workspace = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.get",
        json!({"scope":"workspace","proposal_id":global_id}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&global_from_workspace), "kb_proposal_not_found");
    let global_get = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.get",
        json!({"scope":"global","proposal_id":global_id}),
    )
    .await
    .unwrap();
    assert_eq!(global_get["proposal"]["scope"], "global");

    // Revoking write between read and approve must prevent the active apply.
    dispatch(
        &core,
        instance,
        client,
        "grant.revoke",
        json!({"grant_id":write_grant_id}),
    )
    .await
    .unwrap();
    let denied = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.approve",
        json!({"scope":"global","proposal_id":global_id,"expected_revision":1}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&denied), "kb_grant_denied");
    dispatch(
        &core,
        instance,
        client,
        "grant.grant",
        json!({"scopes":["write"]}),
    )
    .await
    .unwrap();
    let global_approved = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.approve",
        json!({"scope":"global","proposal_id":global_id,"expected_revision":1}),
    )
    .await
    .unwrap();
    assert_eq!(global_approved["proposal"]["scope"], "global");
    assert_eq!(global_approved["item"]["status"], "active");
    dispatch(
        &core,
        instance,
        client,
        "grant.revoke",
        json!({"grant_id":read_grant_id}),
    )
    .await
    .unwrap();
    let read_denied = dispatch(
        &core,
        instance,
        client,
        "kb.proposal.get",
        json!({"scope":"global","proposal_id":global_id}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&read_denied), "kb_grant_denied");
}
