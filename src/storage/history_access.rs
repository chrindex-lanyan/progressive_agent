//! Verified consumed-source provenance and explicitly persisted session grants.
use super::*;
use crate::history_access::managed_text::{self, ManagedTextSource};
use crate::history_access::{
    FrozenHistoryGrants, HistoryAccess, HistoryGrant, ReadTarget, SourcePermission,
    WorkspaceTextSource,
};
use std::collections::BTreeSet;

/// Created only by the canonical worker after verifying the live source.
pub(crate) struct WorkspaceTextWitness(WorkspaceTextSource);

impl WorkspaceTextWitness {
    pub(crate) fn source(self) -> WorkspaceTextSource {
        self.0
    }
}

pub(crate) const SESSION_HISTORY_GRANTS_SCHEMA: &str = "
    CREATE TABLE session_history_grants (
        grant_id TEXT PRIMARY KEY NOT NULL,
        workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
        consumer_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        source_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        created_by TEXT NOT NULL,
        created_at TEXT NOT NULL,
        CHECK (consumer_id <> source_id),
        UNIQUE (workspace_id, consumer_id, source_id)
    );
    CREATE INDEX session_history_grants_consumer ON session_history_grants(consumer_id);
    CREATE INDEX session_history_grants_source ON session_history_grants(source_id);
    CREATE TRIGGER session_history_grants_session_retired AFTER UPDATE OF lifecycle ON session_metadata
        WHEN NEW.lifecycle <> 'active' BEGIN
        DELETE FROM session_history_grants WHERE consumer_id=NEW.session_id OR source_id=NEW.session_id;
    END;
    CREATE TRIGGER session_history_grants_workspace_retired AFTER UPDATE OF lifecycle ON workspaces
        WHEN NEW.lifecycle <> 'active' BEGIN
        DELETE FROM session_history_grants WHERE workspace_id=NEW.id;
    END;";

impl Storage {
    pub(crate) fn session_history_grants(
        &self,
        limit: usize,
    ) -> std::result::Result<Vec<HistoryGrant>, RpcError> {
        let mut stmt = self
            .db
            .prepare(
                "SELECT grant_id,workspace_id,consumer_id,source_id,created_by,created_at
            FROM session_history_grants WHERE workspace_id=?1 ORDER BY grant_id LIMIT ?2",
            )
            .map_err(storage_error)?;
        let grants = stmt
            .query_map(
                params![self.workspace_id.to_string(), limit as i64 + 1],
                |r| {
                    Ok(HistoryGrant {
                        selected: None,
                        target: ReadTarget::SessionHistory,
                        grant_id: uuid_column(r, 0)?,
                        workspace_id: uuid_column(r, 1)?,
                        consumer_session_id: uuid_column(r, 2)?,
                        source_session_id: uuid_column(r, 3)?,
                        created_by: uuid_column(r, 4)?,
                        created_at: r.get(5)?,
                        source_workspace_id: None,
                        read_operation_id: None,
                        lifetime: Some("session"),
                    })
                },
            )
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        if grants.len() > limit {
            return Err(storage_error("session history grant limit exceeded"));
        }
        for grant in &grants {
            self.require_workspace_active()?;
            self.validate_history_grant_source(grant.consumer_session_id, self.workspace_id)?;
            self.validate_history_grant_source(grant.source_session_id, self.workspace_id)?;
        }
        Ok(grants)
    }

    pub(crate) fn insert_session_history_grant(
        &self,
        grant: &HistoryGrant,
    ) -> std::result::Result<(), RpcError> {
        if grant.workspace_id != self.workspace_id {
            return Err(RpcError::invalid_params(
                "session history grant requires the current workspace",
            ));
        }
        self.require_workspace_active()?;
        self.validate_history_grant_source(grant.consumer_session_id, grant.workspace_id)?;
        self.validate_history_grant_source(grant.source_session_id, grant.workspace_id)?;
        self.db.execute("INSERT INTO session_history_grants(grant_id,workspace_id,consumer_id,source_id,created_by,created_at)
            VALUES (?1,?2,?3,?4,?5,?6)",params![grant.grant_id.to_string(),grant.workspace_id.to_string(),
                grant.consumer_session_id.to_string(),grant.source_session_id.to_string(),grant.created_by.to_string(),grant.created_at]).map_err(storage_error)?;
        Ok(())
    }

    pub(crate) fn delete_session_history_grant(
        &self,
        id: Uuid,
    ) -> std::result::Result<bool, RpcError> {
        self.db
            .execute(
                "DELETE FROM session_history_grants WHERE workspace_id=?1 AND grant_id=?2",
                params![self.workspace_id.to_string(), id.to_string()],
            )
            .map(|count| count == 1)
            .map_err(storage_error)
    }
}

