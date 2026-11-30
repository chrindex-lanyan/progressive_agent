#![cfg(target_os = "linux")]

use progressive_agent::core::Core;
use progressive_agent::storage::Storage;
use progressive_agent::wire::{self, RpcError};
use serde_json::{Value, json};
use uuid::Uuid;

async fn call(
    core: &Core,
    instance: Uuid,
    client: Uuid,
    method: &str,
    params: Value,
) -> Result<Value, RpcError> {
    let forwarded = core
        .handle(
            instance,
            "rpc.dispatch",
            json!({"client_ref":client,
        "request":wire::request("explicit-merge-test",method,params)}),
        )
        .await?;
    if let Some(error) = forwarded["response"].get("error") {
        return Err(serde_json::from_value(error.clone()).unwrap());
    }
    Ok(forwarded["response"]["result"].clone())
}

#[tokio::test]
async fn merge_candidates_core_advertises_optional_reads_and_never_approves_selected_sources() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let core = Core::new(Storage::open(&data, &workspace).unwrap(), 4);
    core.configure_kb(
        workspace,
        progressive_agent::kb::KbLimits::default(),
        vec![data],
    )
    .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let owner = serde_json::from_value(
        core.handle(instance, "client.open", json!({"key":"candidate-owner"}))
            .await
            .unwrap()["client_ref"]
            .clone(),
    )
    .unwrap();
    let info = call(&core, instance, owner, "system.info", json!({}))
        .await
        .unwrap();
    let summary = call(&core, instance, owner, "kb.observe.summary", json!({}))
        .await
        .unwrap();
    for cap in progressive_agent::kb::ORGANIZATION_CAPABILITIES {
        assert!(
            !info["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(cap))
        );
    }
    for cap in [
        "kb.merge.candidate.list",
        "kb.merge.candidate.preview",
        "kb.merge.candidate.content",
        "kb.merge.candidate.plan",
        "kb.merge.candidate.review",
        "kb.merge.candidate.review.content",
        "kb.merge.candidate.apply",
        "kb.merge.candidate.active",
        "kb.merge.candidate.edits",
    ] {
        assert!(
            info["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(cap))
        );
        assert!(
            !summary["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(cap))
        );
    }
    let category = call(
        &core,
        instance,
        owner,
        "kb.category.create",
        json!({"name":"Candidate category"}),
    )
    .await
    .unwrap()["category"]["id"]
        .clone();
    let draft=call(&core,instance,owner,"kb.item.create",json!({"category_id":category,"title":"Draft core candidate","body":"CORE_CANDIDATE_BODY","status":"draft"})).await.unwrap()["item"].clone();
    let pending = call(
        &core,
        instance,
        owner,
        "kb.proposal.create",
        json!({"candidate":{"title":"Pending core candidate"},"reason":"Review separately"}),
    )
    .await
    .unwrap()["proposal"]
        .clone();
    let before = call(
        &core,
        instance,
        owner,
        "kb.item.get",
        json!({"id":draft["id"]}),
    )
    .await
    .unwrap();
    let page = call(
        &core,
        instance,
        owner,
        "kb.merge.candidate.list",
        json!({"kind":"draft"}),
    )
    .await
    .unwrap();
    let proposals = call(
        &core,
        instance,
        owner,
        "kb.merge.candidate.list",
        json!({"kind":"proposal"}),
    )
    .await
    .unwrap();
    assert_eq!(page["total"], 1);
    assert_eq!(proposals["total"], 1);
    let preview=call(&core,instance,owner,"kb.merge.candidate.preview",json!({"expected_source_scope_id":page["source_scope_id"],"candidates":[
        {"kind":"draft","id":draft["id"],"expected_revision":draft["revision"]},
        {"kind":"proposal","id":pending["id"],"expected_revision":pending["revision"],"expected_candidate_digest":pending["candidate_digest"]}]})).await.unwrap();
    assert_eq!(preview["requires_review"], true);
    assert_eq!(preview["read_only"], true);
    assert_eq!(
        preview["candidates"][0]["fields"]["body"]["excerpt"],
        "CORE_CANDIDATE_BODY"
    );
    let field = &preview["candidates"][0]["fields"]["body"];
    let content = call(
        &core,
        instance,
        owner,
        "kb.merge.candidate.content",
        json!({"expected_source_scope_id":preview["source_scope_id"],
        "expected_source_policy":preview["source_policy"],"candidate":preview["selection"][0],
        "expected_source_digest":preview["candidates"][0]["source_digest"],"field":"body",
        "fingerprint":{"bytes":field["bytes"],"sha256":field["sha256"]}}),
    )
    .await
    .unwrap();
    assert_eq!(content["text"], "CORE_CANDIDATE_BODY");
    assert_eq!(content["read_only"], true);
    assert_eq!(content["requires_review"], true);
    assert_eq!(
        call(
            &core,
            instance,
            owner,
            "kb.item.get",
            json!({"id":draft["id"]})
        )
        .await
        .unwrap(),
        before
    );
    assert_eq!(
        call(
            &core,
            instance,
            owner,
            "kb.proposal.get",
            json!({"proposal_id":pending["id"]})
        )
        .await
        .unwrap()["proposal"],
        pending
    );
    assert!(
        call(
            &core,
            instance,
            owner,
            "kb.item.get",
            json!({"id":pending["target_item_id"]})
        )
        .await
        .is_err()
    );
    assert_eq!(
        call(&core, instance, owner, "grant.list", json!({}))
            .await
            .unwrap()["grants"],
        json!([])
    );
    // The independent manual apply route confirms a complete target, without
    // approving the source draft or the unrelated pending proposal.
    call(
        &core,
        instance,
        owner,
        "kb.item.update",
        json!({"id":draft["id"],"expected_revision":draft["revision"],
        "process":"steps","structure":"parts","relation_summary":"links"}),
    )
    .await
    .unwrap();
    let source = call(
        &core,
        instance,
        owner,
        "kb.item.get",
        json!({"id":draft["id"]}),
    )
    .await
    .unwrap();
    let page = call(
        &core,
        instance,
        owner,
        "kb.merge.candidate.list",
        json!({"kind":"draft"}),
    )
    .await
    .unwrap();
    let row = &page["candidates"][0];
    let selected = call(
        &core,
        instance,
        owner,
        "kb.merge.candidate.preview",
        json!({"expected_source_scope_id":page["source_scope_id"],
        "candidates":[{"kind":"draft","id":row["id"],"expected_revision":row["revision"]}]}),
    )
    .await
    .unwrap();
    call(
        &core,
        instance,
        owner,
        "grant.grant",
        json!({"scopes":["read","write"]}),
    )
    .await
    .unwrap();
    let plan=call(&core,instance,owner,"kb.merge.candidate.plan",json!({"expected_source_scope_id":selected["source_scope_id"],
        "expected_source_policy":selected["source_policy"],"expected_preview_digest":selected["preview_digest"],"candidates":selected["selection"]})).await.unwrap();
    let review = call(
        &core,
        instance,
        owner,
        "kb.merge.candidate.review",
        json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],
        "target_item_id":plan["units"][0]["target_id"]}),
    )
    .await
    .unwrap();
    let args = json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"expected_revision":plan["job"]["revision"],
        "target_reviews":[{"target_item_id":review["target_item_id"],"review_digest":review["review_digest"]}],"operation_id":Uuid::new_v4(),"confirm":true});
    let applied = call(
        &core,
        instance,
        owner,
        "kb.merge.candidate.apply",
        args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(applied["job"]["status"], "completed");
    assert_eq!(
        call(&core, instance, owner, "kb.merge.candidate.apply", args)
            .await
            .unwrap(),
        applied
    );
    assert_eq!(
        call(
            &core,
            instance,
            owner,
            "kb.item.get",
            json!({"id":draft["id"]})
        )
        .await
        .unwrap(),
        source
    );
    assert_eq!(
        call(
            &core,
            instance,
            owner,
            "kb.proposal.get",
            json!({"proposal_id":pending["id"]})
        )
        .await
        .unwrap()["proposal"],
        pending
    );
}

