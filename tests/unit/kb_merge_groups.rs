use super::*;

fn group_request(sources: &[Uuid], primary: Uuid, target: Uuid, revision: u64) -> Value {
    json!({"item_ids":sources,"item_groups":[{"source_item_ids":sources,"primary_source_item_id":primary,
        "target_item_id":target,"expected_target_revision":revision}]})
}

fn relation(f: &Fixture, from: Uuid, to: Uuid) -> Uuid {
    serde_json::from_value(f.ok("kb.relation.create",json!({"from_item_id":from,"to_item_id":to,
        "relation_type":"association","process_note":"source edge","structure_note":"structure","confidence":0.8}))["relation"]["id"].clone()).unwrap()
}

fn check_group_relation_resume_revision(public_resume: bool) {
    for independent_edit in [false, true] {
        let f = fixture();
        let category = f.category("Relation resume revision", None).0;
        let sources = (0..4)
            .map(|n| f.item(category, &format!("Source {n}"), "body", "active").0)
            .collect::<Vec<_>>();
        let edges = [
            relation(&f, sources[0], sources[2]),
            relation(&f, sources[1], sources[3]),
        ];
        let targets = (0..3)
            .map(|n| global_item(&f, &format!("Target {n}"), "old"))
            .collect::<Vec<_>>();
        f.ok("grant.grant", json!({"scopes":["read"]}));
        let params = || {
            json!({"item_ids":sources,"item_groups":[
            group_request(&sources[..2],sources[0],targets[0],collection_revision(&f,"global",targets[0]))["item_groups"][0],
            group_request(&sources[2..3],sources[2],targets[1],collection_revision(&f,"global",targets[1]))["item_groups"][0],
            group_request(&sources[3..],sources[3],targets[2],collection_revision(&f,"global",targets[2]))["item_groups"][0]]})
        };
        let initial = f.ok("kb.merge.plan", params());
        assert_eq!(apply(&f, &initial)["job"]["status"], "completed");
        for edge in edges {
            f.storage
                .lock()
                .unwrap()
                .kb_test_set_relation_process_note(KbScope::Workspace, edge, "revised edge")
                .unwrap();
        }
        let plan = f.ok("kb.merge.plan", params());
        let job: Uuid = serde_json::from_value(plan["job"]["id"].clone()).unwrap();
        let digest = plan["plan_digest"].as_str().unwrap();
        f.storage
            .lock()
            .unwrap()
            .kb_merge_apply_start(
                KbScope::Workspace,
                job,
                digest,
                "test",
                &KbLimits::default(),
            )
            .unwrap();
        let mut first_relation = None;
        for _ in 0..plan["units"].as_array().unwrap().len() {
            let step = f
                .storage
                .lock()
                .unwrap()
                .kb_merge_apply_step(KbScope::Workspace, job, "test", &KbLimits::default())
                .unwrap();
            if step["job"]["units"]
                .as_array()
                .unwrap()
                .iter()
                .any(|u| u["kind"] == "relation" && u["status"] == "applied")
            {
                first_relation = Some(step);
                break;
            }
        }
        let first_relation =
            first_relation.expect("one relation must have been updated before interruption");
        assert_eq!(first_relation["job"]["status"], "applying");
        assert_eq!(
            first_relation["job"]["units"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|u| u["kind"] == "relation" && u["status"] == "pending")
                .count(),
            1
        );
        if independent_edit {
            f.ok("kb.item.update", json!({"scope":"global","id":targets[0],
                "expected_revision":collection_revision(&f,"global",targets[0]),"title":"Independent target edit"}));
        }
        let before = f.ok("kb.item.get", json!({"scope":"global","id":targets[0]}));
        let before_edges = f.ok(
            "kb.relation.incidents",
            json!({"scope":"global","item_id":targets[0],"limit":20}),
        );
        if independent_edit {
            let error = if public_resume {
                f.err(
                    "kb.merge.apply",
                    json!({"job_id":job,"plan_digest":digest,"confirm":true}),
                )
            } else {
                f.storage
                    .lock()
                    .unwrap()
                    .kb_merge_apply_step(KbScope::Workspace, job, "test", &KbLimits::default())
                    .unwrap_err()
            };
            assert_eq!(static_code(&error), "kb_merge_target_stale");
            let stopped = f.ok("kb.merge.get", json!({"job_id":job}));
            assert_eq!(stopped["job"]["status"], "conflict");
            assert_eq!(stopped["job"]["counts"]["pending"], 1);
        } else {
            let result = if public_resume {
                apply(&f, &plan)
            } else {
                f.storage
                    .lock()
                    .unwrap()
                    .kb_merge_apply_step(KbScope::Workspace, job, "test", &KbLimits::default())
                    .unwrap()
            };
            let completed = if public_resume {
                result
            } else {
                assert_eq!(result["job"]["counts"]["pending"], 0);
                f.storage
                    .lock()
                    .unwrap()
                    .kb_merge_apply_step(KbScope::Workspace, job, "test", &KbLimits::default())
                    .unwrap()
            };
            assert_eq!(completed["job"]["status"], "completed", "{completed:#}");
        }
        if independent_edit {
            assert_eq!(
                f.ok("kb.item.get", json!({"scope":"global","id":targets[0]})),
                before
            );
            assert_eq!(
                f.ok(
                    "kb.relation.incidents",
                    json!({"scope":"global","item_id":targets[0],"limit":20})
                ),
                before_edges
            );
        }
    }
}

