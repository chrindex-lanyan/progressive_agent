//! Offline asset maintenance. This module can only acquire its own instance lock;
//! it cannot collect from a live Storage or infer permissions from shared bytes.
use super::*;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

const MAX_FILES: usize = 10_000;
const MAX_SCAN_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ROWS: usize = 1_000_000;
type Key = (Uuid, String);
type DebugCutoff = Option<chrono::DateTime<Utc>>;

fn debug_cutoff(value: Option<&str>) -> Result<DebugCutoff> {
    value
        .map(|text| {
            let cutoff = chrono::DateTime::parse_from_rfc3339(text)
                .context("debug cutoff must be an RFC3339 timestamp")?
                .with_timezone(&Utc);
            ensure!(
                cutoff.timestamp_subsec_nanos() < 1_000_000_000,
                "debug cutoff cannot be a leap second"
            );
            ensure!(
                cutoff <= Utc::now(),
                "debug cutoff must not be in the future"
            );
            Ok(cutoff)
        })
        .transpose()
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    mode: u32,
    links: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}
impl Stamp {
    fn read(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            mode: metadata.mode(),
            links: metadata.nlink(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

struct Object {
    reference: AssetRef,
    stamp: Stamp,
    children: BTreeSet<String>,
    owners: BTreeSet<String>,
}
struct Scan {
    objects: BTreeMap<Key, Object>,
    private_images: BTreeMap<String, (root_images::PrivateFile, BTreeSet<String>)>,
    by_hash: BTreeMap<String, Vec<Uuid>>,
    source: Sha256,
    scanned_bytes: u64,
    rows: usize,
}
impl Scan {
    fn consume(&mut self, size: usize) -> Result<()> {
        self.scanned_bytes = self
            .scanned_bytes
            .checked_add(size as u64)
            .context("scan size overflow")?;
        ensure!(
            self.scanned_bytes <= MAX_SCAN_BYTES,
            "asset maintenance exceeds scan budget"
        );
        Ok(())
    }
    fn fingerprint(&mut self, bytes: &[u8]) {
        self.source.update((bytes.len() as u64).to_le_bytes());
        self.source.update(bytes);
    }
    fn mark(&mut self, workspace: Option<Uuid>, hashes: &BTreeSet<String>, owner: &str) {
        for hash in hashes {
            if let Some(ids) = self.by_hash.get(hash) {
                for id in ids {
                    if workspace.is_none_or(|expected| expected == *id) {
                        self.objects
                            .get_mut(&(*id, hash.clone()))
                            .expect("indexed asset")
                            .owners
                            .insert(owner.to_owned());
                    }
                }
            }
        }
    }
    fn require(&mut self, workspace: Uuid, reference: &AssetRef, owner: &str) -> Result<()> {
        Storage::validate_asset_reference(reference)?;
        let object = self
            .objects
            .get_mut(&(workspace, reference.sha256.clone()))
            .context("referenced asset is missing; collection refused")?;
        ensure!(
            object.reference.bytes == reference.bytes,
            "referenced asset length mismatch"
        );
        object.owners.insert(owner.to_owned());
        Ok(())
    }
}

pub(super) fn directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "maintenance requires an ordinary directory"
    );
    check_mode(&metadata, path, 0o700)
}
pub(super) fn open_existing(path: &Path, writable: bool) -> Result<File> {
    check_private_file(path)?;
    let before = Stamp::read(&fs::symlink_metadata(path)?);
    let file = OpenOptions::new()
        .read(true)
        .write(writable)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    ensure!(
        before == Stamp::read(&file.metadata()?)
            && before == Stamp::read(&fs::symlink_metadata(path)?),
        "maintenance file changed while opening"
    );
    Ok(file)
}
/// Conservative hash/UUID spelling recognition, including truncated nested JSON.
/// This only decodes ASCII identifier characters and cannot repair a record.
pub(super) fn decode_reference_escapes(bytes: &[u8]) -> Option<Vec<u8>> {
    if !bytes.windows(2).any(|pair| pair == b"\\u") {
        return None;
    }
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    let mut changed = false;
    while index < bytes.len() {
        let start = index;
        while bytes.get(index) == Some(&b'\\') {
            index += 1;
        }
        if index > start && bytes.get(index) == Some(&b'u') && index + 5 <= bytes.len() {
            let value = bytes[index + 1..index + 5]
                .iter()
                .try_fold(0u32, |n, b| (*b as char).to_digit(16).map(|v| (n << 4) | v));
            if let Some(value) = value
                && value <= 127
                && ((value as u8).is_ascii_hexdigit() || value == u32::from(b'-'))
            {
                decoded.push(value as u8);
                index += 5;
                changed = true;
                continue;
            }
        }
        if index > start {
            decoded.extend_from_slice(&bytes[start..index]);
        }
        if index < bytes.len() {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    changed.then_some(decoded)
}
fn hash_strings(bytes: &[u8], hashes: &mut BTreeSet<String>) {
    for run in bytes.split(|b| !b.is_ascii_digit() && !(b'a'..=b'f').contains(b)) {
        if run.len() == 64 {
            hashes.insert(String::from_utf8(run.to_vec()).expect("ASCII digest"));
        }
    }
}
fn value_hashes(
    value: &Value,
    hashes: &mut BTreeSet<String>,
    budget: &mut u64,
    depth: usize,
) -> Result<()> {
    ensure!(depth <= 64, "retention value nesting exceeds bound");
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                hash_strings(key.as_bytes(), hashes);
                value_hashes(value, hashes, budget, depth + 1)?;
            }
        }
        Value::Array(values) => {
            for value in values {
                value_hashes(value, hashes, budget, depth + 1)?;
            }
        }
        Value::String(text) => {
            *budget = budget
                .checked_sub(text.len() as u64)
                .context("nested retention JSON exceeds scan budget")?;
            hash_strings(text.as_bytes(), hashes);
            if matches!(
                text.trim_start().as_bytes().first(),
                Some(b'{' | b'[' | b'"')
            ) && let Ok(nested) = serde_json::from_str::<Value>(text)
            {
                value_hashes(&nested, hashes, budget, depth + 1)?;
            }
        }
        _ => {}
    }
    ensure!(
        hashes.len() <= MAX_FILES,
        "retention reference count exceeds bound"
    );
    Ok(())
}
pub(super) fn references(bytes: &[u8]) -> Result<BTreeSet<String>> {
    let mut hashes = BTreeSet::new();
    hash_strings(bytes, &mut hashes);
    if let Some(decoded) = decode_reference_escapes(bytes) {
        hash_strings(&decoded, &mut hashes);
    }
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        let mut budget = MAX_SCAN_BYTES;
        value_hashes(&value, &mut hashes, &mut budget, 0)?;
    }
    ensure!(
        hashes.len() <= MAX_FILES,
        "retention reference count exceeds bound"
    );
    Ok(hashes)
}