#[tokio::test]
async fn organization_core_requires_runtime_and_live_client_grant_for_status() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let core = Core::new(Storage::open(&data, &workspace).unwrap(), 4);
    core.configure_kb(workspace.clone(), Default::default(), vec![data.clone()])
        .unwrap();
    let mut tools =
        progressive_agent::tools::ToolHost::new(&workspace, Default::default()).unwrap();
    tools.protect(&data).unwrap();
    core.configure_runtime(std::sync::Arc::new(tools), None, None, Default::default())
        .await
        .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let client = serde_json::from_value(
        core.handle(instance, "client.open", json!({"key":"organization-owner"}))
            .await
            .unwrap()["client_ref"]
            .clone(),
    )
    .unwrap();
    let info = call(&core, instance, client, "system.info", json!({}))
        .await
        .unwrap();
    for capability in progressive_agent::kb::ORGANIZATION_CAPABILITIES {
        assert!(
            info["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(capability))
        );
    }
    let request = json!({"operation_id":Uuid::new_v4()});
    let denied = call(
        &core,
        instance,
        client,
        "kb.merge.candidate.organize.list",
        json!({}),
    )
    .await
    .unwrap_err();
    assert_eq!(denied.data.unwrap()["code"], "kb_grant_denied");
    for method in [
        "kb.merge.candidate.organize.get",
        "kb.merge.candidate.organize.cancel",
    ] {
        let error = call(&core, instance, client, method, request.clone())
            .await
            .unwrap_err();
        assert_eq!(error.data.unwrap()["code"], "kb_grant_denied");
    }
    call(
        &core,
        instance,
        client,
        "grant.grant",
        json!({"scopes":["read"]}),
    )
    .await
    .unwrap();
    let error = call(
        &core,
        instance,
        client,
        "kb.merge.candidate.organize.get",
        request,
    )
    .await
    .unwrap_err();
    assert_eq!(error.data.unwrap()["code"], "kb_organization_not_found");
    let page = call(
        &core,
        instance,
        client,
        "kb.merge.candidate.organize.list",
        json!({}),
    )
    .await
    .unwrap();
    assert_eq!(page["total"], 0);
    assert_eq!(page["limit"], 20);
    for params in [
        json!({"limit":0}),
        json!({"limit":21}),
        json!({"after":Uuid::nil()}),
        json!({"include_bodies":true}),
    ] {
        assert_eq!(
            call(
                &core,
                instance,
                client,
                "kb.merge.candidate.organize.list",
                params
            )
            .await
            .unwrap_err()
            .code,
            -32602
        );
    }
    let error = call(
        &core,
        instance,
        client,
        "kb.merge.candidate.organize",
        json!({"approve":true}),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, -32602);
}

