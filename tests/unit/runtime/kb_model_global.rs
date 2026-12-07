use super::*;
use crate::history_access::{GlobalKbSource, HistoryAccess};

#[path = "kb_model_global_write.rs"]
mod write_tests;

async fn global_authority(f: &Fixture) -> (Arc<HistoryAccess>, Uuid, GlobalKbSource) {
    let access = Arc::new(HistoryAccess::default());
    f.runtime.install_history_access(access.clone());
    let session = f.session;
    let (workspace, source) = f
        .runtime
        .db(move |store| {
            Ok((
                store.get_session(session)?.workspace_id,
                GlobalKbSource {
                    global_scope_id: store.kb_scope_id(crate::kb::KbScope::Global)?,
                },
            ))
        })
        .await
        .unwrap();
    (access, workspace, source)
}

async fn global_item(kb: &Arc<crate::kb::KbService>) -> Value {
    kb_handle(kb, "grant.grant", json!({"scopes":["read","write"]})).await;
    let category = kb_handle(
        kb,
        "kb.category.create",
        json!({"scope":"global","name":"Global category"}),
    )
    .await;
    kb_handle(kb, "kb.item.create", json!({"scope":"global","category_id":category["category"]["id"],
        "title":"GRANTED_GLOBAL_SECRET","body":"global evidence","process":"source","structure":"parts","relation_summary":"related","status":"active"})).await["item"]["id"].clone()
}

#[tokio::test]
async fn global_kb_runtime_defaults_to_read_and_keeps_members_isolated() {
    let f = fixture(Vec::new(), kb_registry_settings()).await;
    install_kb(&f);
    global_authority(&f).await;
    let (run, step) = admission_owner(&f).await;
    assert!(step.kb_global_read);
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    assert!(
        crate::runtime::kb_tools::global::WRITE_NAMES
            .iter()
            .all(|name| prefix
                .registry
                .iter()
                .all(|tool| tool["function"]["name"] != *name))
    );
    assert!(prefix.system.contains("workspace first: kb_search"));
    // A new V2 session shows only the business arguments for an ordinary tool.
    let global_search_example = r#"kb_global_search with {"query":"build command","limit":10}"#;
    assert!(prefix.system.contains(global_search_example));
    assert!(
        !prefix
            .system
            .contains(r#""description":"Find global build guidance""#)
    );
    assert!(
        prefix
            .system
            .contains("use target_item_id and base_revision from a same-scope read")
    );
    assert!(!prefix.system.contains("kb_global_proposal_"));
    for name in crate::runtime::kb_tools::global::NAMES {
        assert!(
            prefix
                .registry
                .iter()
                .any(|d| d["function"]["name"] == name)
        );
        assert!(help_enum(&prefix.registry).0.contains(&name.to_string()));
        assert!(!f.runtime.team_read_only_tool_allowed(name));
        assert!(
            crate::runtime::kb_tools::member_definitions()
                .iter()
                .all(|d| d["function"]["name"] != name)
        );
        assert_eq!(core_tool_name(wire_tool_name(name)), name);
    }
    let help = kb_slot(
        "help",
        json!({"names":["kb_global_search","kb_global_item_get","kb_global_category_list"]}),
    );
    f.runtime.call(f.session, run, &step, &help).await.unwrap();
    let (_, result) = kb_result(&events(&f).await, help.call_id);
    assert_eq!(result["result"]["tools"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn global_kb_runtime_loopback_without_read_grant_preserves_provenance_and_replay() {
    let f = fixture(Vec::new(), kb_registry_settings()).await;
    let kb = install_kb(&f);
    let id = global_item(&kb).await;
    global_authority(&f).await;
    *f.mock.replies.lock().unwrap() = vec![
        calls(&[
            ("search", "kb.global.search", json!({})),
            ("read", "kb.global.item.get", json!({"id":id})),
            ("categories", "kb.global.category.list", json!({})),
        ]),
        text("Read shared global evidence"),
    ]
    .into();
    submit(&f).await;
    done(&f).await;
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let history = events(&f).await;
    assert_eq!(
        history
            .iter()
            .filter(|e| e.kind == "audit.note"
                && e.payload["action"] == crate::history_access::AUDIT_ACTION)
            .count(),
        3
    );
    for event in history
        .iter()
        .filter(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main")
    {
        assert_eq!(
            event.payload["tool_name_mapping"]["kb_global_search"],
            "kb.global.search"
        );
        assert!(
            event.payload["tool_name_mapping"]
                .get("kb_global_proposal_create_new")
                .is_none()
        );
        assert_eq!(event.payload["tool_name_mapping"]["web_read"], "web.read");
    }
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let bundle = crate::bundle::build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&bundle.bytes).unwrap()["verified"],
        true
    );
}
