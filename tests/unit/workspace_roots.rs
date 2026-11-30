use super::*;
use crate::history_access::{HistoryAccess, SourcePermission};
use crate::tools::{ToolError, ToolSettings};
use tokio_util::sync::CancellationToken;

fn fixture() -> (tempfile::TempDir, Arc<HistoryAccess>, Uuid, Uuid, Uuid) {
    let temp = tempfile::tempdir().unwrap();
    for name in ["primary", "reference", "private"] {
        std::fs::create_dir(temp.path().join(name)).unwrap();
    }
    let mut primary = ToolHost::new(&temp.path().join("primary"), ToolSettings::default()).unwrap();
    primary.protect(&temp.path().join("private")).unwrap();
    let (sender, _) = tokio::sync::broadcast::channel(256);
    let access = Arc::new(HistoryAccess::new(sender));
    access.install_roots(Arc::new(primary));
    let [client, workspace, consumer] = std::array::from_fn(|_| Uuid::new_v4());
    access
        .load_dependencies(workspace, consumer, BTreeSet::new())
        .unwrap();
    (temp, access, client, workspace, consumer)
}
fn grant(
    access: &HistoryAccess,
    client: Uuid,
    workspace: Uuid,
    consumer: Uuid,
    path: &Path,
) -> RootGrant {
    let prepared = access
        .roots()
        .unwrap()
        .prepare(workspace, path.to_str().unwrap())
        .unwrap();
    access
        .grant_root(
            client,
            workspace,
            consumer,
            prepared,
            access.prepare_generation().unwrap(),
        )
        .unwrap()
}

#[test]
fn frozen_primary_image_authority_follows_workspace_and_session_after_relocation() {
    let (temp, original, _, workspace, consumer) = fixture();
    let (old_source, old_host) = original
        .roots()
        .unwrap()
        .primary_image_host(workspace)
        .unwrap();
    let frozen = [SourcePermission::primary_image(
        old_source.clone(),
        consumer,
    )]
    .into();

    let new_path = temp.path().join("relocated");
    std::fs::rename(old_host.workspace_root(), &new_path).unwrap();
    let (sender, _) = tokio::sync::broadcast::channel(1);
    let relocated = HistoryAccess::new(sender);
    relocated.install_roots(Arc::new(
        ToolHost::new(&new_path, ToolSettings::default()).unwrap(),
    ));
    let (new_source, new_host) = relocated
        .roots()
        .unwrap()
        .primary_image_host(workspace)
        .unwrap();
    assert_ne!(old_source, new_source);

    // Public replay checks exactly the frozen permissions, and subsequent
    // model requests recheck those permissions as loaded dependencies.
    relocated
        .check_root_image_sources(workspace, consumer, &frozen)
        .unwrap();
    relocated
        .load_dependencies(workspace, consumer, frozen.clone())
        .unwrap();
    relocated.check_consumer(workspace, consumer).unwrap();
    assert!(
        relocated
            .check_root_image_sources(workspace, Uuid::new_v4(), &frozen)
            .is_err()
    );
    assert!(
        relocated
            .check_root_image_sources(Uuid::new_v4(), consumer, &frozen)
            .is_err()
    );

    // A stale source/host still cannot read live data. The relocated host can
    // start a new read even while the old frozen image remains a dependency.
    assert!(
        relocated
            .check_primary_image(workspace, consumer, &old_source, &old_host)
            .is_err()
    );
    relocated
        .check_primary_image(workspace, consumer, &new_source, &new_host)
        .unwrap();
}

