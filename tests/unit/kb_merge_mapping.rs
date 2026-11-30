use super::*;
#[path = "kb_merge_groups.rs"]
mod group_tests;

fn collection_page_request(plan: &Value, source: Uuid, collection: &str, offset: u64) -> Value {
    json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],
        "expected_details_digest":plan["job"]["collection_details"]["digest"],
        "source_item_id":source,"collection":collection,"offset":offset,"limit":20})
}

#[test]
fn merge_collection_pages_cover_all_four_collections_and_remain_saved_after_target_changes() {
    let f = fixture();
    let category = f.category("Paged collections", None).0;
    let source = f.item(category, "Source", "source", "active").0;
    let target = global_item(&f, "Target", "target");
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let tags = (0..23)
        .map(|n| f.tag(&format!("Tag {n:02}")).0)
        .collect::<Vec<_>>();
    let labels = (0..23).map(|n| format!("Label {n:02}")).collect::<Vec<_>>();
    f.ok(
        "kb.item.update",
        json!({"id":source,"expected_revision":1,"tags":tags,"related_labels":labels}),
    );
    for n in 0..23 {
        f.ok("kb.evidence.add",json!({"item_id":source,"kind":"manual","locator":format!("source {n}"),"excerpt":"保存的界🙂证据"}));
        let other = global_item(&f, &format!("Outside {n}"), "outside");
        f.ok("kb.relation.create",json!({"scope":"global","from_item_id":other,"to_item_id":target,
            "relation_type":"association","process_note":format!("retain {n}"),"structure_note":"structure","confidence":0.5}));
    }
    let revision = collection_revision(&f, "global", target);
    let plan = f.ok("kb.merge.plan", request(source, target, revision));
    assert!(plan["job"]["collection_details"]["digest"].is_string());
    assert!(!plan.to_string().contains("\"record\""));
    let mut pages = Vec::new();
    for name in ["tags", "related_labels", "evidence", "relations"] {
        let first = f.ok(
            "kb.merge.collection.query",
            collection_page_request(&plan, source, name, 0),
        );
        let last = f.ok(
            "kb.merge.collection.query",
            collection_page_request(&plan, source, name, 20),
        );
        assert_eq!(first["total"], 23);
        assert_eq!(first["next_offset"], 20);
        assert_eq!(first["entries"].as_array().unwrap().len(), 20);
        assert_eq!(last["entries"].as_array().unwrap().len(), 3);
        assert!(last["next_offset"].is_null());
        assert_eq!(
            first["entries"],
            plan["target_changes"][0]["collection_changes"][name]["entries"]
        );
        let identities = first["entries"]
            .as_array()
            .unwrap()
            .iter()
            .chain(last["entries"].as_array().unwrap())
            .map(|row| {
                if name == "related_labels" {
                    row["after"]["sha256"].to_string()
                } else {
                    row["target_ref"].to_string()
                }
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(identities.len(), 23);
        assert_eq!(
            f.ok(
                "kb.merge.collection.query",
                collection_page_request(&plan, source, name, 23)
            )["entries"],
            json!([])
        );
        pages.push((name, first, last));
    }
    assert_eq!(apply(&f, &plan)["job"]["status"], "completed");
    f.ok("kb.item.update",json!({"scope":"global","id":target,"expected_revision":collection_revision(&f,"global",target),"tags":[],"related_labels":[]}));
    for (name, first, last) in pages {
        assert_eq!(
            f.ok(
                "kb.merge.collection.query",
                collection_page_request(&plan, source, name, 0)
            ),
            first
        );
        assert_eq!(
            f.ok(
                "kb.merge.collection.query",
                collection_page_request(&plan, source, name, 20)
            ),
            last
        );
    }
}

#[test]
fn merge_collection_pages_require_current_grant_and_exact_job_plan_source_and_page_arguments() {
    let f = fixture();
    let category = f.category("Pages", None).0;
    let source = f.item(category, "Source", "source", "active").0;
    let target = global_item(&f, "Target", "target");
    let grant = f.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = f.ok("kb.merge.plan", request(source, target, 1));
    let args = collection_page_request(&plan, source, "related_labels", 0);
    for (key, value) in [
        ("limit", json!(0)),
        ("limit", json!(21)),
        ("offset", json!(-1)),
        ("offset", json!(1)),
        ("collection", json!("body")),
        ("source_item_id", json!(Uuid::nil())),
        ("source_item_id", json!(Uuid::new_v4())),
        ("extra", json!(true)),
        ("plan_digest", json!("bad")),
    ] {
        let mut bad = args.clone();
        bad[key] = value;
        assert!(f.call("kb.merge.collection.query", bad).is_err(), "{key}");
    }
    for key in ["plan_digest", "expected_details_digest"] {
        let mut bad = args.clone();
        bad[key] = json!("0".repeat(64));
        assert_eq!(
            static_code(&f.err("kb.merge.collection.query", bad)),
            "kb_merge_collection_stale"
        );
    }
    let mut missing = args.clone();
    missing["job_id"] = json!(Uuid::new_v4());
    assert_eq!(
        static_code(&f.err("kb.merge.collection.query", missing)),
        "kb_merge_not_found"
    );
    let expected = f.ok("kb.merge.collection.query", args.clone());
    f.ok(
        "grant.revoke",
        json!({"grant_id":grant["grants"][0]["grant_id"]}),
    );
    let error = f.err("kb.merge.collection.query", args.clone());
    assert_eq!(static_code(&error), "kb_grant_denied");
    assert!(!serde_json::to_string(&error).unwrap().contains("entries"));
    f.ok("grant.grant", json!({"scopes":["read"]}));
    assert_eq!(f.ok("kb.merge.collection.query", args), expected);
}

fn global_item(fixture: &Fixture, title: &str, body: &str) -> Uuid {
    fixture.ok("grant.grant", json!({"scopes":["write"]}));
    let categories = fixture.ok("kb.category.list", json!({"scope":"workspace"}));
    let name = categories["categories"][0]["name"].as_str().unwrap();
    let existing = fixture.call("kb.category.create", json!({"scope":"global","name":name}));
    let category = match existing {
        Ok(value) => value["category"]["id"].clone(),
        Err(_) => {
            fixture.ok("grant.grant", json!({"scopes":["read"]}));
            fixture.ok("kb.category.list", json!({"scope":"global"}))["categories"][0]["id"].clone()
        }
    };
    let item = fixture.ok(
        "kb.item.create",
        json!({"scope":"global","category_id":category,
        "title":title,"body":body,"process":"source and steps","structure":"parts and hierarchy",
        "relation_summary":"links to other knowledge","confidence":0.5,"status":"active"}),
    );
    serde_json::from_value(item["item"]["id"].clone()).unwrap()
}

fn request(source: Uuid, target: Uuid, revision: u64) -> Value {
    json!({"item_ids":[source],"item_mappings":[{"source_item_id":source,
        "target_item_id":target,"expected_target_revision":revision}]})
}

fn apply(fixture: &Fixture, plan: &Value) -> Value {
    fixture.ok(
        "kb.merge.apply",
        json!({"job_id":plan["job"]["id"],
        "plan_digest":plan["plan_digest"],"confirm":true}),
    )
}

#[test]
fn merge_explicit_mapping_is_strict_and_rejects_ambiguous_batch_selection() {
    let fixture = fixture();
    let boundary = (0..65)
        .map(|_| {
            json!({"source_item_id":Uuid::new_v4(),
        "target_item_id":Uuid::new_v4(),"expected_target_revision":1})
        })
        .collect::<Vec<_>>();
    assert_eq!(
        static_code(&fixture.err("kb.merge.preview", json!({"item_mappings":&boundary[..64]}))),
        "kb_grant_denied"
    );
    assert_eq!(
        static_code(&fixture.err("kb.merge.preview", json!({"item_mappings":boundary}))),
        "kb_merge_mapping_invalid"
    );
    let source = Uuid::new_v4();
    let target = Uuid::new_v4();
    let valid = request(source, target, 1);
    let mapping = valid["item_mappings"][0].clone();
    let mut invalid = vec![
        json!([]),
        json!([{}]),
        json!([mapping.clone(), mapping.clone()]),
    ];
    for (field, value) in [
        ("source_item_id", json!(Uuid::nil())),
        ("target_item_id", json!(source)),
        ("target_item_id", json!(Uuid::nil())),
        ("expected_target_revision", json!(0)),
        ("expected_target_revision", json!(u64::MAX)),
        ("extra", json!(true)),
    ] {
        let mut changed = mapping.clone();
        changed[field] = value;
        invalid.push(json!([changed]));
    }
    let mut another = mapping.clone();
    another["source_item_id"] = json!(Uuid::new_v4());
    invalid.push(json!([mapping.clone(), another]));
    another = mapping.clone();
    another["target_item_id"] = json!(Uuid::new_v4());
    invalid.push(json!([mapping.clone(), another]));
    invalid.push(json!(vec![mapping; MAX_MERGE_PLAN_ITEMS + 1]));
    for mappings in invalid {
        for method in ["kb.merge.preview", "kb.merge.plan"] {
            let error = fixture.err(method, json!({"item_mappings":mappings}));
            assert_eq!(error.code, -32602);
        }
    }
    for method in ["kb.merge.preview", "kb.merge.plan"] {
        let mut mixed = valid.clone();
        mixed["update"] = json!({});
        assert_eq!(
            static_code(&fixture.err(method, mixed)),
            "kb_merge_mapping_invalid"
        );
    }
}

#[test]
fn merge_explicit_mapping_requires_grants_active_target_and_selected_source() {
    let fixture = fixture();
    let category = fixture.category("Sources", None).0;
    let source = fixture.item(category, "Source", "source body", "active").0;
    let other = fixture.item(category, "Other", "other body", "active").0;
    let target = global_item(&fixture, "Target", "target body");
    let params = request(source, target, 1);
    for method in ["kb.merge.preview", "kb.merge.plan"] {
        assert_eq!(
            static_code(&fixture.err(method, params.clone())),
            "kb_grant_denied"
        );
    }
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let mut not_selected = params.clone();
    not_selected["item_ids"] = json!([other]);
    assert_eq!(
        static_code(&fixture.err("kb.merge.preview", not_selected)),
        "kb_merge_update_item_invalid"
    );
    for missing in [other, Uuid::new_v4()] {
        assert_eq!(
            static_code(&fixture.err("kb.merge.plan", request(source, missing, 1))),
            "kb_merge_mapping_target_missing"
        );
    }
    fixture.ok(
        "kb.item.update",
        json!({"scope":"global","id":target,"expected_revision":1,"status":"draft"}),
    );
    assert_eq!(
        static_code(&fixture.err("kb.merge.preview", request(source, target, 2))),
        "kb_merge_mapping_target_inactive"
    );
    assert!(
        fixture.ok("kb.merge.list", json!({}))["jobs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn merge_explicit_mapping_retains_target_identity_and_multiple_origins_with_replay() {
    let fixture = fixture();
    let category = fixture.category("Sources", None).0;
    let first = fixture.item(category, "First", "first body", "active").0;
    let second = fixture.item(category, "Second", "second body", "active").0;
    let target = global_item(&fixture, "Target", "original body");
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let initial = [first, second].map(|id| fixture.ok("kb.item.get", json!({"id":id})));
    let independent = fixture.ok(
        "kb.evidence.add",
        json!({"scope":"global","item_id":target,
        "kind":"manual","locator":"independent","excerpt":"keep this"}),
    )["evidence"]["id"]
        .clone();
    let mut revision =
        fixture.ok("kb.item.get", json!({"scope":"global","id":target}))["item"]["revision"]
            .as_u64()
            .unwrap();
    let mut jobs = Vec::new();
    for source in [first, second] {
        let params = request(source, target, revision);
        let preview = fixture.ok("kb.merge.preview", params.clone());
        assert_eq!(preview["actions"]["update"], 1);
        assert_eq!(preview["actions"]["create"], 0);
        let plan = fixture.ok("kb.merge.plan", params);
        assert_eq!(plan["units"][0]["target_id"], json!(target));
        assert_eq!(plan["units"][0]["base_target_revision"], json!(revision));
        let applied = apply(&fixture, &plan);
        assert_eq!(applied["job"]["status"], "completed");
        assert_eq!(apply(&fixture, &plan), applied);
        jobs.push(plan["job"]["id"].clone());
        revision += 1;
    }
    let final_item = fixture.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(final_item["item"]["id"], json!(target));
    assert_eq!(final_item["item"]["revision"], json!(revision));
    assert_eq!(final_item["item"]["body"], "second body");
    assert_eq!(final_item["item"]["evidence"][0]["id"], independent);
    for (index, source) in [first, second].iter().enumerate() {
        assert_eq!(
            fixture.ok("kb.item.get", json!({"id":source})),
            initial[index]
        );
        let job = fixture.ok("kb.merge.get", json!({"job_id":jobs[index]}));
        assert_eq!(job["job"]["units"][0]["source_ref"], json!(source));
        assert_eq!(job["job"]["units"][0]["target_id"], json!(target));
    }
    let legacy = fixture.ok("kb.merge.preview", json!({"item_ids":[first],"update":{}}));
    assert!(
        legacy["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["code"] == "kb_merge_history_ambiguous")
    );
}

#[test]
fn merge_explicit_mapping_registers_equal_content_origin_once() {
    let fixture = fixture();
    let category = fixture.category("Sources", None).0;
    let source = fixture.item(category, "Same", "same body", "active").0;
    let target = global_item(&fixture, "Same", "same body");
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let first = fixture.ok("kb.merge.plan", request(source, target, 1));
    assert_eq!(apply(&fixture, &first)["job"]["status"], "completed");
    let target_item = fixture.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(target_item["item"]["revision"], 2);
    let revisions = fixture.ok(
        "kb.revision.list",
        json!({"scope":"global","item_id":target}),
    );
    assert_eq!(
        revisions["revisions"][0]["changed"]["merge"]["fields"],
        json!(["source"])
    );
    let second = fixture.ok("kb.merge.plan", request(source, target, 2));
    let applied = apply(&fixture, &second);
    assert_eq!(applied["job"]["units"][0]["status"], "skipped");
    assert_eq!(
        fixture.ok("kb.item.get", json!({"scope":"global","id":target})),
        target_item
    );
}

#[test]
fn merge_explicit_mapping_refuses_stale_preview_and_stale_apply_without_overwrite() {
    let fixture = fixture();
    let category = fixture.category("Sources", None).0;
    let source = fixture.item(category, "Source", "source body", "active").0;
    let target = global_item(&fixture, "Target", "original body");
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    fixture.ok("kb.merge.preview", request(source, target, 1));
    fixture.ok(
        "kb.item.update",
        json!({"scope":"global","id":target,"expected_revision":1,"body":"independent edit"}),
    );
    for method in ["kb.merge.preview", "kb.merge.plan"] {
        assert_eq!(
            static_code(&fixture.err(method, request(source, target, 1))),
            "kb_merge_mapping_revision_mismatch"
        );
    }
    let plan = fixture.ok("kb.merge.plan", request(source, target, 2));
    fixture.ok(
        "kb.item.update",
        json!({"scope":"global","id":target,"expected_revision":2,"body":"another edit"}),
    );
    let before = fixture.ok("kb.item.get", json!({"scope":"global","id":target}));
    let error = fixture.err(
        "kb.merge.apply",
        json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"confirm":true}),
    );
    assert_eq!(static_code(&error), "kb_merge_target_stale");
    assert_eq!(
        fixture.ok("kb.item.get", json!({"scope":"global","id":target})),
        before
    );
}

#[test]
fn merge_explicit_mapping_reuses_evidence_only_for_the_selected_target() {
    let fixture = fixture();
    let category = fixture.category("Sources", None).0;
    let source = fixture.item(category, "Source", "source body", "active").0;
    fixture.ok(
        "kb.evidence.add",
        json!({"item_id":source,"kind":"manual","locator":"source","excerpt":"source evidence"}),
    );
    let first = global_item(&fixture, "First target", "first original");
    let second = global_item(&fixture, "Second target", "second original");
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    for target in [first, second] {
        let plan = fixture.ok("kb.merge.plan", request(source, target, 1));
        assert_eq!(apply(&fixture, &plan)["job"]["status"], "completed");
    }
    let before_first = fixture.ok("kb.item.get", json!({"scope":"global","id":first}));
    let before_second = fixture.ok("kb.item.get", json!({"scope":"global","id":second}));
    assert_ne!(
        before_first["item"]["evidence"][0]["id"],
        before_second["item"]["evidence"][0]["id"]
    );
    let revision = before_second["item"]["revision"].as_u64().unwrap();
    let plan = fixture.ok("kb.merge.plan", request(source, second, revision));
    let applied = apply(&fixture, &plan);
    assert_eq!(applied["job"]["status"], "completed");
    assert_eq!(applied["job"]["units"][0]["status"], "skipped");
    assert_eq!(
        fixture.ok("kb.item.get", json!({"scope":"global","id":first})),
        before_first
    );
    assert_eq!(
        fixture.ok("kb.item.get", json!({"scope":"global","id":second})),
        before_second
    );
}

#[test]
fn merge_explicit_mapping_operation_replay_freezes_the_target_choice() {
    let fixture = fixture();
    let category = fixture.category("Sources", None).0;
    let source = fixture.item(category, "Source", "source body", "active").0;
    let target = global_item(&fixture, "Target", "original");
    let other = global_item(&fixture, "Other", "other original");
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let mut params = request(source, target, 1);
    params["operation_id"] = json!(Uuid::new_v4());
    let plan = fixture.ok("kb.merge.plan", params.clone());
    assert_eq!(fixture.ok("kb.merge.plan", params.clone()), plan);
    params["item_mappings"][0]["target_item_id"] = json!(other);
    assert!(fixture.call("kb.merge.plan", params).is_err());
    assert_eq!(
        fixture.ok("kb.merge.list", json!({}))["jobs"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(apply(&fixture, &plan)["job"]["status"], "completed");
    assert_eq!(
        fixture.ok("kb.item.get", json!({"scope":"global","id":other}))["item"]["body"],
        "other original"
    );
}

#[test]
fn merge_explicit_mapping_reopen_preserves_the_plan_but_requires_fresh_authority_and_confirmation()
{
    let fixture = fixture();
    let category = fixture.category("Sources", None).0;
    let source = fixture.item(category, "Source", "source body", "active").0;
    let target = global_item(&fixture, "Target", "original");
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = fixture.ok("kb.merge.plan", request(source, target, 1));
    let collection_args = collection_page_request(&plan, source, "related_labels", 0);
    let saved_page = fixture.ok("kb.merge.collection.query", collection_args.clone());
    let Fixture {
        _root,
        storage,
        service,
        workspace,
        protected_roots,
    } = fixture;
    let data = _root.path().join("data");
    drop(service);
    drop(storage);
    let reopened = KbService::new(
        Arc::new(Mutex::new(Storage::open(&data, &workspace).unwrap())),
        &workspace,
        KbLimits::default(),
        protected_roots,
    )
    .unwrap();
    assert_eq!(
        static_code(
            &reopened
                .handle(
                    "kb.merge.collection.query",
                    collection_args.clone(),
                    SUBJECT
                )
                .unwrap_err()
        ),
        "kb_grant_denied"
    );
    let params =
        json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"confirm":true});
    assert_eq!(
        static_code(
            &reopened
                .handle("kb.merge.apply", params.clone(), SUBJECT)
                .unwrap_err()
        ),
        "kb_grant_denied"
    );
    reopened
        .handle("grant.grant", json!({"scopes":["read","write"]}), SUBJECT)
        .unwrap();
    assert_eq!(
        reopened
            .handle("kb.merge.collection.query", collection_args, SUBJECT)
            .unwrap(),
        saved_page
    );
    let mut unconfirmed = params.clone();
    unconfirmed["confirm"] = json!(false);
    assert!(
        reopened
            .handle("kb.merge.apply", unconfirmed, SUBJECT)
            .is_err()
    );
    let before = reopened
        .handle(
            "kb.item.get",
            json!({"scope":"global","id":target}),
            SUBJECT,
        )
        .unwrap();
    assert_eq!(before["item"]["revision"], 1);
    let applied = reopened
        .handle("kb.merge.apply", params.clone(), SUBJECT)
        .unwrap();
    assert_eq!(applied["job"]["status"], "completed");
    assert_eq!(applied["job"]["target_changes"], plan["target_changes"]);
    assert_eq!(
        applied["job"]["selection"]["update"]["item_mappings"],
        request(source, target, 1)["item_mappings"]
    );
    assert_eq!(
        reopened.handle("kb.merge.apply", params, SUBJECT).unwrap(),
        applied
    );
}

#[test]
fn merge_explicit_mapping_operation_normalizes_mapping_order() {
    let fixture = fixture();
    let category = fixture.category("Sources", None).0;
    let first = fixture.item(category, "First", "first body", "active").0;
    let second = fixture.item(category, "Second", "second body", "active").0;
    let target_first = global_item(&fixture, "Target first", "original");
    let target_second = global_item(&fixture, "Target second", "original");
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let mappings = json!([
        request(first, target_first, 1)["item_mappings"][0],
        request(second, target_second, 1)["item_mappings"][0]
    ]);
    let mut params =
        json!({"item_ids":[first,second],"item_mappings":mappings,"operation_id":Uuid::new_v4()});
    let plan = fixture.ok("kb.merge.plan", params.clone());
    params["item_ids"].as_array_mut().unwrap().reverse();
    params["item_mappings"].as_array_mut().unwrap().reverse();
    assert_eq!(fixture.ok("kb.merge.plan", params), plan);
    assert_eq!(apply(&fixture, &plan)["job"]["status"], "completed");
}

#[test]
fn merge_explicit_mapping_relation_history_is_bound_to_both_selected_endpoints() {
    let fixture = fixture();
    let category = fixture.category("Sources", None).0;
    let first = fixture.item(category, "First", "first body", "active").0;
    let second = fixture.item(category, "Second", "second body", "active").0;
    let relation = fixture.ok(
        "kb.relation.create",
        json!({"from_item_id":first,"to_item_id":second,
        "relation_type":"association","process_note":"old process","structure_note":"structure",
        "confidence":0.8,"evidence_ids":[]}),
    )["relation"]["id"]
        .as_str()
        .unwrap()
        .parse::<Uuid>()
        .unwrap();
    let targets = [
        global_item(&fixture, "Target A", "original"),
        global_item(&fixture, "Target B", "original"),
        global_item(&fixture, "Target C", "original"),
        global_item(&fixture, "Target D", "original"),
    ];
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let map_request = |a, b, ar, br| {
        json!({"item_ids":[first,second],"item_mappings":[
        request(first,a,ar)["item_mappings"][0],request(second,b,br)["item_mappings"][0]]})
    };
    for pair in targets.chunks(2) {
        let plan = fixture.ok("kb.merge.plan", map_request(pair[0], pair[1], 1, 1));
        assert_eq!(apply(&fixture, &plan)["job"]["status"], "completed");
    }
    let graph = |target| {
        fixture.ok(
            "kb.relation.list",
            json!({"scope":"global","item_id":target,"depth":1}),
        )
    };
    let old_first = graph(targets[0]);
    let old_second = graph(targets[2]);
    assert_ne!(old_first["edges"][0]["id"], old_second["edges"][0]["id"]);
    fixture
        .storage
        .lock()
        .unwrap()
        .kb_test_set_relation_process_note(KbScope::Workspace, relation, "new process")
        .unwrap();
    let rev = |id| {
        fixture.ok("kb.item.get", json!({"scope":"global","id":id}))["item"]["revision"]
            .as_u64()
            .unwrap()
    };
    let plan = fixture.ok(
        "kb.merge.plan",
        map_request(targets[2], targets[3], rev(targets[2]), rev(targets[3])),
    );
    assert_eq!(apply(&fixture, &plan)["job"]["status"], "completed");
    assert_eq!(graph(targets[0]), old_first);
    let updated = graph(targets[2]);
    assert_eq!(updated["edges"][0]["id"], old_second["edges"][0]["id"]);
    assert_eq!(updated["edges"][0]["process_note"], "new process");
}

#[test]
fn merge_explicit_mapping_freezes_bounded_field_changes_and_full_value_fingerprints() {
    use sha2::{Digest, Sha256};
    let fixture = fixture();
    let category = fixture.category("Sources", None).0;
    let body = "界🙂\t\"".repeat(5000);
    let source = fixture.item(category, "Source", &body, "active").0;
    let target = global_item(&fixture, "Target", &"before".repeat(6000));
    fixture.ok("grant.grant", json!({"scopes":["read"]}));
    let params = request(source, target, 1);
    let preview = fixture.ok("kb.merge.preview", params.clone());
    let changes = &preview["target_changes"];
    assert_eq!(changes[0]["append_source"], true);
    let replacement = changes[0]["replacements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|field| field["field"] == "body")
        .unwrap();
    assert_eq!(replacement["after"]["bytes"], json!(body.len()));
    assert_eq!(
        replacement["after"]["sha256"],
        json!(format!("{:x}", Sha256::digest(body.as_bytes())))
    );
    assert_eq!(replacement["after"]["truncated"], true);
    assert!(replacement["after"]["excerpt"].as_str().unwrap().len() <= 128);
    assert!(serde_json::to_vec(&preview).unwrap().len() < 16384);
    let plan = fixture.ok("kb.merge.plan", params);
    assert_eq!(plan["target_changes"], *changes);
    assert_eq!(plan["job"]["target_changes"], *changes);
    let applied = apply(&fixture, &plan);
    assert_eq!(applied["job"]["target_changes"], *changes);
    assert_eq!(
        fixture.ok("kb.merge.get", json!({"job_id":plan["job"]["id"]}))["job"]["target_changes"],
        *changes
    );
    assert_eq!(
        fixture.ok("kb.item.get", json!({"scope":"global","id":target}))["item"]["body"],
        body
    );
}

#[test]
fn merge_explicit_mapping_oversize_preview_and_plan_fail_without_persisting_a_job() {
    let fixture = fixture();
    fixture.ok("grant.grant", json!({"scopes":["read","write"]}));
    let source_category = fixture.category("Quota source", None).0;
    let target_category = fixture.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Quota source"}),
    )["category"]["id"]
        .clone();
    let mut mappings = Vec::new();
    let mut sources = Vec::new();
    let mut targets = Vec::new();
    for index in 0..64 {
        let mut pair = Vec::new();
        for (scope, category, ch) in [
            ("workspace", json!(source_category), '\u{1}'),
            ("global", target_category.clone(), '\u{2}'),
        ] {
            let value = ch.to_string().repeat(128);
            let item = fixture.ok(
                "kb.item.create",
                json!({"scope":scope,"category_id":category,
                "title":format!("{index}:{value}"),"body":value,"process":value,"structure":value,
                "relation_summary":value,"status":"active"}),
            );
            pair.push(item["item"]["id"].clone());
        }
        sources.push(pair[0].clone());
        targets.push(pair[1].clone());
        mappings.push(
            json!({"source_item_id":pair[0],"target_item_id":pair[1],"expected_target_revision":1}),
        );
    }
    let params = json!({"item_ids":sources,"item_mappings":mappings});
    for method in ["kb.merge.preview", "kb.merge.plan"] {
        assert_eq!(
            static_code(&fixture.err(method, params.clone())),
            "kb_merge_quota"
        );
    }
    assert!(
        fixture.ok("kb.merge.list", json!({}))["jobs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        fixture.ok("kb.item.get", json!({"scope":"global","id":targets[0]}))["item"]["revision"],
        1
    );
    let small = json!({"item_ids":[sources[0]],"item_mappings":[mappings[0]]});
    fixture.ok("kb.merge.preview", small.clone());
    let plan = fixture.ok("kb.merge.plan", small);
    assert_eq!(apply(&fixture, &plan)["job"]["status"], "completed");
}

#[test]
fn merge_collection_labels_use_the_database_key_and_preserve_target_spelling() {
    let f = fixture();
    let category = f.category("Labels", None).0;
    let source = f.item(category, "Source", "source body", "active").0;
    let target = global_item(&f, "Target", "target body");
    f.ok("grant.grant", json!({"scopes":["read"]}));
    f.ok(
        "kb.item.update",
        json!({"id":source,"expected_revision":1,
        "related_labels":[" Shared ","NEW","İSTANBUL"]}),
    );
    f.ok(
        "kb.item.update",
        json!({"scope":"global","id":target,"expected_revision":1,
        "related_labels":["shared","Independent","i\u{307}stanbul"]}),
    );
    let before = f.ok("kb.item.get", json!({"id":source}));
    let plan = f.ok("kb.merge.plan", request(source, target, 2));
    assert_eq!(apply(&f, &plan)["job"]["status"], "completed");
    let after = f.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(
        after["item"]["related_labels"],
        json!(["Independent", "i\u{307}stanbul", "NEW", "shared"])
    );
    assert_eq!(f.ok("kb.item.get", json!({"id":source})), before);
    let again = f.ok(
        "kb.merge.plan",
        request(source, target, after["item"]["revision"].as_u64().unwrap()),
    );
    assert_eq!(apply(&f, &again)["job"]["units"][0]["status"], "skipped");
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":target})),
        after
    );
}

fn collection_revision(f: &Fixture, scope: &str, item: Uuid) -> u64 {
    f.ok("kb.item.get", json!({"scope":scope,"id":item}))["item"]["revision"]
        .as_u64()
        .unwrap()
}

#[test]
fn merge_collection_tags_and_labels_describe_actual_union_and_saved_plan() {
    let f = fixture();
    let category = f.category("Collections", None).0;
    let source = f.item(category, "Source", "source", "active").0;
    let target = global_item(&f, "Target", "target");
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let shared = f.tag("Shared").0;
    let new_tag = f.tag("New").0;
    let target_shared =
        f.ok("kb.tag.create", json!({"scope":"global","name":"shared"}))["tag"]["id"].clone();
    let independent = f.ok(
        "kb.tag.create",
        json!({"scope":"global","name":"Independent"}),
    )["tag"]["id"]
        .clone();
    f.ok("kb.item.update",json!({"id":source,"expected_revision":1,"tags":[shared,new_tag],"related_labels":["Shared","new"]}));
    f.ok(
        "kb.item.update",
        json!({"scope":"global","id":target,"expected_revision":1,
        "tags":[target_shared,independent],"related_labels":["shared","independent"]}),
    );
    let before = f.ok("kb.item.get", json!({"id":source}));
    let params = request(source, target, 2);
    let preview = f.ok("kb.merge.preview", params.clone());
    let changes = preview["target_changes"].clone();
    for name in ["tags", "related_labels"] {
        let section = &changes[0]["collection_changes"][name];
        assert_eq!(
            section["counts"],
            json!({"add":1,"update":0,"unchanged":1,"retain":1,"conflict":0})
        );
        assert_eq!(section["entries"].as_array().unwrap().len(), 3);
        assert_eq!(section["truncated"], false);
    }
    let tag = changes[0]["collection_changes"]["tags"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["action"] == "unchanged")
        .unwrap();
    assert_eq!(tag["target_ref"], target_shared);
    assert_eq!(tag["after"]["excerpt"], "shared");
    let plan = f.ok("kb.merge.plan", params);
    assert_eq!(plan["target_changes"], changes);
    assert_eq!(apply(&f, &plan)["job"]["target_changes"], changes);
    let after = f.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(after["item"]["tags"].as_array().unwrap().len(), 3);
    assert_eq!(
        after["item"]["related_labels"],
        json!(["independent", "new", "shared"])
    );
    assert_eq!(f.ok("kb.item.get", json!({"id":source})), before);
    f.ok("kb.item.update",json!({"scope":"global","id":target,"expected_revision":after["item"]["revision"],"related_labels":[]}));
    assert_eq!(
        f.ok("kb.merge.get", json!({"job_id":plan["job"]["id"]}))["job"]["target_changes"],
        changes
    );
}

#[test]
fn merge_collection_evidence_add_update_unchanged_and_independent_retention_match_apply() {
    let f = fixture();
    let category = f.category("Evidence", None).0;
    let source = f.item(category, "Source", "source", "active").0;
    let target = global_item(&f, "Target", "target");
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let ev = f.ok(
        "kb.evidence.add",
        json!({"item_id":source,"kind":"manual","locator":"source","excerpt":"before"}),
    )["evidence"]["id"]
        .clone();
    let independent=f.ok("kb.evidence.add",json!({"scope":"global","item_id":target,"kind":"manual","locator":"independent","excerpt":"keep"}))["evidence"]["id"].clone();
    let first = f.ok(
        "kb.merge.plan",
        request(source, target, collection_revision(&f, "global", target)),
    );
    let initial = &first["target_changes"][0]["collection_changes"]["evidence"];
    assert_eq!(initial["counts"]["add"], 1);
    assert_eq!(initial["counts"]["retain"], 1);
    assert_eq!(apply(&f, &first)["job"]["status"], "completed");
    let same = f.ok(
        "kb.merge.preview",
        request(source, target, collection_revision(&f, "global", target)),
    );
    assert_eq!(
        same["target_changes"][0]["collection_changes"]["evidence"]["counts"]["unchanged"],
        1
    );
    let excerpt = "界🙂".repeat(80);
    let proposal=f.ok("kb.proposal.create",json!({"target_item_id":source,"base_revision":collection_revision(&f,"workspace",source),
        "candidate":{"evidence":[{"id":ev,"kind":"manual","locator":"source","excerpt":excerpt}]},"reason":"update source evidence"}));
    f.ok(
        "kb.proposal.approve",
        json!({"proposal_id":proposal["proposal"]["id"],"expected_revision":1}),
    );
    let before = f.ok("kb.item.get", json!({"id":source}));
    let update = f.ok(
        "kb.merge.plan",
        request(source, target, collection_revision(&f, "global", target)),
    );
    let section = &update["target_changes"][0]["collection_changes"]["evidence"];
    assert_eq!(section["counts"]["update"], 1);
    assert_eq!(section["counts"]["retain"], 1);
    let change = section["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["action"] == "update")
        .unwrap();
    assert_eq!(change["source_ref"], ev);
    assert_eq!(change["after"]["truncated"], true);
    assert!(change["after"]["excerpt"].as_str().unwrap().len() <= 128);
    assert_eq!(apply(&f, &update)["job"]["status"], "completed");
    let after = f.ok("kb.item.get", json!({"scope":"global","id":target}));
    let evidence = after["item"]["evidence"].as_array().unwrap();
    assert_eq!(evidence.len(), 2);
    assert!(
        evidence
            .iter()
            .any(|row| row["id"] == independent && row["excerpt"] == "keep")
    );
    assert!(
        evidence
            .iter()
            .any(|row| row["id"] == change["target_ref"] && row["excerpt"] == excerpt)
    );
    assert_eq!(f.ok("kb.item.get", json!({"id":source})), before);
}

#[test]
fn merge_collection_relations_project_actual_endpoints_and_retain_independent_incoming_edge() {
    let f = fixture();
    let category = f.category("Relations", None).0;
    let first = f.item(category, "First", "first", "active").0;
    let second = f.item(category, "Second", "second", "active").0;
    let source_relation=f.ok("kb.relation.create",json!({"from_item_id":first,"to_item_id":second,
        "relation_type":"association","process_note":"source relation","structure_note":"structure","confidence":0.8,"evidence_ids":[]}))["relation"]["id"].clone();
    let a = global_item(&f, "A", "a");
    let b = global_item(&f, "B", "b");
    let outside = global_item(&f, "Outside", "outside");
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let independent=f.ok("kb.relation.create",json!({"scope":"global","from_item_id":outside,"to_item_id":a,
        "relation_type":"association","process_note":"keep incoming","structure_note":"structure","confidence":0.6,"evidence_ids":[]}))["relation"]["id"].clone();
    let params = || {
        json!({"item_ids":[first,second],"item_mappings":[
        request(first,a,collection_revision(&f,"global",a))["item_mappings"][0],
        request(second,b,collection_revision(&f,"global",b))["item_mappings"][0]]})
    };
    let plan = f.ok("kb.merge.plan", params());
    let row = plan["target_changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["source_item_id"] == json!(first))
        .unwrap();
    let relations = &row["collection_changes"]["relations"];
    assert_eq!(relations["counts"]["add"], 1);
    assert_eq!(relations["counts"]["retain"], 1);
    assert!(
        relations["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["target_ref"] == independent && row["action"] == "retain")
    );
    let source_entry = relations["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["source_ref"] == source_relation)
        .unwrap();
    let target_relation = source_entry["target_ref"].clone();
    assert_eq!(apply(&f, &plan)["job"]["status"], "completed");
    let same = f.ok("kb.merge.preview", params());
    assert!(
        same["target_changes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["collection_changes"]["relations"]["counts"]["unchanged"] == 1)
    );
    f.storage
        .lock()
        .unwrap()
        .kb_test_set_relation_process_note(
            KbScope::Workspace,
            serde_json::from_value(source_relation).unwrap(),
            "changed source relation",
        )
        .unwrap();
    let update = f.ok("kb.merge.plan", params());
    assert!(
        update["target_changes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["collection_changes"]["relations"]["counts"]["update"] == 1)
    );
    assert_eq!(apply(&f, &update)["job"]["status"], "completed");
    let graph = f.ok(
        "kb.relation.incidents",
        json!({"scope":"global","item_id":a,"limit":20}),
    );
    assert!(
        graph["relations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == independent)
    );
    assert!(
        graph["relations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == target_relation)
    );
}

#[test]
fn merge_collection_truncation_is_explicit_and_counts_all_labels() {
    let f = fixture();
    let category = f.category("Bounded", None).0;
    let source = f.item(category, "Source", "source", "active").0;
    let target = global_item(&f, "Target", "target");
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let labels = (0..21)
        .map(|i| format!("{}-{i:02}", "界".repeat(40)))
        .collect::<Vec<_>>();
    f.ok(
        "kb.item.update",
        json!({"id":source,"expected_revision":1,"related_labels":labels}),
    );
    let preview = f.ok("kb.merge.preview", request(source, target, 1));
    let details = &preview["target_changes"][0]["collection_changes"]["related_labels"];
    assert_eq!(details["total"], 21);
    assert_eq!(details["counts"]["add"], 21);
    assert_eq!(details["entries"].as_array().unwrap().len(), 20);
    assert_eq!(details["truncated"], true);
    for row in details["entries"].as_array().unwrap() {
        assert_eq!(row["after"]["truncated"], false);
        assert!(row["after"]["excerpt"].as_str().unwrap().len() <= 128);
    }
    let plan = f.ok("kb.merge.plan", request(source, target, 1));
    assert_eq!(apply(&f, &plan)["job"]["status"], "completed");
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":target}))["item"]["related_labels"]
            .as_array()
            .unwrap()
            .len(),
        21
    );
}

#[test]
fn merge_collection_relation_conflict_is_distinct_from_update_and_keeps_target_contents() {
    let f = fixture();
    let category = f.category("Conflict", None).0;
    let first = f.item(category, "First", "first", "active").0;
    let second = f.item(category, "Second", "second", "active").0;
    f.ok("kb.relation.create",json!({"from_item_id":first,"to_item_id":second,"relation_type":"association",
        "process_note":"source relation","structure_note":"structure","confidence":0.8,"evidence_ids":[]}));
    let a = global_item(&f, "A", "a");
    let b = global_item(&f, "B", "b");
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let independent=f.ok("kb.relation.create",json!({"scope":"global","from_item_id":a,"to_item_id":b,
        "relation_type":"association","process_note":"independent relation","structure_note":"structure","confidence":0.2,"evidence_ids":[]}))["relation"]["id"].clone();
    let before = f.ok(
        "kb.relation.incidents",
        json!({"scope":"global","item_id":a,"limit":20}),
    );
    let params = json!({"item_ids":[first,second],"item_mappings":[
        request(first,a,collection_revision(&f,"global",a))["item_mappings"][0],
        request(second,b,collection_revision(&f,"global",b))["item_mappings"][0]]});
    let preview = f.ok("kb.merge.preview", params.clone());
    assert_eq!(preview["conflicts"].as_array().unwrap().len(), 1);
    for item in preview["target_changes"].as_array().unwrap() {
        let section = &item["collection_changes"]["relations"];
        assert_eq!(section["counts"]["conflict"], 1);
        assert_eq!(section["counts"]["update"], 0);
        assert_eq!(section["entries"][0]["target_ref"], independent);
        assert_ne!(
            section["entries"][0]["before"]["sha256"],
            section["entries"][0]["after"]["sha256"]
        );
    }
    let plan = f.ok("kb.merge.plan", params);
    let result = f.ok(
        "kb.merge.apply",
        json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"confirm":true}),
    );
    assert_eq!(result["job"]["status"], "partial");
    assert!(
        result["job"]["units"]
            .as_array()
            .unwrap()
            .iter()
            .any(|unit| unit["kind"] == "relation"
                && unit["error"]["code"] == "kb_merge_relation_conflict")
    );
    assert_eq!(
        f.ok(
            "kb.relation.incidents",
            json!({"scope":"global","item_id":a,"limit":20})
        )["relations"],
        before["relations"]
    );
}