#[test]
fn merge_group_relation_step_rejects_independent_revision_after_its_own_earlier_bump() {
    check_group_relation_resume_revision(false);
}

#[test]
fn merge_group_relation_public_resume_rejects_independent_revision_after_its_own_earlier_bump() {
    check_group_relation_resume_revision(true);
}

#[test]
fn merge_group_projected_acyclic_edges_cannot_form_a_new_cycle_between_groups() {
    for kind in ["dependency", "association"] {
        let f = fixture();
        let category = f.category("Projected cycle", None).0;
        let sources = (0..4)
            .map(|n| f.item(category, &format!("Source {n}"), "body", "active").0)
            .collect::<Vec<_>>();
        for (from, to) in [(sources[0], sources[1]), (sources[2], sources[3])] {
            f.ok("kb.relation.create",json!({"from_item_id":from,"to_item_id":to,"relation_type":kind,"process_note":"p","structure_note":"s","confidence":0.5}));
        }
        let x = global_item(&f, "X", "x");
        let y = global_item(&f, "Y", "y");
        f.ok("grant.grant", json!({"scopes":["read"]}));
        let params = json!({"item_ids":sources,"item_groups":[group_request(&[sources[0],sources[3]],sources[0],x,1)["item_groups"][0],
            group_request(&[sources[1],sources[2]],sources[1],y,1)["item_groups"][0]]});
        if kind == "dependency" {
            for method in ["kb.merge.preview", "kb.merge.plan"] {
                let error = f.err(method, params.clone());
                assert_eq!(static_code(&error), "kb_merge_group_relation_conflict");
                let data = error.data.unwrap();
                assert_eq!(data["total"], 2);
                assert!(
                    data["conflicts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|row| row["code"] == "kb_merge_group_relation_cycle")
                );
            }
            assert_eq!(f.ok("kb.merge.list", json!({}))["jobs"], json!([]));
            assert_eq!(collection_revision(&f, "global", x), 1);
        } else {
            let plan = f.ok("kb.merge.plan", params);
            assert_eq!(apply(&f, &plan)["job"]["status"], "completed");
            assert_eq!(
                f.ok(
                    "kb.relation.incidents",
                    json!({"scope":"global","item_id":x,"limit":20})
                )["total"],
                2
            );
        }
    }
}

#[test]
fn merge_group_new_relations_recheck_cycles_against_already_applied_edges() {
    let f = fixture();
    let category = f.category("Existing paths", None).0;
    let sources = (0..3)
        .map(|n| f.item(category, &format!("Source {n}"), "body", "active").0)
        .collect::<Vec<_>>();
    let targets = (0..3)
        .map(|n| global_item(&f, &format!("Target {n}"), "old"))
        .collect::<Vec<_>>();
    f.ok("grant.grant", json!({"scopes":["read"]}));
    f.ok("kb.relation.create",json!({"scope":"global","from_item_id":targets[0],"to_item_id":targets[2],"relation_type":"dependency","process_note":"independent","structure_note":"s","confidence":0.5}));
    for (from, to) in [(sources[2], sources[1]), (sources[1], sources[0])] {
        f.ok("kb.relation.create",json!({"from_item_id":from,"to_item_id":to,"relation_type":"dependency","process_note":"p","structure_note":"s","confidence":0.5}));
    }
    let groups = sources
        .iter()
        .zip(&targets)
        .map(|(source, target)| {
            group_request(
                &[*source],
                *source,
                *target,
                collection_revision(&f, "global", *target),
            )["item_groups"][0]
                .clone()
        })
        .collect::<Vec<_>>();
    let plan = f.ok(
        "kb.merge.plan",
        json!({"item_ids":sources,"item_groups":groups}),
    );
    let result = apply(&f, &plan);
    assert_eq!(result["job"]["status"], "partial");
    let relations = result["job"]["units"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|unit| unit["kind"] == "relation")
        .collect::<Vec<_>>();
    assert_eq!(
        relations
            .iter()
            .filter(|unit| unit["status"] == "applied")
            .count(),
        1
    );
    assert_eq!(
        relations
            .iter()
            .filter(|unit| unit["error"]["code"] == "kb_relation_cycle")
            .count(),
        1
    );
}

#[test]
fn merge_group_secondary_relations_and_new_edges_after_noop_items_use_planned_targets() {
    let f = fixture();
    let category = f.category("Grouped edges", None).0;
    let primary = f.item(category, "Primary", "primary body", "active").0;
    let secondary = f.item(category, "Secondary", "secondary body", "active").0;
    let outside = f.item(category, "Outside", "outside body", "active").0;
    let target = global_item(&f, "Target", "old");
    let other = global_item(&f, "Other", "old");
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let params = || {
        json!({"item_ids":[primary,secondary,outside],"item_groups":[
        group_request(&[primary,secondary],primary,target,collection_revision(&f,"global",target))["item_groups"][0],
        group_request(&[outside],outside,other,collection_revision(&f,"global",other))["item_groups"][0]]})
    };
    let first = f.ok("kb.merge.plan", params());
    assert_eq!(apply(&f, &first)["job"]["status"], "completed");
    let edge = relation(&f, secondary, outside);
    let plan = f.ok("kb.merge.plan", params());
    let row = plan["target_changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["target_item_id"] == json!(target))
        .unwrap();
    assert_eq!(row["collection_changes"]["relations"]["counts"]["add"], 1);
    assert_eq!(
        row["collection_changes"]["relations"]["entries"][0]["source_ref"],
        json!(edge)
    );
    let result = apply(&f, &plan);
    assert_eq!(result["job"]["status"], "completed", "{result:#}");
    assert!(
        result["job"]["units"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|unit| unit["kind"] == "item")
            .all(|unit| unit["status"] == "skipped")
    );
    let graph = f.ok(
        "kb.relation.incidents",
        json!({"scope":"global","item_id":target,"limit":20}),
    );
    assert_eq!(graph["relations"].as_array().unwrap().len(), 1);
    assert_eq!(graph["relations"][0]["from_item_id"], json!(target));
    assert_eq!(graph["relations"][0]["to_item_id"], json!(other));
    let same = f.ok("kb.merge.plan", params());
    assert_eq!(apply(&f, &same)["job"]["status"], "completed");
    f.storage
        .lock()
        .unwrap()
        .kb_test_set_relation_process_note(KbScope::Workspace, edge, "updated secondary edge")
        .unwrap();
    let update = f.ok("kb.merge.plan", params());
    assert_eq!(apply(&f, &update)["job"]["status"], "completed");
    assert_eq!(
        f.ok(
            "kb.relation.incidents",
            json!({"scope":"global","item_id":target,"limit":20})
        )["relations"][0]["process_note"],
        "updated secondary edge"
    );
}

#[test]
fn merge_group_collapsed_relations_fail_before_saving_a_job_or_changing_targets() {
    for collision in [false, true] {
        let f = fixture();
        let category = f.category("Conflicts", None).0;
        let a = f.item(category, "A", "a", "active").0;
        let b = f.item(category, "B", "b", "active").0;
        let c = f.item(category, "C", "c", "active").0;
        let x = global_item(&f, "X", "x");
        let y = global_item(&f, "Y", "y");
        f.ok("grant.grant", json!({"scopes":["read"]}));
        let edges = if collision {
            vec![relation(&f, a, c), relation(&f, b, c)]
        } else {
            vec![relation(&f, a, b)]
        };
        let params = json!({"item_ids":[a,b,c],"item_groups":[group_request(&[a,b],a,x,1)["item_groups"][0],group_request(&[c],c,y,1)["item_groups"][0]]});
        let before = f.ok("kb.item.get", json!({"scope":"global","id":x}));
        for method in ["kb.merge.preview", "kb.merge.plan"] {
            let error = f.err(method, params.clone());
            assert_eq!(static_code(&error), "kb_merge_group_relation_conflict");
            let data = error.data.unwrap();
            assert_eq!(data["total"], edges.len());
            let expected = if collision {
                "kb_merge_group_relation_collision"
            } else {
                "kb_merge_group_self_relation"
            };
            for row in data["conflicts"].as_array().unwrap() {
                assert_eq!(row["code"], expected);
                assert!(edges.iter().any(|id| row["source_ref"] == json!(id)));
            }
        }
        assert_eq!(f.ok("kb.merge.list", json!({}))["jobs"], json!([]));
        assert_eq!(
            f.ok("kb.item.get", json!({"scope":"global","id":x})),
            before
        );
    }
}

#[test]
fn merge_group_dto_requires_explicit_primary_disjoint_groups_exact_selection_and_frozen_choice() {
    let f = fixture();
    let category = f.category("Strict groups", None).0;
    let a = f.item(category, "A", "a", "active").0;
    let b = f.item(category, "B", "b", "active").0;
    let target = global_item(&f, "Target", "old");
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let valid = group_request(&[a, b], a, target, 1);
    let mut cases = Vec::new();
    for (field, value) in [
        ("source_item_ids", json!([])),
        ("source_item_ids", json!([a, a])),
        ("primary_source_item_id", json!(Uuid::new_v4())),
        ("primary_source_item_id", json!(Uuid::nil())),
        ("expected_target_revision", json!(0)),
        ("target_item_id", json!(a)),
        ("extra", json!(true)),
    ] {
        let mut bad = valid.clone();
        bad["item_groups"][0][field] = value;
        cases.push(bad);
    }
    for field in ["primary_source_item_id", "source_item_ids"] {
        let mut bad = valid.clone();
        bad["item_groups"][0].as_object_mut().unwrap().remove(field);
        cases.push(bad);
    }
    let mut duplicate = valid.clone();
    duplicate["item_groups"]
        .as_array_mut()
        .unwrap()
        .push(valid["item_groups"][0].clone());
    cases.push(duplicate);
    for field in ["update", "item_mappings"] {
        let mut bad = valid.clone();
        bad[field] = if field == "update" {
            json!({})
        } else {
            request(a, target, 1)["item_mappings"].clone()
        };
        cases.push(bad);
    }
    let mut omitted = valid.clone();
    omitted["item_ids"] = json!([a]);
    cases.push(omitted);
    let mut extra = group_request(&[a], a, target, 1);
    extra["item_ids"] = json!([a, b]);
    cases.push(extra);
    for bad in cases {
        assert!(
            f.call("kb.merge.plan", bad.clone()).is_err(),
            "accepted {bad}"
        );
    }
    let many = (0..65).map(|_| Uuid::new_v4()).collect::<Vec<_>>();
    assert_eq!(
        static_code(&f.err("kb.merge.preview", group_request(&many, many[0], target, 1))),
        "kb_merge_group_invalid"
    );
    assert_eq!(f.ok("kb.merge.list", json!({}))["jobs"], json!([]));
    let mut args = valid;
    args["operation_id"] = json!(Uuid::new_v4());
    let plan = f.ok("kb.merge.plan", args.clone());
    args["item_groups"][0]["primary_source_item_id"] = json!(b);
    assert_eq!(
        static_code(&f.err("kb.merge.plan", args)),
        "kb_operation_reused"
    );
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":target}))["item"]["revision"],
        1
    );
    assert_eq!(plan["target_changes"][0]["source_item_id"], json!(a));
}

#[test]
fn merge_group_size_failure_rolls_back_every_member_evidence_and_target_revision() {
    let f = fixture_with(KbLimits {
        max_total_bytes: 30_000,
        max_item_bytes: 1_100,
        evidence_max_bytes: 650,
        ..KbLimits::default()
    });
    let category = f.category("Atomic", None).0;
    let a = f.item(category, "A", "a", "active").0;
    let b = f.item(category, "B", "b", "active").0;
    for id in [a, b] {
        f.ok("kb.evidence.add",json!({"item_id":id,"kind":"manual","locator":id.to_string(),"excerpt":"x".repeat(540)}));
    }
    let target = global_item(&f, "Target", "original");
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let before = f.ok("kb.item.get", json!({"scope":"global","id":target}));
    let plan = f.ok("kb.merge.plan", group_request(&[a, b], a, target, 1));
    let result = apply(&f, &plan);
    assert_eq!(result["job"]["status"], "partial");
    let units = result["job"]["units"].as_array().unwrap();
    assert_eq!(units.len(), 2);
    assert!(
        units
            .iter()
            .all(|unit| unit["status"] == "failed" && unit["applied_revision"].is_null())
    );
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":target})),
        before
    );
}