#[tokio::test]
async fn root_effects_scopes_are_independent_and_rechecked_at_actual_start() {
    let (temp, access, client, workspace, consumer) = fixture();
    let path = temp.path().join("reference");
    for (scope, expected) in [
        (RootScope::Read, 4),
        (RootScope::ReadWrite, 6),
        (RootScope::ReadExecute, 5),
        (RootScope::ReadWriteExecute, 7),
    ] {
        let prepared = access
            .roots()
            .unwrap()
            .prepare_scoped(workspace, path.to_str().unwrap(), scope)
            .unwrap();
        let grant = access
            .grant_root(
                client,
                workspace,
                consumer,
                prepared,
                access.prepare_generation().unwrap(),
            )
            .unwrap();
        let (_, host) = access
            .roots()
            .unwrap()
            .tool_host_for(workspace, consumer, grant.source.root_id, "file.read")
            .unwrap();
        assert_eq!(host.definitions().len(), expected);
        for name in ["job.start", "job.read", "help"] {
            assert!(host.prepare(Uuid::new_v4(), name, json!({})).is_err());
        }
        let write = host.prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"new","content":"content","create_new":true}),
        );
        assert_eq!(write.is_ok(), scope.write());
        if let Ok(prepared) = write {
            access.revoke_root(client, grant.grant_id).unwrap();
            let read = access
                .roots()
                .unwrap()
                .prepare(workspace, path.to_str().unwrap())
                .unwrap();
            let read = access
                .grant_root(
                    client,
                    workspace,
                    consumer,
                    read,
                    access.prepare_generation().unwrap(),
                )
                .unwrap();
            let gate = access.clone();
            let source = grant.source.clone();
            let outcome = host
                .execute(
                    prepared,
                    CancellationToken::new(),
                    Box::new(move || {
                        gate.admit_root_operation(workspace, consumer, &source, "file.write")
                            .map(|_| ())
                            .map_err(|_| ToolError::new("scope_revoked", false))
                    }),
                )
                .await;
            assert_eq!(outcome.effect, "none");
            assert!(!path.join("new").exists());
            access.revoke_root(client, read.grant_id).unwrap();
        } else {
            access.revoke_root(client, grant.grant_id).unwrap();
        }
    }
    for scopes in [
        vec![],
        vec!["write"],
        vec!["execute"],
        vec!["read", "read"],
        vec!["read", "job.start"],
    ] {
        assert!(
            RootScope::parse(&scopes.iter().map(|s| s.to_string()).collect::<Vec<_>>()).is_err()
        );
    }
}

#[test]
fn root_effects_instruction_loading_uses_only_the_authorized_capability() {
    let (temp, access, client, workspace, consumer) = fixture();
    let path = temp.path().join("reference");
    std::fs::write(path.join("AGENTS.md"), "root rules").unwrap();
    std::fs::create_dir(path.join("nested")).unwrap();
    std::fs::write(path.join("nested/AGENTS.md"), "nested rules").unwrap();
    let prepared = access
        .roots()
        .unwrap()
        .prepare_scoped(workspace, path.to_str().unwrap(), RootScope::ReadWrite)
        .unwrap();
    let grant = access
        .grant_root(
            client,
            workspace,
            consumer,
            prepared,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let (_, host) = access
        .roots()
        .unwrap()
        .tool_host_for(workspace, consumer, grant.source.root_id, "instructions")
        .unwrap();
    let load = host.root_instructions(&["nested".into()].into()).unwrap();
    assert!(load.snapshot().valid);
    assert!(load.prompt_suffix().contains("nested rules"));
    std::fs::remove_file(path.join("nested/AGENTS.md")).unwrap();
    std::os::unix::fs::symlink(
        temp.path().join("private/secret"),
        path.join("nested/AGENTS.md"),
    )
    .unwrap();
    assert!(
        !host
            .root_instructions(&["nested".into()].into())
            .unwrap()
            .snapshot()
            .valid
    );
    assert!(host.root_instructions(&[".git".into()].into()).is_err());
    let moved = temp.path().join("relocated");
    std::fs::rename(&path, &moved).unwrap();
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("AGENTS.md"), "replacement rules must not be read").unwrap();
    assert!(host.root_instructions(&BTreeSet::new()).is_err());
}

