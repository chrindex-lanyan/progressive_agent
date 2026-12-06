//! Compare a verified offline-backup/1 or /2 snapshot with current persisted data.
//! The caller owns the source instance lock and a read-only SQLite transaction.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;

const MANIFEST: &str = "manifest.json";
const MAX_FILES: usize = 10_000;
const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_MANIFEST: u64 = 16 * 1024 * 1024;
const MAX_ATTACHMENT_VERIFICATION_JOURNAL: u64 = 128 * 1024 * 1024;

#[derive(Deserialize, Serialize, PartialEq, Eq, Clone)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    sha256: String,
    bytes: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Database {
    path: String,
    user_version: u32,
    sha256: String,
    bytes: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    schema: String,
    created_at: String,
    user_version: u32,
    sqlite: Database,
    files: Vec<Entry>,
    file_count: usize,
    total_bytes: u64,
    excluded: Vec<String>,
    config: Option<Entry>,
    #[serde(rename = "limits")]
    _limits: Option<Value>,
}
#[derive(Clone, PartialEq, Eq)]
struct Stamp(u64, u64, u32, u64, u64, i64, i64, i64, i64);
fn stamp(metadata: &fs::Metadata) -> Stamp {
    Stamp(
        metadata.dev(),
        metadata.ino(),
        metadata.mode(),
        metadata.nlink(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}
fn relative(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty()
            && !path.contains('\\')
            && path
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != ".."),
        "invalid backup relative path"
    );
    Ok(())
}
fn sensitive_directory(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "credentials"
            | "provider-credentials"
            | "keys"
            | "provider-keys"
            | "logs"
            | "tmp"
            | "temp"
            | "transient"
            | "exports"
            | "export"
    )
}
fn sensitive_file(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "ingress-token"
            | ".env"
            | "instance.lock"
            | "storage.sqlite3-wal"
            | "storage.sqlite3-shm"
            | "storage.sqlite3-journal"
    ) || [".key", ".pem", ".secret", ".token"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}
