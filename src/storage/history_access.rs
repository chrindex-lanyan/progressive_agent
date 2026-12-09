//! Legacy schema and read-only provenance scanner for `session_history_grants`
//! retained for backward-compatible SQLite migration, deletion dependency checks,
//! and offline backup verification.
use super::*;
use crate::history_access::{ReadTarget, SourcePermission};
use std::collections::BTreeSet;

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

fn valid_cross_authorizations(
    audit: &crate::history_access::AccessAudit,
    permissions: &[SourcePermission],
) -> bool {
    if audit.version < 4 || audit.version == 7 {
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
                    if !permissions.iter().any(SourcePermission::is_cross_workspace) =>
                {
                    permissions.clone()
                }
                (Some(permissions), 4)
                    if permissions.iter().any(SourcePermission::is_cross_workspace) =>
                {
                    permissions.clone()
                }
                (Some(permissions), 7)
                    if audit.method == "history.shared_text.get"
                        && matches!(permissions.as_slice(), [SourcePermission::ManagedText(_)]) =>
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
            let managed_read = audit.method == "history.shared_text.get";
            let managed_catalog = audit.method == "history.shared_text.sources";
            if (audit.version == 7) != managed_read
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
            if audit.version == 6
                || audit.write_grant_id.is_some()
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
                        | "history.shared_text.sources"
                        | "history.shared_text.get"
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
                )
                || (audit.version == 1 && audit.method.starts_with("history.artifact."))
                || (audit.version < 3 && audit.method.starts_with("root."))
                || (audit.method.starts_with("history.")
                    && source_ids.is_empty()
                    && !catalog_only
                    && !managed_read)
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
                || audit.result_bytes
                    > if audit.method.starts_with("root.") {
                        65536
                    } else if audit.method == "history.shared_text.get" {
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
}
