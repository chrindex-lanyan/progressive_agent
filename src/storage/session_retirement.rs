//! Explicit offline release: preserve, confirm, commit a tombstone, then unlink.
//! Core recovery reads the tombstone but never runs this module.
use super::retirement_files::{Claim, Snapshot};
use super::*;
use std::collections::{BTreeMap, BTreeSet};

const MAX_AUDIT_BYTES: u64 = 64 * 1024 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum EvidenceKind {
    RecordArchive,
    FullBackup,
}
impl EvidenceKind {
    fn as_str(&self) -> &str {
        match self {
            Self::RecordArchive => "record_archive",
            Self::FullBackup => "full_backup",
        }
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    version: u32,
    session_id: Uuid,
    workspace_id: Uuid,
    operation_id: Uuid,
    plan_id: String,
    evidence_kind: EvidenceKind,
    evidence_sha256: String,
    created_at: String,
    files: BTreeMap<String, Claim>,
    assessment: Value,
    reserved_identifiers: usize,
    identifiers_sha256: String,
}
#[derive(Serialize)]
struct Receipt {
    session_id: Uuid,
    workspace_id: Uuid,
    operation_id: Uuid,
    plan_id: String,
    evidence_kind: EvidenceKind,
    evidence_sha256: String,
    audit_sha256: String,
    state: String,
    created_at: String,
    completed_at: Option<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    version: u32,
    operation_id: Uuid,
    session_id: Uuid,
    plan_id: String,
    completed_at: String,
    files: usize,
}
fn digest(value: &impl Serialize) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}
fn audit_digest(value: &impl Serialize) -> Result<String> {
    let mut bytes = serde_json::to_vec_pretty(&serde_json::to_value(value)?)?;
    bytes.push(b'\n');
    ensure!(
        bytes.len() as u64 <= MAX_AUDIT_BYTES,
        "retirement audit exceeds byte limit"
    );
    Ok(format!("{:x}", Sha256::digest(bytes)))
}
fn receipt(storage: &Storage, session: Uuid) -> Result<Option<Receipt>> {
    storage.db.query_row(
        "SELECT workspace_id,operation_id,plan_id,evidence_kind,evidence_sha256,audit_sha256,state,created_at,completed_at FROM session_retirements WHERE session_id=?1",
        [session.to_string()],|r|Ok(Receipt{session_id:session,workspace_id:uuid_column(r,0)?,operation_id:uuid_column(r,1)?,plan_id:r.get(2)?,
            evidence_kind:match r.get::<_,String>(3)?.as_str() {"record_archive"=>EvidenceKind::RecordArchive,"full_backup"=>EvidenceKind::FullBackup,_=>return Err(rusqlite::Error::InvalidQuery)},
            evidence_sha256:r.get(4)?,audit_sha256:r.get(5)?,state:r.get(6)?,created_at:r.get(7)?,completed_at:r.get(8)?})
    ).optional().map_err(Into::into)
}
fn audit_path(storage: &Storage, operation: Uuid) -> Result<PathBuf> {
    let mut path = storage.data_dir.clone();
    for part in [
        "maintenance".to_owned(),
        "session-retirement".to_owned(),
        operation.to_string(),
    ] {
        path.push(part);
        retention::directory(&path)?;
    }
    Ok(path)
}
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<(T, String)> {
    let mut file = retention::open_existing(path, false)?;
    ensure!(
        file.metadata()?.len() <= MAX_AUDIT_BYTES,
        "retirement audit exceeds byte limit"
    );
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(MAX_AUDIT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_AUDIT_BYTES,
        "retirement audit grew beyond limit"
    );
    Ok((
        serde_json::from_slice(&bytes)?,
        format!("{:x}", Sha256::digest(bytes)),
    ))
}
fn read_intent_base(storage: &Storage, receipt: &Receipt) -> Result<(Intent, PathBuf)> {
    ensure!(
        storage.find_session(receipt.session_id)?.is_none(),
        "retired session reappeared"
    );
    let audit = audit_path(storage, receipt.operation_id)?;
    let (intent, hash): (Intent, String) = read_json(&audit.join("intent.json"))?;
    ensure!(
        hash == receipt.audit_sha256
            && intent.version == 1
            && intent.session_id == receipt.session_id
            && intent.workspace_id == receipt.workspace_id
            && intent.operation_id == receipt.operation_id
            && intent.plan_id == receipt.plan_id
            && intent.evidence_kind == receipt.evidence_kind
            && intent.evidence_sha256 == receipt.evidence_sha256
            && intent.created_at == receipt.created_at,
        "retirement intent does not match committed receipt"
    );
    retirement_files::validate_claims(&intent.files)?;
    let ids: BTreeSet<Uuid> = storage
        .db
        .prepare(
            "SELECT id FROM retired_operation_ids WHERE session_id=?1 ORDER BY id LIMIT 1000001",
        )?
        .query_map([receipt.session_id.to_string()], |r| uuid_column(r, 0))?
        .collect::<rusqlite::Result<_>>()?;
    ensure!(
        ids.len() <= 1_000_000
            && ids.len() == intent.reserved_identifiers
            && digest(&ids)? == intent.identifiers_sha256,
        "retired operation reservations do not match committed intent"
    );
    Ok((intent, audit))
}
fn read_intent(storage: &Storage, receipt: &Receipt) -> Result<(Intent, PathBuf)> {
    let (intent, audit) = read_intent_base(storage, receipt)?;
    group::validate_group_links(storage, receipt, &intent)?;
    Ok((intent, audit))
}
fn schema_shape(db: &Connection) -> Result<Value> {
    let names:Vec<(String,String,i64,i64)>=db.prepare("SELECT name,type,wr,strict FROM pragma_table_list WHERE schema='main' AND name NOT LIKE 'sqlite_%' ORDER BY name")?
        .query_map([],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
    ensure!(names.len() <= 128, "retirement schema exceeds table bound");
    let extras: Vec<(String, String, String, String, Option<String>)> = db.prepare(
        "SELECT 'main',type,name,tbl_name,CASE WHEN length(CAST(sql AS BLOB)) <= 65536 THEN sql END
         FROM main.sqlite_schema WHERE type IN ('trigger','view')
         UNION ALL SELECT 'temp',type,name,tbl_name,NULL FROM temp.sqlite_schema WHERE type IN ('trigger','view')
         ORDER BY 1,2,3 LIMIT 129",
    )?.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<rusqlite::Result<_>>()?;
    ensure!(
        extras.len() <= 128,
        "retirement schema exceeds trigger/view bound"
    );
    type ForeignKey = (
        i64,
        i64,
        String,
        String,
        Option<String>,
        String,
        String,
        String,
    );
    let mut result = BTreeMap::new();
    for (name, kind, wr, strict) in names {
        let columns: Vec<(String, String, i64, i64, i64)> = db
            .prepare(
                "SELECT name,type,\"notnull\",pk,hidden FROM pragma_table_xinfo(?1) ORDER BY cid",
            )?
            .query_map([&name], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let keys:Vec<ForeignKey>=db.prepare("SELECT id,seq,\"table\",\"from\",\"to\",on_update,on_delete,\"match\" FROM pragma_foreign_key_list(?1) ORDER BY id,seq")?
            .query_map([&name],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?)))?.collect::<rusqlite::Result<_>>()?;
        ensure!(
            columns.len() <= 128 && keys.len() <= 128,
            "retirement schema exceeds column/key bound"
        );
        result.insert(name,json!({"kind":kind,"without_rowid":wr,"strict":strict,"columns":columns,"foreign_keys":keys}));
    }
    Ok(json!({"tables": result, "triggers_and_views": extras}))
}
fn supported_schema(storage: &Storage) -> Result<()> {
    ensure!(
        (23..=DATABASE_SCHEMA_VERSION).contains(&storage.schema_version()),
        "retirement requires schema 23 through {DATABASE_SCHEMA_VERSION}; start upgraded Core once; offline migration is never performed"
    );
    let mut expected = Connection::open_in_memory()?;
    expected.execute_batch("PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY;")?;
    open::migrate_schema_to(&mut expected, 0, storage.schema_version())?;
    if storage.schema_version() < 25 {
        expected.execute_batch("DROP TABLE input_documents; DROP INDEX inputs_session_id_identity; PRAGMA user_version=24;")?;
    }
    if storage.schema_version() == 25 {
        expected.execute_batch("PRAGMA user_version=25;")?;
    }
    if storage.schema_version() == 23 {
        expected
            .execute_batch("ALTER TABLE inputs DROP COLUMN images_json; PRAGMA user_version=23;")?;
    }
    ensure!(
        schema_shape(&storage.db)? == schema_shape(&expected)?,
        "retirement refuses a schema with changed tables, columns or foreign keys"
    );
    Ok(())
}
fn evidence(report: &Value) -> Result<(EvidenceKind, String)> {
    if let Some(hash) = report["archive"]["archive_sha256"].as_str() {
        Ok((EvidenceKind::RecordArchive, hash.to_owned()))
    } else if let Some(hash) = report["backup"]["manifest_sha256"].as_str() {
        Ok((EvidenceKind::FullBackup, hash.to_owned()))
    } else {
        anyhow::bail!("preservation evidence is required before retirement")
    }
}
fn verify_preserved(
    storage: &Storage,
    receipt: &Receipt,
    archive: Option<&Path>,
    backup: Option<&Path>,
) -> Result<()> {
    let hash = match receipt.evidence_kind {
        EvidenceKind::RecordArchive => {
            ensure!(
                backup.is_none(),
                "retirement requires the original record archive"
            );
            let bytes = session_retention::archive_bytes(
                &storage.data_dir,
                archive.context("original record archive is required")?,
            )?;
            crate::bundle::verify_bundle(&bytes)?;
            format!("{:x}", Sha256::digest(bytes))
        }
        EvidenceKind::FullBackup => {
            ensure!(
                archive.is_none(),
                "retirement requires the original full backup"
            );
            let proof = backup_verification::verify_artifact(
                storage,
                backup.context("original full backup is required")?,
            )?;
            proof["manifest_sha256"]
                .as_str()
                .context("invalid backup proof")?
                .to_owned()
        }
    };
    ensure!(
        hash == receipt.evidence_sha256,
        "preservation evidence differs from committed retirement receipt"
    );
    Ok(())
}
struct Prepared {
    report: Value,
    files: Snapshot,
    prior: Option<(Receipt, Intent, PathBuf)>,
}
fn prepare(
    storage: &mut Storage,
    session: Uuid,
    archive: Option<&Path>,
    backup: Option<&Path>,
) -> Result<Prepared> {
    if let Some(prior) = receipt(storage, session)? {
        let (intent, audit) = read_intent(storage, &prior)?;
        verify_preserved(storage, &prior, archive, backup)?;
        supported_schema(storage)?;
        let files = retirement_files::capture(storage, session, Some(&intent.files))?;
        let mut report = json!({"version":1,"policy":"offline_session_retirement_v1","action":"resume_cleanup","session_id":session,
            "workspace_id":prior.workspace_id,"receipt":prior,"source_sha256":retention::database_fingerprint(&storage.db)?,
            "files":files,"checks_passed":true,"retirement_available":true,"source_mutated":false,"deletion_authority":false});
        ensure!(
            prior.state == "committed",
            "retirement receipt is not awaiting cleanup"
        );
        report["plan_id"] = json!(digest(&report)?);
        return Ok(Prepared {
            report,
            files,
            prior: Some((prior, intent, audit)),
        });
    }
    let mut report = session_retention::inspect_snapshot(storage, session, archive, backup)?;
    let files = retirement_files::capture(storage, session, None)?;
    let supported = supported_schema(storage).is_ok();
    if !supported {
        report["blockers"]
            .as_array_mut()
            .context("invalid blockers")?
            .push(json!("unsupported_retirement_schema"));
        report["checks_passed"] = json!(false);
    }
    if supported && archive.is_some() && report["checks_passed"] == true {
        let owned = scope(storage, session)?;
        let missing = unpreserved_assets(&report, owned.assets)?;
        if !missing.is_empty() {
            report["blockers"]
                .as_array_mut()
                .context("invalid blockers")?
                .push(json!("asset_dependencies_require_full_backup"));
            report["checks_passed"] = json!(false);
        }
        report["unpreserved_asset_hashes"] = json!(missing);
    }
    report["retirement_schema_supported"] = json!(supported);
    report["retirement_available"] = report["checks_passed"].clone();
    report["retirement_policy"] = json!("offline_session_retirement_v1");
    report["files"] = serde_json::to_value(&files)?;
    report["plan_id"] = json!(digest(&report)?);
    Ok(Prepared {
        report,
        files,
        prior: None,
    })
}
fn unpreserved_assets(report: &Value, mut roots: BTreeSet<String>) -> Result<BTreeSet<String>> {
    let assets = report["assets"]
        .as_array()
        .context("missing asset inventory")?;
    let workspace = report["workspace_id"]
        .as_str()
        .context("missing workspace")?;
    let prefix = format!("asset:{workspace}/");
    let available: BTreeSet<String> = assets
        .iter()
        .filter_map(|a| a["sha256"].as_str().map(str::to_owned))
        .collect();
    roots.retain(|h| available.contains(h));
    loop {
        let before = roots.len();
        for asset in assets {
            if asset["retained_by"]
                .as_array()
                .context("invalid asset owners")?
                .iter()
                .any(|v| {
                    v.as_str()
                        .and_then(|s| s.strip_prefix(&prefix))
                        .is_some_and(|parent| roots.contains(parent))
                })
            {
                roots.insert(
                    asset["sha256"]
                        .as_str()
                        .context("missing asset hash")?
                        .to_owned(),
                );
            }
        }
        if roots.len() == before {
            break;
        }
    }
    let preserved: BTreeSet<String> = report["archive"]["preserved_asset_hashes"]
        .as_array()
        .context("missing archive asset coverage")?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .context("invalid archive asset hash")
        })
        .collect::<Result<_>>()?;
    Ok(roots.difference(&preserved).cloned().collect())
}
struct Scope {
    rows: BTreeMap<String, Vec<i64>>,
    ids: BTreeSet<Uuid>,
    assets: BTreeSet<String>,
}
fn scope(storage: &Storage, session: Uuid) -> Result<Scope> {
    let tables:Vec<String>=storage.db.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?
        .query_map([],|r|r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let mut scope = Scope {
        rows: BTreeMap::new(),
        ids: [session].into(),
        assets: BTreeSet::new(),
    };
    let mut total = 0usize;
    let mut bytes = 0u64;
    for table in tables {
        let Some(predicate) = session_dependencies::owned(&table, "r") else {
            continue;
        };
        let mut query = storage.db.prepare(&format!(
            "SELECT r.rowid,r.* FROM \"{table}\" r WHERE {predicate} ORDER BY r.rowid"
        ))?;
        let columns: Vec<String> = query.column_names().iter().map(|s| s.to_string()).collect();
        let mut rows = query.query([session.to_string()])?;
        let mut owned = Vec::new();
        while let Some(row) = rows.next()? {
            total += 1;
            ensure!(total <= 1_000_000, "retirement row count exceeds limit");
            owned.push(row.get(0)?);
            for (i, name) in columns.iter().enumerate().skip(1) {
                if let rusqlite::types::ValueRef::Text(value)
                | rusqlite::types::ValueRef::Blob(value) = row.get_ref(i)?
                {
                    bytes += value.len() as u64;
                    ensure!(
                        bytes <= 512 * 1024 * 1024,
                        "retirement scope exceeds byte budget"
                    );
                    scope.assets.extend(retention::references(value)?);
                }
                if (name == "id" || name.ends_with("_id"))
                    && !matches!(name.as_str(), "workspace_id" | "scope_id")
                    && let Ok(text) = row.get::<_, String>(i)
                    && let Ok(id) = text.parse::<Uuid>()
                    && !id.is_nil()
                {
                    scope.ids.insert(id);
                }
            }
        }
        scope.rows.insert(table, owned);
    }
    for event in storage.verified_journal(session)? {
        scope.ids.insert(event.event_id);
        scope
            .assets
            .extend(retention::references(&serde_json::to_vec(&event)?)?);
        for name in ["run_id", "step_id", "call_id"] {
            if let Some(text) = event.payload[name].as_str()
                && let Ok(id) = text.parse::<Uuid>()
                && !id.is_nil()
            {
                scope.ids.insert(id);
            }
        }
    }
    ensure!(
        scope.assets.len() <= 10_000,
        "retirement asset references exceed limit"
    );
    ensure!(
        scope.ids.len() <= 1_000_000,
        "retirement identifier count exceeds limit"
    );
    Ok(scope)
}
fn stage_release(
    storage: &mut Storage,
    session: Uuid,
    prepared: &Prepared,
    scope: &Scope,
) -> Result<(Receipt, Intent, PathBuf)> {
    ensure!(
        !storage.db.is_autocommit(),
        "retirement staging requires a transaction"
    );
    let (evidence_kind, evidence_sha256) = evidence(&prepared.report)?;
    let intent = Intent {
        version: 1,
        session_id: session,
        workspace_id: storage.workspace_id,
        operation_id: Uuid::new_v4(),
        plan_id: prepared.report["plan_id"]
            .as_str()
            .context("missing plan")?
            .to_owned(),
        evidence_kind: evidence_kind.clone(),
        evidence_sha256: evidence_sha256.clone(),
        created_at: now_timestamp(),
        files: prepared.files.claims(),
        assessment: prepared.report.clone(),
        reserved_identifiers: scope.ids.len(),
        identifiers_sha256: digest(&scope.ids)?,
    };
    storage.check_new_operation(intent.operation_id)?;
    let audit_sha256 = audit_digest(&intent)?;
    let mut audit = storage.data_dir.clone();
    for part in [
        "maintenance".to_owned(),
        "session-retirement".to_owned(),
        intent.operation_id.to_string(),
    ] {
        audit.push(part);
        private_dir(&audit)?;
    }
    retention::write_audit(&audit.join("intent.json"), &serde_json::to_value(&intent)?)?;
    // Tombstone, reservations and removal of all owned SQL rows are one commit.
    storage.db.execute_batch("PRAGMA defer_foreign_keys=ON;")?;
    storage.db.execute("INSERT INTO session_retirements(session_id,workspace_id,operation_id,plan_id,evidence_kind,evidence_sha256,audit_sha256,state,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,'committed',?8)",
        params![session.to_string(),intent.workspace_id.to_string(),intent.operation_id.to_string(),intent.plan_id,evidence_kind.as_str(),evidence_sha256,audit_sha256,intent.created_at])?;
    let mut insert = storage
        .db
        .prepare("INSERT INTO retired_operation_ids(id,session_id) VALUES(?1,?2)")?;
    for id in &scope.ids {
        insert.execute(params![id.to_string(), session.to_string()])?;
    }
    drop(insert);

    let receipt = receipt(storage, session)?.context("staged retirement receipt missing")?;
    Ok((receipt, intent, audit))
}
fn delete_scope(storage: &Storage, scope: &Scope) -> Result<()> {
    // Predicates depend on parents; all rowids were captured before any deletion.
    for (table, ids) in &scope.rows {
        let mut delete = storage
            .db
            .prepare(&format!("DELETE FROM \"{table}\" WHERE rowid=?1"))?;
        for id in ids {
            delete.execute([id])?;
        }
    }

    Ok(())
}
fn validate_release(storage: &Storage, sessions: &[Uuid]) -> Result<()> {
    ensure!(
        storage
            .db
            .prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_none(),
        "retirement would leave a foreign key violation"
    );

    for session in sessions {
        ensure!(
            storage.find_session(*session)?.is_none(),
            "retirement failed to release session"
        );
    }
    Ok(())
}
fn commit_release(
    storage: &mut Storage,
    session: Uuid,
    prepared: &Prepared,
    fail_before_commit: bool,
) -> Result<(Receipt, Intent, PathBuf)> {
    let scope = scope(storage, session)?;
    let staged = stage_release(storage, session, prepared, &scope)?;
    delete_scope(storage, &scope)?;
    validate_release(storage, &[session])?;
    ensure!(
        !fail_before_commit,
        "simulated retirement interruption before commit"
    );
    storage.db.execute_batch("COMMIT")?;
    Ok(staged)
}
fn completion(audit: &Path, intent: &Intent) -> Result<Completion> {
    let path = audit.join("completed.json");
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            let (existing, _): (Completion, String) = read_json(&path)?;
            ensure!(
                existing.version == 1
                    && existing.operation_id == intent.operation_id
                    && existing.session_id == intent.session_id
                    && existing.plan_id == intent.plan_id
                    && existing.files == intent.files.len()
                    && chrono::DateTime::parse_from_rfc3339(&existing.completed_at).is_ok(),
                "invalid retirement completion receipt"
            );
            Ok(existing)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let result = Completion {
                version: 1,
                operation_id: intent.operation_id,
                session_id: intent.session_id,
                plan_id: intent.plan_id.clone(),
                completed_at: now_timestamp(),
                files: intent.files.len(),
            };
            // A crash may leave a temporary record, but never a partial completed.json.
            let temporary = audit.join(format!("completion-{}.pending", Uuid::new_v4()));
            retention::write_audit(&temporary, &serde_json::to_value(&result)?)?;
            fs::rename(&temporary, &path)?;
            sync_dir(audit)?;
            Ok(result)
        }
        Err(e) => Err(e.into()),
    }
}
fn session_directory_absent(storage: &Storage, session: Uuid) -> Result<bool> {
    match fs::symlink_metadata(storage.data_dir.join("sessions").join(session.to_string())) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
        Ok(_) => Ok(false),
    }
}
fn completed_status(
    storage: &Storage,
    prior: &Receipt,
    intent: &Intent,
    audit: &Path,
) -> Result<Value> {
    ensure!(prior.state == "completed", "retirement is not complete");
    let (done, _): (Completion, String) = read_json(&audit.join("completed.json"))?;
    ensure!(
        done.version == 1
            && done.files == intent.files.len()
            && chrono::DateTime::parse_from_rfc3339(&done.completed_at).is_ok()
            && done.operation_id == intent.operation_id
            && done.session_id == prior.session_id
            && done.plan_id == intent.plan_id
            && prior.completed_at.as_ref() == Some(&done.completed_at),
        "completion receipt mismatch"
    );
    ensure!(
        session_directory_absent(storage, prior.session_id)?,
        "completed retirement has unexpected session files"
    );
    Ok(
        json!({"version":1,"action":"already_retired","session_id":prior.session_id,"receipt":prior,"source_mutated":false,"assets_collected":0}),
    )
}
fn completed_report(storage: &Storage, prior: &Receipt) -> Result<Value> {
    let (intent, audit) = read_intent(storage, prior)?;
    completed_status(storage, prior, &intent, &audit)
}
pub(super) fn run(
    data: &Path,
    session: Uuid,
    archive: Option<&Path>,
    backup: Option<&Path>,
    expected: Option<&str>,
) -> Result<Value> {
    run_inner(data, session, archive, backup, expected, None, false, false)
}
#[allow(clippy::too_many_arguments)]
fn run_inner(
    data: &Path,
    session: Uuid,
    archive: Option<&Path>,
    backup: Option<&Path>,
    expected: Option<&str>,
    fail_after: Option<usize>,
    fail_before_commit: bool,
    fail_after_completion: bool,
) -> Result<Value> {
    ensure!(
        !session.is_nil() && (archive.is_none() || backup.is_none()),
        "invalid session identity or mixed preservation evidence"
    );
    if let Some(hash) = expected {
        Storage::validate_asset_reference(&AssetRef {
            sha256: hash.to_owned(),
            bytes: 0,
        })?;
    }
    let mut storage = retention::open_offline(data)?;
    ensure!(
        (22..=DATABASE_SCHEMA_VERSION).contains(&storage.schema_version()),
        "session retention requires schema 22 through {DATABASE_SCHEMA_VERSION}; no migration is performed"
    );
    if storage.schema_version() < 23 {
        ensure!(
            expected.is_none(),
            "retirement requires schema 23; start upgraded Core once"
        );
        storage.db.execute_batch("BEGIN DEFERRED TRANSACTION")?;
        return session_retention::inspect_snapshot(&mut storage, session, archive, backup);
    }
    storage.db.execute_batch("BEGIN DEFERRED TRANSACTION")?;
    if let Some(prior) = receipt(&storage, session)?
        && prior.state == "completed"
    {
        return completed_report(&storage, &prior);
    }
    let first = prepare(&mut storage, session, archive, backup)?;
    let Some(expected) = expected else {
        return Ok(first.report);
    };
    ensure!(
        first.report["plan_id"].as_str() == Some(expected),
        "retirement plan changed; inspect a fresh preview before applying"
    );
    ensure!(
        first.report["checks_passed"] == true,
        "retirement is blocked; inspect the reported dependencies"
    );
    storage.db.execute_batch("ROLLBACK")?;
    workspace_offline::open_writable(&mut storage, first.files.data)?;
    storage.db.execute_batch("BEGIN IMMEDIATE TRANSACTION")?;
    let mut current = prepare(&mut storage, session, archive, backup)?;
    ensure!(
        current.report["plan_id"].as_str() == Some(expected)
            && current.report["checks_passed"] == true,
        "retirement plan changed during confirmation"
    );
    let pending = if let Some(prior) = current.prior.take() {
        prior
    } else {
        let committed = commit_release(&mut storage, session, &current, fail_before_commit)?;
        storage.db.execute_batch("BEGIN IMMEDIATE TRANSACTION")?;
        committed
    };
    complete_cleanup(
        &mut storage,
        &current.files,
        pending,
        expected,
        fail_after,
        fail_after_completion,
    )
}
fn complete_cleanup(
    storage: &mut Storage,
    files: &Snapshot,
    pending: (Receipt, Intent, PathBuf),
    expected: &str,
    fail_after: Option<usize>,
    fail_after_completion: bool,
) -> Result<Value> {
    ensure!(
        !storage.db.is_autocommit(),
        "retirement cleanup requires a transaction"
    );
    let (mut receipt, intent, audit) = pending;
    let session = receipt.session_id;
    ensure!(
        receipt.state == "committed",
        "retirement is not pending cleanup"
    );
    // Current snapshot is bound to this invocation, not the original file inodes.
    let removed = retirement_files::remove(storage, session, files, &audit, expected, fail_after)?;
    ensure!(
        session_directory_absent(storage, session)?,
        "session directory reappeared during retirement"
    );
    let done = completion(&audit, &intent)?;
    ensure!(
        !fail_after_completion,
        "simulated retirement interruption before completion commit"
    );
    let changed=storage.db.execute("UPDATE session_retirements SET state='completed',completed_at=?2 WHERE session_id=?1 AND state='committed' AND audit_sha256=?3",
        params![session.to_string(),done.completed_at,receipt.audit_sha256])?;
    ensure!(changed == 1, "retirement receipt changed during cleanup");
    storage.db.execute_batch("COMMIT")?;
    receipt.state = "completed".into();
    receipt.completed_at = Some(done.completed_at);
    Ok(
        json!({"version":1,"action":"applied","session_id":session,"plan_id":expected,"receipt":receipt,
        "source_mutated":true,"references_released":true,"cleanup_completed":true,"removed_files_this_run":removed,"assets_collected":0}),
    )
}
#[path = "session_retirement_group.rs"]
mod group;
pub(super) fn run_group(
    data: &Path,
    sessions: &[Uuid],
    backup: Option<&Path>,
    expected: Option<&str>,
) -> Result<Value> {
    group::run(data, sessions, backup, expected)
}

#[cfg(test)]
#[path = "../../tests/unit/storage/session_retirement.rs"]
mod tests;
