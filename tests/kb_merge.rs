#![cfg(target_os = "linux")]
//! End-to-end Core RPC coverage for create-only workspace -> global merge.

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
                "request": wire::request("merge-test", method, params),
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

#[tokio::test]
async fn merge_capabilities_grants_apply_cancel_and_isolation_cross_real_core_rpc() {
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
        .handle(instance, "client.open", json!({"key":"merge"}))
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let info = dispatch(&core, instance, client, "system.info", json!({}))
        .await
        .unwrap();
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "kb.merge")
    );
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "kb.merge.apply")
    );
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
        json!({"scope":"workspace","name":"RPC merge root"}),
    )
    .await
    .unwrap()["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let tag = dispatch(
        &core,
        instance,
        client,
        "kb.tag.create",
        json!({"scope":"workspace","name":"rpc-merge-tag"}),
    )
    .await
    .unwrap()["tag"]["id"]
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
            "scope":"workspace","category_id":category,"title":"rpc merge item",
            "body":"rpc merge body","process":"p","structure":"s",
            "relation_summary":"r","status":"active","tags":[tag],
            "related_labels":["rpc-merge-label"]
        }),
    )
    .await
    .unwrap();
    let item_id = item["item"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let item_revision = item["item"]["revision"].as_u64().unwrap();

    let preview = dispatch(
        &core,
        instance,
        client,
        "kb.merge.preview",
        json!({"source_scope":"workspace"}),
    )
    .await
    .unwrap();
    assert_eq!(preview["counts"]["items"], 1);
    let source_digest = preview["source_digest"].as_str().unwrap().to_owned();
    let denied_plan = dispatch(
        &core,
        instance,
        client,
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global"}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&denied_plan), "kb_grant_denied");
    let read_grant = dispatch(
        &core,
        instance,
        client,
        "grant.grant",
        json!({"scopes":["read"]}),
    )
    .await
    .unwrap();
    let read_grant_id = read_grant["grants"][0]["grant_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let plan = dispatch(
        &core,
        instance,
        client,
        "kb.merge.plan",
        json!({
            "source_scope":"workspace","target_scope":"global",
            "expected_source_digest":source_digest
        }),
    )
    .await
    .unwrap();
    assert_eq!(plan["job"]["status"], "planned");
    assert_eq!(plan["units"].as_array().unwrap().len(), 1);
    let job_id = plan["job"]["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let plan_digest = plan["plan_digest"].as_str().unwrap().to_owned();

    let denied_apply = dispatch(
        &core,
        instance,
        client,
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&denied_apply), "kb_grant_denied");
    let still_planned = dispatch(
        &core,
        instance,
        client,
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    )
    .await
    .unwrap();
    assert_eq!(still_planned["job"]["status"], "planned");

    let write_grant = dispatch(
        &core,
        instance,
        client,
        "grant.grant",
        json!({"scopes":["write"]}),
    )
    .await
    .unwrap();
    let write_grant_id = write_grant["grants"][0]["grant_id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let unconfirmed = dispatch(
        &core,
        instance,
        client,
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":false}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&unconfirmed), "kb_merge_confirm_required");
    let applied = dispatch(
        &core,
        instance,
        client,
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    )
    .await
    .unwrap();
    assert_eq!(applied["job"]["status"], "completed");
    assert_eq!(applied["job"]["counts"]["applied"], 1);
    let global_items = dispatch(
        &core,
        instance,
        client,
        "kb.item.list",
        json!({"scope":"global","status":"active"}),
    )
    .await
    .unwrap();
    assert_eq!(global_items["items"].as_array().unwrap().len(), 1);
    let repeated = dispatch(
        &core,
        instance,
        client,
        "kb.merge.apply",
        json!({"job_id":job_id,"plan_digest":plan_digest,"confirm":true}),
    )
    .await
    .unwrap();
    assert_eq!(repeated["job"]["status"], "completed");
    assert_eq!(repeated["job"]["counts"]["applied"], 1);
    assert_eq!(
        dispatch(
            &core,
            instance,
            client,
            "kb.item.list",
            json!({"scope":"global","status":"active"}),
        )
        .await
        .unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let target_item = applied["job"]["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|unit| unit["kind"] == "item")
        .unwrap()["target_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let source_update = dispatch(
        &core,
        instance,
        client,
        "kb.item.update",
        json!({
            "scope":"workspace","id":item_id,"expected_revision":item_revision,
            "title":"rpc merge item updated"
        }),
    )
    .await
    .unwrap();
    assert_eq!(source_update["item"]["revision"], item_revision + 1);
    let update_preview = dispatch(
        &core,
        instance,
        client,
        "kb.merge.preview",
        json!({"source_scope":"workspace","update":{}}),
    )
    .await
    .unwrap();
    assert_eq!(update_preview["actions"]["update"], 1);
    assert_eq!(update_preview["selection"]["update"], json!({}));
    let update_plan = dispatch(
        &core,
        instance,
        client,
        "kb.merge.plan",
        json!({"source_scope":"workspace","target_scope":"global","update":{}}),
    )
    .await
    .unwrap();
    assert_eq!(update_plan["actions"]["update"], 1);
    let update_unit = update_plan["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|unit| unit["kind"] == "item")
        .unwrap();
    assert_eq!(update_unit["action"], "update");
    assert_eq!(update_unit["target_id"], target_item);
    assert_eq!(update_unit["base_target_revision"], 1);
    let update_job = update_plan["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let update_digest = update_plan["plan_digest"].as_str().unwrap().to_owned();
    let update_applied = dispatch(
        &core,
        instance,
        client,
        "kb.merge.apply",
        json!({"job_id":update_job,"plan_digest":update_digest,"confirm":true}),
    )
    .await
    .unwrap();
    assert_eq!(update_applied["job"]["status"], "completed");
    let target_after = dispatch(
        &core,
        instance,
        client,
        "kb.item.get",
        json!({"scope":"global","id":target_item}),
    )
    .await
    .unwrap();
    assert_eq!(target_after["item"]["id"], target_item);
    assert_eq!(target_after["item"]["revision"], 2);
    assert_eq!(target_after["item"]["title"], "rpc merge item updated");
    let repeated_update = dispatch(
        &core,
        instance,
        client,
        "kb.merge.apply",
        json!({"job_id":update_job,"plan_digest":update_digest,"confirm":true}),
    )
    .await
    .unwrap();
    assert_eq!(repeated_update["job"]["status"], "completed");

    dispatch(
        &core,
        instance,
        client,
        "grant.revoke",
        json!({"grant_id":read_grant_id}),
    )
    .await
    .unwrap();
    let read_denied_list = dispatch(
        &core,
        instance,
        client,
        "kb.merge.list",
        json!({"source_scope":"workspace"}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&read_denied_list), "kb_grant_denied");
    let read_denied_get = dispatch(
        &core,
        instance,
        client,
        "kb.merge.get",
        json!({"source_scope":"workspace","job_id":job_id}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&read_denied_get), "kb_grant_denied");
    dispatch(
        &core,
        instance,
        client,
        "grant.grant",
        json!({"scopes":["read"]}),
    )
    .await
    .unwrap();
    let isolation = dispatch(
        &core,
        instance,
        client,
        "kb.merge.list",
        json!({"source_scope":"global"}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&isolation), "kb_merge_scope_unsupported");
    let source_after = dispatch(
        &core,
        instance,
        client,
        "kb.item.get",
        json!({"scope":"workspace","id":item_id}),
    )
    .await
    .unwrap();
    assert_eq!(source_after["item"]["title"], "rpc merge item updated");
    assert_eq!(source_after["item"]["revision"], item_revision + 1);

    let cancel_plan = dispatch(
        &core,
        instance,
        client,
        "kb.merge.plan",
        json!({"source_scope":"workspace"}),
    )
    .await
    .unwrap();
    let cancel_job = cancel_plan["job"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let cancel_digest = cancel_plan["plan_digest"].as_str().unwrap().to_owned();
    let missing_revision = dispatch(
        &core,
        instance,
        client,
        "kb.merge.cancel",
        json!({"job_id":cancel_job}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&missing_revision), "kb_invalid_params");
    dispatch(
        &core,
        instance,
        client,
        "grant.revoke",
        json!({"grant_id":write_grant_id}),
    )
    .await
    .unwrap();
    let cancel_denied = dispatch(
        &core,
        instance,
        client,
        "kb.merge.cancel",
        json!({"job_id":cancel_job,"expected_revision":1}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&cancel_denied), "kb_grant_denied");
    dispatch(
        &core,
        instance,
        client,
        "grant.grant",
        json!({"scopes":["write"]}),
    )
    .await
    .unwrap();
    let wrong_cancel = dispatch(
        &core,
        instance,
        client,
        "kb.merge.cancel",
        json!({"job_id":cancel_job,"expected_revision":99}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&wrong_cancel), "kb_merge_revision_mismatch");
    let cancelled = dispatch(
        &core,
        instance,
        client,
        "kb.merge.cancel",
        json!({"job_id":cancel_job,"expected_revision":1}),
    )
    .await
    .unwrap();
    assert_eq!(cancelled["job"]["status"], "cancelled");
    let cancelled_apply = dispatch(
        &core,
        instance,
        client,
        "kb.merge.apply",
        json!({"job_id":cancel_job,"plan_digest":cancel_digest,"confirm":true}),
    )
    .await
    .unwrap();
    assert_eq!(cancelled_apply["job"]["status"], "cancelled");
    assert_eq!(
        dispatch(
            &core,
            instance,
            client,
            "kb.item.list",
            json!({"scope":"global","status":"active"}),
        )
        .await
        .unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn merge_plan_reports_source_busy_from_real_core_rpc() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage
        .create_session(Uuid::new_v4(), "merge busy")
        .unwrap()
        .id;
    storage.create_run(session, Uuid::new_v4()).unwrap();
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
        .handle(instance, "client.open", json!({"key":"merge-busy"}))
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let category = dispatch(
        &core,
        instance,
        client,
        "kb.category.create",
        json!({"scope":"workspace","name":"busy source"}),
    )
    .await
    .unwrap()["category"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    dispatch(
        &core,
        instance,
        client,
        "kb.item.create",
        json!({
            "scope":"workspace","category_id":category,"title":"busy item",
            "body":"body","process":"p","structure":"s","relation_summary":"r",
            "status":"active"
        }),
    )
    .await
    .unwrap();
    dispatch(
        &core,
        instance,
        client,
        "grant.grant",
        json!({"scopes":["read"]}),
    )
    .await
    .unwrap();
    let preview = dispatch(
        &core,
        instance,
        client,
        "kb.merge.preview",
        json!({"source_scope":"workspace"}),
    )
    .await
    .unwrap();
    assert_eq!(preview["busy"]["busy"], true);
    assert_eq!(preview["busy"]["authoritative"], false);
    let busy = dispatch(
        &core,
        instance,
        client,
        "kb.merge.plan",
        json!({"source_scope":"workspace"}),
    )
    .await
    .unwrap_err();
    assert_eq!(code(&busy), "kb_merge_source_busy");
}
