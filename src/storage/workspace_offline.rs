//! Shared bounded filesystem and inventory checks for offline workspace maintenance.
use super::*;
use crate::workspace_settings::{MAX_SETTINGS_BYTES, WorkspaceSettings, WorkspaceSettingsFile};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub(super) struct Identity {
    device: u64,
    inode: u64,
}
impl Identity {
    pub(super) fn of(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}
pub(super) struct Target {
    pub(super) path: String,
    file: File,
    pub(super) identity: Identity,
}
pub(super) fn target(data: &Path, requested: &Path) -> Result<Target> {
    let text = requested.to_str().context("workspace root must be UTF-8")?;
    let owner = WorkspaceSettings::new(data, requested);
    let path = owner
        .validate_user_path(text)
        .map_err(|e| anyhow::anyhow!("invalid workspace root: {}", e.code()))?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(&path)?;
    let identity = Identity::of(&file.metadata()?);
    let target = Target {
        path,
        file,
        identity,
    };
    check_target(&target)?;
    Ok(target)
}
pub(super) fn check_target(target: &Target) -> Result<()> {
    let metadata = fs::symlink_metadata(&target.path)?;
    ensure!(
        metadata.is_dir()
            && !metadata.file_type().is_symlink()
            && Identity::of(&metadata) == target.identity
            && Identity::of(&target.file.metadata()?) == target.identity,
        "workspace root identity changed"
    );
    ensure!(
        fs::canonicalize(&target.path)? == Path::new(&target.path),
        "workspace root canonical path changed"
    );
    Ok(())
}
pub(super) fn inventory(db: &Connection) -> Result<Value> {
    let schema: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let state = if schema >= 21 {
        "w.lifecycle,w.revision"
    } else {
        "'active',1"
    };
    let mut query = db.prepare(&format!(
        "SELECT w.id,w.canonical_path,(SELECT count(*) FROM sessions s WHERE s.workspace_id=w.id),
        (SELECT count(*) FROM operations o WHERE o.workspace_id=w.id AND o.state != 'completed'),{state}
        FROM workspaces w ORDER BY w.id LIMIT 10001"
    ))?;
    let mut rows = query.query([])?;
    let mut workspaces = Vec::new();
    while let Some(row) = rows.next()? {
        ensure!(
            workspaces.len() < 10_000,
            "workspace inventory exceeds bound"
        );
        let id = uuid_column(row, 0)?;
        ensure!(!id.is_nil(), "invalid workspace identity");
        let path: Vec<u8> = row.get(1)?;
        workspaces.push(json!({"workspace_id":id,"path":String::from_utf8_lossy(&path),"path_utf8":std::str::from_utf8(&path).is_ok(),
            "path_sha256":format!("{:x}",Sha256::digest(&path)),"sessions":row.get::<_,u64>(2)?,"prepared_creations":row.get::<_,u64>(3)?,
            "lifecycle":row.get::<_,String>(4)?,"revision":row.get::<_,u64>(5)?}));
    }
    Ok(json!(workspaces))
}
pub(super) fn overlay(data: &Path, target: Option<&str>) -> Result<Value> {
    let owner = WorkspaceSettings::new(data, Path::new("/"));
    let settings = owner.load().context(
        "workspace selection overlay is invalid; repair it explicitly before workspace maintenance",
    )?;
    let Some(settings) = settings else {
        return Ok(
            json!({"present":false,"selection":"config","target_selection":"choose_in_config"}),
        );
    };
    let file = retention::open_existing(&owner.path(), false)?;
    ensure!(
        file.metadata()?.len() <= MAX_SETTINGS_BYTES as u64,
        "workspace overlay exceeds bound"
    );
    let mut bytes = Vec::new();
    file.take(MAX_SETTINGS_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_SETTINGS_BYTES,
        "workspace overlay grew beyond bound"
    );
    let observed: WorkspaceSettingsFile = serde_json::from_slice(&bytes)?;
    ensure!(
        serde_json::to_value(&observed)? == serde_json::to_value(&settings)?,
        "workspace overlay changed while reading"
    );
    Ok(
        json!({"present":true,"revision":settings.revision,"workspace_dir":settings.workspace_dir,
        "sha256":format!("{:x}",Sha256::digest(&bytes)),"target_selected":target.is_some_and(|p|p==settings.workspace_dir),
        "selection":"explicit_overlay_unchanged"}),
    )
}

pub(super) fn open_writable(storage: &mut Storage, expected_data: Identity) -> Result<()> {
    let data = &storage.data_dir;
    retention::directory(data)?;
    ensure!(
        Identity::of(&fs::metadata(data)?) == expected_data,
        "data directory was replaced"
    );
    let lock_path = data.join("instance.lock");
    let lock = retention::open_existing(&lock_path, false)?;
    ensure!(
        Identity::of(&lock.metadata()?) == Identity::of(&storage._lock.0.metadata()?),
        "instance lock was replaced"
    );
    let db_path = data.join(DATABASE_NAME);
    let db_file = retention::open_existing(&db_path, false)?;
    let db_identity = Identity::of(&db_file.metadata()?);
    let db = Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    ensure!(
        Identity::of(&fs::symlink_metadata(&db_path)?) == db_identity,
        "database file was replaced"
    );
    db.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL; PRAGMA trusted_schema=OFF;",
    )?;
    storage.db = db;
    Ok(())
}

pub(super) fn bindings(db: &Connection) -> Result<Value> {
    let schema: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if schema < 22 {
        return Ok(Value::Null);
    }
    let mut query=db.prepare("SELECT canonical_path,workspace_id,revision FROM workspace_bindings ORDER BY canonical_path LIMIT 10001")?;
    let mut rows = query.query([])?;
    let mut values = Vec::new();
    while let Some(row) = rows.next()? {
        ensure!(
            values.len() < 10_000,
            "workspace binding inventory exceeds bound"
        );
        let path: Vec<u8> = row.get(0)?;
        values.push(json!({"path":String::from_utf8_lossy(&path),"path_sha256":format!("{:x}",Sha256::digest(&path)),
            "workspace_id":uuid_column(row,1)?,"revision":row.get::<_,u64>(2)?}));
    }
    Ok(json!(values))
}
pub(super) fn audit_directory(data: &Path, kind: &str, operation: Uuid) -> Result<PathBuf> {
    ensure!(
        matches!(kind, "workspace-relocation" | "workspace-identities"),
        "unknown workspace audit kind"
    );
    let maintenance = data.join("maintenance");
    private_dir(&maintenance)?;
    let audit_root = maintenance.join(kind);
    private_dir(&audit_root)?;
    let audit = audit_root.join(operation.to_string());
    private_dir(&audit)?;
    Ok(audit)
}