#[tokio::test]
async fn merge_cross_workspace_source_grants_and_recovery_remain_client_bound_through_core() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let source_path = root.path().join("source");
    let consumer_path = root.path().join("consumer");
    std::fs::create_dir(&source_path).unwrap();
    std::fs::create_dir(&consumer_path).unwrap();
    let instance = Uuid::new_v4();
    let source;
    {
        let store = Storage::open(&data, &source_path).unwrap();
        let core = Core::new(store, 4);
        core.configure_kb(
            source_path.clone(),
            progressive_agent::kb::KbLimits::default(),
            vec![data.clone()],
        )
        .unwrap();
        core.initialized();
        let owner = serde_json::from_value(
            core.handle(instance, "client.open", json!({"key":"source-owner"}))
                .await
                .unwrap()["client_ref"]
                .clone(),
        )
        .unwrap();
        let category = call(
            &core,
            instance,
            owner,
            "kb.category.create",
            json!({"name":"Source only"}),
        )
        .await
        .unwrap()["category"]["id"]
            .clone();
        source = serde_json::from_value::<Uuid>(
            call(&core, instance, owner, "workspace.get", json!({}))
                .await
                .unwrap()["workspace"]["workspace_id"]
                .clone(),
        )
        .unwrap();
        call(
            &core,
            instance,
            owner,
            "kb.item.create",
            json!({"category_id":category,"title":"Foreign source","body":"FOREIGN_CORE_SECRET",
            "process":"steps","structure":"parts","relation_summary":"links","status":"active"}),
        )
        .await
        .unwrap();
        call(
            &core,
            instance,
            owner,
            "kb.scope.archive",
            json!({"scope":"workspace","operation_id":Uuid::new_v4(),"confirm":true}),
        )
        .await
        .unwrap();
    }
    let core = Core::new(Storage::open(&data, &consumer_path).unwrap(), 4);
    core.configure_kb(
        consumer_path.clone(),
        progressive_agent::kb::KbLimits::default(),
        vec![data.clone()],
    )
    .unwrap();
    core.initialized();
    let owner = serde_json::from_value(
        core.handle(instance, "client.open", json!({"key":"consumer-owner"}))
            .await
            .unwrap()["client_ref"]
            .clone(),
    )
    .unwrap();
    let other = serde_json::from_value(
        core.handle(instance, "client.open", json!({"key":"consumer-other"}))
            .await
            .unwrap()["client_ref"]
            .clone(),
    )
    .unwrap();
    let catalog = call(&core, instance, owner, "kb.merge.sources", json!({}))
        .await
        .unwrap();
    assert_eq!(catalog["sources"].as_array().unwrap().len(), 1);
    assert_eq!(catalog["sources"][0]["workspace_id"], json!(source));
    assert!(!catalog.to_string().contains("FOREIGN_CORE_SECRET"));
    let selected = &catalog["sources"][0];
    let params = json!({"target":"workspace_kb","scopes":["read"],"source_workspace_id":source,
        "source_scope_id":selected["source_scope_id"],"expected_source_revision":selected["revision"],"operation_id":Uuid::new_v4(),"confirm":true});
    let granted = call(&core, instance, owner, "grant.grant", params.clone())
        .await
        .unwrap();
    assert_eq!(
        call(&core, instance, owner, "grant.grant", params.clone())
            .await
            .unwrap(),
        granted
    );
    let listing = call(&core, instance, owner, "grant.list", json!({}))
        .await
        .unwrap();
    assert_eq!(listing["grants"], json!([]));
    assert_eq!(
        listing["workspace_kb"]["grants"].as_array().unwrap().len(),
        1
    );
    let preview_params = json!({"source_workspace_id":source,"allow_archived_source":true});
    let preview = call(
        &core,
        instance,
        owner,
        "kb.merge.preview",
        preview_params.clone(),
    )
    .await
    .unwrap();
    assert_eq!(preview["counts"]["items"], 1);
    assert_eq!(
        call(
            &core,
            instance,
            other,
            "kb.merge.preview",
            preview_params.clone()
        )
        .await
        .unwrap_err()
        .data
        .unwrap()["code"],
        "kb_source_grant_denied"
    );
    assert_eq!(
        call(
            &core,
            instance,
            owner,
            "kb.merge.plan",
            preview_params.clone()
        )
        .await
        .unwrap_err()
        .data
        .unwrap()["code"],
        "kb_grant_denied"
    );
    call(
        &core,
        instance,
        owner,
        "grant.grant",
        json!({"scopes":["read","write"]}),
    )
    .await
    .unwrap();
    let p=call(&core,instance,owner,"kb.merge.plan",json!({"source_workspace_id":source,"allow_archived_source":true,"expected_source_digest":preview["source_digest"]})).await.unwrap();
    call(
        &core,
        instance,
        owner,
        "grant.revoke",
        json!({"grant_id":granted["grants"][0]["grant_id"]}),
    )
    .await
    .unwrap();
    assert_eq!(
        call(&core, instance, owner, "grant.grant", params.clone())
            .await
            .unwrap_err()
            .data
            .unwrap()["code"],
        "kb_source_grant_operation_used"
    );
    let apply = json!({"source_workspace_id":source,"job_id":p["job"]["id"],"plan_digest":p["plan_digest"],"confirm":true});
    assert_eq!(
        call(&core, instance, owner, "kb.merge.apply", apply.clone())
            .await
            .unwrap_err()
            .data
            .unwrap()["code"],
        "kb_source_grant_denied"
    );
    let mut new_params = params.clone();
    new_params["operation_id"] = json!(Uuid::new_v4());
    call(&core, instance, owner, "grant.grant", new_params)
        .await
        .unwrap();
    let applied = call(&core, instance, owner, "kb.merge.apply", apply.clone())
        .await
        .unwrap();
    assert_eq!(applied["job"]["status"], "completed");
    assert_eq!(
        call(&core, instance, owner, "kb.merge.apply", apply)
            .await
            .unwrap(),
        applied
    );
    core.handle(instance, "client.close", json!({"client_ref":owner}))
        .await
        .unwrap();
    let reopened = serde_json::from_value(
        core.handle(instance, "client.open", json!({"key":"consumer-owner"}))
            .await
            .unwrap()["client_ref"]
            .clone(),
    )
    .unwrap();
    assert_ne!(owner, reopened);
    assert_eq!(
        call(&core, instance, reopened, "grant.list", json!({}))
            .await
            .unwrap()["workspace_kb"]["grants"],
        json!([])
    );
    assert_eq!(
        call(
            &core,
            instance,
            reopened,
            "kb.merge.preview",
            preview_params
        )
        .await
        .unwrap_err()
        .data
        .unwrap()["code"],
        "kb_source_grant_denied"
    );
}

