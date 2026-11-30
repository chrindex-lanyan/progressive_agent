use super::*;

#[test]
fn global_kb_model_collections_require_only_write_grant_and_replay_without_reapplying() {
    let f = fixture();
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let category = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Global collections"}),
    )["category"]["id"]
        .clone();
    let target=f.ok("kb.item.create",json!({"scope":"global","category_id":category,"title":"Target","body":"body","process":"p","structure":"s","relation_summary":"r","status":"active"}))["item"].clone();
    let (session, workspace, source) = identity(&f, "global collections");
    let (other, _, _) = identity(&f, "other collections");
    let access = HistoryAccess::default();
    let operation = Uuid::new_v4();
    let args = json!({"target_item_id":target["id"],"base_revision":target["revision"],"reason":"review evidence","candidate":{"collection_patch":{"evidence":{"upsert":[{"kind":"manual","locator":"source","excerpt":"model evidence"}]}}}});
    let call = |consumer, call, args| {
        f.service.model_global_write(
            write_request(consumer, call, "kb.global.proposal.create", args),
            &access,
            &|| Ok(()),
        )
    };
    // A user client's broad global grant never grants model authority.
    assert!(call(session, operation, args.clone()).is_err());
    let client = Uuid::new_v4();
    let read = access
        .grant_model_global_kb(
            client,
            workspace,
            session,
            source.clone(),
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    assert!(call(session, operation, args.clone()).is_err());
    let write = access
        .grant_model_global_kb_write(
            client,
            workspace,
            session,
            source.clone(),
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let (pending, audit) = call(session, operation, args.clone()).unwrap();
    assert_eq!(pending["applied"], false);
    assert_eq!(audit.payload["version"], 6);
    assert_eq!(audit.payload["grant_ids"], json!([source.global_scope_id]));
    assert_eq!(audit.payload["write_grant_id"], json!(write.grant_id));
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":target["id"]}))["item"],
        target
    );
    grants(&access, other, workspace, source.clone());
    assert!(call(other, operation, args.clone()).is_err());
    let local = f.category("Local", None).0;
    let local = f.item(local, "Local", "body", "active").0;
    let mut wrong = args.clone();
    wrong["target_item_id"] = json!(local);
    assert!(call(session, Uuid::new_v4(), wrong).is_err());
    f.ok(
        "kb.proposal.approve",
        json!({"scope":"global","proposal_id":pending["proposal_id"],"expected_revision":1}),
    );
    let approved = f.ok("kb.item.get", json!({"scope":"global","id":target["id"]}))["item"].clone();
    assert_eq!(approved["evidence"].as_array().unwrap().len(), 1);
    assert_eq!(approved["evidence"][0]["excerpt"], "model evidence");
    assert_eq!(call(session, operation, args.clone()).unwrap().0, pending);
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":target["id"]}))["item"],
        approved
    );
    access
        .revoke_model_global_kb(client, write.grant_id)
        .unwrap();
    assert!(call(session, operation, args.clone()).is_err());
    access.check_consumer(workspace, session).unwrap();
    access
        .grant_model_global_kb_write(
            client,
            workspace,
            session,
            source,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    access
        .revoke_model_global_kb(client, read.grant_id)
        .unwrap();
    assert_eq!(call(session, operation, args).unwrap().0, pending);
    assert_eq!(
        f.ok("kb.proposal.list", json!({"scope":"global"}))["total"],
        1
    );
}
