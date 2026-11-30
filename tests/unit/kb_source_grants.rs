use super::*;

fn binding() -> SourceGrantBinding {
    SourceGrantBinding {
        consumer_workspace_id: Uuid::new_v4(),
        source_workspace_id: Uuid::new_v4(),
        source_scope_id: Uuid::new_v4(),
        source_workspace_revision: 1,
    }
}
fn allowed(registry: &SourceGrantRegistry, subject: &str, b: &SourceGrantBinding) -> bool {
    registry.allows(
        subject,
        b.consumer_workspace_id,
        b.source_workspace_id,
        b.source_scope_id,
    )
}
fn code(error: RpcError) -> String {
    error.data.unwrap()["code"].as_str().unwrap().to_owned()
}

#[test]
fn source_grant_registry_separates_client_consumer_source_and_scope() {
    let mut registry = SourceGrantRegistry::default();
    let b = binding();
    assert!(!allowed(&registry, "owner", &b));
    let grant = registry
        .issue(" owner ", b.clone(), Uuid::new_v4())
        .unwrap();
    assert_eq!(grant.target, "workspace_kb");
    assert_eq!(grant.scope, KbGrantScope::Read);
    assert!(allowed(&registry, "owner", &b));
    assert!(!allowed(&registry, "other", &b));
    for field in ["consumer", "source", "scope"] {
        let mut changed = b.clone();
        match field {
            "consumer" => changed.consumer_workspace_id = Uuid::new_v4(),
            "source" => changed.source_workspace_id = Uuid::new_v4(),
            _ => changed.source_scope_id = Uuid::new_v4(),
        };
        assert!(!allowed(&registry, "owner", &changed), "{field}");
    }
    assert!(registry.revoke("other", grant.grant_id).is_none());
    assert!(allowed(&registry, "owner", &b));
}

#[test]
fn source_grant_confirmation_replay_never_resurrects_revoked_authority() {
    let mut registry = SourceGrantRegistry::default();
    let b = binding();
    let operation = Uuid::new_v4();
    let first = registry.issue("owner", b.clone(), operation).unwrap();
    assert_eq!(
        registry
            .issue("owner", b.clone(), operation)
            .unwrap()
            .grant_id,
        first.grant_id
    );
    assert_eq!(
        registry.snapshot("owner")["history"]["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    registry.revoke("owner", first.grant_id).unwrap();
    assert_eq!(
        code(registry.issue("owner", b.clone(), operation).unwrap_err()),
        "kb_source_grant_operation_used"
    );
    let second = registry.issue("owner", b.clone(), Uuid::new_v4()).unwrap();
    assert_ne!(first.grant_id, second.grant_id);
    assert_eq!(
        code(registry.issue("owner", b.clone(), operation).unwrap_err()),
        "kb_source_grant_operation_used"
    );
    assert_eq!(registry.len(), 1);
    assert!(allowed(&registry, "owner", &b));
}

#[test]
fn source_grant_confirmation_binds_identity_and_observed_revision() {
    let mut registry = SourceGrantRegistry::default();
    let b = binding();
    let operation = Uuid::new_v4();
    registry.issue("owner", b.clone(), operation).unwrap();
    for field in ["consumer", "source", "scope", "revision"] {
        let mut changed = b.clone();
        match field {
            "consumer" => changed.consumer_workspace_id = Uuid::new_v4(),
            "source" => changed.source_workspace_id = Uuid::new_v4(),
            "scope" => changed.source_scope_id = Uuid::new_v4(),
            _ => changed.source_workspace_revision += 1,
        };
        assert_eq!(
            code(registry.issue("owner", changed, operation).unwrap_err()),
            "kb_source_grant_operation_conflict"
        );
    }
    assert_eq!(registry.len(), 1);
}

#[test]
fn source_grant_registry_bounds_active_sources_confirmations_and_history() {
    let mut registry = SourceGrantRegistry::default();
    for _ in 0..SOURCE_ACTIVE_LIMIT {
        registry.issue("owner", binding(), Uuid::new_v4()).unwrap();
    }
    assert_eq!(registry.len(), SOURCE_ACTIVE_LIMIT);
    assert_eq!(
        code(
            registry
                .issue("owner", binding(), Uuid::new_v4())
                .unwrap_err()
        ),
        "kb_source_grant_limit"
    );
    let mut registry = SourceGrantRegistry::default();
    let b = binding();
    for _ in 0..SOURCE_OPERATION_LIMIT {
        let grant = registry.issue("owner", b.clone(), Uuid::new_v4()).unwrap();
        registry.revoke("owner", grant.grant_id).unwrap();
    }
    let snapshot = registry.snapshot("owner");
    assert_eq!(
        snapshot["history"]["events"].as_array().unwrap().len(),
        HISTORY_LIMIT
    );
    assert_eq!(snapshot["history"]["truncated"], true);
    assert_eq!(registry.len(), 0);
    assert_eq!(
        code(registry.issue("owner", b, Uuid::new_v4()).unwrap_err()),
        "kb_source_grant_limit"
    );
}

#[test]
fn source_grant_clear_drops_only_closed_clients_authority_and_descriptive_history() {
    let mut registry = SourceGrantRegistry::default();
    let b = binding();
    registry.issue("owner", b.clone(), Uuid::new_v4()).unwrap();
    registry.issue("other", b.clone(), Uuid::new_v4()).unwrap();
    registry.clear_subject("owner");
    assert!(!allowed(&registry, "owner", &b));
    assert!(allowed(&registry, "other", &b));
    assert_eq!(registry.snapshot("owner")["history"]["events"], json!([]));
    assert_eq!(registry.snapshot("owner")["grants"], json!([]));
    registry.clear();
    assert!(!allowed(&registry, "other", &b));
    assert_eq!(registry.len(), 0);
    assert!(!allowed(&SourceGrantRegistry::default(), "owner", &b));
}
