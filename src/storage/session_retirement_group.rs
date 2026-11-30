//! One atomic release of a bounded selection; cleanup remains explicit per receipt.
use super::super::workspace_offline::Identity;
use super::*;

const MAX_GROUP_IDS: usize = 1_000_000;
const MAX_GROUP_FILES: usize = 1024;
const MAX_GROUP_FILE_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct GroupIdentity {
    session_ids: Vec<Uuid>,
    reserved_identifiers: usize,
    identifiers_sha256: String,
}
fn selection(ids: &[Uuid]) -> Result<BTreeSet<Uuid>> {
    let members: BTreeSet<_> = ids.iter().copied().collect();
    ensure!(
        (2..=session_dependencies::MAX_RELEASE_SESSIONS).contains(&ids.len())
            && members.len() == ids.len()
            && !members.contains(&Uuid::nil()),
        "group retirement requires 2 through 16 distinct nonnil sessions"
    );
    Ok(members)
}
fn identity(intent: &Intent) -> Result<Option<GroupIdentity>> {
    let Some(value) = intent.assessment.get("retirement_group") else {
        return Ok(None);
    };
    let group: GroupIdentity = serde_json::from_value(value.clone())?;
    let members = selection(&group.session_ids)?;
    ensure!(
        members.iter().copied().collect::<Vec<_>>() == group.session_ids
            && members.contains(&intent.session_id)
            && group.reserved_identifiers <= MAX_GROUP_IDS
            && intent.evidence_kind == EvidenceKind::FullBackup
            && intent.assessment["retirement_policy"] == "offline_session_group_retirement_v1",
        "invalid retirement group identity"
    );
    Storage::validate_asset_reference(&AssetRef {
        sha256: group.identifiers_sha256.clone(),
        bytes: 0,
    })?;
    Ok(Some(group))
}
pub(super) fn validate_group_links(
    storage: &Storage,
    primary: &Receipt,
    intent: &Intent,
) -> Result<()> {
    let Some(group) = identity(intent)? else {
        return Ok(());
    };
    let mut reserved = BTreeSet::new();
    let mut audit_bytes = 0u64;
    for id in &group.session_ids {
        let member = receipt(storage, *id)?.context("retirement group receipt missing")?;
        ensure!(
            member.plan_id == primary.plan_id
                && member.evidence_kind == EvidenceKind::FullBackup
                && member.evidence_sha256 == primary.evidence_sha256
                && matches!(member.state.as_str(), "committed" | "completed"),
            "retirement group receipt mismatch"
        );
        let audit = audit_path(storage, member.operation_id)?;
        audit_bytes = audit_bytes
            .checked_add(fs::metadata(audit.join("intent.json"))?.len())
            .context("group audit size overflow")?;
        ensure!(
            audit_bytes <= MAX_AUDIT_BYTES,
            "retirement group audit exceeds limit"
        );
        if *id != primary.session_id {
            let (other, _) = read_intent_base(storage, &member)?;
            ensure!(
                identity(&other)?.as_ref() == Some(&group),
                "retirement group membership mismatch"
            );
        }
        let mut query = storage.db.prepare(
            "SELECT id FROM retired_operation_ids WHERE session_id=?1 ORDER BY id LIMIT 1000001",
        )?;
        let mut rows = query.query([id.to_string()])?;
        while let Some(row) = rows.next()? {
            let id = uuid_column(row, 0)?;
            ensure!(
                !id.is_nil() && reserved.insert(id),
                "invalid group identifier reservation"
            );
            ensure!(
                reserved.len() <= MAX_GROUP_IDS,
                "retirement group identifiers exceed limit"
            );
        }
    }
    ensure!(
        reserved.len() == group.reserved_identifiers
            && digest(&reserved)? == group.identifiers_sha256,
        "retirement group reservations do not match committed intent"
    );
    Ok(())
}
struct Member {
    id: Uuid,
    workspace: Uuid,
    prepared: Option<Prepared>,
    scope: Option<Scope>,
    completed: Option<Value>,
}
struct GroupPrepared {
    report: Value,
    members: Vec<Member>,
    data: Identity,
    resumed: bool,
}
fn file_budget(files: &Snapshot, count: &mut usize, bytes: &mut u64) -> Result<()> {
    *count = count
        .checked_add(files.files.len())
        .context("group file count overflow")?;
    for state in files.files.values() {
        *bytes = bytes
            .checked_add(state.claim.bytes)
            .context("group file size overflow")?;
    }
    ensure!(
        *count <= MAX_GROUP_FILES && *bytes <= MAX_GROUP_FILE_BYTES,
        "retirement group file inventory exceeds limit"
    );
    Ok(())
}
fn report_members(members: &[Member]) -> Vec<Value> {
    members
        .iter()
        .map(|m| {
            m.prepared
                .as_ref()
                .map(|p| p.report.clone())
                .unwrap_or_else(|| m.completed.as_ref().expect("completed member").clone())
        })
        .collect()
}
fn reserved_collision(storage: &Storage, ids: &BTreeSet<Uuid>) -> Result<bool> {
    let ids: Vec<_> = ids.iter().map(|id| id.to_string()).collect();
    for chunk in ids.chunks(900) {
        let marks = vec!["?"; chunk.len()].join(",");
        let sql =
            format!("SELECT EXISTS(SELECT 1 FROM retired_operation_ids WHERE id IN ({marks}))");
        if storage
            .db
            .query_row(&sql, rusqlite::params_from_iter(chunk.iter()), |r| {
                r.get::<_, bool>(0)
            })?
        {
            return Ok(true);
        }
    }
    Ok(false)
}
fn prepare_live(
    storage: &mut Storage,
    selected: &BTreeSet<Uuid>,
    backup: Option<&Path>,
) -> Result<GroupPrepared> {
    let inventory = retention::inspect_snapshot(storage)?;
    let backup_proof = backup
        .map(|path| backup_verification::verify(storage, path))
        .transpose()?;
    let context = session_retention::GroupContext {
        inventory: &inventory,
        members: selected,
        backup: backup.zip(backup_proof.as_ref()),
    };
    let supported = supported_schema(storage).is_ok();
    let mut members = Vec::new();
    let mut all_ids = BTreeSet::new();
    let mut row_count = 0usize;
    let mut id_count = 0usize;
    let mut files_count = 0usize;
    let mut files_bytes = 0u64;
    for id in selected {
        let mut report = session_retention::inspect_group_snapshot(storage, *id, &context)?;
        let workspace = storage.workspace_id;
        if !supported {
            report["blockers"]
                .as_array_mut()
                .context("invalid group blockers")?
                .push(json!("unsupported_retirement_schema"));
            report["checks_passed"] = json!(false);
        }
        let mut owned = if supported {
            Some(scope(storage, *id)?)
        } else {
            None
        };
        if let Some(scope) = owned.as_mut() {
            row_count += scope.rows.values().map(Vec::len).sum::<usize>();
            id_count += scope.ids.len();
            ensure!(
                row_count <= MAX_GROUP_IDS && id_count <= MAX_GROUP_IDS,
                "retirement group scope exceeds limit"
            );
            all_ids.extend(scope.ids.iter().copied());
            scope.assets.clear();
        }
        let files = retirement_files::capture(storage, *id, None)?;
        file_budget(&files, &mut files_count, &mut files_bytes)?;
        report["files"] = serde_json::to_value(&files)?;
        report["retirement_schema_supported"] = json!(supported);
        report["retirement_policy"] = json!("offline_session_group_retirement_v1");
        report["retirement_available"] = report["checks_passed"].clone();
        members.push(Member {
            id: *id,
            workspace,
            prepared: Some(Prepared {
                report,
                files,
                prior: None,
            }),
            scope: owned,
            completed: None,
        });
    }
    let collision = reserved_collision(storage, &all_ids)?;
    if collision {
        for member in &mut members {
            let report = &mut member.prepared.as_mut().expect("live member").report;
            report["blockers"]
                .as_array_mut()
                .context("invalid group blockers")?
                .push(json!("identifiers_already_reserved"));
            report["checks_passed"] = json!(false);
            report["retirement_available"] = json!(false);
        }
    }
    let group = GroupIdentity {
        session_ids: selected.iter().copied().collect(),
        reserved_identifiers: all_ids.len(),
        identifiers_sha256: digest(&all_ids)?,
    };
    // Foreign identifiers can occur in several members. Reserve the union once.
    let mut assigned = BTreeSet::new();
    for member in &mut members {
        if let Some(scope) = member.scope.as_mut() {
            scope.ids.retain(|id| assigned.insert(*id));
        }
    }
    let available = members
        .iter()
        .all(|m| m.prepared.as_ref().expect("live member").report["checks_passed"] == true);
    let data = members[0]
        .prepared
        .as_ref()
        .expect("nonempty selection")
        .files
        .data;
    let mut report = json!({"version":1,"policy":"offline_session_group_retirement_v1","action":"inspect",
        "database_schema_version":storage.schema_version(),"session_ids":group.session_ids,"retirement_group":group,
        "source_sha256":inventory["source_sha256"],"asset_inventory_plan_id":inventory["plan_id"],"backup":backup_proof,
        "members":report_members(&members),"files":files_count,"file_bytes":files_bytes,
        "checks_passed":available,"retirement_available":available,"source_mutated":false,"deletion_authority":false,"assets_collected":0});
    ensure!(
        serde_json::to_vec(&report)?.len() as u64 <= MAX_AUDIT_BYTES,
        "retirement group report exceeds limit"
    );
    let plan = digest(&report)?;
    report["plan_id"] = json!(plan);
    for member in &mut members {
        let inner = &mut member.prepared.as_mut().expect("live member").report;
        inner["retirement_group"] = serde_json::to_value(&group)?;
        inner["plan_id"] = json!(plan);
    }
    Ok(GroupPrepared {
        report,
        members,
        data,
        resumed: false,
    })
}
fn prepare_existing(
    storage: &mut Storage,
    selected: &BTreeSet<Uuid>,
    backup: Option<&Path>,
) -> Result<GroupPrepared> {
    let first = receipt(storage, *selected.first().context("empty group")?)?
        .context("group receipt missing")?;
    let (first_intent, _) = read_intent(storage, &first)?;
    let original =
        identity(&first_intent)?.context("selected receipts were not created as one group")?;
    ensure!(
        original
            .session_ids
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            == *selected,
        "retirement group membership cannot change"
    );
    let pending: bool = selected.iter().try_fold(false, |any, id| {
        let receipt = receipt(storage, *id)?.context("group receipt missing")?;
        Ok::<_, anyhow::Error>(any || receipt.state == "committed")
    })?;
    let proof = if pending {
        supported_schema(storage)?;
        let proof = backup_verification::verify_artifact(
            storage,
            backup.context("original full backup is required for group cleanup")?,
        )?;
        ensure!(
            proof["manifest_sha256"].as_str() == Some(first.evidence_sha256.as_str()),
            "group preservation evidence differs from original"
        );
        Some(proof)
    } else {
        None
    };
    let mut members = Vec::new();
    let mut files_count = 0usize;
    let mut files_bytes = 0u64;
    for id in selected {
        let receipt = receipt(storage, *id)?.context("group receipt missing")?;
        let (intent, audit) = read_intent_base(storage, &receipt)?;
        ensure!(
            identity(&intent)?.as_ref() == Some(&original),
            "retirement group membership mismatch"
        );
        let workspace = receipt.workspace_id;
        if receipt.state == "completed" {
            let status = completed_status(storage, &receipt, &intent, &audit)?;
            members.push(Member {
                id: *id,
                workspace,
                prepared: None,
                scope: None,
                completed: Some(status),
            });
        } else {
            ensure!(
                receipt.state == "committed",
                "retirement group has invalid state"
            );
            let files = retirement_files::capture(storage, *id, Some(&intent.files))?;
            file_budget(&files, &mut files_count, &mut files_bytes)?;
            let report = json!({"version":1,"action":"resume_cleanup","session_id":id,"workspace_id":workspace,
                "receipt":receipt,"files":files,"checks_passed":true,"retirement_available":true,"source_mutated":false});
            members.push(Member {
                id: *id,
                workspace,
                prepared: Some(Prepared {
                    report,
                    files,
                    prior: Some((receipt, intent, audit)),
                }),
                scope: None,
                completed: None,
            });
        }
    }
    let data = Identity::of(&fs::metadata(&storage.data_dir)?);
    let mut report = json!({"version":1,"policy":"offline_session_group_retirement_v1","action":if pending {"resume_cleanup"}else{"already_retired"},
        "database_schema_version":storage.schema_version(),"session_ids":original.session_ids,"retirement_group":original,"original_plan_id":first.plan_id,
        "source_sha256":retention::database_fingerprint(&storage.db)?,"data_identity":data,"backup":proof,
        "members":report_members(&members),"files":files_count,"file_bytes":files_bytes,"checks_passed":true,"retirement_available":pending,
        "source_mutated":false,"references_released":true,"cleanup_completed":!pending,"assets_collected":0});
    ensure!(
        serde_json::to_vec(&report)?.len() as u64 <= MAX_AUDIT_BYTES,
        "retirement group report exceeds limit"
    );
    report["plan_id"] = json!(digest(&report)?);
    Ok(GroupPrepared {
        report,
        members,
        data,
        resumed: true,
    })
}
fn prepare_group(
    storage: &mut Storage,
    selected: &BTreeSet<Uuid>,
    backup: Option<&Path>,
) -> Result<GroupPrepared> {
    let mut retired = 0usize;
    for id in selected {
        if receipt(storage, *id)?.is_some() {
            retired += 1;
        }
    }
    ensure!(
        retired == 0 || retired == selected.len(),
        "cannot mix live sessions with a committed retirement group"
    );
    if retired == 0 {
        prepare_live(storage, selected, backup)
    } else {
        prepare_existing(storage, selected, backup)
    }
}
#[derive(Default)]
struct Interrupt {
    after_staged: Option<usize>,
    before_commit: bool,
    after_members: Option<usize>,
    after_file: Option<(Uuid, usize)>,
    before_completion_commit: Option<Uuid>,
}
pub(super) fn run(
    data: &Path,
    ids: &[Uuid],
    backup: Option<&Path>,
    expected: Option<&str>,
) -> Result<Value> {
    run_inner(data, ids, backup, expected, Interrupt::default())
}
fn run_inner(
    data: &Path,
    ids: &[Uuid],
    backup: Option<&Path>,
    expected: Option<&str>,
    interrupt: Interrupt,
) -> Result<Value> {
    let selected = selection(ids)?;
    if let Some(hash) = expected {
        Storage::validate_asset_reference(&AssetRef {
            sha256: hash.to_owned(),
            bytes: 0,
        })?;
    }
    let mut storage = retention::open_offline(data)?;
    ensure!(
        (23..=DATABASE_SCHEMA_VERSION).contains(&storage.schema_version()),
        "group retirement requires schema 23 through {DATABASE_SCHEMA_VERSION}; start upgraded Core once"
    );
    storage.db.execute_batch("BEGIN DEFERRED TRANSACTION")?;
    let first = prepare_group(&mut storage, &selected, backup)?;
    if expected.is_none() || first.report["action"] == "already_retired" {
        return Ok(first.report);
    }
    let expected = expected.context("group plan is required")?;
    ensure!(
        first.report["plan_id"].as_str() == Some(expected),
        "retirement group plan changed; inspect a fresh preview"
    );
    ensure!(
        first.report["checks_passed"] == true,
        "retirement group is blocked; inspect member dependencies"
    );
    storage.db.execute_batch("ROLLBACK")?;
    workspace_offline::open_writable(&mut storage, first.data)?;
    storage.db.execute_batch("BEGIN IMMEDIATE TRANSACTION")?;
    let mut current = prepare_group(&mut storage, &selected, backup)?;
    ensure!(
        current.report["plan_id"].as_str() == Some(expected)
            && current.report["checks_passed"] == true,
        "retirement group changed during confirmation"
    );
    if !current.resumed {
        let mut audit_bytes = 0u64;
        for (index, member) in current.members.iter_mut().enumerate() {
            storage.workspace_id = member.workspace;
            let prepared = member
                .prepared
                .as_mut()
                .context("live group member missing")?;
            let staged = stage_release(
                &mut storage,
                member.id,
                prepared,
                member.scope.as_ref().context("group scope missing")?,
            )?;
            audit_bytes = audit_bytes
                .checked_add(fs::metadata(staged.2.join("intent.json"))?.len())
                .context("group audit size overflow")?;
            ensure!(
                audit_bytes <= MAX_AUDIT_BYTES,
                "retirement group audit exceeds limit"
            );
            prepared.prior = Some(staged);
            ensure!(
                interrupt.after_staged != Some(index + 1),
                "simulated group interruption while staging"
            );
        }
        for member in &current.members {
            delete_scope(
                &storage,
                member.scope.as_ref().context("group scope missing")?,
            )?;
        }
        validate_release(&storage, &selected.iter().copied().collect::<Vec<_>>())?;
        ensure!(
            !interrupt.before_commit,
            "simulated group interruption before commit"
        );
        storage.db.execute_batch("COMMIT")?;
    } else {
        // Nothing is released on resume. End the confirmation transaction before
        // each independently durable completion transaction below.
        storage.db.execute_batch("COMMIT")?;
    }
    ensure!(
        interrupt.after_members != Some(0),
        "simulated group interruption after commit"
    );
    let mut completed = 0usize;
    let mut results = Vec::new();
    let mut removed = 0u64;
    for member in &mut current.members {
        let Some(prepared) = member.prepared.as_mut() else {
            results.push(
                member
                    .completed
                    .take()
                    .context("completed group result missing")?,
            );
            continue;
        };
        storage.workspace_id = member.workspace;
        storage.db.execute_batch("BEGIN IMMEDIATE TRANSACTION")?;
        let pending = prepared
            .prior
            .take()
            .context("committed group receipt missing")?;
        validate_group_links(&storage, &pending.0, &pending.1)?;
        let fail_after = interrupt
            .after_file
            .filter(|(id, _)| *id == member.id)
            .map(|(_, n)| n);
        let result = complete_cleanup(
            &mut storage,
            &prepared.files,
            pending,
            expected,
            fail_after,
            interrupt.before_completion_commit == Some(member.id),
        )?;
        removed += result["removed_files_this_run"]
            .as_u64()
            .context("invalid cleanup result")?;
        results.push(result);
        completed += 1;
        ensure!(
            interrupt.after_members != Some(completed),
            "simulated group interruption between members"
        );
    }
    Ok(
        json!({"version":1,"policy":"offline_session_group_retirement_v1","action":"applied",
        "session_ids":selected,"plan_id":expected,"members":results,"source_mutated":true,
        "references_released":true,"cleanup_completed":true,"removed_files_this_run":removed,"assets_collected":0}),
    )
}

#[cfg(test)]
#[path = "../../tests/unit/storage/session_retirement_group.rs"]
mod tests;