#[tokio::test]
async fn merge_explicit_target_choice_and_field_changes_remain_client_authorized_through_core_rpc()
{
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let core = Core::new(Storage::open(&data, &workspace).unwrap(), 4);
    core.configure_kb(
        workspace,
        progressive_agent::kb::KbLimits::default(),
        vec![data],
    )
    .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let owner = core
        .handle(instance, "client.open", json!({"key":"explicit-owner"}))
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let other = core
        .handle(instance, "client.open", json!({"key":"explicit-other"}))
        .await
        .unwrap()["client_ref"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    call(
        &core,
        instance,
        owner,
        "grant.grant",
        json!({"scopes":["read","write"]}),
    )
    .await
    .unwrap();
    let summary = call(&core, instance, owner, "kb.observe.summary", json!({}))
        .await
        .unwrap();
    assert!(
        summary["merge_update_modes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|mode| mode == "explicit_v1")
    );
    let mut ids = Vec::new();
    for (scope, body) in [
        ("workspace", "source body"),
        ("global", "independent target body"),
    ] {
        let category = call(
            &core,
            instance,
            owner,
            "kb.category.create",
            json!({"scope":scope,"name":"Explicit source"}),
        )
        .await
        .unwrap()["category"]["id"]
            .clone();
        let item=call(&core,instance,owner,"kb.item.create",json!({"scope":scope,"category_id":category,"title":scope,
            "body":body,"process":"steps","structure":"parts","relation_summary":"links","status":"active"})).await.unwrap();
        ids.push(item["item"]["id"].clone());
    }
    let params = json!({"item_ids":[ids[0]],"item_mappings":[{"source_item_id":ids[0],"target_item_id":ids[1],"expected_target_revision":1}]});
    for method in ["kb.merge.preview", "kb.merge.plan"] {
        let denied = call(&core, instance, other, method, params.clone())
            .await
            .unwrap_err();
        assert_eq!(denied.data.unwrap()["code"], "kb_grant_denied");
    }
    let before = call(&core, instance, owner, "kb.item.get", json!({"id":ids[0]}))
        .await
        .unwrap();
    let preview = call(&core, instance, owner, "kb.merge.preview", params.clone())
        .await
        .unwrap();
    assert_eq!(preview["target_changes"][0]["target_item_id"], ids[1]);
    let mut plan_params = params;
    plan_params["expected_source_digest"] = preview["source_digest"].clone();
    let plan = call(&core, instance, owner, "kb.merge.plan", plan_params)
        .await
        .unwrap();
    assert_eq!(plan["target_changes"], preview["target_changes"]);
    let info = call(&core, instance, owner, "system.info", json!({}))
        .await
        .unwrap();
    assert!(
        info["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("kb.merge.collection.query"))
    );
    let page_args = json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],
        "expected_details_digest":plan["job"]["collection_details"]["digest"],"source_item_id":ids[0],"collection":"related_labels"});
    let page = call(
        &core,
        instance,
        owner,
        "kb.merge.collection.query",
        page_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(page["target_item_id"], ids[1]);
    let denied = call(
        &core,
        instance,
        other,
        "kb.merge.collection.query",
        page_args,
    )
    .await
    .unwrap_err();
    assert_eq!(denied.data.unwrap()["code"], "kb_grant_denied");
    let apply =
        json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"confirm":true});
    let denied = call(&core, instance, other, "kb.merge.apply", apply.clone())
        .await
        .unwrap_err();
    assert_eq!(denied.data.unwrap()["code"], "kb_grant_denied");
    let applied = call(&core, instance, owner, "kb.merge.apply", apply.clone())
        .await
        .unwrap();
    assert_eq!(applied["job"]["status"], "completed");
    assert_eq!(
        call(&core, instance, owner, "kb.merge.apply", apply)
            .await
            .unwrap(),
        applied
    );
    let denied = call(
        &core,
        instance,
        other,
        "kb.merge.get",
        json!({"job_id":plan["job"]["id"]}),
    )
    .await
    .unwrap_err();
    assert_eq!(denied.data.unwrap()["code"], "kb_grant_denied");
    let target = call(
        &core,
        instance,
        owner,
        "kb.item.get",
        json!({"scope":"global","id":ids[1]}),
    )
    .await
    .unwrap();
    assert_eq!(target["item"]["id"], ids[1]);
    assert_eq!(target["item"]["revision"], 2);
    assert_eq!(target["item"]["body"], "source body");
    assert_eq!(
        call(&core, instance, owner, "kb.item.get", json!({"id":ids[0]}))
            .await
            .unwrap(),
        before
    );
}