#[tokio::test]
async fn root_effects_regrant_does_not_revive_a_prepared_directory_handle() {
    let (temp, access, client, workspace, consumer) = fixture();
    let path = temp.path().join("reference");
    let prepared = access
        .roots()
        .unwrap()
        .prepare_scoped(workspace, path.to_str().unwrap(), RootScope::ReadWrite)
        .unwrap();
    let first = access
        .grant_root(
            client,
            workspace,
            consumer,
            prepared,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    let (_, host) = access
        .roots()
        .unwrap()
        .tool_host_for(workspace, consumer, first.source.root_id, "file.write")
        .unwrap();
    let plan = host
        .prepare(
            Uuid::new_v4(),
            "file.write",
            json!({"path":"must-not-exist","content":"stale","create_new":true}),
        )
        .unwrap();
    access.revoke_root(client, first.grant_id).unwrap();
    let prepared = access
        .roots()
        .unwrap()
        .prepare_scoped(workspace, path.to_str().unwrap(), RootScope::ReadWrite)
        .unwrap();
    let second = access
        .grant_root(
            client,
            workspace,
            consumer,
            prepared,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    assert_eq!(first.source, second.source);
    assert_ne!(first.grant_id, second.grant_id);
    let bound = host.clone();
    let registry = access.clone();
    let source = first.source;
    let outcome = host
        .execute(
            plan,
            CancellationToken::new(),
            Box::new(move || {
                registry
                    .admit_bound_root_operation(workspace, consumer, &source, "file.write", &bound)
                    .map(|_| ())
                    .map_err(|_| ToolError::new("stale_root_handle", false))
            }),
        )
        .await;
    assert_eq!(outcome.effect, "none");
    assert!(!path.join("must-not-exist").exists());
    let (_, current) = access
        .roots()
        .unwrap()
        .tool_host_for(workspace, consumer, second.source.root_id, "file.write")
        .unwrap();
    access
        .admit_bound_root_operation(workspace, consumer, &second.source, "file.write", &current)
        .unwrap();
}

#[test]
fn root_effects_frozen_instruction_validation_rejects_forgery_and_combined_budget_overflow() {
    let (temp, access, client, workspace, consumer) = fixture();
    let mut entries = Vec::new();
    for index in 0..3 {
        let path = temp.path().join(format!("rules-{index}"));
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("AGENTS.md"), "x".repeat(16384)).unwrap();
        let prepared = access
            .roots()
            .unwrap()
            .prepare_scoped(workspace, path.to_str().unwrap(), RootScope::ReadWrite)
            .unwrap();
        let grant = access
            .grant_root(
                client,
                workspace,
                consumer,
                prepared,
                access.prepare_generation().unwrap(),
            )
            .unwrap();
        let (_, host) = access
            .roots()
            .unwrap()
            .tool_host_for(workspace, consumer, grant.source.root_id, "instructions")
            .unwrap();
        let loaded = host.root_instructions(&BTreeSet::new()).unwrap();
        let mut metadata = loaded.snapshot_json();
        metadata["scope_dirs"] = json!([]);
        entries.push(crate::root_instructions::Entry {
            source: grant.source,
            instructions: metadata,
            rendered: loaded.prompt_suffix().into(),
        });
    }
    entries.sort_by(|a, b| a.source.cmp(&b.source));
    let mut frozen = crate::root_instructions::Frozen {
        version: 1,
        workspace_id: workspace,
        roots: entries[..2].to_vec(),
    };
    frozen.validate().unwrap();
    for index in 0..5 {
        let mut bad = frozen.clone();
        match index {
            0 => bad.workspace_id = Uuid::new_v4(),
            1 => bad.roots[0].source.root_id = Uuid::new_v4(),
            2 => bad.roots[0].rendered.push('!'),
            3 => bad.roots[0].instructions["authority"] = json!("all_roots"),
            _ => bad.roots.reverse(),
        }
        assert!(bad.validate().is_err(), "forgery {index}");
    }
    frozen.roots = entries;
    assert!(frozen.validate().is_err());
}

#[tokio::test]
async fn workspace_roots_confine_reads_and_deny_writes_commands_links_and_protected_paths() {
    let (temp, access, client, workspace, consumer) = fixture();
    let root = temp.path().join("reference");
    std::fs::write(root.join("evidence.txt"), "attached evidence").unwrap();
    std::fs::write(temp.path().join("private/secret"), "private-secret").unwrap();
    std::os::unix::fs::symlink(temp.path().join("private/secret"), root.join("escape")).unwrap();
    std::fs::hard_link(temp.path().join("private/secret"), root.join("hardlink")).unwrap();
    let granted = grant(&access, client, workspace, consumer, &root);
    let (_, tools) = access
        .roots()
        .unwrap()
        .tool_host(workspace, consumer, granted.source.root_id)
        .unwrap();
    for name in [
        "file.write",
        "file.edit",
        "command.execute",
        "job.start",
        "job.read",
        "help",
    ] {
        assert_eq!(
            tools
                .prepare(Uuid::new_v4(), name, json!({}))
                .err()
                .unwrap()
                .code,
            "attached_root_read_only"
        );
    }
    for path in ["../private/secret", "/etc/passwd", "escape", "hardlink"] {
        assert!(
            tools
                .prepare(Uuid::new_v4(), "file.read", json!({"path":path}))
                .is_err(),
            "{path}"
        );
    }
    for path in [
        temp.path().to_path_buf(),
        temp.path().join("private"),
        temp.path().join("primary"),
        Path::new("/").into(),
    ] {
        assert!(
            access
                .roots()
                .unwrap()
                .prepare(workspace, path.to_str().unwrap())
                .is_err()
        );
    }
    let prepared = tools
        .prepare(Uuid::new_v4(), "file.read", json!({"path":"evidence.txt"}))
        .unwrap();
    let outcome = tools
        .execute(prepared, CancellationToken::new(), Box::new(|| Ok(())))
        .await;
    assert_eq!(outcome.status, "completed");
    assert!(outcome.result.to_string().contains("attached evidence"));
    assert_eq!(
        std::fs::read(root.join("evidence.txt")).unwrap(),
        b"attached evidence"
    );
    assert_eq!(
        access.roots().unwrap().definitions(RootScope::Read).len(),
        4
    );
    assert_eq!(
        granted.source,
        grant(&access, client, workspace, consumer, &root).source
    );
}

#[test]
fn workspace_roots_revoke_fence_cleanup_and_regrant_preserve_consumed_dependencies() {
    let (temp, access, client, workspace, consumer) = fixture();
    let path = temp.path().join("reference");
    let first = grant(&access, client, workspace, consumer, &path);
    let permissions = [SourcePermission::Root(first.source.clone())].into();
    access
        .admit_sources(workspace, consumer, &permissions)
        .unwrap();
    assert!(access.has_dependencies(consumer));
    assert!(access.revoke_root(Uuid::new_v4(), first.grant_id).is_err());
    access.revoke_root(client, first.grant_id).unwrap();
    assert!(access.check_consumer(workspace, consumer).is_err());
    let other = Uuid::new_v4();
    access
        .grant(
            client,
            workspace,
            consumer,
            other,
            access.prepare_generation().unwrap(),
        )
        .unwrap();
    // The actual read must recheck all previous context, even if its caller
    // checked that context before a concurrent revoke became visible.
    assert!(
        access
            .admit_sources(
                workspace,
                consumer,
                &[SourcePermission::history(other)].into()
            )
            .is_err()
    );
    let next = grant(&access, client, workspace, consumer, &path);
    assert_eq!(next.source, first.source);
    assert_ne!(next.grant_id, first.grant_id);
    access.check_consumer(workspace, consumer).unwrap();
    let generation = access.prepare_generation().unwrap();
    let prepared = access
        .roots()
        .unwrap()
        .prepare(workspace, path.to_str().unwrap())
        .unwrap();
    let mut fence = access.fence(consumer).unwrap();
    assert!(!access.roots_available(consumer));
    assert!(
        access
            .grant_root(client, workspace, consumer, prepared, generation)
            .is_err()
    );
    fence.commit().unwrap();
    drop(fence);
    assert!(access.check_consumer(workspace, consumer).is_err());
    assert_eq!(
        access.roots().unwrap().snapshot(client).unwrap()["history"]["events"][0]["actor"],
        "core:session_lifecycle"
    );
    grant(&access, client, workspace, consumer, &path);
    access.clear_client(client);
    assert!(access.check_consumer(workspace, consumer).is_err());
    assert_eq!(
        access.roots().unwrap().snapshot(client).unwrap()["history"]["events"],
        json!([])
    );
}

#[tokio::test]
async fn workspace_roots_recheck_prepared_reads_but_allow_already_admitted_read_to_finish() {
    let (temp, access, client, workspace, consumer) = fixture();
    let path = temp.path().join("reference");
    std::fs::write(path.join("evidence"), "read-once-root").unwrap();
    let first = grant(&access, client, workspace, consumer, &path);
    let (_, tools) = access
        .roots()
        .unwrap()
        .tool_host(workspace, consumer, first.source.root_id)
        .unwrap();
    let prepared = tools
        .prepare(Uuid::new_v4(), "file.read", json!({"path":"evidence"}))
        .unwrap();
    access.revoke_root(client, first.grant_id).unwrap();
    let owner = access.clone();
    let source = first.source.clone();
    let result = tools
        .execute(
            prepared,
            CancellationToken::new(),
            Box::new(move || {
                owner
                    .admit_sources(
                        workspace,
                        consumer,
                        &[SourcePermission::Root(source)].into(),
                    )
                    .map(|_| ())
                    .map_err(|_| ToolError::new("root_revoked", false))
            }),
        )
        .await;
    assert_ne!(result.status, "completed");
    assert!(!result.result.to_string().contains("read-once-root"));
    let next = grant(&access, client, workspace, consumer, &path);
    let owner = access.clone();
    let prepared = tools
        .prepare(Uuid::new_v4(), "file.read", json!({"path":"evidence"}))
        .unwrap();
    let result = tools
        .execute(
            prepared,
            CancellationToken::new(),
            Box::new(move || {
                owner
                    .admit_sources(
                        workspace,
                        consumer,
                        &[SourcePermission::Root(next.source)].into(),
                    )
                    .unwrap();
                owner.revoke_root(client, next.grant_id).unwrap();
                Ok(())
            }),
        )
        .await;
    assert_eq!(result.status, "completed");
    assert!(result.result.to_string().contains("read-once-root"));
    assert!(access.check_consumer(workspace, consumer).is_err());
}

#[test]
fn workspace_roots_bound_live_roots_and_composite_permissions() {
    let (temp, access, client, workspace, consumer) = fixture();
    let first = grant(
        &access,
        client,
        workspace,
        consumer,
        &temp.path().join("reference"),
    );
    std::fs::create_dir(temp.path().join("reference/nested")).unwrap();
    let nested = access
        .roots()
        .unwrap()
        .prepare(
            workspace,
            temp.path().join("reference/nested").to_str().unwrap(),
        )
        .unwrap();
    assert!(
        access
            .grant_root(
                client,
                workspace,
                consumer,
                nested,
                access.prepare_generation().unwrap()
            )
            .is_err()
    );
    for i in 1..8 {
        let path = temp.path().join(format!("root-{i}"));
        std::fs::create_dir(&path).unwrap();
        grant(&access, client, workspace, consumer, &path);
    }
    let extra = temp.path().join("extra");
    std::fs::create_dir(&extra).unwrap();
    let prepared = access
        .roots()
        .unwrap()
        .prepare(workspace, extra.to_str().unwrap())
        .unwrap();
    assert!(
        access
            .grant_root(
                client,
                workspace,
                consumer,
                prepared,
                access.prepare_generation().unwrap()
            )
            .is_err()
    );
    for _ in 0..24 {
        access
            .grant(
                Uuid::new_v4(),
                workspace,
                consumer,
                Uuid::new_v4(),
                access.prepare_generation().unwrap(),
            )
            .unwrap();
    }
    assert!(
        access
            .grant(
                Uuid::new_v4(),
                workspace,
                consumer,
                Uuid::new_v4(),
                access.prepare_generation().unwrap()
            )
            .is_err()
    );
    access
        .admit_sources(
            workspace,
            consumer,
            &[SourcePermission::Root(first.source)].into(),
        )
        .unwrap();
    access.revoke_root(client, first.grant_id).unwrap();
    let prepared = access
        .roots()
        .unwrap()
        .prepare(workspace, extra.to_str().unwrap())
        .unwrap();
    assert!(
        access
            .grant_root(
                client,
                workspace,
                consumer,
                prepared,
                access.prepare_generation().unwrap()
            )
            .is_err()
    );
}

#[test]
fn root_document_permissions_recheck_typed_dependencies_and_exact_host() {
    let (temp, access, client, workspace, consumer) = fixture();
    let path = temp.path().join("reference");
    let plain = grant(&access, client, workspace, consumer, &path);
    let roots = access.roots().unwrap();
    let doc = || {
        access
            .grant_root(
                client,
                workspace,
                consumer,
                roots
                    .prepare_scoped_with_document_read(
                        workspace,
                        path.to_str().unwrap(),
                        RootScope::Read,
                        true,
                    )
                    .unwrap(),
                access.prepare_generation().unwrap(),
            )
            .unwrap()
    };
    let bound = || {
        roots.tool_host_for(
            workspace,
            consumer,
            plain.source.root_id,
            DOCUMENT_READ_TOOL,
        )
    };
    assert!(bound().is_err());
    let (_, plain_host) = roots
        .tool_host(workspace, consumer, plain.source.root_id)
        .unwrap();
    assert!(
        access
            .check_bound_root_document(workspace, consumer, &plain.source, &plain_host)
            .is_err()
    );

    let first = doc();
    assert_eq!(doc().grant_id, first.grant_id);
    assert_ne!(first.grant_id, plain.grant_id);
    let (source, host) = bound().unwrap();
    assert_eq!(source, plain.source);
    assert!(!Arc::ptr_eq(&plain_host, &host));
    access
        .check_bound_root_document(workspace, consumer, &source, &host)
        .unwrap();
    assert!(!access.has_dependencies(consumer));

    access
        .admit_sources(
            workspace,
            consumer,
            &[SourcePermission::Root(source.clone())].into(),
        )
        .unwrap();
    let cancel = CancellationToken::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let admitted = access
        .admit_bound_root_document(workspace, consumer, &source, &host, &cancel, deadline)
        .unwrap();
    assert_eq!(admitted.grant_id, first.grant_id);
    assert_eq!(
        admitted.source,
        SourcePermission::root_document(source.clone())
    );
    // The document grant can also satisfy the ordinary dependency, without
    // merging it with the stricter document permission.
    access.revoke_root(client, plain.grant_id).unwrap();
    access.check_consumer(workspace, consumer).unwrap();
    let replacement_plain = grant(&access, client, workspace, consumer, &path);
    access.revoke_root(client, first.grant_id).unwrap();
    assert!(access.check_consumer(workspace, consumer).is_err());
    assert!(
        access
            .admit_bound_root_operation(
                workspace,
                consumer,
                &source,
                "file.read",
                &roots
                    .tool_host(workspace, consumer, source.root_id)
                    .unwrap()
                    .1
            )
            .is_err()
    );

    let next = doc();
    let (_, current_host) = bound().unwrap();
    assert_ne!(next.grant_id, first.grant_id);
    assert_eq!(next.source, replacement_plain.source);
    assert!(
        access
            .check_bound_root_document(workspace, consumer, &source, &host)
            .is_err()
    );
    assert!(
        access
            .admit_bound_root_document(workspace, consumer, &source, &host, &cancel, deadline)
            .is_err()
    );
    access
        .check_bound_root_document(workspace, consumer, &source, &current_host)
        .unwrap();
    access.check_consumer(workspace, consumer).unwrap();
}

#[tokio::test]
async fn root_image_grant_is_independent_and_stale_hosts_cannot_read() {
    use crate::tools::{CheckRootImage, RootImageExecution, RootImageSourceGate};

    let (temp, access, client, workspace, consumer) = fixture();
    let path = temp.path().join("reference");
    let original = b"original image source bytes";
    std::fs::write(path.join("example.png"), original).unwrap();
    let plain = grant(&access, client, workspace, consumer, &path);
    let roots = access.roots().unwrap();
    let issue = |document_read, image_read| {
        let prepared = roots
            .prepare_scoped_with_reads(
                workspace,
                path.to_str().unwrap(),
                RootScope::Read,
                document_read,
                image_read,
            )
            .unwrap();
        access
            .grant_root(
                client,
                workspace,
                consumer,
                prepared,
                access.prepare_generation().unwrap(),
            )
            .unwrap()
    };
    let doc = issue(true, false);
    let bind =
        |session| roots.tool_host_for(workspace, session, plain.source.root_id, IMAGE_READ_TOOL);
    assert!(!roots.image_available(consumer));
    assert!(bind(consumer).is_err());
    assert_ne!(doc.grant_id, plain.grant_id);
    let first = issue(false, true);
    assert_eq!(issue(false, true).grant_id, first.grant_id);
    assert_ne!(first.grant_id, doc.grant_id);
    assert!(!first.document_read && first.image_read);
    assert!(roots.image_available(consumer));
    assert!(bind(Uuid::new_v4()).is_err());
    let (source, host) = bind(consumer).unwrap();
    let required: BTreeSet<_> = [SourcePermission::root_image(source.clone())].into();
    let record = serde_json::to_value(required.iter().next().unwrap()).unwrap();
    assert_eq!(record, json!({"root":source,"access":"image_read"}));
    access
        .check_root_image_sources(workspace, consumer, &required)
        .unwrap();
    assert!(!access.has_dependencies(consumer));

    let make_check = |host: Arc<ToolHost>| -> CheckRootImage {
        let access = access.clone();
        let source = source.clone();
        Arc::new(move || {
            access
                .check_bound_root_image(workspace, consumer, &source, &host)
                .map_err(|_| ToolError::new("root_image_grant_required", false))
        })
    };
    let gate = crate::workspace_gate::WorkspaceGate::new(false);
    let cancel = CancellationToken::new();
    let check = make_check(host.clone());
    let prepare = |name| {
        host.prepare_root_image_read(
            Uuid::new_v4(),
            source.root_id,
            json!({"path":name}),
            RootImageSourceGate {
                cancel: &cancel,
                check: &check,
                not_after: std::time::Instant::now() + std::time::Duration::from_secs(2),
            },
        )
    };
    let prepared = prepare("example.png").unwrap();
    let bytes = host
        .execute_root_image_read(
            prepared,
            RootImageExecution {
                cancel: cancel.clone(),
                start: Box::new(|| Ok(())),
                check: check.clone(),
                run_not_after: std::time::Instant::now() + std::time::Duration::from_secs(2),
                workspace: Arc::new(gate.execute().unwrap()),
            },
        )
        .await
        .unwrap();
    assert_eq!(bytes, original);
    assert!(!access.has_dependencies(consumer));
    let stale = prepare("example.png").unwrap();

    access.revoke_root(client, first.grant_id).unwrap();
    assert!(
        access
            .check_root_image_sources(workspace, consumer, &required)
            .is_err()
    );
    let replacement = issue(false, true);
    assert_ne!(replacement.grant_id, first.grant_id);
    access
        .check_root_image_sources(workspace, consumer, &required)
        .unwrap();
    assert_eq!(
        prepare("missing.png").unwrap_err().code,
        "root_image_grant_required"
    );
    assert_eq!(
        host.execute_root_image_read(
            stale,
            RootImageExecution {
                cancel: cancel.clone(),
                start: Box::new(|| panic!("stale grant consumed the start permit")),
                check: check.clone(),
                run_not_after: std::time::Instant::now() + std::time::Duration::from_secs(2),
                workspace: Arc::new(gate.execute().unwrap()),
            }
        )
        .await
        .unwrap_err()
        .code,
        "root_image_grant_required"
    );
    assert!(!access.has_dependencies(consumer));
    let (_, current_host) = bind(consumer).unwrap();
    let admitted = access
        .admit_bound_root_image(
            workspace,
            consumer,
            &source,
            &current_host,
            &cancel,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        )
        .unwrap();
    assert_eq!(admitted.grant_id, replacement.grant_id);
    assert_eq!(
        admitted.source,
        SourcePermission::root_image(source.clone())
    );
    let current_check = make_check(current_host.clone());
    let prepared = current_host
        .prepare_root_image_read(
            Uuid::new_v4(),
            source.root_id,
            json!({"path":"example.png"}),
            RootImageSourceGate {
                cancel: &cancel,
                check: &current_check,
                not_after: std::time::Instant::now() + std::time::Duration::from_secs(2),
            },
        )
        .unwrap();
    let revoke_access = access.clone();
    let revoke_id = replacement.grant_id;
    assert_eq!(
        current_host
            .execute_root_image_read(
                prepared,
                RootImageExecution {
                    cancel: cancel.clone(),
                    start: Box::new(move || {
                        revoke_access.revoke_root(client, revoke_id).unwrap();
                        Ok(())
                    }),
                    check: current_check,
                    run_not_after: std::time::Instant::now() + std::time::Duration::from_secs(2),
                    workspace: Arc::new(gate.execute().unwrap()),
                }
            )
            .await
            .unwrap_err()
            .code,
        "root_image_grant_required"
    );
    assert!(access.check_consumer(workspace, consumer).is_err());
    assert_eq!(std::fs::read(path.join("example.png")).unwrap(), original);
}