pub(super) fn open_offline(data: &Path) -> Result<Storage> {
    open_offline_inner(data, true)
}

pub(super) fn open_for_relocation(data: &Path) -> Result<Storage> {
    // A missing root may have to be rebound before ordinary Core recovery can
    // run. This mode never collects assets or repairs business state.
    open_offline_inner(data, false)
}

fn open_offline_inner(data: &Path, require_settled: bool) -> Result<Storage> {
    directory(data)?;
    let data_dir = fs::canonicalize(data)?;
    let lock_path = data_dir.join("instance.lock");
    let file = if require_settled {
        open_existing(&lock_path, true)?
    } else {
        // Offline backup excludes instance.lock. Relocation must work before
        // Core can open a missing old root; never bootstrap a database here.
        open_existing(&data_dir.join(DATABASE_NAME), false)?;
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&lock_path)
        {
            Ok(file) => {
                file.sync_all()?;
                sync_dir(&data_dir)?;
                file
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                open_existing(&lock_path, true)?
            }
            Err(error) => return Err(error.into()),
        }
    };
    FileExt::try_lock_exclusive(&file)
        .context("stop Core before offline maintenance: instance lock is held")?;
    let lock = InstanceLock(file);
    ensure!(
        Stamp::read(&lock.0.metadata()?)
            == Stamp::read(&fs::symlink_metadata(data_dir.join("instance.lock"))?),
        "instance lock was replaced"
    );
    let mut database_bytes = 0u64;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = data_dir.join(format!("{DATABASE_NAME}{suffix}"));
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                let file = open_existing(&path, false)?;
                database_bytes = database_bytes
                    .checked_add(file.metadata()?.len())
                    .context("database size overflow")?;
                ensure!(
                    database_bytes <= MAX_SCAN_BYTES,
                    "database maintenance exceeds size bound"
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !suffix.is_empty() => {}
            Err(error) => return Err(error.into()),
        }
    }
    let db = Connection::open_with_flags(
        data_dir.join(DATABASE_NAME),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")?;
    let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        (20..=DATABASE_SCHEMA_VERSION).contains(&version),
        "offline maintenance requires schema 20 through {}; actual schema {}; no migration is performed",
        DATABASE_SCHEMA_VERSION,
        version
    );
    let integrity: String = db.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    ensure!(integrity == "ok", "database integrity check failed");
    ensure!(
        db.prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_none(),
        "database foreign key check failed"
    );
    for table in ["operations", "business_audits"] {
        let pending: bool = db.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE state != 'completed')"),
            [],
            |r| r.get(0),
        )?;
        ensure!(
            !require_settled || !pending,
            "prepared business state requires Core recovery before maintenance"
        );
    }
    Ok(Storage {
        db,
        _lock: lock,
        host_global_scope_id: None,
        data_dir,
        workspace_id: Uuid::nil(),
        workspace_gate: crate::workspace_gate::WorkspaceGate::new(true),
        workspace_root: None,
        poisoned: Arc::new(AtomicBool::new(false)),
        asset_pages: Default::default(),
        boundaries: HashMap::new(),
        recent: Default::default(),
        archive_sweep: None,
        journal_cache: Vec::new(),
        journal_cache_max_bytes: 0,
        oversized_journal: None,
        verified_large_append: None,
        checked_frames: Default::default(),
        #[cfg(test)]
        journal_full_scans: 0,
        #[cfg(test)]
        journal_cache_measured_events: 0,
        transcript_boundaries: Default::default(),
        transcript_pages: Default::default(),
        event_window: None,
        state_history: None,
        history_index: history_index::HistoryIndex::default(),
    })
}