fn valid_cross_authorizations(
    audit: &crate::history_access::AccessAudit,
    permissions: &[SourcePermission],
) -> bool {
    if audit.version < 4 || matches!(audit.version, 7 | 8) {
        return audit.cross_read_authorizations.is_none();
    }
    let Some(authorizations) = &audit.cross_read_authorizations else {
        return false;
    };
    let content = matches!(
        audit.method.as_str(),
        "history.search" | "history.event.get" | "history.artifact.list" | "history.artifact.get"
    );
    let expected: BTreeSet<_> = permissions
        .iter()
        .filter_map(|p| match p {
            SourcePermission::Session(source)
                if content && source.source_workspace_id.is_some() =>
            {
                Some(source.clone())
            }
            _ => None,
        })
        .collect();
    let actual: BTreeSet<_> = authorizations.iter().map(|a| a.source.clone()).collect();
    actual == expected
        && authorizations.len() == expected.len()
        && authorizations.iter().all(|a| {
            !a.operation_id.is_nil()
                && !a.grant_id.is_nil()
                && audit.grant_ids.contains(&a.grant_id)
        })
        && authorizations
            .iter()
            .map(|a| a.grant_id)
            .collect::<BTreeSet<_>>()
            .len()
            == authorizations.len()
}

impl Storage {
    pub(crate) fn validate_history_grant_source(
        &self,
        source: Uuid,
        workspace: Uuid,
    ) -> std::result::Result<(), RpcError> {
        self.require_active_in_workspace(source, workspace)
    }

    /// Load verified provenance and restore any live, grant-free text scope.
    /// The caller holds the canonical Storage worker's lock.
    pub(crate) fn ensure_history_access_dependencies(
        &self,
        access: &HistoryAccess,
        consumer: Uuid,
    ) -> std::result::Result<Uuid, RpcError> {
        let workspace = self.get_session(consumer)?.workspace_id;
        if !access.dependencies_loaded(consumer) {
            access.load_dependencies(workspace, consumer, self.history_dependencies(consumer)?)?;
        }
        for source in access.unconfirmed_workspace_text_sources(consumer)? {
            self.confirm_workspace_text_source(access, source)?;
        }
        Ok(workspace)
    }

    fn confirm_workspace_text_source(
        &self,
        access: &HistoryAccess,
        source: WorkspaceTextSource,
    ) -> std::result::Result<(), RpcError> {
        let unavailable = || RpcError::new(CONFLICT, "workspace text source unavailable");
        if source.workspace_id != self.workspace_id {
            return Err(unavailable());
        }
        let session = source.workspace_text_session_id;
        self.require_active(session)?;
        if !self
            .operation_for_session(session)
            .map_err(storage_error)?
            .is_some_and(|creation| {
                creation.workspace_id == self.workspace_id && creation.state == "completed"
            })
        {
            return Err(unavailable());
        }
        access.confirm_workspace_text_source(WorkspaceTextWitness(source))
    }