#[tokio::test]
async fn merge_archived_workspace_through_core_keeps_controls_and_client_grants_separate() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let mut store = Storage::open(&data, &workspace).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "Preserve stopped session")
        .unwrap()
        .id;
    let core = Core::new(store, 4);
    core.configure_kb(workspace.clone(), Default::default(), vec![data.clone()])
        .unwrap();
    let mut tools =
        progressive_agent::tools::ToolHost::new(&workspace, Default::default()).unwrap();
    tools.protect(&data).unwrap();
    core.configure_runtime(std::sync::Arc::new(tools), None, None, Default::default())
        .await
        .unwrap();
    core.initialized();
    let instance = Uuid::new_v4();
    let mut clients = Vec::new();
    for key in ["archive-owner", "archive-other"] {
        let opened = core
            .handle(instance, "client.open", json!({"key":key}))
            .await
            .unwrap();
        clients.push(serde_json::from_value::<Uuid>(opened["client_ref"].clone()).unwrap());
    }
    let owner = clients[0];
    let other = clients[1];
    let category = call(
        &core,
        instance,
        owner,
        "kb.category.create",
        json!({"scope":"workspace","name":"Archived current source"}),
    )
    .await
    .unwrap()["category"]["id"]
        .clone();
    let item=call(&core,instance,owner,"kb.item.create",json!({"scope":"workspace","category_id":category,"title":"Retained source","body":"Retained body","process":"steps","structure":"parts","relation_summary":"links","status":"active"})).await.unwrap()["item"]["id"].clone();
    let before = call(&core, instance, owner, "kb.item.get", json!({"id":item}))
        .await
        .unwrap();
    let info = call(&core, instance, owner, "workspace.get", json!({}))
        .await
        .unwrap()["workspace"]
        .clone();
    call(&core,instance,owner,"workspace.archive",json!({"workspace_id":info["workspace_id"],"expected_revision":info["revision"],"operation_id":Uuid::new_v4(),"confirm":true})).await.unwrap();
    let archived = call(&core, instance, owner, "workspace.get", json!({}))
        .await
        .unwrap();
    let stopped = call(
        &core,
        instance,
        owner,
        "session.state",
        json!({"session_id":session}),
    )
    .await
    .unwrap()["controls"]
        .clone();
    assert_eq!(stopped["user_stopped"], true);
    let preview = call(
        &core,
        instance,
        other,
        "kb.merge.preview",
        json!({"allow_archived_source":true}),
    )
    .await
    .unwrap();
    assert_eq!(
        preview["selection"]["source_policy"]["workspace_id"],
        info["workspace_id"]
    );
    assert_eq!(
        preview["selection"]["source_policy"]["workspace_lifecycle"],
        "archived"
    );
    let request =
        json!({"allow_archived_source":true,"expected_source_digest":preview["source_digest"]});
    assert_eq!(
        call(&core, instance, other, "kb.merge.plan", request.clone())
            .await
            .unwrap_err()
            .data
            .unwrap()["code"],
        "kb_grant_denied"
    );
    call(
        &core,
        instance,
        owner,
        "grant.grant",
        json!({"scopes":["read","write"]}),
    )
    .await
    .unwrap();
    let planned = call(&core, instance, owner, "kb.merge.plan", request)
        .await
        .unwrap();
    let apply =
        json!({"job_id":planned["job"]["id"],"plan_digest":planned["plan_digest"],"confirm":true});
    assert_eq!(
        call(&core, instance, other, "kb.merge.apply", apply.clone())
            .await
            .unwrap_err()
            .data
            .unwrap()["code"],
        "kb_grant_denied"
    );
    let result = call(&core, instance, owner, "kb.merge.apply", apply.clone())
        .await
        .unwrap();
    assert_eq!(result["job"]["status"], "completed");
    assert_eq!(
        call(&core, instance, owner, "kb.merge.apply", apply)
            .await
            .unwrap(),
        result
    );
    assert_eq!(
        call(&core, instance, owner, "workspace.get", json!({}))
            .await
            .unwrap(),
        archived
    );
    assert_eq!(
        call(
            &core,
            instance,
            owner,
            "session.state",
            json!({"session_id":session})
        )
        .await
        .unwrap()["controls"],
        stopped
    );
    assert_eq!(
        call(&core, instance, owner, "kb.item.get", json!({"id":item}))
            .await
            .unwrap(),
        before
    );
    let rejected = call(
        &core,
        instance,
        owner,
        "kb.item.update",
        json!({"id":item,"expected_revision":1,"body":"Forbidden"}),
    )
    .await
    .unwrap_err();
    assert_eq!(rejected.data.unwrap()["code"], "workspace_inactive");
    core.shutdown();
}