fn private_objects(storage: &Storage, scan: &mut Scan, workspaces: &BTreeSet<Uuid>) -> Result<()> {
    for file in root_images::inventory(&storage.data_dir, &|| Ok(()))
        .map_err(|e| anyhow::anyhow!(e.message))?
    {
        ensure!(
            workspaces.contains(&file.workspace),
            "unknown private image workspace"
        );
        let owner:Option<String>=storage.db.query_row(
            "SELECT workspace_id FROM sessions WHERE id=?1 UNION SELECT workspace_id FROM session_retirements WHERE session_id=?1",
            [file.session.to_string()],|r|r.get(0)).optional()?;
        ensure!(
            owner.as_deref() == Some(file.workspace.to_string().as_str()),
            "unknown private image session owner"
        );
        scan.consume(file.bytes as usize)?;
        scan.fingerprint(file.relative_path.as_bytes());
        scan.fingerprint(file.sha256.as_bytes());
        scan.fingerprint(&serde_json::to_vec(&Stamp::read(&file.metadata))?);
        scan.private_images
            .insert(file.relative_path.clone(), (file, BTreeSet::new()));
    }
    Ok(())
}

fn objects(storage: &mut Storage, scan: &mut Scan, workspaces: &BTreeSet<Uuid>) -> Result<()> {
    let root = storage.data_dir.join("assets");
    match fs::symlink_metadata(&root) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
        Ok(_) => directory(&root)?,
    }
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid asset workspace name"))?;
        let id: Uuid = name.parse().context("invalid asset workspace identity")?;
        ensure!(
            id.to_string() == name && workspaces.contains(&id),
            "unknown asset workspace"
        );
        directory(&entry.path())?;
        storage.workspace_id = id;
        for entry in fs::read_dir(entry.path())? {
            let path = entry?.path();
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .context("invalid asset name")?;
            let file = open_existing(&path, false)?;
            let stamp = Stamp::read(&file.metadata()?);
            let reference = AssetRef {
                sha256: name.to_owned(),
                bytes: stamp.size,
            };
            Storage::validate_asset_reference(&reference)
                .context("invalid or pending asset; Core recovery may be required")?;
            scan.consume(stamp.size as usize)?;
            let mut bytes = Vec::new();
            file.take(MAX_ASSET_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() as u64 == reference.bytes
                    && format!("{:x}", Sha256::digest(&bytes)) == reference.sha256,
                "asset integrity check failed"
            );
            ensure!(
                stamp == Stamp::read(&fs::symlink_metadata(&path)?),
                "asset changed during maintenance scan"
            );
            let children = references(&bytes)?;
            scan.by_hash
                .entry(reference.sha256.clone())
                .or_default()
                .push(id);
            scan.objects.insert(
                (id, reference.sha256.clone()),
                Object {
                    reference,
                    stamp,
                    children,
                    owners: BTreeSet::new(),
                },
            );
            ensure!(
                scan.objects.len() <= MAX_FILES,
                "asset maintenance file count exceeds bound"
            );
        }
    }
    Ok(())
}

/// Content identity independent of SQLite pages, WAL placement, or file inode.
pub(super) fn database_fingerprint(db: &Connection) -> Result<String> {
    let mut scan = Scan {
        objects: BTreeMap::new(),
        private_images: BTreeMap::new(),
        by_hash: BTreeMap::new(),
        source: Sha256::new(),
        scanned_bytes: 0,
        rows: 0,
    };
    let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    scan.fingerprint(&version.to_le_bytes());
    database_roots(db, &mut scan)?;
    // Hidden row IDs (and SQLite's sequence table) also affect future behavior.
    // They are not part of SELECT * and cannot be inferred from visible columns.
    let tables: Vec<String> = db.prepare(
        "SELECT name FROM pragma_table_list WHERE schema='main' AND wr=0 AND name!='sqlite_schema' ORDER BY name"
    )?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    ensure!(tables.len() <= 128, "backup table count exceeds bound");
    for table in tables {
        ensure!(
            !table.is_empty()
                && table
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "unsupported backup table identifier"
        );
        let query = db.prepare(&format!("SELECT * FROM \"{table}\" LIMIT 0"))?;
        let columns: BTreeSet<String> = query
            .column_names()
            .iter()
            .map(|n| n.to_ascii_lowercase())
            .collect();
        ensure!(columns.len() <= 128, "backup column count exceeds bound");
        let alias = ["rowid", "_rowid_", "oid"]
            .into_iter()
            .find(|n| !columns.contains(*n))
            .context("backup table shadows all rowid aliases")?;
        drop(query);
        scan.fingerprint(table.as_bytes());
        let mut query = db.prepare(&format!(
            "SELECT {alias},* FROM \"{table}\" ORDER BY {alias}"
        ))?;
        let count = query.column_count();
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            scan.rows += 1;
            ensure!(
                scan.rows <= MAX_ROWS,
                "backup database row scan exceeds bound"
            );
            for index in 0..count {
                use rusqlite::types::ValueRef;
                let (tag, bytes) = match row.get_ref(index)? {
                    ValueRef::Null => (0, Vec::new()),
                    ValueRef::Integer(n) => (1, n.to_le_bytes().to_vec()),
                    ValueRef::Real(n) => (2, n.to_bits().to_le_bytes().to_vec()),
                    ValueRef::Text(bytes) => (3, bytes.to_vec()),
                    ValueRef::Blob(bytes) => (4, bytes.to_vec()),
                };
                scan.consume(bytes.len())?;
                scan.fingerprint(&[tag]);
                scan.fingerprint(&bytes);
            }
        }
    }
    Ok(format!("{:x}", scan.source.finalize()))
}

