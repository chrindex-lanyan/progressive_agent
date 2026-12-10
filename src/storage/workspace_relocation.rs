//! Offline path rebinding preserves UUIDs and their associated history.
use super::workspace_offline::*;
use super::*;
#[cfg(test)]
use crate::workspace_settings::WorkspaceSettings;

fn plan(
    db: &Connection,
    data: &Path,
    workspace: Uuid,
    target: &Target,
) -> Result<(Value, Vec<u8>)> {
    let original: Vec<u8> = db
        .query_row(
            "SELECT canonical_path FROM workspaces WHERE id=?1",
            [workspace.to_string()],
            |r| r.get(0),
        )
        .optional()?
        .context("workspace does not exist; relocation never creates an identity")?;
    let owner: Option<Uuid> = db
        .query_row(
            "SELECT id FROM workspaces WHERE canonical_path=?1 AND id!=?2 LIMIT 1",
            params![target.path.as_bytes(), workspace.to_string()],
            |r| uuid_column(r, 0),
        )
        .optional()?;
    ensure!(
        original == target.path.as_bytes() || owner.is_none(),
        "target path belongs to a different workspace; merging is not supported"
    );
    check_target(target)?;
    let schema: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let mut report = json!({"version":1,"policy":"offline_workspace_relocation_v1","database_schema_version":schema,
        "data_identity":Identity::of(&fs::metadata(data)?),"workspace_id":workspace,"workspaces":inventory(db)?,"bindings":bindings(db)?,
        "source_path":String::from_utf8_lossy(&original),"source_path_sha256":format!("{:x}",Sha256::digest(&original)),
        "target_path":target.path,"target_identity":target.identity,"already_bound":original==target.path.as_bytes(),
        "startup_overlay":overlay(data,Some(&target.path))?,"moves_files":false,"changes_startup_selection":false});
    report["plan_id"] = json!(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&report)?)
    ));
    Ok((report, original))
}

pub(super) fn run(
    data: &Path,
    requested: Option<(Uuid, &Path)>,
    expected: Option<&str>,
) -> Result<Value> {
    run_inner(data, requested, expected, false)
}
fn run_inner(
    data: &Path,
    requested: Option<(Uuid, &Path)>,
    expected: Option<&str>,
    fail_after_commit: bool,
) -> Result<Value> {
    if let Some(hash) = expected {
        Storage::validate_asset_reference(&AssetRef {
            sha256: hash.to_owned(),
            bytes: 0,
        })?;
    }
    ensure!(
        requested.is_some() || expected.is_none(),
        "relocation apply requires a workspace and root"
    );
    if let Some((id, _)) = requested {
        ensure!(!id.is_nil(), "workspace identity must be non-nil");
    }
    let mut storage = workspace_offline::open_for_relocation(data)?;
    let data = storage.data_dir.clone();
    let root_identity = Identity::of(&fs::metadata(&data)?);
    let Some((workspace, path)) = requested else {
        return Ok(
            json!({"version":1,"action":"inventory","database_schema_version":storage.schema_version(),"workspaces":inventory(&storage.db)?,"bindings":bindings(&storage.db)?,
            "startup_overlay":overlay(&data,None)?,"changes_startup_selection":false}),
        );
    };
    let target = target(&data, path)?;
    let (mut report, original) = plan(&storage.db, &data, workspace, &target)?;
    let Some(expected) = expected else {
        report["action"] = json!("preview");
        return Ok(report);
    };
    ensure!(
        report["plan_id"].as_str() == Some(expected),
        "workspace relocation plan changed; inspect a fresh preview"
    );
    if report["already_bound"] == true {
        report["action"] = json!("already_bound");
        return Ok(report);
    }
    open_writable(&mut storage, root_identity)?;
    let tx = storage
        .db
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (current, _) = plan(&tx, &data, workspace, &target)?;
    ensure!(
        current["plan_id"].as_str() == Some(expected),
        "workspace relocation plan changed at commit"
    );
    let operation = Uuid::new_v4();
    let audit = audit_directory(&data, "workspace-relocation", operation)?;
    workspace_offline::write_audit(
        &audit.join("intent.json"),
        &json!({"version":1,"operation_id":operation,"created_at":now_timestamp(),"plan":report}),
    )?;
    check_target(&target)?;
    let schema: u32 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let sql = if schema >= 21 {
        "UPDATE workspaces SET canonical_path=?1,revision=revision+1 WHERE id=?2 AND canonical_path=?3 AND revision<9223372036854775807"
    } else {
        "UPDATE workspaces SET canonical_path=?1 WHERE id=?2 AND canonical_path=?3"
    };
    let changed = tx.execute(
        sql,
        params![target.path.as_bytes(), workspace.to_string(), original],
    )?;
    ensure!(changed == 1, "workspace binding changed before commit");
    if schema >= 22 {
        // A selected row moves its binding through the composite FK cascade.
        // An unselected archived row leaves the other identity's old binding intact.
        let selected = tx.execute(
            "INSERT INTO workspace_bindings(canonical_path,workspace_id) VALUES (?1,?2)
             ON CONFLICT(canonical_path) DO UPDATE SET workspace_id=excluded.workspace_id,revision=workspace_bindings.revision+1
             WHERE workspace_bindings.workspace_id=excluded.workspace_id AND workspace_bindings.revision<9223372036854775807",
            params![target.path.as_bytes(),workspace.to_string()],
        )?;
        ensure!(
            selected == 1,
            "workspace selection changed before relocation"
        );
    }
    tx.commit()?;
    sync_dir(&data)?;
    ensure!(
        !fail_after_commit,
        "simulated interruption after workspace binding commit"
    );
    workspace_offline::write_audit(
        &audit.join("completed.json"),
        &json!({"version":1,"operation_id":operation,"plan_id":expected,
        "workspace_id":workspace,"target_path":target.path,"completed_at":now_timestamp()}),
    )
    .context(
        "workspace binding committed but completion audit failed; inspect the current binding",
    )?;
    report["action"] = json!("applied");
    report["operation_id"] = json!(operation);
    Ok(report)
}

#[cfg(test)]
#[path = "../../tests/unit/storage/workspace_relocation.rs"]
mod tests;