#[derive(PartialEq, Eq)]
struct Tree {
    identities: BTreeMap<String, Stamp>,
    files: BTreeSet<String>,
    excluded: BTreeSet<String>,
}
fn tree(root: &Path, source: bool) -> Result<Tree> {
    retention::directory(root)?;
    let mut result = Tree {
        identities: BTreeMap::new(),
        files: BTreeSet::new(),
        excluded: BTreeSet::new(),
    };
    result
        .identities
        .insert(String::new(), stamp(&fs::symlink_metadata(root)?));
    let mut pending = vec![(root.to_path_buf(), String::new(), 0usize)];
    let mut nodes = 0usize;
    let mut bytes = 0u64;
    while let Some((directory, prefix, depth)) = pending.pop() {
        ensure!(depth <= 64, "backup directory nesting exceeds limit");
        for entry in fs::read_dir(&directory)? {
            nodes += 1;
            ensure!(nodes <= MAX_FILES, "backup tree exceeds entry limit");
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("non-UTF-8 backup path"))?;
            let path = entry.path();
            let rel = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            relative(&rel)?;
            let metadata = fs::symlink_metadata(&path)?;
            ensure!(
                !metadata.file_type().is_symlink(),
                "backup/source tree contains a symlink"
            );
            ensure!(
                metadata.is_file() || metadata.is_dir(),
                "backup/source tree contains a special file"
            );
            let excluded = if metadata.is_dir() {
                sensitive_directory(&name)
            } else {
                sensitive_directory(&name)
                    || sensitive_file(&name)
                    || (prefix.is_empty() && name == MANIFEST)
            };
            if source && excluded {
                result.excluded.insert(rel);
                continue;
            }
            if !source && rel != MANIFEST {
                ensure!(
                    !excluded,
                    "backup contains excluded credential or transient data"
                );
            }
            result.identities.insert(rel.clone(), stamp(&metadata));
            if metadata.is_dir() {
                retention::directory(&path)?;
                pending.push((path, rel, depth + 1));
            } else {
                check_private_file(&path)?;
                ensure!(
                    metadata.len() <= MAX_FILE_BYTES,
                    "backup file exceeds byte limit"
                );
                bytes = bytes
                    .checked_add(metadata.len())
                    .context("backup size overflow")?;
                ensure!(
                    bytes <= MAX_BYTES + MAX_MANIFEST,
                    "backup tree exceeds total byte limit"
                );
                if !(source && rel == DATABASE_NAME) {
                    result.files.insert(rel);
                }
            }
        }
    }
    Ok(result)
}
fn digest_file(path: &Path, limit: u64) -> Result<(String, u64)> {
    let mut file = retention::open_existing(path, false)?;
    let before = stamp(&file.metadata()?);
    ensure!(before.4 <= limit, "backup file exceeds byte limit");
    let mut digest = Sha256::new();
    let mut bytes = 0u64;
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        bytes = bytes
            .checked_add(count as u64)
            .context("backup byte count overflow")?;
        ensure!(bytes <= limit, "backup file grew beyond limit");
        digest.update(&buffer[..count]);
    }
    ensure!(
        bytes == before.4
            && stamp(&file.metadata()?) == before
            && stamp(&fs::symlink_metadata(path)?) == before,
        "backup file changed while hashing"
    );
    Ok((format!("{:x}", digest.finalize()), bytes))
}
fn read_manifest(root: &Path) -> Result<(Manifest, String)> {
    let path = root.join(MANIFEST);
    let mut file = retention::open_existing(&path, false)?;
    let before = stamp(&file.metadata()?);
    ensure!(before.4 <= MAX_MANIFEST, "backup manifest exceeds limit");
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == before.4
            && stamp(&file.metadata()?) == before
            && stamp(&fs::symlink_metadata(path)?) == before,
        "backup manifest changed while reading"
    );
    Ok((
        serde_json::from_slice(&bytes)?,
        format!("{:x}", Sha256::digest(&bytes)),
    ))
}
fn verify_input_documents(
    db: &Connection,
    root: &Path,
    entries: &BTreeMap<String, &Entry>,
) -> Result<usize> {
    // Inspect every completed session so a deleted attachment row cannot
    // hide a surviving journal attachment from semantic verification.
    let mut sessions = db.prepare(
        "SELECT o.session_id FROM operations o WHERE o.state='completed'
         UNION SELECT d.session_id FROM input_documents d ORDER BY 1",
    )?;
    let mut rows = sessions.query([])?;
    let mut verified = 0usize;
    while let Some(row) = rows.next()? {
        let session_id = uuid_column(row, 0)?;
        let session = db.query_row(
            "SELECT id,workspace_id,title,status,created_at,updated_at,interactive FROM sessions WHERE id=?1",
            [session_id.to_string()],session_row,
        )?;
        let operation = db.query_row(
            "SELECT operation_id,workspace_id,digest,session_id,event_id,state,event_json FROM operations WHERE session_id=?1",
            [session_id.to_string()],operation_row,
        )?;
        validate_operation(&operation, &session)?;
        ensure!(
            operation.state == "completed",
            "attachment session creation is not committed"
        );
        let head: (u64, String, String) = db.query_row(
            "SELECT seq,event_id,digest FROM journal_heads WHERE session_id=?1",
            [session_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let journal = root
            .join("sessions")
            .join(session_id.to_string())
            .join("events.jsonl");
        ensure!(
            retention::open_existing(&journal, false)?.metadata()?.len()
                <= MAX_ATTACHMENT_VERIFICATION_JOURNAL,
            "backup attachment semantic verification journal exceeds 128 MiB"
        );
        let history = scan_journal(
            &journal,
            session_id,
            false,
            &operation.event,
            head.0,
            Some(head.clone()),
        )?;
        verify_events(&history, &operation)?;
        ensure!(
            projected_session_title(&history)? == session.title,
            "session title projection differs from backup journal"
        );
        let last = history.last().context("missing input document journal")?;
        ensure!(
            last.seq.parse::<u64>()? == head.0
                && last.event_id.to_string() == head.1
                && event_digest(last)? == head.2,
            "input document journal head differs from archive database"
        );

        let mut documents = input_documents::document_rows(db, session_id, None)?;
        let mut query = db.prepare(
            "SELECT i.id,i.session_id,i.operation_id,i.content,i.created_at,i.consumed_by,i.origin,i.images_json
             FROM inputs i WHERE i.session_id=?1
               AND EXISTS(SELECT 1 FROM input_documents d WHERE d.input_id=i.id AND d.session_id=i.session_id)"
        )?;
        let input_rows = query.query_map([session_id.to_string()], input_row)?;
        let mut inputs = Vec::new();
        for input in input_rows {
            let mut input = input?;
            input.documents = documents
                .remove(&input.id)
                .context("missing attachment relation")?;
            inputs.push(input);
        }
        ensure!(documents.is_empty(), "attachment relation has no input");
        let asset_entry = |reference: &AssetRef| -> Result<&Entry> {
            Storage::validate_asset_reference(reference)?;
            let name = format!("assets/{}/{}", session.workspace_id, reference.sha256);
            let entry = entries
                .get(&name)
                .context("backup omits input document asset")?;
            ensure!(
                entry.bytes == reference.bytes && entry.sha256 == reference.sha256,
                "backup input document asset identity differs"
            );
            Ok(entry)
        };
        let read = |reference: &AssetRef| -> std::result::Result<Vec<u8>, RpcError> {
            let entry = asset_entry(reference).map_err(storage_error)?;
            let file =
                retention::open_existing(&root.join(&entry.path), false).map_err(storage_error)?;
            let mut bytes = Vec::new();
            file.take(reference.bytes + 1)
                .read_to_end(&mut bytes)
                .map_err(storage_error)?;
            Ok(bytes)
        };
        input_documents::verify_history(session_id, &inputs, &history, &read, &mut |reference| {
            asset_entry(reference).map_err(storage_error)?;
            verified += 1;
            Ok(())
        })?;
    }
    Ok(verified)
}

fn matches(entry: &Entry, path: &Path) -> Result<()> {
    let (digest, bytes) = digest_file(path, MAX_FILE_BYTES)?;
    ensure!(
        entry.bytes == bytes && entry.sha256 == digest,
        "backup/source file content mismatch: {}",
        entry.path
    );
    Ok(())
}

fn has_private_evidence(path: &Path) -> Result<bool> {
    use std::io::BufRead as _;
    let file = retention::open_existing(path, false)?;
    let mut reader = std::io::BufReader::new(file);
    let mut found = false;
    loop {
        let mut line = Vec::new();
        let size = std::io::Read::by_ref(&mut reader)
            .take(MAX_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if size == 0 {
            break;
        }
        ensure!(size <= MAX_LINE_BYTES, "backup journal line exceeds limit");
        let event: JournalEvent = serde_json::from_slice(&line)?;
        found |= crate::root_images::has_root_image_evidence(&event)
            || crate::remote_ssh_records::has_evidence(&event);
    }
    Ok(found)
}

fn verify_private_root_images(
    db: &Connection,
    root: &Path,
    entries: &BTreeMap<String, &Entry>,
    format: u32,
) -> Result<(usize, usize)> {
    let inventory =
        root_images::inventory(root, &|| Ok(())).map_err(|e| anyhow::anyhow!(e.message))?;
    ensure!(
        format == 2 || inventory.is_empty(),
        "private root images require offline-backup/2"
    );
    for file in &inventory {
        let entry = entries
            .get(&file.relative_path)
            .context("private file missing from manifest")?;
        ensure!(
            entry.sha256 == file.sha256 && entry.bytes == file.bytes,
            "private file inventory differs"
        );
        let workspace:Option<String>=db.query_row(
            "SELECT workspace_id FROM sessions WHERE id=?1 UNION SELECT workspace_id FROM session_retirements WHERE session_id=?1",
            [file.session.to_string()],|row|row.get(0)).optional()?;
        ensure!(
            workspace.as_deref() == Some(file.workspace.to_string().as_str()),
            "private file owner is absent"
        );
    }
    let mut sessions = db
        .prepare("SELECT session_id FROM operations WHERE state='completed' ORDER BY session_id")?;
    let ids = sessions
        .query_map([], |row| uuid_column(row, 0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut verified = 0usize;
    let mut ssh_verified = 0usize;
    for id in ids {
        let session=db.query_row(
            "SELECT id,workspace_id,title,status,created_at,updated_at,interactive FROM sessions WHERE id=?1",
            [id.to_string()],session_row)?;
        let operation=db.query_row(
            "SELECT operation_id,workspace_id,digest,session_id,event_id,state,event_json FROM operations WHERE session_id=?1",
            [id.to_string()],operation_row)?;
        validate_operation(&operation, &session)?;
        let head: (u64, String, String) = db.query_row(
            "SELECT seq,event_id,digest FROM journal_heads WHERE session_id=?1",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let path = root
            .join("sessions")
            .join(id.to_string())
            .join("events.jsonl");
        let has_file = inventory
            .iter()
            .any(|file| file.session == id && file.workspace == session.workspace_id);
        if !has_file && !has_private_evidence(&path)? {
            continue;
        }
        ensure!(
            retention::open_existing(&path, false)?.metadata()?.len()
                <= MAX_ATTACHMENT_VERIFICATION_JOURNAL,
            "private image verification journal exceeds limit"
        );
        let history = scan_journal(
            &path,
            id,
            false,
            &operation.event,
            head.0,
            Some(head.clone()),
        )?;
        verify_events(&history, &operation)?;
        ensure!(
            projected_session_title(&history)? == session.title,
            "session title projection differs from backup journal"
        );
        let last = history.last().context("missing private image journal")?;
        ensure!(
            last.seq.parse::<u64>()? == head.0
                && last.event_id.to_string() == head.1
                && event_digest(last)? == head.2,
            "private image journal head mismatch"
        );
        let candidates = history.iter().any(|event| {
            event.payload.get("root_image").is_some()
                || event.payload["method"] == crate::root_images::METHOD
                || event.payload["source_permissions"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|r| r["access"] == "image_read"))
        });
        ensure!(
            format == 2 || !candidates,
            "legacy backup contains private image evidence"
        );
        let read_ordinary = |reference: &AssetRef| -> Result<Vec<u8>, RpcError> {
            let entry = entries
                .get(&format!(
                    "assets/{}/{}",
                    session.workspace_id, reference.sha256
                ))
                .ok_or_else(|| storage_error("backup manifest asset is missing"))?;
            if entry.sha256 != reference.sha256 || entry.bytes != reference.bytes {
                return Err(storage_error("backup asset mismatch"));
            }
            let mut bytes = Vec::new();
            retention::open_existing(&root.join(&entry.path), false)
                .map_err(storage_error)?
                .take(reference.bytes + 1)
                .read_to_end(&mut bytes)
                .map_err(storage_error)?;
            Ok(bytes)
        };
        let bindings = crate::root_images::verify_root_image_bindings(
            session.workspace_id,
            id,
            &history,
            &read_ordinary,
        )
        .map_err(|e| anyhow::anyhow!(e.message))?;
        for image in bindings.values() {
            let reference = image.private_ref();
            let entry = entries
                .get(&reference.relative_path())
                .context("private image missing from backup")?;
            ensure!(
                entry.sha256 == reference.sha256() && entry.bytes == reference.bytes(),
                "private image manifest mismatch"
            );
            Storage::read_private_root_image_at(root, image, &|| Ok(()))
                .map_err(|e| anyhow::anyhow!(e.message))?;
            verified += 1;
        }
        let ssh = crate::remote_ssh_records::verify_audits(
            session.workspace_id,
            id,
            &history,
            &read_ordinary,
            &|| Ok(()),
        )
        .map_err(|e| anyhow::anyhow!(e.message))?;
        ssh_verified += ssh.len();
        if !bindings.is_empty()
            || !ssh.is_empty()
            || history.iter().any(|e| {
                e.payload
                    .get(crate::projection::shared_images::MARKER)
                    .is_some()
            })
        {
            let replay = crate::projection::replay_events_with_root_images(
                id,
                session.workspace_id,
                &history,
                &read_ordinary,
                &|bound| Storage::read_private_root_image_at(root, bound, &|| Ok(())),
                &|image| read_ordinary(&image.reference),
            )
            .map_err(|e| anyhow::anyhow!(e.message))?;
            ensure!(
                replay["replayable"] == true,
                "private image request replay is not exact"
            );
        }
    }
    Ok((verified, ssh_verified))
}

pub(super) fn verify(storage: &Storage, path: &Path) -> Result<Value> {
    verify_inner(storage, path, true)
}
/// Integrity of the originally preserved artifact after release changed the source.
pub(super) fn verify_artifact(storage: &Storage, path: &Path) -> Result<Value> {
    verify_inner(storage, path, false)
}
fn verify_inner(storage: &Storage, path: &Path, compare_current: bool) -> Result<Value> {
    retention::directory(path)?;
    let root = fs::canonicalize(path)?;
    ensure!(
        !root.starts_with(&storage.data_dir) && !storage.data_dir.starts_with(&root),
        "backup and source data directories must not overlap"
    );
    let initial = tree(&root, false)?;
    let source = if compare_current {
        Some(tree(&storage.data_dir, true)?)
    } else {
        None
    };
    let (manifest, manifest_sha256) = read_manifest(&root)?;
    ensure!(
        matches!(manifest.format, 1 | 2)
            && manifest.schema == format!("offline-backup/{}", manifest.format)
            && !manifest.created_at.is_empty(),
        "unsupported backup manifest"
    );
    ensure!(
        (22..=DATABASE_SCHEMA_VERSION).contains(&manifest.user_version)
            && (!compare_current || manifest.user_version == storage.schema_version()),
        "backup schema {} does not match supported schemas 22 through {} or current source schema {}",
        manifest.user_version,
        DATABASE_SCHEMA_VERSION,
        storage.schema_version()
    );
    ensure!(
        manifest.files.len() == manifest.file_count
            && manifest.file_count > 0
            && manifest.file_count <= MAX_FILES
            && manifest.total_bytes <= MAX_BYTES,
        "backup manifest limits or file count mismatch"
    );
    let mut entries = BTreeMap::new();
    let mut total = 0u64;
    let mut directories = BTreeSet::new();
    for entry in &manifest.files {
        relative(&entry.path)?;
        ensure!(
            entry.path != MANIFEST
                && entry.bytes <= MAX_FILE_BYTES
                && entry.sha256.len() == 64
                && entry
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid backup file entry"
        );
        total = total
            .checked_add(entry.bytes)
            .context("backup total overflow")?;
        ensure!(total <= MAX_BYTES, "backup total exceeds limit");
        ensure!(
            entries.insert(entry.path.clone(), entry).is_none(),
            "duplicate backup path"
        );
        let mut parent = Path::new(&entry.path).parent();
        while let Some(p) = parent.filter(|p| !p.as_os_str().is_empty()) {
            directories.insert(p.to_str().context("non-UTF-8 parent")?.to_owned());
            parent = p.parent();
        }
    }
    ensure!(total == manifest.total_bytes, "backup total byte mismatch");
    let expected_files = entries
        .keys()
        .cloned()
        .chain([MANIFEST.to_owned()])
        .collect();
    ensure!(
        initial.files == expected_files,
        "backup has missing or unlisted files"
    );
    let actual_directories: BTreeSet<String> = initial
        .identities
        .keys()
        .filter(|p| !p.is_empty() && !initial.files.contains(*p))
        .cloned()
        .collect();
    ensure!(
        actual_directories == directories,
        "backup contains unlisted directories"
    );
    for excluded in &manifest.excluded {
        relative(excluded)?;
    }
    let database = entries
        .get(DATABASE_NAME)
        .context("backup database is missing")?;
    ensure!(
        manifest.sqlite.path == DATABASE_NAME
            && manifest.sqlite.user_version == manifest.user_version
            && manifest.sqlite.bytes == database.bytes
            && manifest.sqlite.sha256 == database.sha256,
        "backup SQLite metadata mismatch"
    );
    let mut persisted: BTreeSet<String> = entries
        .keys()
        .filter(|p| p.as_str() != DATABASE_NAME)
        .cloned()
        .collect();
    if let Some(config) = &manifest.config {
        relative(&config.path)?;
        ensure!(
            config.path.starts_with("config/")
                && config.path.split('/').count() == 2
                && entries.get(&config.path) == Some(&config)
                && source
                    .as_ref()
                    .is_none_or(|s| !s.files.contains(&config.path)),
            "invalid or overlapping optional configuration file"
        );
        persisted.remove(&config.path);
    }
    if let Some(source) = &source {
        ensure!(
            persisted == source.files,
            "backup does not cover all current persisted files"
        );
    }
    for entry in entries.values() {
        matches(entry, &root.join(&entry.path))?;
    }
    if let Some(source) = &source {
        for rel in &source.files {
            matches(entries[rel], &storage.data_dir.join(rel))?;
        }
    }
    let db_path = root.join(DATABASE_NAME);
    let file = retention::open_existing(&db_path, false)?;
    let before = stamp(&file.metadata()?);
    // Keep the private file open and check all identities after querying.
    // Immutable reads avoid modifying the backup or consulting SQLite sidecars.
    let db = Connection::open_with_flags(
        format!("file:/proc/self/fd/{}?immutable=1", file.as_raw_fd()),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY; BEGIN DEFERRED TRANSACTION;")?;
    let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        version == manifest.user_version,
        "backup database version mismatch"
    );
    let integrity: String = db.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    ensure!(integrity == "ok", "backup database integrity check failed");
    ensure!(
        db.prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_none(),
        "backup database foreign key check failed"
    );
    ensure!(
        manifest.format != 1 || version <= 25,
        "private image schema requires offline-backup/2"
    );
    let (private_images, ssh_access) =
        verify_private_root_images(&db, &root, &entries, manifest.format)?;
    let document_attachments = if version >= 25 {
        Some(verify_input_documents(&db, &root, &entries)?)
    } else {
        None
    };
    if version >= 32 {
        super::attachment_grants::verify_offline(&db)?;
    }
    if version >= 37 {
        super::asset_grants::verify_offline(&db)?;
    }
    let archived = retention::database_fingerprint(&db)?;
    if compare_current {
        ensure!(
            archived == retention::database_fingerprint(&storage.db)?,
            "backup database differs from current logical data"
        );
    }
    drop(db);
    ensure!(
        stamp(&file.metadata()?) == before && stamp(&fs::symlink_metadata(&db_path)?) == before,
        "backup database changed during inspection"
    );
    ensure!(
        tree(&root, false)? == initial
            && (source.is_none() || Some(tree(&storage.data_dir, true)?) == source)
            && fs::canonicalize(path)? == root,
        "backup/source paths changed during inspection"
    );
    let mut proof = json!({"format":manifest.format,"schema":manifest.schema,"manifest_sha256":manifest_sha256,
        "database_sha256":archived,"matched_persisted_files":source.as_ref().map(|s|s.files.len()+1),
        "backup_file_count":manifest.file_count,"backup_bytes":manifest.total_bytes,
        "full_database_backup":true,"current_data_verified":compare_current,
        "excluded":source.as_ref().map(|s|&s.excluded),"deletion_authority":false});
    if let Some(count) = document_attachments {
        proof["document_attachments_verified"] = json!(count);
    }
    proof["private_root_images_verified"] = json!(private_images);
    proof["ssh_access_audits_verified"] = json!(ssh_access);
    proof["proof_sha256"] = json!(format!("{:x}", Sha256::digest(serde_json::to_vec(&proof)?)));
    Ok(proof)
}

#[cfg(test)]
#[path = "../../tests/unit/storage/backup_verification.rs"]
mod tests;