fn database_roots(db: &Connection, scan: &mut Scan) -> Result<()> {
    let version: u32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let definitions: Vec<(String, String, String)> = db
        .prepare("SELECT type,name,coalesce(sql,'') FROM sqlite_master ORDER BY type,name")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for definition in definitions {
        let bytes = serde_json::to_vec(&definition)?;
        scan.consume(bytes.len())?;
        scan.fingerprint(&bytes);
        scan.mark(None, &references(&bytes)?, "database:schema");
    }
    let schema: Vec<(String, String)> = db.prepare("SELECT name,coalesce(sql,'') FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    ensure!(schema.len() <= 128, "database table count exceeds bound");
    for (table, sql) in schema {
        ensure!(
            !table.is_empty()
                && table
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
            "unsupported maintenance table identifier"
        );
        scan.fingerprint(table.as_bytes());
        scan.fingerprint(sql.as_bytes());
        // FTS shadow tables include WITHOUT ROWID tables. Sort by every actual
        // column so the fingerprint covers them without inventing a rowid.
        let layout = db.prepare(&format!("SELECT * FROM \"{table}\" LIMIT 0"))?;
        let count = layout.column_count();
        let columns: Vec<String> = layout
            .column_names()
            .iter()
            .map(|s| s.to_string())
            .collect();
        drop(layout);
        ensure!(
            (1..=128).contains(&count),
            "maintenance column count exceeds bound"
        );
        let order = (1..=count)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let mut query = db.prepare(&format!("SELECT * FROM \"{table}\" ORDER BY {order}"))?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            scan.rows += 1;
            ensure!(
                scan.rows <= MAX_ROWS,
                "database maintenance row count exceeds bound"
            );
            for (index, column) in columns.iter().enumerate() {
                use rusqlite::types::ValueRef;
                let (tag, bytes) = match row.get_ref(index)? {
                    ValueRef::Null => (0, Vec::new()),
                    ValueRef::Integer(n) => (1, n.to_le_bytes().to_vec()),
                    ValueRef::Real(n) => (2, n.to_bits().to_le_bytes().to_vec()),
                    ValueRef::Text(bytes) => (3, bytes.to_vec()),
                    ValueRef::Blob(bytes) => (4, bytes.to_vec()),
                };
                scan.consume(bytes.len())?;
                scan.fingerprint(&[tag]);
                scan.fingerprint(&bytes);
                // Only the three typed v23 receipt digests are historical.
                // Legacy extension tables and future columns keep conservative roots.
                let historical_digest = version >= 23
                    && table == "session_retirements"
                    && matches!(
                        column.as_str(),
                        "plan_id" | "evidence_sha256" | "audit_sha256"
                    );
                if historical_digest {
                    ensure!(
                        tag == 3
                            && bytes.len() == 64
                            && bytes
                                .iter()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)),
                        "invalid historical retirement digest"
                    );
                }
                if tag >= 3 && !historical_digest {
                    scan.mark(None, &references(&bytes)?, &format!("database:{table}"));
                }
            }
        }
    }
    Ok(())
}

fn owned_artifacts(storage: &Storage, scan: &mut Scan) -> Result<()> {
    for (kind, query) in [
        (
            "job",
            "SELECT j.id,s.workspace_id,j.result_json FROM background_jobs j JOIN sessions s ON s.id=j.session_id WHERE j.result_json IS NOT NULL ORDER BY j.id",
        ),
        (
            "member_tool",
            "SELECT c.id,s.workspace_id,c.result_json FROM team_member_tool_calls c JOIN teams t ON t.id=c.team_id JOIN sessions s ON s.id=t.root_session_id WHERE c.result_json IS NOT NULL ORDER BY c.id",
        ),
    ] {
        let mut query = storage.db.prepare(query)?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let workspace = uuid_column(row, 1)?;
            let value: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
            ensure!(value.is_object(), "invalid durable artifact result");
            if let Some(artifacts) = value.get("artifacts") {
                for artifact in artifacts
                    .as_array()
                    .context("invalid durable artifact list")?
                {
                    let reference: AssetRef = serde_json::from_value(artifact["asset"].clone())?;
                    scan.require(workspace, &reference, &format!("{kind}:{id}"))?;
                }
            }
        }
    }
    Ok(())
}

