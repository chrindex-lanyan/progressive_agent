//! Read-only archive preconditions. No deletion, reference release or recovery.
use super::*;
use std::os::unix::fs::MetadataExt;

pub(super) fn archive_bytes(data: &Path, path: &Path) -> Result<Vec<u8>> {
    let canonical = fs::canonicalize(path).context("record archive does not exist")?;
    ensure!(
        !canonical.starts_with(data),
        "record archive must be outside the source data directory"
    );
    let file = retention::open_existing(path, false)?;
    ensure!(
        fs::canonicalize(path)? == canonical,
        "record archive path changed while opening"
    );
    let stamp = |m: &fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.len(),
            m.mode(),
            m.nlink(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    let before = stamp(&file.metadata()?);
    ensure!(
        before.2 <= crate::bundle::MAX_BUNDLE_BYTES as u64,
        "record archive exceeds bundle limit"
    );
    let mut bytes = Vec::new();
    (&file)
        .take(crate::bundle::MAX_BUNDLE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == before.2
            && stamp(&file.metadata()?) == before
            && stamp(&fs::symlink_metadata(path)?) == before
            && fs::canonicalize(path)? == canonical,
        "record archive changed during read"
    );
    Ok(bytes)
}

pub(super) fn load_boundary(storage: &mut Storage, session: &SessionInfo) -> Result<()> {
    let operation = storage
        .operation_for_session(session.id)?
        .context("session creation is missing")?;
    validate_operation(&operation, session)?;
    let history = scan_journal(
        &storage.journal_path(session.id),
        session.id,
        false,
        &operation.event,
        storage.protected_seq(session.id, &operation)?,
        storage.journal_head(session.id)?,
    )?;
    verify_events(&history, &operation)?;
    storage.verify_head(session.id, &history)?;
    let last = history.last().context("session history is empty")?;
    ensure!(
        storage.journal_head(session.id)?
            == Some((
                last.seq.parse()?,
                last.event_id.to_string(),
                event_digest(last)?
            )),
        "session history requires Core recovery"
    );
    ensure!(
        history.len() <= 65_536,
        "record archive event limit exceeded"
    );
    // Re-loading one session is expected: the offline preflight re-verifies the
    // same session between stages, and the fold below is deterministic.
    storage
        .boundaries
        .insert(session.id, super::journal::boundary_for(&history)?);
    let mut identities = std::collections::HashSet::new();
    for event in &history {
        ensure!(
            identities.insert(event.event_id),
            "duplicate event identity"
        );
    }
    Ok(())
}

pub(super) fn run(data: &Path, session_id: Uuid, archive: Option<&Path>) -> Result<Value> {
    run_with_backup(data, session_id, archive, None)
}

pub(super) fn run_with_backup(
    data: &Path,
    session_id: Uuid,
    archive: Option<&Path>,
    backup: Option<&Path>,
) -> Result<Value> {
    ensure!(
        archive.is_none() || backup.is_none(),
        "choose either a record archive or a full backup"
    );
    ensure!(!session_id.is_nil(), "session identity must be non-nil");
    let mut storage = retention::open_offline(data)?;
    ensure!(
        (22..=DATABASE_SCHEMA_VERSION).contains(&storage.schema_version()),
        "session retention preflight requires schema 22 through {DATABASE_SCHEMA_VERSION}; no migration is performed"
    );
    storage.db.execute_batch("BEGIN DEFERRED TRANSACTION")?;
    inspect_snapshot(&mut storage, session_id, archive, backup)
}

pub(super) struct GroupContext<'a> {
    pub(super) inventory: &'a Value,
    pub(super) members: &'a std::collections::BTreeSet<Uuid>,
    pub(super) backup: Option<(&'a Path, &'a Value)>,
}
pub(super) fn inspect_group_snapshot(
    storage: &mut Storage,
    session_id: Uuid,
    group: &GroupContext<'_>,
) -> Result<Value> {
    inspect_inner(
        storage,
        session_id,
        None,
        group.backup.map(|(path, _)| path),
        Some(group),
    )
}