    pub(crate) fn history_dependencies(
        &self,
        consumer: Uuid,
    ) -> std::result::Result<BTreeSet<SourcePermission>, RpcError> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        self.history_dependencies_controlled(consumer, &|| {
            if std::time::Instant::now() >= deadline {
                Err(RpcError::new(
                    CONFLICT,
                    "session history provenance deadline",
                ))
            } else {
                Ok(())
            }
        })
    }

    pub(super) fn history_dependencies_controlled(
        &self,
        consumer: Uuid,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<BTreeSet<SourcePermission>, RpcError> {
        self.history_dependencies_in_workspace_controlled(consumer, self.workspace_id, check)
    }

    fn history_dependencies_in_workspace_controlled(
        &self,
        consumer: Uuid,
        workspace: Uuid,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<BTreeSet<SourcePermission>, RpcError> {
        Ok(self
            .history_access_records(consumer, workspace, check)?
            .into_iter()
            .flat_map(|audit| {
                audit.source_permissions.unwrap_or_else(|| {
                    audit
                        .source_session_ids
                        .into_iter()
                        .map(|id| SourcePermission::new(id, ReadTarget::SessionHistory))
                        .collect()
                })
            })
            .collect())
    }

    fn history_access_records(
        &self,
        consumer: Uuid,
        workspace: Uuid,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Vec<crate::history_access::AccessAudit>, RpcError> {
        self.session_in_workspace(consumer, workspace)?;
        check()?;
        let guard = || check().map_err(|_| anyhow::anyhow!("history admission stopped"));
        let history = self.verified_journal_controlled(consumer, &guard);
        check()?;
        let history = history
            .map_err(|_| RpcError::new(STORAGE_ERROR, "session history provenance unreadable"))?;
        let read = |reference: &crate::storage::AssetRef| {
            check()?;
            let asset_check =
                || check().map_err(|_| anyhow::anyhow!("root image authority stopped"));
            let result =
                self.read_asset_in_workspace_controlled(reference, workspace, &asset_check);
            check()?;
            result
                .map_err(|_| RpcError::new(STORAGE_ERROR, "root image authority asset unreadable"))
        };
        let root_images = crate::root_images::verify_root_image_bindings_controlled(
            workspace, consumer, &history, &read, check,
        )?;
        let ssh =
            crate::remote_ssh_records::verify_audits(workspace, consumer, &history, &read, check)?;
        let mut audits = Vec::new();
        for event in history {
            check()?;
            if event.kind != "audit.note"
                || event.payload["action"] != crate::history_access::AUDIT_ACTION
            {
                continue;
            }
            let audit: crate::history_access::AccessAudit =
                serde_json::from_value(event.payload)
                    .map_err(|_| RpcError::new(CONFLICT, "session history provenance invalid"))?;
            if matches!(
                audit.method.as_str(),
                "ssh.sources" | "ssh.read" | "ssh.list" | "ssh.exec" | "ssh.write"
            ) {
                if let Some(sources) = ssh.get(&event.event_id) {
                    if audit
                        .source_permissions
                        .as_ref()
                        .is_none_or(|p| p.iter().cloned().collect::<BTreeSet<_>>() != *sources)
                    {
                        return Err(RpcError::new(CONFLICT, "SSH provenance invalid"));
                    }
                    audits.push(audit);
                }
                continue;
            }
            if audit
                .source_permissions
                .as_ref()
                .is_some_and(|p| p.iter().any(SourcePermission::is_remote_ssh))
            {
                return Err(RpcError::new(CONFLICT, "SSH provenance method invalid"));
            }
            if audit.method == "root.image.read" {
                // Only the exact completed primary result creates a recovered
                // dependency. An orphan audit alone cannot add a source.
                if let Some(bound) = root_images.get(&event.event_id) {
                    let source = bound.record().permission();
                    if audit.source_permissions.as_deref() != Some(std::slice::from_ref(&source)) {
                        return Err(RpcError::new(CONFLICT, "root image provenance invalid"));
                    }
                    audits.push(audit);
                }
                continue;
            }
            if audit
                .source_permissions
                .as_ref()
                .is_some_and(|sources| sources.iter().any(SourcePermission::is_root_image))
            {
                return Err(RpcError::new(CONFLICT, "root image provenance invalid"));
            }
            let permissions = match (&audit.source_permissions, audit.version) {
                (None, 1) => audit
                    .source_session_ids
                    .iter()
                    .map(|id| SourcePermission::new(*id, ReadTarget::SessionHistory))
                    .collect::<Vec<_>>(),
                (Some(permissions), 2)
                    if permissions
                        .iter()
                        .all(|p| p.session_id().is_some() && !p.is_cross_workspace()) =>
                {
                    permissions.clone()
                }
                (Some(permissions), 3)
                    if !permissions
                        .iter()
                        .any(|p| p.is_cross_workspace() || p.is_global_kb()) =>
                {
                    permissions.clone()
                }
                (Some(permissions), 4)
                    if permissions.iter().any(SourcePermission::is_cross_workspace)
                        && !permissions.iter().any(SourcePermission::is_global_kb) =>
                {
                    permissions.clone()
                }
                (Some(permissions), 8)
                    if audit.method == crate::history_access::shared_context::GET
                        && matches!(
                            permissions.as_slice(),
                            [SourcePermission::SharedContext(_)]
                        ) =>
                {
                    permissions.clone()
                }
                (Some(permissions), 7)
                    if audit.method == managed_text::READ
                        && matches!(permissions.as_slice(), [SourcePermission::ManagedText(_)]) =>
                {
                    permissions.clone()
                }
                (Some(permissions), 5 | 6)
                    if permissions.iter().any(SourcePermission::is_global_kb) =>
                {
                    permissions.clone()
                }
                _ => {
                    return Err(RpcError::new(
                        CONFLICT,
                        "session history provenance invalid",
                    ));
                }
            };
            let managed_read = audit.method == managed_text::READ;
            let managed_catalog = audit.method == managed_text::SOURCES;
            let context_read = audit.method == crate::history_access::shared_context::GET;
            if (audit.version == 8) != context_read
                || permissions
                    .iter()
                    .any(|p| matches!(p, SourcePermission::SharedContext(_)))
                    != context_read
                || (audit.version == 7) != managed_read
                || permissions
                    .iter()
                    .any(|p| matches!(p, SourcePermission::ManagedText(_)))
                    != managed_read
                || (managed_catalog && (!permissions.is_empty() || audit.version != 2))
            {
                return Err(RpcError::new(
                    CONFLICT,
                    "managed file evidence provenance invalid",
                ));
            }
            let source_ids: BTreeSet<_> = permissions
                .iter()
                .filter_map(SourcePermission::session_id)
                .collect();
            for permission in &permissions {
                if let SourcePermission::GlobalKb(source) = permission
                    && source.global_scope_id != self.effective_global_kb_id()?
                {
                    return Err(RpcError::new(
                        CONFLICT,
                        "global KB provenance scope changed",
                    ));
                }
            }
            let global_write = matches!(
                audit.method.as_str(),
                "kb.global.proposal.create"
                    | "kb.global.proposal.create_new"
                    | "kb.global.item.delete"
            );
            // A catalog with no explicitly granted sources records quota and
            // result integrity, not any authority to open the listed IDs.
            let catalog_only = (audit.method == "history.sources" || managed_catalog)
                && audit.version == 2
                && permissions.is_empty();
            let grant_count = permissions
                .iter()
                .filter(|p| !p.is_workspace_text())
                .count();
            let own_text_only = grant_count == 0 && !permissions.is_empty();
            if (audit.version == 6) != global_write
                || if global_write {
                    audit
                        .write_grant_id
                        .is_none_or(|id| id.is_nil() || audit.grant_ids.contains(&id))
                } else {
                    audit.write_grant_id.is_some()
                }
                || !valid_cross_authorizations(&audit, &permissions)
                || (permissions.is_empty() && !catalog_only)
                || permissions.len() > crate::history_access::MAX_SOURCES_PER_CONSUMER
                || permissions.iter().collect::<BTreeSet<_>>().len() != permissions.len()
                || source_ids != audit.source_session_ids.iter().copied().collect()
                || audit.workspace_id != workspace
                || audit.consumer_session_id != consumer
                || (audit.version < 3 && audit.source_session_ids.is_empty() && !catalog_only)
                || permissions
                    .iter()
                    .any(|p| !p.valid_for(workspace, consumer))
                || audit
                    .source_session_ids
                    .iter()
                    .any(|source| source.is_nil() || *source == consumer)
                || audit
                    .source_session_ids
                    .iter()
                    .collect::<BTreeSet<_>>()
                    .len()
                    != audit.source_session_ids.len()
                || audit.source_session_ids.len() > crate::history_access::MAX_SOURCES_PER_CONSUMER
                || audit.grant_ids.len() != grant_count
                || (own_text_only
                    && (permissions.len() != 1
                        || !matches!(
                            audit.method.as_str(),
                            "history.search" | "history.event.get"
                        )))
                || audit.grant_ids.iter().collect::<BTreeSet<_>>().len() != audit.grant_ids.len()
                || audit.grant_ids.iter().any(Uuid::is_nil)
                || [audit.run_id, audit.step_id, audit.call_id]
                    .iter()
                    .any(Uuid::is_nil)
                || !matches!(
                    audit.method.as_str(),
                    "history.sources"
                        | "history.search"
                        | "history.event.get"
                        | crate::history_access::shared_context::GET
                        | managed_text::SOURCES
                        | managed_text::READ
                        | "history.artifact.sources"
                        | "history.artifact.list"
                        | "history.artifact.get"
                        | "root.sources"
                        | "root.file.read"
                        | "root.file.list"
                        | "root.file.glob"
                        | "root.file.search"
                        | "root.document.inspect"
                        | "root.instructions"
                        | "root.file.write"
                        | "root.file.edit"
                        | "root.command.execute"
                        | "kb.global.search"
                        | "kb.global.item.get"
                        | "kb.global.category.list"
                        | "kb.global.proposal.create"
                        | "kb.global.proposal.create_new"
                        | "kb.global.item.delete"
                        | "kb.global.item.delete.preview"
                )
                || (audit.version == 1 && audit.method.starts_with("history.artifact."))
                || (audit.version < 3 && audit.method.starts_with("root."))
                || (audit.method.starts_with("history.")
                    && source_ids.is_empty()
                    && !catalog_only
                    && !managed_read
                    && !context_read)
                || if audit.method == "root.document.inspect" {
                    audit.version != 3
                        || permissions.len() != 1
                        || !permissions[0].is_root_document()
                } else {
                    permissions.iter().any(SourcePermission::is_root_document)
                        || (audit.method.starts_with("root.")
                            && permissions
                                .iter()
                                .any(|p| !matches!(p, SourcePermission::Root(_))))
                }
                || (audit.method.starts_with("kb.global.")
                    && (audit.version != if global_write { 6 } else { 5 }
                        || permissions.len() != 1
                        || !permissions[0].is_global_kb()))
                || audit.result_bytes
                    > if audit.method.starts_with("root.") {
                        65536
                    } else if audit.method == managed_text::READ || context_read {
                        managed_text::MAX_REPLY_BYTES
                    } else if audit.method.starts_with("kb.global.") {
                        32768
                    } else {
                        16384
                    }
                || audit.result_sha256.len() != 64
                || !audit
                    .result_sha256
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(RpcError::new(
                    CONFLICT,
                    "session history provenance invalid",
                ));
            }
            audits.push(audit);
        }

        Ok(audits)
    }

    fn local_history_candidates(
        &self,
        consumer: Uuid,
        excluded: &BTreeSet<Uuid>,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<(Vec<Value>, bool), RpcError> {
        const LIMIT: usize = 16;
        // Only this worker's canonical workspace is considered. Session
        // preparation inserts active rows before creation finishes, so require
        // a committed creation. Project only IDs, never titles or journal data.
        let workspace = self.workspace_id;
        let mut stmt = self
            .db
            .prepare_cached(
                "SELECT s.id FROM sessions s JOIN session_metadata m ON m.session_id=s.id
                 WHERE s.workspace_id=?1 AND s.id<>?2 AND m.lifecycle='active'
                   AND EXISTS (SELECT 1 FROM operations o WHERE o.session_id=s.id
                               AND o.workspace_id=s.workspace_id AND o.state='completed')
                 ORDER BY s.created_at DESC,s.id DESC LIMIT ?3",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(
                params![
                    workspace.to_string(),
                    consumer.to_string(),
                    (LIMIT + 1 + excluded.len()) as i64
                ],
                |row| uuid_column(row, 0),
            )
            .map_err(storage_error)?;
        let mut candidates = Vec::new();
        for row in rows {
            check()?;
            let id = row.map_err(storage_error)?;
            if excluded.contains(&id) {
                continue;
            }
            if candidates.len() == LIMIT {
                return Ok((candidates, true));
            }
            candidates.push(json!({"session_id":id,"workspace_id":workspace}));
        }
        Ok((candidates, false))
    }

    /// Runs only on the actual blocking worker. The store mutex keeps the
    /// canonical read and its provenance audit together; no body leaves before
    /// the audit commits. Effective permissions remain exclusively in memory.
    #[cfg(test)]
    pub(crate) fn read_session_history(
        &mut self,
        context: crate::history_access::ReadContext,
        access: &HistoryAccess,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<(Value, JournalEvent), RpcError> {
        self.read_session_history_scoped(context, access, None, None, None, check)
    }

    pub(crate) fn read_session_history_scoped(
        &mut self,
        context: crate::history_access::ReadContext,
        access: &HistoryAccess,
        frozen: Option<&FrozenHistoryGrants>,
        visual_budget: Option<usize>,
        prepared: Option<(ManagedTextSource, Value)>,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<(Value, JournalEvent), RpcError> {
        use crate::history_access::{
            AUDIT_ACTION, AccessAudit, AccessGrant, HistoryQuery, MAX_SOURCES_PER_CONSUMER,
            WorkspaceTextQuery,
        };
        let consumer = context.consumer;
        check()?;
        self.require_active(consumer)?;
        let workspace = self.get_session(consumer)?.workspace_id;
        access.check_consumer(workspace, consumer)?;
        let method = context.query.method();
        let managed = matches!(
            context.query,
            HistoryQuery::ManagedSources | HistoryQuery::ManagedPage(_)
        );
        let previous = self.history_access_records(consumer, workspace, check)?;
        let mut calls = 0;
        let mut used_bytes = 0;
        for audit in previous {
            if audit.run_id == context.run
                && audit.method.starts_with("history.")
                && !matches!(
                    audit.method.as_str(),
                    managed_text::SOURCES
                        | managed_text::READ
                        | crate::history_access::shared_context::GET
                )
            {
                calls += 1;
                used_bytes += audit.result_bytes;
            }
        }
        if !managed && (calls >= 4 || used_bytes >= 16384) {
            return Err(RpcError::new(
                CONFLICT,
                "session history run quota exhausted",
            ));
        }
        let target = context.query.target();
        let catalog = matches!(
            context.query,
            HistoryQuery::Sources | HistoryQuery::ManagedSources
        );
        let content = !matches!(
            context.query,
            HistoryQuery::Sources | HistoryQuery::ArtifactSources
        );
        let root =
            |session, artifact| -> std::result::Result<BTreeSet<_>, RpcError> {
                Ok([access
                    .source_permission(workspace, consumer, session, target, frozen, artifact)?]
                .into())
            };
        let workspace_text_root = |session| -> std::result::Result<BTreeSet<_>, RpcError> {
            let source = WorkspaceTextSource {
                workspace_id: workspace,
                workspace_text_session_id: session,
            };
            let permission = SourcePermission::WorkspaceText(source);
            if !permission.valid_for(workspace, consumer) {
                return Err(RpcError::new(CONFLICT, "workspace text source unavailable"));
            }
            self.confirm_workspace_text_source(access, source)?;
            Ok([permission].into())
        };
        let roots: BTreeSet<_> = match &context.query {
            HistoryQuery::Sources | HistoryQuery::ArtifactSources => access
                .sources_scoped(workspace, consumer, target, frozen)?
                .into_iter()
                .collect(),
            HistoryQuery::Search(args) => root(args.session_id, None)?,
            HistoryQuery::Event(args) => root(args.session_id, None)?,
            HistoryQuery::WorkspaceText(WorkspaceTextQuery::Search(args)) => {
                workspace_text_root(args.session_id)?
            }
            HistoryQuery::WorkspaceText(WorkspaceTextQuery::Event(args)) => {
                workspace_text_root(args.session_id)?
            }
            HistoryQuery::ManagedSources => BTreeSet::new(),
            HistoryQuery::ManagedPage(_) => {
                let (source, _) = prepared
                    .as_ref()
                    .ok_or_else(|| RpcError::new(CONFLICT, "managed page unavailable"))?;
                [SourcePermission::ManagedText(source.clone())].into()
            }
            HistoryQuery::ArtifactList(args) => root(args.session_id, None)?,
            HistoryQuery::ArtifactGet(args) => root(args.session_id, Some(args))?,
        };
        // Authorize roots before inspecting their private provenance metadata.
        let check_sources = |sources: &BTreeSet<_>| {
            if managed || (catalog && sources.is_empty()) {
                access.check_consumer(workspace, consumer)
            } else {
                access.check_history_sources(workspace, consumer, sources, content, frozen)
            }
        };
        check_sources(&roots)?;
        let mut required = roots.clone();
        // The owned-text projection returns only submitted originals. It
        // cannot expose context previously imported by that source, so its
        // own read dependencies do not become dependencies of this operation.
        let mut pending: Vec<_> = roots
            .iter()
            .filter(|p| !p.is_workspace_text())
            .filter_map(|p| p.session_id().zip(p.source_workspace(workspace)))
            .collect();
        let mut visited = BTreeSet::new();
        while let Some((source, source_workspace)) = pending.pop() {
            check()?;
            if !visited.insert((source, source_workspace)) {
                continue;
            }
            check_sources(&required)?;
            self.require_active_in_workspace(source, source_workspace)?;
            for dependency in
                self.history_dependencies_in_workspace_controlled(source, source_workspace, check)?
            {
                if dependency.is_root_image() {
                    return Err(RpcError::new(
                        CONFLICT,
                        "attached image provenance cannot cross sessions",
                    ));
                }
                if dependency.is_root_document() {
                    return Err(RpcError::new(
                        CONFLICT,
                        "attached document provenance cannot cross sessions",
                    ));
                }
                if dependency.is_remote_ssh() {
                    return Err(RpcError::new(
                        CONFLICT,
                        "remote SSH provenance cannot cross sessions",
                    ));
                }
                let dependency = dependency.rebase(source_workspace, workspace);
                // This consumer's own history is already governed by its
                // complete dependency check above; it needs no self Grant.
                if dependency.session_id() == Some(consumer) {
                    if dependency.source_workspace(workspace) != Some(workspace) {
                        return Err(RpcError::new(CONFLICT, "invalid self source workspace"));
                    }
                    continue;
                }
                if required.contains(&dependency) {
                    continue;
                }
                if required.len() == MAX_SOURCES_PER_CONSUMER {
                    return Err(RpcError::new(CONFLICT, "session history source limit"));
                }
                if let SourcePermission::WorkspaceText(source) = dependency {
                    self.confirm_workspace_text_source(access, source)?;
                } else if let Some(id) = dependency
                    .session_id()
                    .zip(dependency.source_workspace(workspace))
                {
                    pending.push(id);
                }
                required.insert(dependency);
            }
        }
        check()?;
        check_sources(&required)?;
        let source_workspace = |session| {
            roots
                .iter()
                .find(|p| p.session_id() == Some(session))
                .and_then(|p| p.source_workspace(workspace))
                .ok_or_else(|| RpcError::new(CONFLICT, "source scope is unavailable"))
        };
        let workspace_text_only = matches!(context.query, HistoryQuery::WorkspaceText(_));
        let receipt = Uuid::new_v4();
        let mut managed_commit = None;
        let result = match context.query {
            HistoryQuery::Sources | HistoryQuery::ArtifactSources => {
                let mut rows = Vec::new();
                for permission in &roots {
                    check()?;
                    let source = permission
                        .session_id()
                        .expect("history query has session sources");
                    let scope = permission
                        .source_workspace(workspace)
                        .ok_or_else(|| RpcError::new(CONFLICT, "source scope is unavailable"))?;
                    let info = self.session_in_workspace(source, scope)?;
                    let mut end = info.title.len().min(64);
                    while !info.title.is_char_boundary(end) {
                        end -= 1;
                    }
                    let mut row = json!({"session_id":source,"workspace_id":scope,"target":target,"title":&info.title[..end],"title_truncated":end<info.title.len()});
                    if let SourcePermission::Session(p) = permission
                        && let Some(item) = &p.selected
                    {
                        row["selected"] = json!(item);
                    }
                    rows.push(row);
                }
                let mut result = json!({"sources":rows,"historical_evidence":true,"instruction_authority":"none"});
                if catalog {
                    // A captured target cannot fall back to the workspace
                    // projection, so even a revoked one is not a candidate.
                    let excluded = roots
                        .iter()
                        .filter_map(SourcePermission::session_id)
                        .chain(
                            frozen
                                .into_iter()
                                .flat_map(FrozenHistoryGrants::history_sources),
                        )
                        .collect();
                    let (candidates, truncated) =
                        self.local_history_candidates(consumer, &excluded, check)?;
                    result["local_candidates"] = json!(candidates);
                    result["local_candidates_truncated"] = json!(truncated);
                }
                result
            }
            HistoryQuery::Search(args)
            | HistoryQuery::WorkspaceText(WorkspaceTextQuery::Search(args)) => {
                let scope = source_workspace(args.session_id)?;
                self.session_search_in_workspace(args, scope, check, workspace_text_only)?
            }
            HistoryQuery::Event(args)
            | HistoryQuery::WorkspaceText(WorkspaceTextQuery::Event(args)) => {
                let scope = source_workspace(args.session_id)?;
                self.session_event_get_in_workspace(args, scope, check, workspace_text_only)?
            }
            HistoryQuery::ManagedSources => access.managed_sources(
                frozen.ok_or_else(|| RpcError::new(CONFLICT, "managed text snapshot missing"))?,
                consumer,
            )?,
            HistoryQuery::ManagedPage(args) => {
                let (source, page) =
                    prepared.ok_or_else(|| RpcError::new(CONFLICT, "managed page unavailable"))?;
                // The host response and UTF-8 boundary were checked before entering Storage.
                let end = page["end"]
                    .as_u64()
                    .ok_or_else(|| RpcError::new(CONFLICT, "managed page end missing"))?;
                managed_commit = Some((args.grant_id, source, args.offset as u64, end));
                page
            }
            HistoryQuery::ArtifactList(args) => {
                let scope = source_workspace(args.session_id)?;
                if scope == workspace {
                    self.session_artifact_list(args, check)?
                } else {
                    self.session_artifact_list_in_workspace(args, scope, check)?
                }
            }
            HistoryQuery::ArtifactGet(args) => {
                let scope = source_workspace(args.session_id)?;
                let image = roots.iter().find_map(|permission| match permission {
                    SourcePermission::Session(s) => s.selected.as_ref()?.image_key(),
                    _ => None,
                });
                if let Some(key) = image {
                    if args.offset.is_some() || args.max_bytes.is_some() {
                        return Err(RpcError::invalid_params(
                            "an original image requires a vision-enabled model and no text offsets",
                        ));
                    }
                    let (asset, _) = self.verified_asset_source(
                        args.session_id,
                        &key,
                        &args.expected_sha256,
                        check,
                    )?;
                    let cap = visual_budget
                        .ok_or_else(|| RpcError::new(CONFLICT, "shared_image_requires_vision"))?;
                    // A single original must at least fit its base64 data and the same
                    // standard request overhead used by Runtime::gate_failure.
                    if asset.reference.bytes.div_ceil(3) * 4 + 256 > cap as u64 {
                        return Err(RpcError::new(
                            CONFLICT,
                            "shared_image_exceeds_context_budget",
                        ));
                    }
                    crate::projection::shared_images::check_sole_call(
                        self,
                        context.consumer,
                        context.run,
                        context.step,
                        context.call,
                    )?;
                    crate::projection::shared_images::original_result(
                        receipt,
                        args.session_id,
                        asset,
                    )
                } else if scope == workspace {
                    self.session_artifact_get(args, check)?
                } else {
                    self.session_artifact_get_in_workspace(args, scope, check)?
                }
            }
        };
        check()?;
        let bytes = serde_json::to_vec(&result).map_err(storage_error)?;
        let remaining = if method == managed_text::READ {
            managed_text::MAX_REPLY_BYTES
        } else if managed {
            16384
        } else {
            16384 - used_bytes
        };
        if bytes.len() as u64 > remaining {
            return Err(RpcError::new(
                CONFLICT,
                "session history result exceeds remaining quota",
            ));
        }
        let cross = required.iter().any(SourcePermission::is_cross_workspace);
        let global_kb = required.iter().any(SourcePermission::is_global_kb);
        let mut audit = |grants: Vec<AccessGrant>, authorizations| {
            let audit = AccessAudit {
                action: AUDIT_ACTION.into(),
                version: if method == managed_text::READ {
                    7
                } else if global_kb {
                    5
                } else if cross {
                    4
                } else if required.iter().any(|p| p.session_id().is_none()) {
                    3
                } else {
                    2
                },
                workspace_id: workspace,
                consumer_session_id: consumer,
                source_session_ids: required
                    .iter()
                    .filter_map(SourcePermission::session_id)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                source_permissions: Some(required.iter().cloned().collect()),
                cross_read_authorizations: (cross || global_kb).then_some(authorizations),
                write_grant_id: None,
                grant_ids: grants.iter().map(|grant| grant.grant_id).collect(),
                run_id: context.run,
                step_id: context.step,
                call_id: context.call,
                method: method.into(),
                result_bytes: bytes.len() as u64,
                result_sha256: format!("{:x}", Sha256::digest(&bytes)),
            };
            match self.append(EventDraft {
                event_id: receipt,
                session_id: consumer,
                kind: "audit.note".into(),
                created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true),
                payload: serde_json::to_value(audit).map_err(storage_error)?,
            }) {
                AppendOutcome::Committed(event) => Ok(event),
                AppendOutcome::RejectedBeforeWrite(error)
                | AppendOutcome::Indeterminate { error, .. } => Err(error),
            }
        };
        let event = if let Some((id, source, offset, end)) = managed_commit {
            access.commit_managed_page(id, &source, offset, end, || {
                audit(
                    vec![AccessGrant {
                        grant_id: id,
                        source: SourcePermission::ManagedText(source.clone()),
                    }],
                    Vec::new(),
                )
            })?
        } else if catalog && required.is_empty() {
            access.commit_history_catalog(workspace, consumer, || audit(Vec::new(), Vec::new()))?
        } else {
            access.commit_history_read(workspace, consumer, &required, content, frozen, audit)?
        };
        check()?;
        Ok((result, event))
    }
}