fn journals(
    storage: &mut Storage,
    scan: &mut Scan,
    workspaces: &BTreeSet<Uuid>,
    cutoff: DebugCutoff,
) -> Result<(usize, Vec<Value>)> {
    let mut missing_debug: BTreeMap<Key, u64> = BTreeMap::new();
    let sessions: Vec<SessionInfo> = storage.db.prepare("SELECT id,workspace_id,title,status,created_at,updated_at,interactive FROM sessions ORDER BY id")?
        .query_map([], session_row)?.collect::<rusqlite::Result<_>>()?;
    ensure!(
        sessions.len() <= MAX_FILES,
        "maintenance session count exceeds bound"
    );
    let root = storage.data_dir.join("sessions");
    directory(&root)?;
    let ids: BTreeSet<_> = sessions.iter().map(|s| s.id.to_string()).collect();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        ensure!(
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| ids.contains(name)),
            "unknown session directory prevents collection"
        );
        directory(&entry.path())?;
    }
    for session in &sessions {
        ensure!(
            workspaces.contains(&session.workspace_id),
            "unknown session workspace"
        );
        storage.workspace_id = session.workspace_id;
        let session_dir = root.join(session.id.to_string());
        directory(&session_dir)?;
        // Recovered partial tails are still evidence. They cannot authorize
        // replay, but mentions in them conservatively pin existing objects.
        for entry in fs::read_dir(&session_dir)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("unknown session evidence filename"))?;
            if name == "events.jsonl" {
                continue;
            }
            let suffix = name
                .strip_prefix("events.partial-")
                .and_then(|s| s.strip_suffix(".bin"))
                .context("unknown session evidence prevents collection")?;
            ensure!(
                suffix
                    .parse::<Uuid>()
                    .is_ok_and(|id| id.to_string() == suffix),
                "unknown partial evidence identity"
            );
            let file = open_existing(&entry.path(), false)?;
            let stamp = Stamp::read(&file.metadata()?);
            ensure!(
                stamp.size <= MAX_LINE_BYTES as u64,
                "partial evidence exceeds bound"
            );
            scan.consume(stamp.size as usize)?;
            let mut bytes = Vec::new();
            file.take(MAX_LINE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() as u64 == stamp.size
                    && stamp == Stamp::read(&fs::symlink_metadata(entry.path())?),
                "partial evidence changed during scan"
            );
            scan.fingerprint(name.as_bytes());
            scan.fingerprint(&bytes);
            scan.mark(
                Some(session.workspace_id),
                &references(&bytes)?,
                &format!("recovery:{}", session.id),
            );
        }
        let path = storage.journal_path(session.id);
        let stamp = Stamp::read(&open_existing(&path, false)?.metadata()?);
        scan.consume(usize::try_from(stamp.size)?)?;
        let operation = storage
            .operation_for_session(session.id)?
            .context("missing session creation")?;
        validate_operation(&operation, session)?;
        let history = scan_journal(
            &path,
            session.id,
            false,
            &operation.event,
            storage.protected_seq(session.id, &operation)?,
            storage.journal_head(session.id)?,
        )?;
        verify_events(&history, &operation)?;
        storage.verify_head(session.id, &history)?;
        let last = history.last().context("missing session history")?;
        ensure!(
            storage.journal_head(session.id)?
                == Some((
                    last.seq.parse()?,
                    last.event_id.to_string(),
                    event_digest(last)?
                )),
            "unsettled journal head requires Core recovery"
        );
        let owner = format!("session:{}", session.id);
        let inputs = storage.list_inputs(session.id)?;
        for input in &inputs {
            let bytes = serde_json::to_vec(input)?;
            scan.consume(bytes.len())?;
            scan.fingerprint(&bytes);
        }
        let root_images = crate::root_images::verify_root_image_bindings(
            session.workspace_id,
            session.id,
            &history,
            &|reference| {
                storage
                    .read_asset_in_workspace_controlled(reference, session.workspace_id, &|| Ok(()))
                    .map_err(storage_error)
            },
        )
        .map_err(|e| anyhow::anyhow!(e.message))?;
        for (audit_id, image) in &root_images {
            ensure!(
                *audit_id == image.audit_event_id(),
                "private audit binding mismatch"
            );
            let reference = image.private_ref();
            Storage::read_private_root_image_at(&storage.data_dir, image, &|| Ok(()))
                .map_err(|e| anyhow::anyhow!(e.message))?;
            let (file, owners) = scan
                .private_images
                .get_mut(&reference.relative_path())
                .context("required private root image is missing")?;
            ensure!(
                file.sha256 == reference.sha256() && file.bytes == reference.bytes(),
                "required private image differs from record"
            );
            owners.insert(owner.clone());
        }
        crate::remote_ssh_records::verify_audits(
            session.workspace_id,
            session.id,
            &history,
            &|reference| {
                storage
                    .read_asset_in_workspace_controlled(reference, session.workspace_id, &|| Ok(()))
                    .map_err(storage_error)
            },
            &|| Ok(()),
        )
        .map_err(|e| anyhow::anyhow!(e.message))?;
        let deps =
            crate::bundle::retained_assets(session, &history, &inputs, &|r| storage.read_asset(r))?;
        for (reference, required) in deps {
            if required {
                scan.require(session.workspace_id, &reference, &owner)?;
            }
        }
        if cutoff.is_some() {
            let replay = crate::projection::replay_events_with_root_images(
                session.id,
                session.workspace_id,
                &history,
                &|r| storage.read_asset(r),
                &|bound| Storage::read_private_root_image_at(&storage.data_dir, bound, &|| Ok(())),
                &|image| storage.read_asset(&image.reference),
            )?;
            ensure!(
                replay["replayable"] == true,
                "exact replay is required before expiring diagnostics"
            );
        }
        for event in &history {
            let bytes = serde_json::to_vec(event)?;
            // Fingerprint the original evidence, never the copy used for root scanning.
            scan.fingerprint(&bytes);
            let mut roots = event.clone();
            if event.kind == "request.snapshot"
                && let Some(value) = event.payload.get("request_body_asset")
            {
                let reference: AssetRef = serde_json::from_value(value.clone())?;
                Storage::validate_asset_reference(&reference)?;
                let key = (session.workspace_id, reference.sha256.clone());
                let created =
                    chrono::DateTime::parse_from_rfc3339(&event.created_at)?.with_timezone(&Utc);
                let old_consumer = cutoff.is_some_and(|before| created < before);
                let eligible = if let Some(object) = scan.objects.get(&key) {
                    ensure!(
                        object.reference.bytes == reference.bytes,
                        "optional diagnostic length mismatch"
                    );
                    old_consumer
                        && cutoff.is_some_and(|before| {
                            object.stamp.modified
                                < (
                                    before.timestamp(),
                                    i64::from(before.timestamp_subsec_nanos()),
                                )
                        })
                } else {
                    if let Some(previous) = missing_debug.insert(key, reference.bytes) {
                        ensure!(
                            previous == reference.bytes,
                            "conflicting missing diagnostic lengths"
                        );
                    }
                    ensure!(
                        missing_debug.len() <= MAX_FILES,
                        "missing diagnostic count exceeds bound"
                    );
                    old_consumer
                };
                if eligible {
                    let payload = roots
                        .payload
                        .as_object_mut()
                        .context("invalid request snapshot payload")?;
                    payload.remove("request_body_asset");
                    if payload.get("request_sha256").and_then(Value::as_str)
                        == Some(reference.sha256.as_str())
                    {
                        payload.remove("request_sha256");
                    }
                }
            }
            scan.mark(
                Some(session.workspace_id),
                &references(&serde_json::to_vec(&roots)?)?,
                &owner,
            );
        }
        ensure!(
            stamp == Stamp::read(&fs::symlink_metadata(path)?),
            "journal changed during maintenance scan"
        );
    }
    let missing = missing_debug.into_iter().map(|((workspace, hash), bytes)|
        json!({"workspace_id":workspace,"sha256":hash,"bytes":bytes})).collect();
    Ok((sessions.len(), missing))
}