#[test]
fn merge_group_storage_quota_rolls_back_and_persists_partial() {
    for full_scope in [KbScope::Global, KbScope::Workspace] {
        let f = fixture();
        let category = f.category("Quota rollback", None).0;
        let a = f.item(category, "A", "replacement body", "active").0;
        let b = f.item(category, "B", "extra content", "active").0;
        f.ok(
            "kb.evidence.add",
            json!({"item_id":b,"kind":"manual","locator":"quota fixture","excerpt":"new evidence"}),
        );
        let target = global_item(&f, "Target", "original");
        f.ok("grant.grant", json!({"scopes":["read"]}));
        let target_args = json!({"scope":"global","id":target});
        let before = f.ok("kb.item.get", target_args.clone());
        let usage = f.service.storage_usage(KbScope::Global).unwrap();
        let original_limit = f.service.storage_usage(full_scope).unwrap().limit_bytes;
        let request = group_request(&[a, b], a, target, 1);
        let plan = f.ok("kb.merge.plan", request.clone());
        let id = &plan["job"]["id"];
        let apply_args = json!({"job_id":id,"plan_digest":plan["plan_digest"],"confirm":true});
        let result =
            f.service
                .kb_test_merge_apply_with_after_start_hook(SUBJECT, apply_args, &|| {
                    // The plan and applying state are already durable. Only the next
                    // unit should see the tighter byte quota, not the older text limit.
                    let used = f.service.storage_usage(full_scope).unwrap().estimated_bytes;
                    f.service.set_storage_limit(full_scope, used).unwrap();
                });
        let stored = f.ok("kb.merge.get", json!({"job_id":id}));
        assert_eq!(
            stored["job"]["status"], "partial",
            "{full_scope:?}: {result:?}"
        );
        assert_eq!(result.unwrap()["job"], stored["job"]);
        assert_eq!(stored["job"]["error"]["code"], "kb_storage_quota_exceeded");
        let units = stored["job"]["units"].as_array().unwrap();
        assert_eq!(units.len(), 2);
        assert!(units.iter().all(|unit| unit["status"] == "failed"
            && unit["error"]["code"] == "kb_storage_quota_exceeded"
            && unit["applied_revision"].is_null()));
        assert_eq!(f.ok("kb.item.get", target_args.clone()), before);
        let after = f.service.storage_usage(KbScope::Global).unwrap();
        assert_eq!(after.estimated_bytes, usage.estimated_bytes);
        assert_eq!(after.ledger_bytes, usage.ledger_bytes);

        let cancelled = f.ok(
            "kb.merge.cancel",
            json!({"job_id":id,"expected_revision":stored["job"]["revision"]}),
        );
        assert_eq!(cancelled["job"]["status"], "cancelled");
        f.service
            .set_storage_limit(full_scope, original_limit)
            .unwrap();
        let retry = f.ok("kb.merge.plan", request);
        assert_eq!(apply(&f, &retry)["job"]["status"], "completed");
        assert_eq!(f.ok("kb.item.get", target_args)["item"]["revision"], 2);
    }
}

