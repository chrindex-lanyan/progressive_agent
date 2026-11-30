use super::*;
#[path = "kb_organization.rs"]
mod organization_tests;
use crate::kb::KbService;
use std::sync::{Arc, Mutex};

const OWNER: &str = "cross-source-owner";

fn candidate_apply_request(f: &Fixture) -> (Value, Value) {
    candidate_apply_kind_request(f, "proposal")
}

fn candidate_apply_kind_request(f: &Fixture, kind: &str) -> (Value, Value) {
    candidate_apply_edited_request(f, kind, false)
}

fn candidate_apply_edited_request(f: &Fixture, kind: &str, edited: bool) -> (Value, Value) {
    let page = f.ok(
        "kb.merge.candidate.list",
        json!({"source_workspace_id":f.source,"allow_archived_source":true,"kind":kind}),
    );
    let row = &page["candidates"][0];
    let mut reference = json!({"kind":kind,"id":row["id"],"expected_revision":row["revision"]});
    if kind == "proposal" {
        reference["expected_candidate_digest"] = row["candidate_digest"].clone();
    }
    let preview=f.ok("kb.merge.candidate.preview",json!({"source_workspace_id":f.source,"allow_archived_source":true,"expected_source_scope_id":f.scope,
        "candidates":[reference]}));
    let mut request = json!({"source_workspace_id":f.source,"allow_archived_source":true,"expected_source_scope_id":f.scope,
        "expected_source_policy":preview["source_policy"],"expected_preview_digest":preview["preview_digest"],"candidates":preview["selection"],"operation_id":Uuid::new_v4()});
    if edited {
        let source = if kind == "proposal" {
            &row["target_item_id"]
        } else {
            &row["id"]
        };
        request["content_edits"] =
            json!([{"source_item_id":source,"fields":{"body":"FOREIGN_ORGANIZED_TARGET_ONLY"}}]);
    }
    let plan = f.ok("kb.merge.candidate.plan", request);
    let review = f.ok(
        "kb.merge.candidate.review",
        json!({"source_workspace_id":f.source,"job_id":plan["job"]["id"],
        "plan_digest":plan["plan_digest"],"target_item_id":plan["units"][0]["target_id"]}),
    );
    let args = json!({"source_workspace_id":f.source,"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],
        "expected_revision":plan["job"]["revision"],"target_reviews":[{"target_item_id":review["target_item_id"],"review_digest":review["review_digest"]}],
        "operation_id":Uuid::new_v4(),"confirm":true});
    (plan, args)
}

#[test]
fn merge_candidate_apply_foreign_archived_confirmation_and_receipt_need_fresh_grants_after_reopen()
{
    for (kind, edited) in [
        ("proposal", false),
        ("active", false),
        ("proposal", true),
        ("active", true),
    ] {
        let f = fixture("workspace", false);
        f.all_grants();
        let (plan, args) = candidate_apply_edited_request(&f, kind, edited);
        let f = f.reopen();
        assert_eq!(
            code(&f.err("kb.merge.candidate.apply", args.clone())),
            "kb_source_grant_denied"
        );
        f.source_grant();
        f.ok("grant.grant", json!({"scopes":["write"]}));
        assert_eq!(
            code(&f.err("kb.merge.candidate.apply", args.clone())),
            "kb_grant_denied"
        );
        assert_eq!(f.targets(), 0);
        f.unchanged();
        f.ok("grant.grant", json!({"scopes":["read"]}));
        let result = f.ok("kb.merge.candidate.apply", args.clone());
        assert_eq!(result["job"]["status"], "completed");
        assert_eq!(f.targets(), 1);
        f.unchanged();
        if edited {
            let target = f.ok(
                "kb.item.get",
                json!({"scope":"global","id":plan["units"][0]["target_id"]}),
            );
            assert_eq!(target["item"]["body"], "FOREIGN_ORGANIZED_TARGET_ONLY");
        }
        let f = f.reopen();
        assert_eq!(
            code(&f.err("kb.merge.candidate.apply", args.clone())),
            "kb_source_grant_denied"
        );
        f.all_grants();
        assert_eq!(f.ok("kb.merge.candidate.apply", args.clone()), result);
        let loaded = f.ok(
            "kb.merge.get",
            json!({"source_workspace_id":f.source,"job_id":plan["job"]["id"]}),
        );
        assert_eq!(loaded["job"], result["job"]);
        assert_eq!(
            loaded["job"]["candidate_application"]["target_reviews"],
            args["target_reviews"]
        );
        assert_eq!(f.targets(), 1);
        f.unchanged();
        let mut changed = args;
        changed["source_workspace_id"] = Value::Null;
        assert_eq!(
            code(&f.err("kb.merge.candidate.apply", changed)),
            "kb_operation_reused"
        );
    }
}

#[test]
fn merge_candidate_content_edits_private_record_corruption_cannot_change_the_confirmed_projection()
{
    for remove in [false, true] {
        let f = fixture("", false);
        f.all_grants();
        let (plan, apply) = candidate_apply_edited_request(&f, "active", true);
        let job_id = plan["job"]["id"].as_str().unwrap();
        {
            let store = f.store.lock().unwrap();
            let raw: String = store
                .db
                .query_row(
                    "SELECT summary_json FROM kb_merge_jobs WHERE id=?1",
                    [job_id],
                    |r| r.get(0),
                )
                .unwrap();
            let mut value: Value = serde_json::from_str(&raw).unwrap();
            if remove {
                value
                    .as_object_mut()
                    .unwrap()
                    .remove("candidate_content_edits");
            } else {
                value["candidate_content_edits"][0]["fields"]["body"] =
                    json!("tampered private body");
            }
            store
                .db
                .execute(
                    "UPDATE kb_merge_jobs SET summary_json=?2 WHERE id=?1",
                    params![job_id, value.to_string()],
                )
                .unwrap();
        }
        let query = json!({"source_workspace_id":f.source,"job_id":job_id,"plan_digest":plan["plan_digest"],"target_item_id":plan["units"][0]["target_id"]});
        assert_eq!(
            code(&f.err("kb.merge.candidate.review", query)),
            "kb_merge_candidate_review_stale"
        );
        let error = f.err("kb.merge.candidate.apply", apply);
        assert_eq!(code(&error), "kb_merge_candidate_review_stale");
        assert!(
            !serde_json::to_string(&error)
                .unwrap()
                .contains("tampered private body")
        );
        assert_eq!(f.targets(), 0);
        f.unchanged();
    }
}