fn close_graph(scan: &mut Scan) -> Result<()> {
    let mut queue: VecDeque<Key> = scan
        .objects
        .iter()
        .filter(|(_, o)| !o.owners.is_empty())
        .map(|(key, _)| key.clone())
        .collect();
    let mut visited = BTreeSet::new();
    let mut edges = 0usize;
    while let Some(key) = queue.pop_front() {
        if !visited.insert(key.clone()) {
            continue;
        }
        let children = scan.objects[&key].children.clone();
        for hash in children {
            edges += 1;
            ensure!(edges <= 1_000_000, "asset graph exceeds edge bound");
            let target = (key.0, hash);
            if let Some(object) = scan.objects.get_mut(&target) {
                object.owners.insert(format!("asset:{}/{}", key.0, key.1));
                queue.push_back(target);
            }
        }
    }
    Ok(())
}

fn inspect(storage: &mut Storage, cutoff: DebugCutoff) -> Result<(Value, Scan)> {
    if storage.schema_version() >= 23 {
        ensure!(
            !storage.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM session_retirements WHERE state!='completed')",
                [],
                |r| r.get::<_, bool>(0)
            )?,
            "unfinished session retirement requires explicit cleanup before asset maintenance"
        );
    }
    let workspaces: BTreeSet<Uuid> = storage
        .db
        .prepare("SELECT id FROM workspaces ORDER BY id")?
        .query_map([], |r| uuid_column(r, 0))?
        .collect::<rusqlite::Result<_>>()?;
    ensure!(
        !workspaces.contains(&Uuid::nil()) && workspaces.len() <= MAX_FILES,
        "invalid workspace inventory"
    );
    let mut scan = Scan {
        objects: BTreeMap::new(),
        private_images: BTreeMap::new(),
        by_hash: BTreeMap::new(),
        source: Sha256::new(),
        scanned_bytes: 0,
        rows: 0,
    };
    let data = fs::metadata(&storage.data_dir)?;
    scan.fingerprint(&data.dev().to_le_bytes());
    scan.fingerprint(&data.ino().to_le_bytes());
    objects(storage, &mut scan, &workspaces)?;
    private_objects(storage, &mut scan, &workspaces)?;
    database_roots(&storage.db, &mut scan)?;
    owned_artifacts(storage, &mut scan)?;
    let (session_count, missing_debug) = journals(storage, &mut scan, &workspaces, cutoff)?;
    close_graph(&mut scan)?;
    let mut assets = Vec::new();
    let mut retained_bytes = 0u64;
    let mut reclaimable_bytes = 0u64;
    let mut retained_count = 0usize;
    for ((workspace, hash), object) in &scan.objects {
        let retained = !object.owners.is_empty();
        if retained {
            retained_count += 1;
            retained_bytes += object.reference.bytes;
        } else {
            reclaimable_bytes += object.reference.bytes;
        }
        assets.push(json!({"workspace_id":workspace,"sha256":hash,"bytes":object.reference.bytes,"retained_by":object.owners,"identity":object.stamp}));
    }
    let mut report = json!({"version":1,"policy":"offline_unreferenced_v1","database_schema_version":storage.schema_version(),
        "source_sha256":format!("{:x}",scan.source.clone().finalize()),"workspaces":workspaces.len(),"sessions":session_count,
        "retained_assets":retained_count,"retained_bytes":retained_bytes,"reclaimable_assets":assets.len()-retained_count,"reclaimable_bytes":reclaimable_bytes,"assets":assets});
    report["private_root_images"]=json!(scan.private_images.iter().map(|(path,(file,owners))|
        json!({"path":path,"workspace_id":file.workspace,"session_id":file.session,"call_id":file.call,
            "sha256":file.sha256,"bytes":file.bytes,"identity":Stamp::read(&file.metadata),"retained_by":owners})
    ).collect::<Vec<_>>());
    report["debug_before"] =
        json!(cutoff.map(|before| before.to_rfc3339_opts(SecondsFormat::AutoSi, true)));
    report["missing_optional_debug"] = json!(missing_debug);
    if cutoff.is_some() {
        report["policy"] = json!("offline_optional_debug_v1");
    }
    let plan_id = format!("{:x}", Sha256::digest(serde_json::to_vec(&report)?));
    report["plan_id"] = json!(plan_id);
    Ok((report, scan))
}

