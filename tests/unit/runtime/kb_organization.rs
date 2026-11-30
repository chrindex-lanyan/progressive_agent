use super::*;
use crate::kb::{KbLimits, KbService, OrganizationArgs, parse_organization_output};
use std::collections::BTreeSet;

const SUBJECT: &str = "organization-test";
fn ok(kb: &KbService, method: &str, args: Value) -> Value {
    kb.handle(method, args, SUBJECT)
        .unwrap_or_else(|e| panic!("{method}: {e:?}"))
}
fn install(f: &Fixture) -> Arc<KbService> {
    let kb = Arc::new(
        KbService::new(
            f.runtime.store.clone(),
            &f.workspace,
            KbLimits::default(),
            vec![f._temp.path().join("data")],
        )
        .unwrap(),
    );
    f.runtime.install_kb(kb.clone());
    kb
}
fn source_plan(kb: &KbService) -> (Uuid, Value) {
    let cat =
        ok(kb, "kb.category.create", json!({"name":"Organization"}))["category"]["id"].clone();
    let item = ok(
        kb,
        "kb.item.create",
        json!({"category_id":cat,"title":"Source title","body":"ORGANIZATION_SOURCE_DO_NOT_INJECT",
        "process":"source steps","structure":"source parts","relation_summary":"source links","status":"active","related_labels":["source label"]}),
    );
    let id = serde_json::from_value(item["item"]["id"].clone()).unwrap();
    ok(kb, "grant.grant", json!({"scopes":["read"]}));
    let page = ok(kb, "kb.merge.candidate.list", json!({"kind":"active"}));
    let preview = ok(
        kb,
        "kb.merge.candidate.preview",
        json!({"expected_source_scope_id":page["source_scope_id"],"candidates":[{"id":id,"kind":"active","expected_revision":1}]}),
    );
    let plan = ok(
        kb,
        "kb.merge.candidate.plan",
        json!({"expected_source_scope_id":preview["source_scope_id"],"expected_source_policy":preview["source_policy"],
        "expected_preview_digest":preview["preview_digest"],"candidates":preview["selection"],"operation_id":Uuid::new_v4()}),
    );
    (id, plan)
}
fn arguments(f: &Fixture, plan: &Value) -> Value {
    json!({"session_id":f.session,"job_id":plan["job"]["id"],"plan_digest":plan["plan_digest"],"expected_revision":plan["job"]["revision"],
        "operation_id":Uuid::new_v4(),"selection":f.runtime.default_selection().unwrap(),"instructions":"整理说明，保留依据"})
}
fn output(id: Uuid, body: &str) -> String {
    json!({"version":1,"edits":[{"source_item_id":id,"fields":{"title":"Organized title","body":body,
        "process":"organized steps","structure":"organized structure","relation_summary":"organized links"}}]}).to_string()
}
async fn invoke(f: &Fixture, method: &str, args: Value) -> Result<Value, RpcError> {
    f.runtime
        .kb_organization_rpc(method, args, SUBJECT.into())
        .await
}
fn reference(args: &Value) -> Value {
    let mut value = json!({"operation_id":args["operation_id"]});
    if let Some(source) = args.get("source_workspace_id") {
        value["source_workspace_id"] = source.clone();
    }
    value
}
async fn terminal(f: &Fixture, args: &Value) -> Value {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let value = invoke(f, "kb.merge.candidate.organize.get", reference(args))
                .await
                .unwrap();
            if !matches!(
                value["status"].as_str(),
                Some("prepared" | "requesting" | "ready")
            ) {
                f.runtime.drain(Duration::from_secs(3)).await;
                assert!(f.runtime.kb_organization_work.lock().unwrap().is_empty());
                return value;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("organization did not terminate")
}
async fn sent(f: &Fixture) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while f.mock.requests.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("organization did not reach loopback");
}