#[test]
fn merge_group_source_and_target_changes_reject_whole_group_before_writes() {
    for change_source in [false, true] {
        let f = fixture();
        let category = f.category("Stale group", None).0;
        let a = f.item(category, "A", "a", "active").0;
        let b = f.item(category, "B", "b", "active").0;
        let target = global_item(&f, "Target", "old");
        f.ok("grant.grant", json!({"scopes":["read"]}));
        let plan = f.ok("kb.merge.plan", group_request(&[a, b], a, target, 1));
        f.ok("kb.item.update",json!({"scope":if change_source {"workspace"}else{"global"},"id":if change_source {b}else{target},"expected_revision":1,"title":"changed after planning"}));
        let before = f.ok("kb.item.get", json!({"scope":"global","id":target}));
        let error = f.err(
            "kb.merge.apply",
            json!({"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"confirm":true}),
        );
        assert_eq!(
            static_code(&error),
            if change_source {
                "kb_merge_plan_stale"
            } else {
                "kb_merge_target_stale"
            }
        );
        assert_eq!(
            f.ok("kb.item.get", json!({"scope":"global","id":target})),
            before
        );
    }
}

#[test]
fn merge_group_primary_supplies_scalars_and_unions_all_origins_with_one_revision() {
    let f = fixture();
    let category = f.category("Primary category", None).0;
    let other_category = f.category("Secondary category", None).0;
    let primary = f
        .item(category, "Primary title", "Primary body", "active")
        .0;
    let secondary = f
        .item(
            other_category,
            "Secondary title",
            "Secondary body",
            "active",
        )
        .0;
    let target = global_item(&f, "Target", "Target body");
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let shared = f.tag("Shared").0;
    let first = f.tag("First only").0;
    let second = f.tag("Second only").0;
    for (item, tags, labels) in [
        (primary, vec![shared, first], vec!["Shared", "primary only"]),
        (
            secondary,
            vec![shared, second],
            vec!["shared", "secondary only"],
        ),
    ] {
        f.ok(
            "kb.item.update",
            json!({"id":item,"expected_revision":1,"tags":tags,"related_labels":labels}),
        );
        f.ok("kb.evidence.add",json!({"item_id":item,"kind":"manual","locator":item.to_string(),"excerpt":"source evidence"}));
    }
    f.ok("kb.item.update",json!({"scope":"global","id":target,"expected_revision":1,"related_labels":["shared","target only"]}));
    f.ok("kb.evidence.add",json!({"scope":"global","item_id":target,"kind":"manual","locator":"target","excerpt":"independent"}));
    let before_primary = f.ok("kb.item.get", json!({"id":primary}));
    let before_secondary = f.ok("kb.item.get", json!({"id":secondary}));
    let revision = collection_revision(&f, "global", target);
    let mut args = group_request(&[secondary, primary], primary, target, revision);
    args["operation_id"] = json!(Uuid::new_v4());
    let plan = f.ok("kb.merge.plan", args.clone());
    assert_eq!(plan["target_changes"].as_array().unwrap().len(), 1);
    let saved = f.ok(
        "kb.merge.collection.query",
        collection_page_request(&plan, primary, "evidence", 0),
    );
    assert_eq!(saved["total"], 3);
    assert_eq!(saved["counts"]["add"], 2);
    assert_eq!(saved["counts"]["retain"], 1);
    assert!(
        f.call(
            "kb.merge.collection.query",
            collection_page_request(&plan, secondary, "evidence", 0)
        )
        .is_err()
    );
    assert_eq!(plan["target_changes"][0]["source_item_id"], json!(primary));
    assert_eq!(
        plan["target_changes"][0]["group_sources"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    args["item_ids"].as_array_mut().unwrap().reverse();
    args["item_groups"][0]["source_item_ids"]
        .as_array_mut()
        .unwrap()
        .reverse();
    assert_eq!(f.ok("kb.merge.plan", args), plan);
    let applied = apply(&f, &plan);
    assert_eq!(applied["job"]["status"], "completed");
    let after = f.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(after["item"]["revision"], revision + 1);
    assert_eq!(after["item"]["title"], "Primary title");
    assert_eq!(after["item"]["body"], "Primary body");
    let categories = f.ok("kb.category.list", json!({"scope":"global"}));
    assert!(
        !categories["categories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "Secondary category")
    );
    assert_eq!(
        f.ok(
            "kb.merge.collection.query",
            collection_page_request(&plan, primary, "evidence", 0)
        ),
        saved
    );
    assert_eq!(after["item"]["tags"].as_array().unwrap().len(), 3);
    assert_eq!(after["item"]["evidence"].as_array().unwrap().len(), 3);
    assert_eq!(
        after["item"]["related_labels"],
        json!(["primary only", "secondary only", "shared", "target only"])
    );
    for unit in applied["job"]["units"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|unit| unit["kind"] == "item")
    {
        assert_eq!(unit["status"], "applied");
        assert_eq!(unit["applied_revision"], revision + 1);
    }
    assert_eq!(apply(&f, &plan), applied);
    assert_eq!(f.ok("kb.item.get", json!({"id":primary})), before_primary);
    assert_eq!(
        f.ok("kb.item.get", json!({"id":secondary})),
        before_secondary
    );
    let again = f.ok(
        "kb.merge.plan",
        group_request(&[primary, secondary], primary, target, revision + 1),
    );
    assert_eq!(again["target_changes"][0]["append_source"], false);
    let repeated = apply(&f, &again);
    assert_eq!(repeated["job"]["status"], "completed");
    assert!(
        repeated["job"]["units"]
            .as_array()
            .unwrap()
            .iter()
            .all(|unit| unit["status"] == "skipped")
    );
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":target})),
        after
    );
    let switch = f.ok(
        "kb.merge.plan",
        group_request(&[primary, secondary], secondary, target, revision + 1),
    );
    assert_eq!(apply(&f, &switch)["job"]["status"], "completed");
    let switched = f.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(switched["item"]["title"], "Secondary title");
    assert_eq!(switched["item"]["revision"], revision + 2);
    assert_eq!(switched["item"]["evidence"].as_array().unwrap().len(), 3);
}

#[test]
fn merge_group_one_step_commits_all_origins_and_cancel_keeps_the_completed_group() {
    let f = fixture();
    let category = f.category("Cancel group", None).0;
    let mut sources = (0..3)
        .map(|n| f.item(category, &format!("Source {n}"), "body", "active").0)
        .collect::<Vec<_>>();
    sources.sort_unstable();
    let target = global_item(&f, "Target", "old");
    let later = global_item(&f, "Later", "untouched");
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let params = json!({"item_ids":sources,"item_groups":[group_request(&sources[..2],sources[1],target,1)["item_groups"][0],group_request(&sources[2..],sources[2],later,1)["item_groups"][0]]});
    let plan = f.ok("kb.merge.plan", params);
    let job: Uuid = serde_json::from_value(plan["job"]["id"].clone()).unwrap();
    let step = {
        let mut store = f.storage.lock().unwrap();
        store
            .kb_merge_apply_start(
                KbScope::Workspace,
                job,
                plan["plan_digest"].as_str().unwrap(),
                "test",
                &KbLimits::default(),
            )
            .unwrap();
        store
            .kb_merge_apply_step(KbScope::Workspace, job, "test", &KbLimits::default())
            .unwrap()
    };
    assert_eq!(step["job"]["counts"]["applied"], 2);
    let cancelled = f.ok(
        "kb.merge.cancel",
        json!({"job_id":job,"expected_revision":step["job"]["revision"]}),
    );
    assert_eq!(cancelled["job"]["status"], "cancelled");
    let units = cancelled["job"]["units"].as_array().unwrap();
    for id in &sources[..2] {
        let unit = units
            .iter()
            .find(|unit| unit["source_ref"] == json!(id))
            .unwrap();
        assert_eq!(unit["status"], "applied");
        assert_eq!(unit["applied_revision"], 2);
    }
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":target}))["item"]["revision"],
        2
    );
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":later}))["item"]["body"],
        "untouched"
    );
    assert_eq!(apply(&f, &plan)["job"]["status"], "cancelled");
}