/// Read-only inspection for other offline checks; never enters the sweep path.
pub(super) fn inspect_snapshot(storage: &mut Storage) -> Result<Value> {
    inspect(storage, None).map(|(report, _)| report)
}

pub(super) fn write_audit(path: &Path, value: &Value) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(&serde_json::to_vec_pretty(value)?)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    sync_dir(path.parent().context("audit parent missing")?)
}

fn unfinished_audits(data: &Path) -> Result<Vec<Uuid>> {
    let mut root = data.to_path_buf();
    for component in ["maintenance", "asset-gc"] {
        root.push(component);
        match fs::symlink_metadata(&root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
            Ok(_) => directory(&root)?,
        }
    }
    let mut unfinished = Vec::new();
    let mut count = 0usize;
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        count += 1;
        ensure!(count <= MAX_FILES, "maintenance audit count exceeds bound");
        directory(&entry.path())?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid maintenance audit name"))?;
        let id: Uuid = name.parse()?;
        ensure!(id.to_string() == name, "invalid maintenance audit identity");
        let receipt = entry.path().join("completed.json");
        match fs::symlink_metadata(&receipt) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => unfinished.push(id),
            Err(error) => return Err(error.into()),
            Ok(_) => {
                let file = open_existing(&receipt, false)?;
                ensure!(
                    file.metadata()?.len() <= 4096,
                    "maintenance receipt exceeds bound"
                );
                let mut bytes = Vec::new();
                file.take(4097).read_to_end(&mut bytes)?;
                if !serde_json::from_slice::<Value>(&bytes).is_ok_and(|r| {
                    r["version"] == 1
                        && r["operation_id"] == json!(id)
                        && r["removed_assets"].is_u64()
                        && r["removed_bytes"].is_u64()
                }) {
                    unfinished.push(id);
                }
            }
        }
    }
    unfinished.sort();
    Ok(unfinished)
}

#[cfg(test)]
type PrivateRemoveHook = Option<(PathBuf, Box<dyn FnOnce()>)>;
#[cfg(test)]
std::thread_local! {
    static PRIVATE_REMOVE_HOOK: std::cell::RefCell<PrivateRemoveHook> =
        const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
pub(super) fn test_before_private_remove<T>(
    data: &Path,
    hook: impl FnOnce() + 'static,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            PRIVATE_REMOVE_HOOK.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    PRIVATE_REMOVE_HOOK.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some((data.to_path_buf(), Box::new(hook)));
    });
    let _reset = Reset;
    run()
}
#[cfg(test)]
fn before_private_remove(data: &Path) {
    let hook = PRIVATE_REMOVE_HOOK.with(|slot| {
        let matches = slot
            .borrow()
            .as_ref()
            .is_some_and(|(owner, _)| owner == data);
        if matches {
            slot.borrow_mut().take().map(|(_, hook)| hook)
        } else {
            None
        }
    });
    if let Some(hook) = hook {
        hook();
    }
}