#[test]
fn merge_candidate_apply_receipt_storage_failure_rolls_back_every_target_and_can_retry_after_reopen()
 {
    let f = fixture("", false);
    f.all_grants();
    let (plan, args) = candidate_apply_request(&f);
    let before = f.ok(
        "kb.merge.get",
        json!({"source_workspace_id":f.source,"job_id":plan["job"]["id"]}),
    );
    let (target_before, ops_before) = {
        let store = f.store.lock().unwrap();
        let global = store.kb_scope_id(KbScope::Global).unwrap();
        let snapshot = snapshot(&store, store.workspace_id, global);
        let ops: i64 = store
            .db
            .query_row("SELECT count(*) FROM kb_ops", [], |r| r.get(0))
            .unwrap();
        // Fail after business rows, revisions, audit and receipt metadata were
        // written in the transaction, immediately before operation recording.
        store.db.execute_batch("CREATE TEMP TRIGGER fail_candidate_receipt BEFORE INSERT ON kb_ops
            WHEN NEW.kind='kb.merge.candidate.apply' BEGIN SELECT RAISE(ABORT,'injected receipt failure'); END;").unwrap();
        (snapshot, ops)
    };
    f.err("kb.merge.candidate.apply", args.clone());
    assert_eq!(
        f.ok(
            "kb.merge.get",
            json!({"source_workspace_id":f.source,"job_id":plan["job"]["id"]})
        ),
        before
    );
    assert_eq!(f.targets(), 0);
    f.unchanged();
    {
        let store = f.store.lock().unwrap();
        let global = store.kb_scope_id(KbScope::Global).unwrap();
        assert_eq!(snapshot(&store, store.workspace_id, global), target_before);
        assert_eq!(
            store
                .db
                .query_row("SELECT count(*) FROM kb_ops", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            ops_before
        );
    }
    let f = f.reopen();
    f.all_grants();
    assert_eq!(
        f.ok(
            "kb.merge.get",
            json!({"source_workspace_id":f.source,"job_id":plan["job"]["id"]})
        ),
        before
    );
    let result = f.ok("kb.merge.candidate.apply", args.clone());
    assert_eq!(result["job"]["status"], "completed");
    assert_eq!(f.targets(), 1);
    f.unchanged();
    assert_eq!(f.ok("kb.merge.candidate.apply", args), result);
}

#[test]
fn merge_candidate_apply_actual_target_drift_is_detected_and_the_entire_transaction_rolls_back() {
    let f = fixture("", false);
    f.all_grants();
    let (plan, args) = candidate_apply_request(&f);
    {
        let store = f.store.lock().unwrap();
        let global = store.kb_scope_id(KbScope::Global).unwrap();
        store.db.execute_batch(&format!("CREATE TEMP TRIGGER inject_target_drift AFTER INSERT ON kb_items
            WHEN NEW.scope_id='{global}' BEGIN UPDATE kb_items SET body='unexpected projection' WHERE id=NEW.id; END;")).unwrap();
    }
    assert_eq!(
        code(&f.err("kb.merge.candidate.apply", args.clone())),
        "kb_merge_candidate_projection_mismatch"
    );
    assert_eq!(f.targets(), 0);
    f.unchanged();
    assert_eq!(
        f.ok(
            "kb.merge.get",
            json!({"source_workspace_id":f.source,"job_id":plan["job"]["id"]})
        )["job"],
        plan["job"]
    );
    let f = f.reopen();
    f.all_grants();
    assert_eq!(
        f.ok("kb.merge.candidate.apply", args)["job"]["status"],
        "completed"
    );
    assert_eq!(f.targets(), 1);
    f.unchanged();
}

#[test]
fn merge_candidate_plan_foreign_archived_sources_require_both_grants_and_saved_plans_survive_reopen()
 {
    let f = fixture("workspace", false);
    f.source_grant();
    let page = f.ok(
        "kb.merge.candidate.list",
        json!({"source_workspace_id":f.source,"allow_archived_source":true,"kind":"proposal"}),
    );
    let row = &page["candidates"][0];
    let preview=f.ok("kb.merge.candidate.preview",json!({"source_workspace_id":f.source,"allow_archived_source":true,"expected_source_scope_id":f.scope,
        "candidates":[{"kind":"proposal","id":row["id"],"expected_revision":row["revision"],"expected_candidate_digest":row["candidate_digest"]}]}));
    let args = json!({"source_workspace_id":f.source,"allow_archived_source":true,"expected_source_scope_id":f.scope,
        "expected_source_policy":preview["source_policy"],"expected_preview_digest":preview["preview_digest"],"candidates":preview["selection"],"operation_id":Uuid::new_v4()});
    assert_eq!(
        code(&f.err("kb.merge.candidate.plan", args.clone())),
        "kb_grant_denied"
    );
    f.ok("grant.grant", json!({"scopes":["read"]}));
    let plan = f.ok("kb.merge.candidate.plan", args.clone());
    assert_eq!(plan["job"]["candidate_review"]["requires_review"], true);
    let review_args = json!({"source_workspace_id":f.source,"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],
        "target_item_id":plan["units"][0]["target_id"]});
    let review = f.ok("kb.merge.candidate.review", review_args.clone());
    let content = json!({"review":review_args,"expected_review_digest":review["review_digest"],"field":"title",
        "fingerprint":{"bytes":review["fields"]["title"]["bytes"],"sha256":review["fields"]["title"]["sha256"]}});
    assert_eq!(
        f.ok("kb.merge.candidate.review.content", content.clone())["text"],
        "Unmerged pending title"
    );
    f.unchanged();
    assert_eq!(f.targets(), 0);
    let f = f.reopen();
    assert_eq!(
        code(&f.err("kb.merge.candidate.review", review_args.clone())),
        "kb_source_grant_denied"
    );
    assert_eq!(
        code(&f.err("kb.merge.candidate.review.content", content.clone())),
        "kb_source_grant_denied"
    );
    assert_eq!(
        code(&f.err("kb.merge.candidate.plan", args.clone())),
        "kb_source_grant_denied"
    );
    f.source_grant();
    assert_eq!(
        code(&f.err("kb.merge.candidate.review", review_args.clone())),
        "kb_grant_denied"
    );
    assert_eq!(
        code(&f.err("kb.merge.candidate.review.content", content.clone())),
        "kb_grant_denied"
    );
    f.all_grants();
    assert_eq!(f.ok("kb.merge.candidate.plan", args), plan);
    assert_eq!(
        f.ok("kb.merge.candidate.review", review_args.clone()),
        review
    );
    assert_eq!(
        f.ok("kb.merge.candidate.review.content", content.clone())["text"],
        "Unmerged pending title"
    );
    let loaded = f.ok(
        "kb.merge.get",
        json!({"source_workspace_id":f.source,"job_id":plan["job"]["id"]}),
    );
    assert_eq!(loaded["job"], plan["job"]);
    let error = f
        .store
        .lock()
        .unwrap()
        .kb_merge_apply_step(
            crate::kb::MergeSourceOptions {
                scope: KbScope::Workspace,
                source_workspace_id: Some(f.source),
                allow_archived_source: true,
            },
            id(&plan["job"]["id"]),
            OWNER,
            &KbLimits::default(),
        )
        .unwrap_err();
    assert_eq!(code(&error), "kb_merge_candidate_review_required");
    f.unchanged();
    assert_eq!(f.targets(), 0);
    // Older saved plans remain loadable; they cannot fabricate a complete
    // target snapshot from today's values when no fingerprint was frozen.
    f.store.lock().unwrap().db.execute("UPDATE kb_merge_jobs SET summary_json=json_remove(summary_json,'$.candidate_target_digests') WHERE id=?1",
        [plan["job"]["id"].as_str().unwrap()]).unwrap();
    assert_eq!(code(&f.err("kb.merge.candidate.apply",json!({"source_workspace_id":f.source,"job_id":plan["job"]["id"],
        "plan_digest":plan["plan_digest"],"expected_revision":plan["job"]["revision"],
        "target_reviews":[{"target_item_id":review["target_item_id"],"review_digest":review["review_digest"]}],
        "operation_id":Uuid::new_v4(),"confirm":true}))),"kb_merge_candidate_review_unavailable");
    assert_eq!(
        code(&f.err("kb.merge.candidate.review", review_args)),
        "kb_merge_candidate_review_unavailable"
    );
    assert_eq!(
        code(&f.err("kb.merge.candidate.review.content", content)),
        "kb_merge_candidate_review_unavailable"
    );
}

#[test]
fn merge_candidates_foreign_proposals_require_live_source_grants_across_reads_and_reopen() {
    let f = fixture("workspace", false);
    let list =
        json!({"source_workspace_id":f.source,"allow_archived_source":true,"kind":"proposal"});
    assert_eq!(
        code(&f.err("kb.merge.candidate.list", list.clone())),
        "kb_source_grant_denied"
    );
    let grant = f.source_grant();
    let page = f.ok("kb.merge.candidate.list", list.clone());
    assert_eq!(page["total"], 1);
    let row = &page["candidates"][0];
    let args = json!({"source_workspace_id":f.source,"allow_archived_source":true,"expected_source_scope_id":f.scope,
        "candidates":[{"kind":"proposal","id":row["id"],"expected_revision":row["revision"],"expected_candidate_digest":row["candidate_digest"]}]});
    let preview = f.ok("kb.merge.candidate.preview", args.clone());
    assert_eq!(preview["source_workspace_id"], json!(f.source));
    assert_eq!(preview["source_scope_id"], json!(f.scope));
    assert_eq!(
        preview["candidates"][0]["fields"]["title"]["excerpt"],
        "Unmerged pending title"
    );
    let title = &preview["candidates"][0]["fields"]["title"];
    let content = json!({"source_workspace_id":f.source,"allow_archived_source":true,
        "expected_source_scope_id":f.scope,"expected_source_policy":preview["source_policy"],
        "candidate":preview["selection"][0],"expected_source_digest":preview["candidates"][0]["source_digest"],
        "field":"title","fingerprint":{"bytes":title["bytes"],"sha256":title["sha256"]},"limit":4});
    assert_eq!(
        f.ok("kb.merge.candidate.content", content.clone())["text"],
        "Unme"
    );
    assert_eq!(
        code(
            &f.service
                .handle(
                    "kb.merge.candidate.content",
                    content.clone(),
                    "other-client"
                )
                .unwrap_err()
        ),
        "kb_source_grant_denied"
    );
    assert!(
        f.service
            .handle("kb.merge.candidate.preview", args.clone(), "other-client")
            .is_err()
    );
    let mut wrong = args.clone();
    wrong["source_workspace_id"] = Value::Null;
    assert_eq!(
        code(&f.err("kb.merge.candidate.preview", wrong)),
        "kb_merge_candidate_source_mismatch"
    );
    f.ok("grant.revoke", json!({"grant_id":grant["grant_id"]}));
    let mut next = content.clone();
    next["offset"] = json!(4);
    assert_eq!(
        code(&f.err("kb.merge.candidate.content", next.clone())),
        "kb_source_grant_denied"
    );
    assert_eq!(
        code(&f.err("kb.merge.candidate.preview", args.clone())),
        "kb_source_grant_denied"
    );
    f.unchanged();
    assert_eq!(f.targets(), 0);
    let f = f.reopen();
    assert_eq!(
        code(&f.err("kb.merge.candidate.content", next.clone())),
        "kb_source_grant_denied"
    );
    assert_eq!(
        code(&f.err("kb.merge.candidate.list", list.clone())),
        "kb_source_grant_denied"
    );
    f.source_grant();
    assert_eq!(f.ok("kb.merge.candidate.list", list), page);
    assert_eq!(f.ok("kb.merge.candidate.preview", args), preview);
    assert_eq!(f.ok("kb.merge.candidate.content", next)["text"], "rged");
    f.unchanged();
    assert_eq!(f.targets(), 0);
}

fn collection_target(f: &Fixture) -> Value {
    let category = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Saved pages"}),
    )["category"]["id"]
        .clone();
    f.ok(
        "kb.item.create",
        json!({"scope":"global","category_id":category,"title":"Target","body":"target",
        "process":"steps","structure":"parts","relation_summary":"links","status":"active"}),
    )["item"]["id"]
        .clone()
}

fn collection_selection(f: &Fixture, target: &Value) -> Value {
    json!({"source_workspace_id":f.source,"item_ids":[f.items[0]],"item_mappings":[{
        "source_item_id":f.items[0],"target_item_id":target,"expected_target_revision":1}]})
}

#[test]
fn merge_collection_cross_pages_recheck_both_grants_namespace_and_saved_record_integrity() {
    let f = fixture("", false);
    let source_grant = f.source_grant();
    let global = f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let target = collection_target(&f);
    let plan = f.ok("kb.merge.plan", collection_selection(&f, &target));
    let args = json!({"source_workspace_id":f.source,"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],
        "expected_details_digest":plan["job"]["collection_details"]["digest"],"source_item_id":f.items[0],"collection":"evidence"});
    let saved = f.ok("kb.merge.collection.query", args.clone());
    assert_eq!(saved["source_workspace_id"], json!(f.source));
    assert!(
        !f.ok("kb.merge.list", json!({"source_workspace_id":f.source}))
            .to_string()
            .contains("\"record\"")
    );
    let mut other = args.clone();
    other.as_object_mut().unwrap().remove("source_workspace_id");
    assert_eq!(
        code(&f.err("kb.merge.collection.query", other)),
        "kb_merge_not_found"
    );
    f.ok("grant.revoke", json!({"grant_id":source_grant["grant_id"]}));
    assert_eq!(
        code(&f.err("kb.merge.collection.query", args.clone())),
        "kb_source_grant_denied"
    );
    f.source_grant();
    let read = global["grants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|grant| grant["scope"] == "read")
        .unwrap();
    f.ok("grant.revoke", json!({"grant_id":read["grant_id"]}));
    assert_eq!(
        code(&f.err("kb.merge.collection.query", args.clone())),
        "kb_grant_denied"
    );
    f.ok("grant.grant", json!({"scopes":["read"]}));
    assert_eq!(f.ok("kb.merge.collection.query", args.clone()), saved);
    let job = plan["job"]["id"].as_str().unwrap();
    let raw: String = f
        .store
        .lock()
        .unwrap()
        .db
        .query_row(
            "SELECT summary_json FROM kb_merge_jobs WHERE id=?1",
            [job],
            |row| row.get(0),
        )
        .unwrap();
    let original: Value = serde_json::from_str(&raw).unwrap();
    let mut corrupt = original.clone();
    corrupt["collection_details"]["record"]["items"][0]["source_revision"] = json!(999);
    f.store
        .lock()
        .unwrap()
        .db
        .execute(
            "UPDATE kb_merge_jobs SET summary_json=?1 WHERE id=?2",
            params![corrupt.to_string(), job],
        )
        .unwrap();
    assert_eq!(
        code(&f.err("kb.merge.collection.query", args.clone())),
        "kb_merge_collection_unavailable"
    );
    let mut legacy = original;
    legacy.as_object_mut().unwrap().remove("collection_details");
    f.store
        .lock()
        .unwrap()
        .db
        .execute(
            "UPDATE kb_merge_jobs SET summary_json=?1 WHERE id=?2",
            params![legacy.to_string(), job],
        )
        .unwrap();
    assert_eq!(
        code(&f.err("kb.merge.collection.query", args)),
        "kb_merge_collection_unavailable"
    );
    let old = f.ok(
        "kb.merge.get",
        json!({"source_workspace_id":f.source,"job_id":job}),
    );
    assert!(old["job"]["collection_details"].is_null());
    assert_eq!(old["job"]["target_changes"], plan["target_changes"]);
    f.unchanged();
}

#[test]
fn merge_collection_saved_detail_quota_rolls_back_plan_units_and_operation() {
    // Exercise both incremental serialized-byte budgeting and the early count gate.
    for retained in [4000, 9000] {
        let f = fixture("", false);
        f.all_grants();
        let target = collection_target(&f);
        // Isolated fixture: simulate a target accumulated over many previous merges.
        {
            let mut store = f.store.lock().unwrap();
            let tx = store.db.transaction().unwrap();
            for n in 0..retained {
                let label = format!("retained label {n:05}");
                tx.execute(
                    "INSERT INTO kb_item_related_labels(item_id,label,label_key) VALUES (?1,?2,?2)",
                    params![target.as_str().unwrap(), label],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let mut args = collection_selection(&f, &target);
        args["operation_id"] = json!(Uuid::new_v4());
        let error = f.err("kb.merge.plan", args);
        assert_eq!(code(&error), "kb_merge_quota");
        assert!(error.message.contains("1 MiB"));
        let store = f.store.lock().unwrap();
        for table in ["kb_merge_jobs", "kb_merge_units", "kb_merge_mappings"] {
            assert_eq!(
                store
                    .db
                    .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
        assert_eq!(
            store
                .db
                .query_row(
                    "SELECT COUNT(*) FROM kb_ops WHERE kind='kb.merge.plan'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .db
                .query_row(
                    "SELECT revision FROM kb_items WHERE id=?1",
                    [target.as_str().unwrap()],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
        drop(store);
        f.unchanged();
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    data: PathBuf,
    source_path: PathBuf,
    consumer_path: PathBuf,
    source: Uuid,
    scope: Uuid,
    session: Uuid,
    items: Vec<Uuid>,
    category_params: Value,
    legacy_plan: Option<(Value, Value)>,
    before: Value,
    store: Arc<Mutex<Storage>>,
    service: KbService,
}

fn call(service: &KbService, method: &str, params: Value) -> Value {
    service
        .handle(method, params, OWNER)
        .unwrap_or_else(|e| panic!("{method}: {e:?}"))
}
fn code(error: &RpcError) -> &str {
    error.data.as_ref().unwrap()["code"].as_str().unwrap()
}
fn id(value: &Value) -> Uuid {
    serde_json::from_value(value.clone()).unwrap()
}

fn rows(db: &Connection, sql: &str, binding: &str) -> Value {
    let mut query = db.prepare(sql).unwrap();
    let columns = query.column_count();
    let output = query
        .query_map([binding], |row| {
            (0..columns)
                .map(|i| {
                    Ok(match row.get_ref(i)? {
                        rusqlite::types::ValueRef::Null => Value::Null,
                        rusqlite::types::ValueRef::Integer(v) => json!(v),
                        rusqlite::types::ValueRef::Real(v) => json!(v),
                        rusqlite::types::ValueRef::Text(v) => {
                            json!(std::str::from_utf8(v).unwrap())
                        }
                        rusqlite::types::ValueRef::Blob(v) => json!(v),
                    })
                })
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    json!(output)
}
fn snapshot(store: &Storage, source: Uuid, scope: Uuid) -> Value {
    let mut value = json!({});
    for table in [
        "kb_scopes",
        "kb_categories",
        "kb_tags",
        "kb_items",
        "kb_evidence",
        "kb_relations",
        "kb_revisions",
        "kb_change_proposals",
    ] {
        value[table] = rows(
            &store.db,
            &format!("SELECT * FROM {table} WHERE scope_id=?1 ORDER BY rowid"),
            &scope.to_string(),
        );
    }
    for table in ["kb_item_tags", "kb_item_related_labels"] {
        value[table] = rows(
            &store.db,
            &format!(
                "SELECT * FROM {table} WHERE item_id IN (SELECT id FROM kb_items WHERE scope_id=?1) ORDER BY rowid"
            ),
            &scope.to_string(),
        );
    }
    value["workspace"] = rows(
        &store.db,
        "SELECT * FROM workspaces WHERE id=?1",
        &source.to_string(),
    );
    value["controls"] = rows(
        &store.db,
        "SELECT * FROM session_controls WHERE session_id IN (SELECT id FROM sessions WHERE workspace_id=?1) ORDER BY rowid",
        &source.to_string(),
    );
    value
}

fn fixture(archive: &str, legacy: bool) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let source_path = root.path().join("source");
    let consumer_path = root.path().join("consumer");
    fs::create_dir(&source_path).unwrap();
    fs::create_dir(&consumer_path).unwrap();
    let store = Arc::new(Mutex::new(Storage::open(&data, &source_path).unwrap()));
    let service = KbService::new(
        store.clone(),
        &source_path,
        KbLimits::default(),
        vec![data.clone()],
    )
    .unwrap();
    let source = store.lock().unwrap().workspace_id;
    let scope = store
        .lock()
        .unwrap()
        .kb_scope_id(KbScope::Workspace)
        .unwrap();
    let session = store
        .lock()
        .unwrap()
        .create_session(Uuid::new_v4(), "Source controls")
        .unwrap()
        .id;
    let category_params = json!({"name":"Foreign private category","operation_id":Uuid::new_v4()});
    let category =
        call(&service, "kb.category.create", category_params.clone())["category"]["id"].clone();
    let mut items = Vec::new();
    for n in 0..2 {
        let item = call(
            &service,
            "kb.item.create",
            json!({"category_id":category,"title":format!("Foreign private item {n}"),
            "body":format!("FOREIGN_BODY_SECRET_{n}"),"process":"foreign steps","structure":"foreign structure","relation_summary":"foreign relations","status":"active"}),
        );
        items.push(id(&item["item"]["id"]));
    }
    call(
        &service,
        "kb.proposal.create",
        json!({"target_item_id":items[0],"base_revision":1,"candidate":{"title":"Unmerged pending title"},"reason":"Preserve pending proposal"}),
    );
    let legacy_plan = legacy.then(|| {
        call(&service, "grant.grant", json!({"scopes":["read"]}));
        let params = json!({"operation_id":Uuid::new_v4()});
        let response = call(&service, "kb.merge.plan", params.clone());
        (params, response)
    });
    if archive == "kb" {
        call(
            &service,
            "kb.scope.archive",
            json!({"scope":"workspace","confirm":true,"operation_id":Uuid::new_v4()}),
        );
    }
    if archive == "workspace" {
        let mut store = store.lock().unwrap();
        let args=serde_json::from_value(json!({"workspace_id":source,"expected_revision":1,"confirm":true,"operation_id":Uuid::new_v4()})).unwrap();
        let change = store.change_workspace(args, true, OWNER).unwrap();
        change.guard.unwrap().finish().unwrap();
    }
    let before = snapshot(&store.lock().unwrap(), source, scope);
    drop(service);
    drop(store);
    let store = Arc::new(Mutex::new(Storage::open(&data, &consumer_path).unwrap()));
    let service = KbService::new(
        store.clone(),
        &consumer_path,
        KbLimits::default(),
        vec![data.clone()],
    )
    .unwrap();
    assert_ne!(store.lock().unwrap().workspace_id, source);
    Fixture {
        _root: root,
        data,
        source_path,
        consumer_path,
        source,
        scope,
        session,
        items,
        category_params,
        legacy_plan,
        before,
        store,
        service,
    }
}
impl Fixture {
    fn ok(&self, method: &str, params: Value) -> Value {
        call(&self.service, method, params)
    }
    fn err(&self, method: &str, params: Value) -> RpcError {
        self.service.handle(method, params, OWNER).unwrap_err()
    }
    fn grant_params(&self) -> Value {
        let binding = self
            .store
            .lock()
            .unwrap()
            .kb_merge_source_binding(self.source)
            .unwrap();
        json!({
        "target":"workspace_kb","scopes":["read"],"source_workspace_id":self.source,"source_scope_id":self.scope,
        "expected_source_revision":binding.source_workspace_revision,"operation_id":Uuid::new_v4(),"confirm":true})
    }
    fn source_grant(&self) -> Value {
        let (binding, operation) = self
            .service
            .prepare_source_grant(self.grant_params())
            .unwrap();
        self.service
            .issue_source_grant(OWNER, binding, operation)
            .unwrap()["grants"][0]
            .clone()
    }
    fn all_grants(&self) {
        self.source_grant();
        self.ok("grant.grant", json!({"scopes":["read","write"]}));
    }
    fn plan(&self, archived: bool) -> Value {
        let preview = self.ok(
            "kb.merge.preview",
            json!({"source_workspace_id":self.source,"allow_archived_source":archived}),
        );
        self.ok("kb.merge.plan",json!({"source_workspace_id":self.source,"allow_archived_source":archived,"expected_source_digest":preview["source_digest"]}))
    }
    fn apply_args(&self, p: &Value) -> Value {
        json!({"source_workspace_id":self.source,"job_id":p["job"]["id"],"plan_digest":p["plan_digest"],"confirm":true})
    }
    fn apply(&self, p: &Value) -> Value {
        self.ok("kb.merge.apply", self.apply_args(p))
    }
    fn options(&self) -> MergeSourceOptions {
        MergeSourceOptions {
            scope: KbScope::Workspace,
            source_workspace_id: Some(self.source),
            allow_archived_source: false,
        }
    }
    fn unchanged(&self) {
        assert_eq!(
            snapshot(&self.store.lock().unwrap(), self.source, self.scope),
            self.before
        );
    }
    fn targets(&self) -> u64 {
        let store = self.store.lock().unwrap();
        store
            .db
            .query_row(
                "SELECT count(*) FROM kb_items WHERE scope_id=?1",
                [store.kb_scope_id(KbScope::Global).unwrap().to_string()],
                |r| r.get(0),
            )
            .unwrap()
    }
    fn reopen(self) -> Self {
        let Self {
            _root,
            data,
            source_path,
            consumer_path,
            source,
            scope,
            session,
            items,
            category_params,
            legacy_plan,
            before,
            store,
            service,
        } = self;
        drop(service);
        drop(store);
        let store = Arc::new(Mutex::new(Storage::open(&data, &consumer_path).unwrap()));
        let service = KbService::new(
            store.clone(),
            &consumer_path,
            KbLimits::default(),
            vec![data.clone()],
        )
        .unwrap();
        Self {
            _root,
            data,
            source_path,
            consumer_path,
            source,
            scope,
            session,
            items,
            category_params,
            legacy_plan,
            before,
            store,
            service,
        }
    }
}

#[test]
fn merge_cross_catalog_exposes_only_bounded_identity_metadata_and_never_opens_source_path() {
    let f = fixture("", false);
    fs::remove_dir(&f.source_path).unwrap();
    let result = f.ok("kb.merge.sources", json!({"limit":1}));
    assert_eq!(result["sources"].as_array().unwrap().len(), 1);
    assert_eq!(result["sources"][0]["workspace_id"], json!(f.source));
    let text = result.to_string();
    for private in [
        "FOREIGN_BODY_SECRET",
        "Foreign private",
        "counts",
        "items",
        "tags",
    ] {
        assert!(!text.contains(private));
    }
    assert_eq!(
        f.ok("kb.merge.sources", json!({"after":f.source}))["sources"],
        json!([])
    );
    for params in [
        json!({"limit":0}),
        json!({"limit":21}),
        json!({"after":Uuid::nil()}),
        json!({"source_workspace_id":f.source}),
    ] {
        assert_eq!(f.err("kb.merge.sources", params).code, -32602);
    }
    f.all_grants();
    assert_eq!(f.apply(&f.plan(false))["job"]["status"], "completed");
    f.unchanged();
}

#[test]
fn merge_cross_source_read_and_global_rights_are_independent_and_client_scoped() {
    let f = fixture("", false);
    let params = json!({"source_workspace_id":f.source});
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    for method in [
        "kb.merge.preview",
        "kb.merge.plan",
        "kb.merge.list",
        "kb.merge.source.items",
    ] {
        assert_eq!(
            code(&f.err(method, params.clone())),
            "kb_source_grant_denied"
        );
    }
    f.service.grants().clear_subject(OWNER);
    f.source_grant();
    let preview = f.ok("kb.merge.preview", params.clone());
    assert_eq!(preview["counts"]["items"], 2);
    assert_eq!(
        code(&f.err("kb.merge.plan", params.clone())),
        "kb_grant_denied"
    );
    assert_eq!(
        code(
            &f.service
                .handle("kb.merge.preview", params.clone(), "other-client")
                .unwrap_err()
        ),
        "kb_source_grant_denied"
    );
    let active = f.ok("grant.list", json!({}));
    assert_eq!(active["grants"], json!([]));
    assert_eq!(
        active["workspace_kb"]["grants"].as_array().unwrap().len(),
        1
    );
    assert!(
        f.err("kb.item.get", json!({"id":f.items[0]}))
            .data
            .is_some()
    );
    assert_eq!(
        f.err(
            "kb.item.get",
            json!({"id":f.items[0],"source_workspace_id":f.source})
        )
        .code,
        -32602
    );
    f.unchanged();
}

#[test]
fn merge_cross_grant_confirmation_is_strict_bound_and_replay_cannot_revive_revocation() {
    let f = fixture("", false);
    let params = f.grant_params();
    let current = f.store.lock().unwrap().workspace_id;
    for (field, value) in [
        ("confirm", json!(false)),
        ("scopes", json!(["read", "write"])),
        ("source_scope_id", json!(Uuid::new_v4())),
        ("expected_source_revision", json!(2)),
        ("source_workspace_id", json!(current)),
        ("operation_id", json!(Uuid::nil())),
    ] {
        let mut bad = params.clone();
        bad[field] = value;
        assert!(f.service.prepare_source_grant(bad).is_err(), "{field}");
    }
    let (binding, operation) = f.service.prepare_source_grant(params.clone()).unwrap();
    let first = f
        .service
        .issue_source_grant(OWNER, binding.clone(), operation)
        .unwrap();
    assert_eq!(
        f.service
            .issue_source_grant(OWNER, binding.clone(), operation)
            .unwrap(),
        first
    );
    f.ok(
        "grant.revoke",
        json!({"grant_id":first["grants"][0]["grant_id"]}),
    );
    f.source_grant();
    assert_eq!(
        code(
            &f.service
                .issue_source_grant(OWNER, binding, operation)
                .unwrap_err()
        ),
        "kb_source_grant_operation_used"
    );
    assert_eq!(
        f.ok("grant.list", json!({}))["history"]["events"],
        json!([])
    );
}

#[test]
fn merge_cross_source_items_page_contains_only_active_metadata_and_requires_live_read() {
    let f = fixture("", false);
    let grant = f.source_grant();
    let page = f.ok(
        "kb.merge.source.items",
        json!({"source_workspace_id":f.source,"limit":1}),
    );
    assert_eq!(page["total"], 2);
    assert_eq!(page["next_offset"], 1);
    assert_eq!(page["source_scope_id"], json!(f.scope));
    assert!(!page.to_string().contains("FOREIGN_BODY_SECRET"));
    let last = f.ok(
        "kb.merge.source.items",
        json!({"source_workspace_id":f.source,"limit":1,"offset":1}),
    );
    assert_ne!(page["items"][0]["id"], last["items"][0]["id"]);
    assert!(last["next_offset"].is_null());
    f.ok("grant.revoke", json!({"grant_id":grant["grant_id"]}));
    assert_eq!(
        code(&f.err(
            "kb.merge.source.items",
            json!({"source_workspace_id":f.source})
        )),
        "kb_source_grant_denied"
    );
}

#[test]
fn merge_cross_active_source_preserves_records_capacity_and_actual_provenance() {
    let f = fixture("", false);
    f.all_grants();
    let preview = f.ok("kb.merge.preview", json!({"source_workspace_id":f.source}));
    assert_eq!(preview["selection"]["source_policy"]["version"], 2);
    assert_eq!(
        preview["selection"]["source_policy"]["allow_archived_source"],
        false
    );
    let used = usage_bytes(&f.store.lock().unwrap().db, &f.scope.to_string()).unwrap();
    assert_eq!(preview["capacity"]["used_bytes"], used);
    assert!(used > 0);
    assert_eq!(
        f.ok("kb.observe.summary", json!({}))["usage"]["used_bytes"],
        0
    );
    let p = f.plan(false);
    let applied = f.apply(&p);
    assert_eq!(applied["job"]["status"], "completed");
    assert_eq!(f.targets(), 2);
    assert_eq!(f.apply(&p), applied);
    let store = f.store.lock().unwrap();
    let origins = rows(
        &store.db,
        "SELECT k.workspace_id,u.source_ref,u.target_id FROM kb_merge_units u JOIN kb_merge_jobs j ON j.id=u.job_id JOIN kb_scopes k ON k.scope_id=j.source_scope_id WHERE j.target_scope_id=?1 AND u.kind='item' AND u.status='applied' ORDER BY u.ordinal",
        &store.kb_scope_id(KbScope::Global).unwrap().to_string(),
    );
    assert_eq!(origins.as_array().unwrap().len(), 2);
    assert!(origins.to_string().contains(&f.source.to_string()));
    assert!(
        !origins
            .to_string()
            .contains(&store.workspace_id.to_string())
    );
    drop(store);
    f.unchanged();
}

#[test]
fn merge_cross_archived_kb_and_workspace_require_opt_in_and_preserve_stop_controls() {
    for archive in ["kb", "workspace"] {
        let f = fixture(archive, false);
        f.all_grants();
        assert_eq!(
            code(&f.err("kb.merge.plan", json!({"source_workspace_id":f.source}))),
            "kb_scope_archived"
        );
        let p = f.plan(true);
        assert_eq!(p["selection"]["source_policy"]["version"], 2);
        assert_eq!(f.apply(&p)["job"]["status"], "completed");
        f.unchanged();
    }
}

#[test]
fn merge_cross_current_execution_does_not_block_foreign_source_or_change_current_identity() {
    let f = fixture("", false);
    f.all_grants();
    let current = f.store.lock().unwrap().workspace_id;
    let gate = f.store.lock().unwrap().workspace_gate();
    let lease = gate.execute().unwrap();
    let p = f.plan(false);
    assert_eq!(f.apply(&p)["job"]["status"], "completed");
    assert_eq!(f.store.lock().unwrap().workspace_id, current);
    drop(lease);
    f.unchanged();
}

#[test]
fn merge_cross_foreign_pending_inputs_block_plan_start_and_each_step_without_consuming() {
    for phase in ["plan", "start", "step"] {
        let f = fixture("", false);
        f.all_grants();
        let p = (phase != "plan").then(|| f.plan(false));
        if phase == "step" {
            let p = p.as_ref().unwrap();
            f.store
                .lock()
                .unwrap()
                .kb_merge_apply_start(
                    f.options(),
                    id(&p["job"]["id"]),
                    p["plan_digest"].as_str().unwrap(),
                    OWNER,
                    &KbLimits::default(),
                )
                .unwrap();
        }
        let input = Uuid::new_v4();
        f.store.lock().unwrap().db.execute("INSERT INTO inputs(id,session_id,operation_id,content,created_at) VALUES(?1,?2,?1,'Do not consume','2026-11-09T00:00:00Z')",params![input.to_string(),f.session.to_string()]).unwrap();
        if phase == "plan" {
            assert_eq!(
                code(&f.err("kb.merge.plan", json!({"source_workspace_id":f.source}))),
                "kb_merge_source_busy"
            );
        } else if phase == "start" {
            assert_eq!(
                code(&f.err("kb.merge.apply", f.apply_args(p.as_ref().unwrap()))),
                "kb_merge_source_busy"
            );
        } else {
            let p = p.as_ref().unwrap();
            let paused = f
                .store
                .lock()
                .unwrap()
                .kb_merge_apply_step(
                    f.options(),
                    id(&p["job"]["id"]),
                    OWNER,
                    &KbLimits::default(),
                )
                .unwrap();
            assert_eq!(paused["job"]["status"], "partial");
            assert_eq!(paused["job"]["error"]["code"], "kb_merge_source_busy");
        }
        assert_eq!(f.targets(), 0);
        assert!(
            f.store
                .lock()
                .unwrap()
                .db
                .query_row(
                    "SELECT consumed_by IS NULL FROM inputs WHERE id=?1",
                    [input.to_string()],
                    |r| r.get::<_, bool>(0)
                )
                .unwrap()
        );
    }
}

#[test]
fn merge_cross_saved_policy_rechecks_current_source_revision_before_writes() {
    for phase in ["preview", "start", "step"] {
        let f = fixture("", false);
        f.all_grants();
        let preview = f.ok("kb.merge.preview", json!({"source_workspace_id":f.source}));
        let p = (phase != "preview").then(|| f.plan(false));
        if phase == "step" {
            let p = p.as_ref().unwrap();
            f.store
                .lock()
                .unwrap()
                .kb_merge_apply_start(
                    f.options(),
                    id(&p["job"]["id"]),
                    p["plan_digest"].as_str().unwrap(),
                    OWNER,
                    &KbLimits::default(),
                )
                .unwrap();
        }
        f.store
            .lock()
            .unwrap()
            .db
            .execute(
                "UPDATE workspaces SET revision=revision+1 WHERE id=?1",
                [f.source.to_string()],
            )
            .unwrap();
        if phase == "preview" {
            assert_eq!(code(&f.err("kb.merge.plan",json!({"source_workspace_id":f.source,"expected_source_digest":preview["source_digest"]}))),"kb_merge_plan_stale");
        } else if phase == "start" {
            assert_eq!(
                code(&f.err("kb.merge.apply", f.apply_args(p.as_ref().unwrap()))),
                "kb_merge_source_policy_stale"
            );
        } else {
            let p = p.as_ref().unwrap();
            let paused = f
                .store
                .lock()
                .unwrap()
                .kb_merge_apply_step(
                    f.options(),
                    id(&p["job"]["id"]),
                    OWNER,
                    &KbLimits::default(),
                )
                .unwrap();
            assert_eq!(paused["job"]["status"], "partial");
            assert_eq!(
                paused["job"]["error"]["code"],
                "kb_merge_source_policy_stale"
            );
        }
        assert_eq!(f.targets(), 0);
    }
}

#[test]
fn merge_cross_source_revocation_during_apply_records_partial_without_returning_private_job() {
    let f = fixture("", false);
    let grant = f.source_grant();
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let p = f.plan(false);
    let denied = f
        .service
        .kb_test_merge_apply_with_after_start_hook(OWNER, f.apply_args(&p), &|| {
            // One actual unit commits before revocation; subsequent units must stop.
            let applied = f
                .store
                .lock()
                .unwrap()
                .kb_merge_apply_step(
                    f.options(),
                    id(&p["job"]["id"]),
                    OWNER,
                    &KbLimits::default(),
                )
                .unwrap();
            assert_eq!(applied["job"]["counts"]["applied"], 1);
            f.ok("grant.revoke", json!({"grant_id":grant["grant_id"]}));
        })
        .unwrap_err();
    assert_eq!(code(&denied), "kb_source_grant_denied");
    assert_eq!(denied.data.as_ref().unwrap()["phase"], "step");
    let message = serde_json::to_string(&denied).unwrap();
    for secret in [
        "FOREIGN_BODY",
        "Foreign private",
        "target_changes",
        "source_snapshot",
        "units",
    ] {
        assert!(!message.contains(secret));
    }
    assert_eq!(f.targets(), 1);
    assert_eq!(
        code(&f.err(
            "kb.merge.get",
            json!({"source_workspace_id":f.source,"job_id":p["job"]["id"]})
        )),
        "kb_source_grant_denied"
    );
    f.source_grant();
    let loaded = f.ok(
        "kb.merge.get",
        json!({"source_workspace_id":f.source,"job_id":p["job"]["id"]}),
    );
    assert_eq!(loaded["job"]["status"], "partial");
    assert_eq!(loaded["job"]["counts"]["applied"], 1);
    assert_eq!(f.apply(&p)["job"]["status"], "completed");
    assert_eq!(f.targets(), 2);
    f.unchanged();
}

#[test]
fn merge_cross_jobs_reopen_without_grants_and_are_source_scoped_for_get_list_cancel() {
    let f = fixture("workspace", false);
    f.all_grants();
    let p = f.plan(true);
    let f = f.reopen();
    assert_eq!(
        f.ok("grant.list", json!({}))["workspace_kb"]["grants"],
        json!([])
    );
    assert_eq!(
        code(&f.err("kb.merge.apply", f.apply_args(&p))),
        "kb_source_grant_denied"
    );
    f.all_grants();
    assert_eq!(f.ok("kb.merge.list", json!({}))["total"], 0);
    assert_eq!(
        code(&f.err("kb.merge.get", json!({"job_id":p["job"]["id"]}))),
        "kb_merge_not_found"
    );
    assert_eq!(
        f.ok("kb.merge.list", json!({"source_workspace_id":f.source}))["total"],
        1
    );
    let cancelled=f.ok("kb.merge.cancel",json!({"source_workspace_id":f.source,"job_id":p["job"]["id"],"expected_revision":p["job"]["revision"]}));
    assert_eq!(cancelled["job"]["status"], "cancelled");
    assert_eq!(f.targets(), 0);
    f.unchanged();
}

#[test]
fn merge_cross_operation_replay_is_bound_to_stored_scope_after_real_workspace_switch() {
    let f = fixture("", true);
    f.all_grants();
    assert_eq!(
        code(&f.err("kb.category.create", f.category_params.clone())),
        "kb_operation_reused"
    );
    let (params, plan) = f.legacy_plan.as_ref().unwrap();
    assert_eq!(
        code(&f.err("kb.merge.plan", params.clone())),
        "kb_operation_reused"
    );
    // Old current-source jobs can be resumed as foreign only with live rights.
    assert_eq!(f.apply(plan)["job"]["status"], "completed");
    f.unchanged();
}

#[test]
fn merge_cross_source_nil_current_and_other_job_identity_never_fall_back_to_current() {
    let f = fixture("", false);
    f.all_grants();
    let current = f.store.lock().unwrap().workspace_id;
    for source in [Uuid::nil(), current, Uuid::new_v4()] {
        for method in [
            "kb.merge.preview",
            "kb.merge.plan",
            "kb.merge.list",
            "kb.merge.source.items",
        ] {
            assert!(
                f.service
                    .handle(method, json!({"source_workspace_id":source}), OWNER)
                    .is_err(),
                "{method}"
            );
        }
    }
    assert_eq!(f.targets(), 0);
    f.unchanged();
}

#[test]
fn merge_cross_explicit_target_keeps_uuid_and_revoked_read_never_returns_saved_body_changes() {
    let f = fixture("", false);
    let source_grant = f.source_grant();
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let category = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Independent target"}),
    )["category"]["id"]
        .clone();
    let target=f.ok("kb.item.create",json!({"scope":"global","category_id":category,"title":"Existing global item","body":"Independent target body",
        "process":"steps","structure":"parts","relation_summary":"links","status":"active"}))["item"]["id"].clone();
    let selection = json!({"source_workspace_id":f.source,"item_ids":[f.items[0]],
        "item_mappings":[{"source_item_id":f.items[0],"target_item_id":target,"expected_target_revision":1}]});
    let preview = f.ok("kb.merge.preview", selection.clone());
    assert!(
        preview["target_changes"]
            .to_string()
            .contains("FOREIGN_BODY_SECRET_0")
    );
    let mut params = selection;
    params["expected_source_digest"] = preview["source_digest"].clone();
    let p = f.ok("kb.merge.plan", params);
    let denied = f
        .service
        .kb_test_merge_apply_with_after_start_hook(OWNER, f.apply_args(&p), &|| {
            f.ok("grant.revoke", json!({"grant_id":source_grant["grant_id"]}));
        })
        .unwrap_err();
    assert_eq!(code(&denied), "kb_source_grant_denied");
    assert!(
        !serde_json::to_string(&denied)
            .unwrap()
            .contains("FOREIGN_BODY_SECRET")
    );
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":target}))["item"]["body"],
        "Independent target body"
    );
    f.source_grant();
    assert_eq!(f.apply(&p)["job"]["status"], "completed");
    let saved = f.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(saved["item"]["id"], target);
    assert_eq!(saved["item"]["revision"], 2);
    assert_eq!(saved["item"]["body"], "FOREIGN_BODY_SECRET_0");
    assert_eq!(f.targets(), 1);
    f.unchanged();
}

#[test]
fn merge_cross_primary_group_reopens_with_all_origins_and_rechecks_source_authority() {
    let f = fixture("", false);
    let source_grant = f.source_grant();
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let category = f.ok(
        "kb.category.create",
        json!({"scope":"global","name":"Group target"}),
    )["category"]["id"]
        .clone();
    let target = f.ok(
        "kb.item.create",
        json!({"scope":"global","category_id":category,"title":"Independent","body":"original",
        "process":"p","structure":"s","relation_summary":"r","status":"active"}),
    )["item"]["id"]
        .clone();
    let plan=f.ok("kb.merge.plan",json!({"source_workspace_id":f.source,"item_ids":f.items,
        "item_groups":[{"source_item_ids":f.items,"primary_source_item_id":f.items[1],"target_item_id":target,"expected_target_revision":1}]}));
    let denied = f
        .service
        .kb_test_merge_apply_with_after_start_hook(OWNER, f.apply_args(&plan), &|| {
            f.ok("grant.revoke", json!({"grant_id":source_grant["grant_id"]}));
        })
        .unwrap_err();
    assert_eq!(code(&denied), "kb_source_grant_denied");
    assert_eq!(
        f.ok("kb.item.get", json!({"scope":"global","id":target}))["item"]["body"],
        "original"
    );
    let f = f.reopen();
    f.ok("grant.grant", json!({"scopes":["read","write"]}));
    assert_eq!(
        code(&f.err(
            "kb.merge.get",
            json!({"source_workspace_id":f.source,"job_id":plan["job"]["id"]})
        )),
        "kb_source_grant_denied"
    );
    f.source_grant();
    let job = id(&plan["job"]["id"]);
    {
        let mut store = f.store.lock().unwrap();
        store
            .kb_merge_apply_start(
                f.options(),
                job,
                plan["plan_digest"].as_str().unwrap(),
                OWNER,
                &KbLimits::default(),
            )
            .unwrap();
    }
    let step = f
        .store
        .lock()
        .unwrap()
        .kb_merge_apply_step(f.options(), job, OWNER, &KbLimits::default())
        .unwrap();
    assert_eq!(step["job"]["counts"]["applied"], 2);
    let f = f.reopen();
    f.all_grants();
    let applied = f.apply(&plan);
    assert_eq!(applied["job"]["status"], "completed");
    assert_eq!(applied["job"]["units"].as_array().unwrap().len(), 2);
    for unit in applied["job"]["units"].as_array().unwrap() {
        assert_eq!(unit["applied_revision"], 2);
    }
    let after = f.ok("kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(after["item"]["body"], "FOREIGN_BODY_SECRET_1");
    assert_eq!(after["item"]["revision"], 2);
    assert_eq!(f.apply(&plan), applied);
    f.unchanged();
}

#[test]
fn merge_cross_global_write_revocation_is_a_step_error_and_can_resume_with_fresh_write() {
    let f = fixture("", false);
    f.source_grant();
    let global = f.ok("grant.grant", json!({"scopes":["read","write"]}));
    let write = global["grants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["scope"] == "write")
        .unwrap()["grant_id"]
        .clone();
    let p = f.plan(false);
    let denied = f
        .service
        .kb_test_merge_apply_with_after_start_hook(OWNER, f.apply_args(&p), &|| {
            f.ok("grant.revoke", json!({"grant_id":write}));
        })
        .unwrap_err();
    assert_eq!(code(&denied), "kb_grant_denied");
    assert_eq!(denied.data.unwrap()["phase"], "step");
    assert_eq!(f.targets(), 0);
    assert_eq!(
        f.ok(
            "kb.merge.get",
            json!({"source_workspace_id":f.source,"job_id":p["job"]["id"]})
        )["job"]["status"],
        "partial"
    );
    f.ok("grant.grant", json!({"scopes":["write"]}));
    assert_eq!(f.apply(&p)["job"]["status"], "completed");
    f.unchanged();
}

#[test]
fn merge_cross_manual_grants_do_not_depend_on_consumer_execution_lifecycle() {
    let f = fixture("", false);
    {
        let mut store = f.store.lock().unwrap();
        let current = store.workspace_id;
        let args=serde_json::from_value(json!({"workspace_id":current,"expected_revision":1,"confirm":true,"operation_id":Uuid::new_v4()})).unwrap();
        store
            .change_workspace(args, true, OWNER)
            .unwrap()
            .guard
            .unwrap()
            .finish()
            .unwrap();
    }
    f.all_grants();
    assert_eq!(f.apply(&f.plan(false))["job"]["status"], "completed");
    assert!(f.store.lock().unwrap().workspace_gate().execute().is_err());
    f.unchanged();
}