#[test]
fn organization_output_requires_exact_targets_complete_text_and_bounded_json() {
    let id = Uuid::new_v4();
    let expected = BTreeSet::from([id]);
    let valid: Value = serde_json::from_str(&output(id, "text")).unwrap();
    assert_eq!(
        parse_organization_output(&valid.to_string(), &expected)
            .unwrap()
            .len(),
        1
    );
    for mut bad in [
        valid.clone(),
        valid.clone(),
        valid.clone(),
        valid.clone(),
        valid.clone(),
        valid.clone(),
    ]
    .into_iter()
    .enumerate()
    {
        match bad.0 {
            0 => {
                bad.1["version"] = json!(2);
            }
            1 => {
                bad.1["edits"][0]["fields"]
                    .as_object_mut()
                    .unwrap()
                    .remove("body");
            }
            2 => {
                bad.1["edits"][0]["fields"]["status"] = json!("active");
            }
            3 => {
                bad.1["edits"][0]["source_item_id"] = json!(Uuid::new_v4());
            }
            4 => {
                let duplicate = bad.1["edits"][0].clone();
                bad.1["edits"].as_array_mut().unwrap().push(duplicate);
            }
            _ => {
                bad.1["approve"] = json!(true);
            }
        }
        assert_eq!(
            parse_organization_output(&bad.1.to_string(), &expected)
                .unwrap_err()
                .data
                .unwrap()["code"],
            "kb_organization_output_invalid"
        );
    }
    assert!(parse_organization_output(&format!("```json\n{valid}\n```"), &expected).is_err());
    assert!(parse_organization_output(&output(id, &"x".repeat(1024 * 1024)), &expected).is_err());
    assert!(parse_organization_output(&output(id, "text"), &BTreeSet::new()).is_err());
}

#[tokio::test]
async fn organization_sends_once_saves_pending_text_and_exports_without_context_injection() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install(&f);
    let (source, parent) = source_plan(&kb);
    let args = arguments(&f, &parent);
    let original = ok(&kb, "kb.item.get", json!({"id":source}));
    let old_parent = ok(&kb, "kb.merge.get", json!({"job_id":parent["job"]["id"]}));
    let generated = "MODEL_ORGANIZED_PRIVATE_TEXT🙂<script>literal</script>";
    f.mock
        .replies
        .lock()
        .unwrap()
        .push_back(text(&output(source, generated)));
    let first = invoke(&f, "kb.merge.candidate.organize", args.clone())
        .await
        .unwrap();
    assert_eq!(first["status"], "prepared");
    let done = terminal(&f, &args).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(
        invoke(&f, "kb.merge.candidate.organize", args.clone())
            .await
            .unwrap(),
        done
    );
    assert_eq!(
        invoke(&f, "kb.merge.candidate.organize.cancel", reference(&args))
            .await
            .unwrap(),
        done
    );
    assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
    assert_eq!(ok(&kb, "kb.item.get", json!({"id":source})), original);
    let replaced = ok(&kb, "kb.merge.get", json!({"job_id":parent["job"]["id"]}));
    assert_eq!(replaced["job"]["status"], "cancelled");
    for field in [
        "plan_digest",
        "source_digest",
        "target_digest",
        "selection",
        "candidate_review",
    ] {
        assert_eq!(replaced["job"][field], old_parent["job"][field]);
    }
    assert_eq!(
        ok(&kb, "kb.item.list", json!({"scope":"global"}))["total"],
        0
    );
    let candidate = ok(
        &kb,
        "kb.merge.get",
        json!({"job_id":done["candidate_job_id"]}),
    );
    assert_eq!(candidate["job"]["status"], "planned");
    assert!(
        candidate
            .to_string()
            .contains("MODEL_ORGANIZED_PRIVATE_TEXT")
    );
    assert!(
        candidate
            .to_string()
            .contains("ORGANIZATION_SOURCE_DO_NOT_INJECT")
    );
    let history = events(&f).await;
    assert!(!history.iter().any(crate::projection::is_history));
    let request = history
        .iter()
        .find(|e| e.payload["action"] == "kb.organization.request")
        .unwrap();
    let response = history
        .iter()
        .find(|e| e.payload["action"] == "kb.organization.response")
        .unwrap();
    {
        let store = f.runtime.store.lock().unwrap();
        let raw = store
            .read_asset(&serde_json::from_value(request.payload["request_asset"].clone()).unwrap())
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&raw).unwrap(),
            f.mock.requests.lock().unwrap()[0]
        );
        assert!(
            String::from_utf8(raw)
                .unwrap()
                .contains("ORGANIZATION_SOURCE_DO_NOT_INJECT")
        );
        let bytes = store
            .read_asset(
                &serde_json::from_value(response.payload["response_asset"].clone()).unwrap(),
            )
            .unwrap();
        assert!(String::from_utf8(bytes).unwrap().contains(generated));
        let bundle = crate::bundle::build_export(
            &store,
            f.session,
            crate::bundle::ExportOptions::default(),
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(
            crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
            true
        );
    }
    assert!(f.runtime.replay(f.session).await.is_ok());
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["usage"]["cumulative"]["requests"], 1);
    assert_eq!(state["usage"]["cumulative"]["reported_tokens"], 2);
    let (run, step) = admission_owner(&f).await;
    let snapshot = f
        .runtime
        .snapshot(f.session, run, &step, "main", Vec::new(), None)
        .await
        .unwrap();
    f.runtime
        .model(f.session, run, &step, &snapshot)
        .await
        .unwrap();
    let ordinary = f.mock.requests.lock().unwrap()[1].to_string();
    assert!(!ordinary.contains("ORGANIZATION_SOURCE_DO_NOT_INJECT"));
    assert!(!ordinary.contains("MODEL_ORGANIZED_PRIVATE_TEXT"));
}

