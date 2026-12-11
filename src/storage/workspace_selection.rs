//! Explicit offline creation/selection never restores lifecycle or execution.
use super::workspace_offline::*;
use super::*;

#[derive(Clone, Copy)]
enum Selection {
    New,
    Existing(Uuid),
}
fn plan(db: &Connection, data: &Path, choice: Selection, root: &Target) -> Result<Value> {
    check_target(root)?;
    let workspaces = inventory(db)?;
    let selected: Option<(Uuid, i64)> = db
        .query_row(
            "SELECT workspace_id,revision FROM workspace_bindings WHERE canonical_path=?1",
            [root.path.as_bytes()],
            |r| Ok((uuid_column(r, 0)?, r.get(1)?)),
        )
        .optional()?;
    let (mode, id, already_selected) = match choice {
        Selection::New => {
            let active: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM workspaces WHERE canonical_path=?1 AND lifecycle='active')",
                [root.path.as_bytes()], |r| r.get(0),
            )?;
            ensure!(
                !active,
                "path already has an active workspace; archive it explicitly before creating another identity"
            );
            ensure!(
                workspaces.as_array().is_some_and(|w| w.len() < 10_000),
                "workspace inventory exceeds bound"
            );
            ("new", None, false)
        }
        Selection::Existing(id) => {
            let matches: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM workspaces WHERE id=?1 AND canonical_path=?2)",
                params![id.to_string(), root.path.as_bytes()],
                |r| r.get(0),
            )?;
            ensure!(matches, "selected identity no longer belongs to this path");
            ("existing", Some(id), selected.is_some_and(|v| v.0 == id))
        }
    };
    ensure!(
        already_selected || selected.is_none_or(|v| v.1 < i64::MAX),
        "workspace selection revision exhausted"
    );
    let mut report = json!({
        "version":1,"policy":"offline_workspace_identity_v1","database_schema_version":db.pragma_query_value(None,"user_version",|r|r.get::<_,u32>(0))?,
        "data_identity":Identity::of(&fs::metadata(data)?),"selection":mode,"workspace_id":id,
        "workspaces":workspaces,"bindings":bindings(db)?,"target_path":root.path,
        "target_identity":root.identity,"already_selected":already_selected,
        "startup_overlay":overlay(data,Some(&root.path))?,
        "moves_files":false,"changes_startup_path":false,"restores_lifecycle":false
    });
    report["plan_id"] = json!(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&report)?)
    ));
    Ok(report)
}
pub(super) fn run(
    data: &Path,
    requested: Option<WorkspaceIdentityAction<'_>>,
    expected: Option<&str>,
) -> Result<Value> {
    run_inner(data, requested, expected, false)
}
fn run_inner(
    data: &Path,
    requested: Option<WorkspaceIdentityAction<'_>>,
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
        "identity apply requires an explicit new root or existing UUID"
    );
    let mut storage = workspace_offline::open_for_relocation(data)?;
    ensure!(
        (22..=DATABASE_SCHEMA_VERSION).contains(&storage.schema_version()),
        "workspace identities require schema 22; start the upgraded Core once before offline selection"
    );
    let data = storage.data_dir.clone();
    let data_identity = Identity::of(&fs::metadata(&data)?);
    let Some(requested) = requested else {
        return Ok(
            json!({"version":1,"action":"inventory","database_schema_version":storage.schema_version(),
            "workspaces":inventory(&storage.db)?,"bindings":bindings(&storage.db)?,
            "startup_overlay":overlay(&data,None)?,"changes_startup_path":false}),
        );
    };
    let (choice, path) = match requested {
        WorkspaceIdentityAction::New(path) => (Selection::New, path.to_path_buf()),
        WorkspaceIdentityAction::Select(id) => {
            ensure!(!id.is_nil(), "workspace identity must be non-nil");
            let path: Vec<u8> = storage
                .db
                .query_row(
                    "SELECT canonical_path FROM workspaces WHERE id=?1",
                    [id.to_string()],
                    |r| r.get(0),
                )
                .optional()?
                .context("workspace identity does not exist")?;
            (
                Selection::Existing(id),
                PathBuf::from(
                    std::str::from_utf8(&path)
                        .context("workspace path must be UTF-8; use offline relocation")?,
                ),
            )
        }
    };
    let root = target(&data, &path)?;
    let mut report = plan(&storage.db, &data, choice, &root)?;
    let Some(expected) = expected else {
        report["action"] = json!("preview");
        return Ok(report);
    };
    ensure!(
        report["plan_id"].as_str() == Some(expected),
        "workspace identity plan changed; inspect a fresh preview"
    );
    if report["already_selected"] == true {
        report["action"] = json!("already_selected");
        return Ok(report);
    }
    open_writable(&mut storage, data_identity)?;
    let tx = storage
        .db
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    ensure!(
        plan(&tx, &data, choice, &root)?["plan_id"].as_str() == Some(expected),
        "workspace identity plan changed at commit"
    );
    let id = match choice {
        Selection::New => Uuid::new_v4(),
        Selection::Existing(id) => id,
    };
    let operation = Uuid::new_v4();
    let audit = audit_directory(&data, "workspace-identities", operation)?;
    workspace_offline::write_audit(
        &audit.join("intent.json"),
        &json!({
            "version":1,"operation_id":operation,"workspace_id":id,"created_at":now_timestamp(),"plan":report
        }),
    )?;
    check_target(&root)?;
    if matches!(choice, Selection::New) {
        tx.execute(
            "INSERT INTO workspaces(id,canonical_path) VALUES (?1,?2)",
            params![id.to_string(), root.path.as_bytes()],
        )?;
    }
    let changed = tx.execute(
        "INSERT INTO workspace_bindings(canonical_path,workspace_id) VALUES (?1,?2)
         ON CONFLICT(canonical_path) DO UPDATE SET workspace_id=excluded.workspace_id,revision=workspace_bindings.revision+1
         WHERE workspace_bindings.revision<9223372036854775807",
        params![root.path.as_bytes(),id.to_string()],
    )?;
    ensure!(changed == 1, "workspace selection revision changed");
    tx.commit()?;
    sync_dir(&data)?;
    ensure!(
        !fail_after_commit,
        "simulated interruption after workspace identity commit"
    );
    workspace_offline::write_audit(&audit.join("completed.json"),&json!({
        "version":1,"operation_id":operation,"plan_id":expected,"workspace_id":id,"completed_at":now_timestamp()
    })).context("workspace identity committed but completion audit failed; inspect fresh inventory")?;
    report["action"] = json!("applied");
    report["operation_id"] = json!(operation);
    report["workspace_id"] = json!(id);
    Ok(report)
}

#[cfg(test)]
#[path = "../../tests/unit/storage/workspace_selection.rs"]
mod tests;