pub(super) fn inspect_snapshot(
    storage: &mut Storage,
    session_id: Uuid,
    archive: Option<&Path>,
    backup: Option<&Path>,
) -> Result<Value> {
    inspect_inner(storage, session_id, archive, backup, None)
}
fn inspect_inner(
    storage: &mut Storage,
    session_id: Uuid,
    archive: Option<&Path>,
    backup: Option<&Path>,
    group: Option<&GroupContext<'_>>,
) -> Result<Value> {
    storage.clear_journal_caches();
    let data_identity = fs::metadata(&storage.data_dir)?;
    let session = storage
        .find_session(session_id)?
        .context("session does not exist")?;
    let owned_inventory;
    let inventory = if let Some(group) = group {
        group.inventory
    } else {
        owned_inventory = retention::inspect_snapshot(storage)?;
        &owned_inventory
    };
    storage.workspace_id = session.workspace_id;
    load_boundary(storage, &session)?;
    let metadata = storage.session_metadata(session_id)?;
    let controls = storage.controls(session_id)?;
    let mut observations = json!({});
    for (name, sql) in [
        (
            "active_runs",
            "SELECT count(*) FROM runs WHERE session_id=?1 AND status IN ('active','waiting_approval')",
        ),
        (
            "active_jobs",
            "SELECT count(*) FROM background_jobs WHERE session_id=?1 AND status IN ('starting','running','cancelling')",
        ),
        (
            "active_members",
            "SELECT count(*) FROM team_member_runs r JOIN teams t ON t.id=r.team_id WHERE t.root_session_id=?1 AND r.status='running'",
        ),
        (
            "active_dispatches",
            "SELECT count(*) FROM team_task_dispatches d JOIN teams t ON t.id=d.team_id WHERE t.root_session_id=?1 AND d.status IN ('dispatched','running')",
        ),
        (
            "teams",
            "SELECT count(*) FROM teams WHERE root_session_id=?1",
        ),
        (
            "jobs",
            "SELECT count(*) FROM background_jobs WHERE session_id=?1",
        ),
        (
            "automations",
            "SELECT count(*) FROM automations WHERE session_id=?1",
        ),
    ] {
        observations[name] = json!(
            storage
                .db
                .query_row(sql, [session_id.to_string()], |r| r.get::<_, u64>(0))?
        );
    }
    let mut blockers = Vec::new();
    if metadata.lifecycle != SessionLifecycle::Deleted {
        blockers.push("session_not_deleted");
    }
    if !controls.user_stopped {
        blockers.push("session_not_stopped");
    }
    if controls.needs_review {
        blockers.push("unresolved_effects_require_review");
    }
    if [
        "active_runs",
        "active_jobs",
        "active_members",
        "active_dispatches",
    ]
    .iter()
    .any(|key| observations[*key].as_u64().unwrap_or(1) != 0)
    {
        blockers.push("persisted_execution_requires_recovery");
    }
    if ["teams", "jobs", "automations"]
        .iter()
        .any(|key| observations[*key].as_u64().unwrap_or(1) != 0)
        && backup.is_none()
    {
        blockers.push("additional_business_state_outside_record_archive");
    }
    let has_private = inventory["private_root_images"]
        .as_array()
        .is_some_and(|files| {
            files.iter().any(|file| {
                file["session_id"] == json!(session_id)
                    && file["retained_by"]
                        .as_array()
                        .is_some_and(|owners| !owners.is_empty())
            })
        });
    if has_private && backup.is_none() {
        anyhow::bail!("private root images require a verified complete offline backup");
    }
    let (proof, backup_proof) = if let Some(path) = archive {
        let bytes = archive_bytes(&storage.data_dir, path)?;
        (
            crate::bundle::verify_retention_archive(storage, session_id, &bytes)?,
            Value::Null,
        )
    } else if let Some(path) = backup {
        let proof = if let Some(group) = group {
            group
                .backup
                .context("missing verified group backup")?
                .1
                .clone()
        } else {
            backup_verification::verify(storage, path)?
        };
        (Value::Null, proof)
    } else {
        blockers.push("preservation_evidence_required");
        (Value::Null, Value::Null)
    };
    let dependencies = if let Some(group) = group {
        session_dependencies::inspect_selected(storage, session_id, group.members)?
    } else {
        session_dependencies::inspect(storage, session_id)?
    };
    for (field, code) in [
        ("external_foreign_keys", "external_relational_references"),
        ("incoming_history", "retained_history_consumers"),
        (
            "external_database_mentions",
            "external_database_mentions_require_review",
        ),
        (
            "external_journal_mentions",
            "external_journal_mentions_require_review",
        ),
        (
            "external_recovery_mentions",
            "external_recovery_mentions_require_review",
        ),
        ("unknown_tables", "unknown_schema_requires_review"),
        ("triggers", "unknown_schema_requires_review"),
    ] {
        if dependencies[field]
            .as_array()
            .is_some_and(|v| !v.is_empty())
            && !blockers.contains(&code)
        {
            blockers.push(code);
        }
    }
    if backup.is_none() {
        if dependencies["record_missing_tables"]
            .as_object()
            .is_some_and(|v| !v.is_empty())
            && !blockers.contains(&"additional_business_state_outside_record_archive")
        {
            blockers.push("additional_business_state_outside_record_archive");
        }
        if dependencies["recovery_evidence"]
            .as_array()
            .is_some_and(|v| !v.is_empty())
        {
            blockers.push("recovery_evidence_requires_full_backup");
        }
    }
    let assets: Vec<Value> = if group.is_some() {
        Vec::new()
    } else {
        inventory["assets"]
            .as_array()
            .context("invalid retention inventory")?
            .iter()
            .filter(|asset| asset["workspace_id"] == json!(session.workspace_id))
            .cloned()
            .collect()
    };
    let assets_scope = if group.is_some() {
        "group"
    } else {
        "workspace"
    };
    let reference_policy = if group.is_some() {
        "conservative_outside_selection"
    } else {
        "conservative_all_current_references"
    };
    let mut report = json!({"version":1,"policy":"offline_session_retention_preflight_v1","action":"inspect",
        "database_schema_version":storage.schema_version(),"session_id":session_id,"workspace_id":session.workspace_id,
        "lifecycle":metadata.lifecycle,"metadata_revision":metadata.revision,"controls":controls,"business_state":observations,
        "source_sha256":inventory["source_sha256"],"archive":proof,"backup":backup_proof,"blockers":blockers,"checks_passed":blockers.is_empty(),
        "dependencies":dependencies,"assets_scope":assets_scope,"assets":assets,"reference_policy":reference_policy,
        "purge_available":false,"deletion_authority":false,"source_mutated":false});
    retention::directory(&storage.data_dir)?;
    let current_data = fs::metadata(&storage.data_dir)?;
    ensure!(
        (current_data.dev(), current_data.ino()) == (data_identity.dev(), data_identity.ino()),
        "source data directory changed during inspection"
    );
    let current_lock =
        retention::open_existing(&storage.data_dir.join("instance.lock"), false)?.metadata()?;
    let held_lock = storage._lock.0.metadata()?;
    ensure!(
        (current_lock.dev(), current_lock.ino()) == (held_lock.dev(), held_lock.ino()),
        "source instance lock changed during inspection"
    );
    report["assessment_id"] = json!(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&report)?)
    ));
    Ok(report)
}

#[cfg(test)]
#[path = "../../tests/unit/storage/session_retention.rs"]
mod tests;