#[tokio::test]
async fn organization_invalid_output_and_transport_failure_do_not_retry_or_create_plans() {
    for reply in [text("{\"approve\":true}"), (503, json!({}))] {
        let f = fixture(vec![reply], RuntimeSettings::default()).await;
        let kb = install(&f);
        let (_, parent) = source_plan(&kb);
        let args = arguments(&f, &parent);
        let before = ok(&kb, "kb.merge.list", json!({}));
        invoke(&f, "kb.merge.candidate.organize", args.clone())
            .await
            .unwrap();
        let done = terminal(&f, &args).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done["candidate_job_id"].is_null());
        assert_eq!(ok(&kb, "kb.merge.list", json!({})), before);
        assert_eq!(
            invoke(&f, "kb.merge.candidate.organize", args.clone())
                .await
                .unwrap(),
            done
        );
        assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
        let history = events(&f).await;
        assert_eq!(
            history
                .iter()
                .filter(|e| e.kind == "budget.admitted")
                .count(),
            1
        );
        assert_eq!(
            history
                .iter()
                .filter(|e| e.kind == "budget.settled")
                .count(),
            1
        );
        let bundle = crate::bundle::build_export(
            &f.runtime.store.lock().unwrap(),
            f.session,
            crate::bundle::ExportOptions::default(),
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(
            crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
            true
        );
    }
}