pub(super) fn run(data: &Path, expected_plan: Option<&str>) -> Result<Value> {
    run_inner(data, expected_plan, None)
}
pub(super) fn run_with_debug_cutoff(
    data: &Path,
    expected_plan: Option<&str>,
    debug_before: Option<&str>,
) -> Result<Value> {
    run_with_policy(data, expected_plan, None, debug_cutoff(debug_before)?)
}
fn run_inner(data: &Path, expected_plan: Option<&str>, fail_after: Option<usize>) -> Result<Value> {
    run_with_policy(data, expected_plan, fail_after, None)
}
fn run_with_policy(
    data: &Path,
    expected_plan: Option<&str>,
    fail_after: Option<usize>,
    cutoff: DebugCutoff,
) -> Result<Value> {
    if let Some(hash) = expected_plan {
        Storage::validate_asset_reference(&AssetRef {
            sha256: hash.to_owned(),
            bytes: 0,
        })?;
    }
    let mut storage = open_offline(data)?;
    let root_file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_DIRECTORY)
        .open(&storage.data_dir)?;
    let root_identity = (root_file.metadata()?.dev(), root_file.metadata()?.ino());
    let root_cap = cap_std::fs::Dir::from_std_file(root_file);
    let (mut report, scan) = inspect(&mut storage, cutoff)?;
    // Prior intents never pin assets or prove a deletion. Surface uncertainty;
    // this invocation always derives its decision from current durable state.
    report["unfinished_sweeps"] = json!(unfinished_audits(&storage.data_dir)?);
    let Some(expected) = expected_plan else {
        report["action"] = json!("preview");
        return Ok(report);
    };
    ensure!(
        report["plan_id"].as_str() == Some(expected),
        "asset plan changed; inspect a fresh preview before applying"
    );
    let check_binding = || -> Result<()> {
        directory(&storage.data_dir)?;
        let current = fs::metadata(&storage.data_dir)?;
        ensure!(
            (current.dev(), current.ino()) == root_identity,
            "storage directory was replaced"
        );
        ensure!(
            Stamp::read(&storage._lock.0.metadata()?)
                == Stamp::read(&fs::symlink_metadata(
                    storage.data_dir.join("instance.lock")
                )?),
            "instance lock was replaced"
        );
        Ok(())
    };
    check_binding()?;
    let maintenance = storage.data_dir.join("maintenance");
    private_dir(&maintenance)?;
    let audit_root = maintenance.join("asset-gc");
    private_dir(&audit_root)?;
    let operation = Uuid::new_v4();
    let audit = audit_root.join(operation.to_string());
    private_dir(&audit)?;
    write_audit(
        &audit.join("intent.json"),
        &json!({"version":1,"operation_id":operation,"created_at":now_timestamp(),"plan":report}),
    )?;
    let mut progress = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(audit.join("removed.jsonl"))?;
    progress.sync_all()?;
    sync_dir(&audit)?;
    let mut removed = 0usize;
    let mut removed_bytes = 0u64;
    for ((workspace, hash), object) in &scan.objects {
        if !object.owners.is_empty() {
            continue;
        }
        let directory = storage.data_dir.join("assets").join(workspace.to_string());
        let path = directory.join(hash);
        check_binding()?;
        self::directory(&storage.data_dir.join("assets"))?;
        self::directory(&directory)?;
        let object_dir = root_cap.open_dir(Path::new("assets").join(workspace.to_string()))?;
        // cap-std may use O_PATH for a Dir. Open a readable descriptor before
        // removing anything; fsync on the O_PATH handle would fail afterwards.
        let sync_directory = object_dir.open(".")?.into_std();
        let file = object_dir.open(hash)?.into_std();
        ensure!(
            object.stamp == Stamp::read(&file.metadata()?)
                && object.stamp == Stamp::read(&fs::symlink_metadata(&path)?),
            "asset changed after preview; sweep stopped"
        );
        let mut bytes = Vec::new();
        file.take(MAX_ASSET_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == object.reference.bytes
                && format!("{:x}", Sha256::digest(&bytes)) == *hash,
            "asset changed before removal"
        );
        // The unlink and durability barrier stay on this opened directory even
        // if an ancestor path is renamed after the final binding check.
        object_dir.remove_file(hash)?;
        sync_directory.sync_all()?;
        removed += 1;
        removed_bytes += object.reference.bytes;
        // Test interruption after a durable unlink but before its receipt. The
        // intent remains evidence of uncertainty; a fresh scan is authoritative.
        ensure!(
            fail_after != Some(removed),
            "simulated maintenance interruption"
        );
        serde_json::to_writer(
            &mut progress,
            &json!({"workspace_id":workspace,"asset":object.reference}),
        )?;
        progress.write_all(b"\n")?;
        progress.sync_all()?;
    }
    let mut removed_private = 0usize;
    for (path, (object, owners)) in &scan.private_images {
        if !owners.is_empty() {
            continue;
        }
        check_binding()?;
        let relative = Path::new(path);
        let parent = relative.parent().context("invalid private image path")?;
        let name = relative
            .file_name()
            .context("invalid private image filename")?;
        let dir = root_cap.open_dir(parent)?;
        let mut options = cap_std::fs::OpenOptions::new();
        use cap_std::fs::OpenOptionsExt as _;
        options
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        let mut file = dir.open_with(name, &options)?.into_std();
        ensure!(
            Stamp::read(&file.metadata()?) == Stamp::read(&object.metadata)
                && Stamp::read(&fs::symlink_metadata(storage.data_dir.join(path))?)
                    == Stamp::read(&object.metadata),
            "private image changed after preview"
        );
        let mut bytes = Vec::new();
        std::io::Read::by_ref(&mut file)
            .take(crate::root_images::MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == object.bytes
                && crate::compaction::digest(&bytes) == object.sha256,
            "private image changed before removal"
        );
        #[cfg(test)]
        before_private_remove(&storage.data_dir);
        check_binding()?;
        let named = dir.open_with(name, &options)?.into_std();
        ensure!(
            Stamp::read(&file.metadata()?) == Stamp::read(&object.metadata)
                && Stamp::read(&named.metadata()?) == Stamp::read(&object.metadata)
                && Stamp::read(&fs::symlink_metadata(storage.data_dir.join(path))?)
                    == Stamp::read(&object.metadata),
            "private image changed during removal read"
        );
        let sync = dir.open(".")?.into_std();
        dir.remove_file(name)?;
        sync.sync_all()?;
        removed += 1;
        removed_private += 1;
        removed_bytes += object.bytes;
        ensure!(
            fail_after != Some(removed),
            "simulated maintenance interruption"
        );
        serde_json::to_writer(
            &mut progress,
            &json!({"private_root_image":path,"sha256":object.sha256,"bytes":object.bytes}),
        )?;
        progress.write_all(b"\n")?;
        progress.sync_all()?;
    }
    report["removed_private_root_images"] = json!(removed_private);
    report["action"] = json!("applied");
    report["operation_id"] = json!(operation);
    report["removed_assets"] = json!(removed);
    report["removed_bytes"] = json!(removed_bytes);
    write_audit(
        &audit.join("completed.json"),
        &json!({"version":1,"operation_id":operation,"plan_id":expected,"completed_at":now_timestamp(),"removed_assets":removed,"removed_bytes":removed_bytes}),
    )?;
    Ok(report)
}

#[cfg(test)]
#[path = "../../tests/unit/storage/retention.rs"]
mod tests;