#[tokio::test]
async fn organization_budget_refusal_sends_nothing_and_preserves_unknown_usage() {
    let f = fixture(
        Vec::new(),
        RuntimeSettings {
            cumulative: crate::budget::BudgetSettings {
                max_tokens: Some(1),
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    let kb = install(&f);
    let (_, parent) = source_plan(&kb);
    let args = arguments(&f, &parent);
    invoke(&f, "kb.merge.candidate.organize", args.clone())
        .await
        .unwrap();
    let done = terminal(&f, &args).await;
    assert_eq!(done["status"], "failed");
    assert!(f.mock.requests.lock().unwrap().is_empty());
    assert!(
        !events(&f)
            .await
            .iter()
            .any(|e| e.kind == "budget.admitted" || e.kind == "budget.settled")
    );
}

#[tokio::test]
async fn organization_cancel_stop_shutdown_and_timeout_never_save_late_output() {
    for action in ["cancel", "stop", "shutdown", "timeout"] {
        let f = fixture(
            Vec::new(),
            RuntimeSettings {
                max_turn_seconds: 1,
                ..Default::default()
            },
        )
        .await;
        let kb = install(&f);
        let (id, parent) = source_plan(&kb);
        let args = arguments(&f, &parent);
        *f.mock.delay.lock().unwrap() = Some(Duration::from_secs(2));
        f.mock
            .replies
            .lock()
            .unwrap()
            .push_back(text(&output(id, "late")));
        invoke(&f, "kb.merge.candidate.organize", args.clone())
            .await
            .unwrap();
        sent(&f).await;
        match action {
            "cancel" => {
                assert_eq!(
                    invoke(&f, "kb.merge.candidate.organize.cancel", reference(&args))
                        .await
                        .unwrap()["status"],
                    "cancelled"
                );
            }
            "stop" => {
                f.runtime
                    .stop(f.session, StopMode::Immediate)
                    .await
                    .unwrap();
            }
            "shutdown" => f.runtime.shutdown(),
            _ => {}
        }
        let done = terminal(&f, &args).await;
        assert_eq!(
            done["status"],
            if action == "timeout" {
                "failed"
            } else {
                "cancelled"
            },
            "{action}: {done}"
        );
        assert!(done["candidate_job_id"].is_null());
        assert_eq!(f.mock.requests.lock().unwrap().len(), 1);
        assert_eq!(
            ok(&kb, "kb.merge.list", json!({}))["jobs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let settled = events(&f)
            .await
            .into_iter()
            .find(|e| e.kind == "budget.settled")
            .unwrap();
        assert!(settled.payload["usage"].is_null());
    }
}

#[tokio::test]
async fn organization_rechecks_source_parent_and_read_grant_after_model_returns() {
    for mutation in ["source", "parent", "grant", "busy"] {
        let f = fixture(Vec::new(), RuntimeSettings::default()).await;
        let kb = install(&f);
        let (id, parent) = source_plan(&kb);
        let args = arguments(&f, &parent);
        *f.mock.delay.lock().unwrap() = Some(Duration::from_millis(150));
        f.mock
            .replies
            .lock()
            .unwrap()
            .push_back(text(&output(id, "stale output")));
        invoke(&f, "kb.merge.candidate.organize", args.clone())
            .await
            .unwrap();
        sent(&f).await;
        match mutation {
            "source" => {
                ok(
                    &kb,
                    "kb.item.update",
                    json!({"id":id,"expected_revision":1,"body":"changed after request"}),
                );
            }
            "parent" => {
                ok(&kb, "grant.grant", json!({"scopes":["write"]}));
                ok(
                    &kb,
                    "kb.merge.cancel",
                    json!({"job_id":parent["job"]["id"],"expected_revision":1}),
                );
            }
            "busy" => {
                f.runtime
                    .submit(
                        f.session,
                        Uuid::new_v4(),
                        "do not consume this pending input".into(),
                    )
                    .await
                    .unwrap();
            }
            _ => {
                let grants = ok(&kb, "grant.list", json!({}));
                let grant = grants["grants"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|g| g["scope"] == "read")
                    .unwrap();
                ok(&kb, "grant.revoke", json!({"grant_id":grant["grant_id"]}));
            }
        }
        f.runtime.drain(Duration::from_secs(4)).await;
        if mutation == "grant" {
            assert!(
                invoke(&f, "kb.merge.candidate.organize.get", reference(&args))
                    .await
                    .is_err()
            );
            ok(&kb, "grant.grant", json!({"scopes":["read"]}));
        }
        let done = terminal(&f, &args).await;
        assert_eq!(done["status"], "failed", "{mutation}: {done}");
        assert!(done["candidate_job_id"].is_null());
        assert_eq!(
            ok(&kb, "kb.merge.list", json!({}))["jobs"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn organization_group_preserves_explicit_primary_existing_target_and_collection_union() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install(&f);
    let cat = ok(
        &kb,
        "kb.category.create",
        json!({"name":"Grouped organization"}),
    )["category"]["id"]
        .clone();
    let mut ids = Vec::new();
    let mut originals = Vec::new();
    for name in ["primary", "secondary"] {
        let item = ok(
            &kb,
            "kb.item.create",
            json!({"category_id":cat,"title":name,"body":format!("source {name}"),"status":"draft",
            "process":"steps","structure":"parts","relation_summary":"links","related_labels":[name]}),
        );
        let id: Uuid = serde_json::from_value(item["item"]["id"].clone()).unwrap();
        ids.push(id);
        originals.push(ok(&kb, "kb.item.get", json!({"id":id})));
    }
    let grants = ok(&kb, "grant.grant", json!({"scopes":["read","write"]}));
    let cat = ok(
        &kb,
        "kb.category.create",
        json!({"scope":"global","name":"Global group"}),
    )["category"]["id"]
        .clone();
    let target=ok(&kb,"kb.item.create",json!({"scope":"global","category_id":cat,"title":"Target","body":"existing target", "status":"active",
        "process":"old steps","structure":"old parts","relation_summary":"old links","related_labels":["retained"]}))["item"]["id"].clone();
    let page = ok(&kb, "kb.merge.candidate.list", json!({"kind":"draft"}));
    let preview = ok(
        &kb,
        "kb.merge.candidate.preview",
        json!({"expected_source_scope_id":page["source_scope_id"],
        "candidates":ids.iter().map(|id|json!({"kind":"draft","id":id,"expected_revision":1})).collect::<Vec<_>>()}),
    );
    let parent = ok(
        &kb,
        "kb.merge.candidate.plan",
        json!({"expected_source_scope_id":preview["source_scope_id"],"expected_source_policy":preview["source_policy"],
        "expected_preview_digest":preview["preview_digest"],"candidates":preview["selection"],"operation_id":Uuid::new_v4(),
        "item_groups":[{"source_item_ids":ids,"primary_source_item_id":ids[0],"target_item_id":target,"expected_target_revision":1}]}),
    );
    let write = grants["grants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["scope"] == "write")
        .unwrap();
    ok(&kb, "grant.revoke", json!({"grant_id":write["grant_id"]}));
    let mut args = arguments(&f, &parent);
    f.mock
        .replies
        .lock()
        .unwrap()
        .push_back(text(&output(ids[1], "wrong secondary")));
    invoke(&f, "kb.merge.candidate.organize", args.clone())
        .await
        .unwrap();
    assert_eq!(terminal(&f, &args).await["status"], "failed");
    assert_eq!(
        ok(&kb, "kb.merge.get", json!({"job_id":parent["job"]["id"]}))["job"]["status"],
        "planned"
    );
    args["operation_id"] = json!(Uuid::new_v4());
    f.mock
        .replies
        .lock()
        .unwrap()
        .push_back(text(&output(ids[0], "synthesized pending text")));
    invoke(&f, "kb.merge.candidate.organize", args.clone())
        .await
        .unwrap();
    let done = terminal(&f, &args).await;
    assert_eq!(done["status"], "completed", "{done}");
    let candidate = ok(
        &kb,
        "kb.merge.get",
        json!({"job_id":done["candidate_job_id"]}),
    );
    assert_eq!(
        candidate["job"]["selection"]["update"]["item_groups"],
        parent["selection"]["update"]["item_groups"]
    );
    let params = json!({"job_id":done["candidate_job_id"],"plan_digest":candidate["job"]["plan_digest"],"target_item_id":target});
    let review = ok(&kb, "kb.merge.candidate.review", params);
    assert_eq!(review["primary_source_item_id"], json!(ids[0]));
    assert_eq!(review["source_item_ids"].as_array().unwrap().len(), 2);
    assert_eq!(
        review["fields"]["body"]["excerpt"],
        "synthesized pending text"
    );
    assert_eq!(
        ok(&kb, "kb.item.get", json!({"scope":"global","id":target}))["item"]["body"],
        "existing target"
    );
    ok(&kb, "grant.grant", json!({"scopes":["write"]}));
    ok(
        &kb,
        "kb.merge.candidate.apply",
        json!({"job_id":done["candidate_job_id"],"plan_digest":candidate["job"]["plan_digest"],"expected_revision":1,
        "target_reviews":[{"target_item_id":target,"review_digest":review["review_digest"]}],"confirm":true,"operation_id":Uuid::new_v4()}),
    );
    let applied = ok(&kb, "kb.item.get", json!({"scope":"global","id":target}));
    assert_eq!(applied["item"]["body"], "synthesized pending text");
    assert_eq!(
        applied["item"]["related_labels"],
        json!(["primary", "retained", "secondary"])
    );
    for (id, before) in ids.iter().zip(originals) {
        assert_eq!(ok(&kb, "kb.item.get", json!({"id":id})), before);
    }
}

#[tokio::test]
async fn organization_orphan_lookup_never_resends_and_changed_idempotency_arguments_fail() {
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let kb = install(&f);
    let (_, parent) = source_plan(&kb);
    let args = arguments(&f, &parent);
    let prepared = kb
        .organization_prepare(
            SUBJECT,
            serde_json::from_value::<OrganizationArgs>(args.clone()).unwrap(),
            f.runtime.generation,
        )
        .unwrap();
    assert!(prepared.input.is_some());
    let status = invoke(&f, "kb.merge.candidate.organize.get", reference(&args))
        .await
        .unwrap();
    assert_eq!(status["status"], "interrupted");
    assert_eq!(
        invoke(&f, "kb.merge.candidate.organize", args.clone())
            .await
            .unwrap(),
        status
    );
    let mut changed = args.clone();
    changed["instructions"] = json!("different");
    assert!(
        invoke(&f, "kb.merge.candidate.organize", changed)
            .await
            .is_err()
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
    let mut next = args;
    next["operation_id"] = json!(Uuid::new_v4());
    kb.organization_prepare(
        SUBJECT,
        serde_json::from_value(next.clone()).unwrap(),
        Uuid::new_v4(),
    )
    .unwrap();
    assert_eq!(
        invoke(&f, "kb.merge.candidate.organize.get", reference(&next))
            .await
            .unwrap()["status"],
        "interrupted"
    );
    assert_eq!(
        invoke(&f, "kb.merge.candidate.organize", next)
            .await
            .unwrap()["status"],
        "interrupted"
    );
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn organization_live_pre_send_gate_rejects_revoke_stop_and_changed_active_identity() {
    for action in ["grant", "stop"] {
        let f = fixture(Vec::new(), RuntimeSettings::default()).await;
        let kb = install(&f);
        let (_, parent) = source_plan(&kb);
        let args = arguments(&f, &parent);
        let gate = Arc::new(super::super::test_support::ModelAdmissionGate {
            entered: Notify::new(),
            release: Notify::new(),
        });
        *f.runtime.model_admission_gate.lock().unwrap() = Some(gate.clone());
        invoke(&f, "kb.merge.candidate.organize", args.clone())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
            .await
            .unwrap();
        let page = invoke(&f, "kb.merge.candidate.organize.list", json!({}))
            .await
            .unwrap();
        assert_eq!(page["operations"][0]["operation_id"], args["operation_id"]);
        assert_eq!(page["operations"][0]["status"], "requesting");
        assert!(f.mock.requests.lock().unwrap().is_empty());
        let mut changed = args.clone();
        changed["instructions"] = json!("changed while active");
        assert!(
            invoke(&f, "kb.merge.candidate.organize", changed)
                .await
                .is_err()
        );
        if action == "grant" {
            kb.grants().clear_subject(SUBJECT);
        } else {
            f.runtime.stop(f.session, StopMode::Boundary).await.unwrap();
        }
        gate.release.notify_one();
        f.runtime.drain(Duration::from_secs(4)).await;
        ok(&kb, "grant.grant", json!({"scopes":["read"]}));
        let done = terminal(&f, &args).await;
        assert!(matches!(
            done["status"].as_str(),
            Some("failed" | "cancelled")
        ));
        assert!(f.mock.requests.lock().unwrap().is_empty());
        let history = events(&f).await;
        let settled = history.iter().find(|e| e.kind == "budget.settled").unwrap();
        assert_eq!(settled.payload["status"], "not_sent");
        assert!(settled.payload["usage"].is_null());
    }
}
