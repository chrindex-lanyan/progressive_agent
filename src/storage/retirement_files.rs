//! Bound file inventory and unlink for a committed session-retirement intent.
use super::workspace_offline::Identity;
use super::*;
use std::collections::BTreeMap;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

const MAX_FILES: usize = 1024;
const MAX_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Claim {
    pub(super) bytes: u64,
    pub(super) sha256: String,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(super) struct Stamp(u64, u64, u64, u32, u64, i64, i64, i64, i64);
fn stamp(m: &fs::Metadata) -> Stamp {
    Stamp(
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
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(super) struct FileState {
    pub(super) claim: Claim,
    identity: Stamp,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub(super) data: Identity,
    sessions: Identity,
    directory: Option<Identity>,
    pub(super) files: BTreeMap<String, FileState>,
}
impl Snapshot {
    pub(super) fn claims(&self) -> BTreeMap<String, Claim> {
        self.files
            .iter()
            .map(|(n, f)| (n.clone(), f.claim.clone()))
            .collect()
    }
}
fn filename(name: &str) -> bool {
    name == "events.jsonl"
        || name
            .strip_prefix("events.partial-")
            .and_then(|s| s.strip_suffix(".bin"))
            .is_some_and(|s| s.parse::<Uuid>().is_ok_and(|id| id.to_string() == s))
}
pub(super) fn validate_claims(claims: &BTreeMap<String, Claim>) -> Result<()> {
    ensure!(
        !claims.is_empty() && claims.len() <= MAX_FILES && claims.contains_key("events.jsonl"),
        "invalid retirement file inventory"
    );
    let mut total = 0u64;
    for (name, claim) in claims {
        ensure!(filename(name), "unknown retirement filename");
        Storage::validate_asset_reference(&AssetRef {
            sha256: claim.sha256.clone(),
            bytes: 0,
        })?;
        total = total
            .checked_add(claim.bytes)
            .context("retirement size overflow")?;
        ensure!(
            total <= MAX_BYTES,
            "retirement file inventory exceeds byte limit"
        );
    }
    Ok(())
}
fn read_claim(file: &mut File, limit: u64) -> Result<Claim> {
    let size = file.metadata()?.len();
    ensure!(size <= limit, "retirement file exceeds limit");
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        bytes += count as u64;
        ensure!(bytes <= limit, "retirement file grew beyond limit");
        hash.update(&buffer[..count]);
    }
    ensure!(bytes == size, "retirement file size changed");
    Ok(Claim {
        bytes,
        sha256: format!("{:x}", hash.finalize()),
    })
}
pub(super) fn capture(
    storage: &Storage,
    session: Uuid,
    expected: Option<&BTreeMap<String, Claim>>,
) -> Result<Snapshot> {
    if let Some(claims) = expected {
        validate_claims(claims)?;
    }
    let root = storage.data_dir.join("sessions");
    let path = root.join(session.to_string());
    retention::directory(&storage.data_dir)?;
    retention::directory(&root)?;
    let mut snapshot = Snapshot {
        data: Identity::of(&fs::metadata(&storage.data_dir)?),
        sessions: Identity::of(&fs::metadata(&root)?),
        directory: None,
        files: BTreeMap::new(),
    };
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && expected.is_some() => {
            return Ok(snapshot);
        }
        Err(e) => return Err(e.into()),
        Ok(_) => retention::directory(&path)?,
    }
    snapshot.directory = Some(Identity::of(&fs::metadata(&path)?));
    let mut total = 0u64;
    for entry in fs::read_dir(&path)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("non-UTF-8 retirement filename"))?;
        ensure!(
            filename(&name) && snapshot.files.len() < MAX_FILES,
            "unknown or excessive session files"
        );
        let mut file = retention::open_existing(&entry.path(), false)?;
        let before = stamp(&file.metadata()?);
        let claim = read_claim(&mut file, MAX_BYTES - total)?;
        total += claim.bytes;
        ensure!(
            stamp(&file.metadata()?) == before
                && stamp(&fs::symlink_metadata(entry.path())?) == before,
            "retirement file changed during inventory"
        );
        if let Some(expected) = expected {
            ensure!(
                expected.get(&name) == Some(&claim),
                "remaining session file differs from committed retirement intent"
            );
        }
        snapshot.files.insert(
            name,
            FileState {
                claim,
                identity: before,
            },
        );
    }
    if expected.is_none() {
        validate_claims(&snapshot.claims())?;
    }
    check_bindings(storage, session, &snapshot)?;
    Ok(snapshot)
}
fn check_bindings(storage: &Storage, session: Uuid, snapshot: &Snapshot) -> Result<()> {
    for (path, expected) in [
        (storage.data_dir.clone(), Some(snapshot.data)),
        (storage.data_dir.join("sessions"), Some(snapshot.sessions)),
        (
            storage.data_dir.join("sessions").join(session.to_string()),
            snapshot.directory,
        ),
    ] {
        if let Some(expected) = expected {
            retention::directory(&path)?;
            ensure!(
                Identity::of(&fs::metadata(path)?) == expected,
                "retirement directory changed"
            );
        }
    }
    let lock = retention::open_existing(&storage.data_dir.join("instance.lock"), false)?;
    ensure!(
        Identity::of(&lock.metadata()?) == Identity::of(&storage._lock.0.metadata()?),
        "retirement lock changed"
    );
    Ok(())
}
fn open_dir(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_DIRECTORY)
        .open(path)?)
}
pub(super) fn remove(
    storage: &Storage,
    session: Uuid,
    snapshot: &Snapshot,
    audit: &Path,
    confirmed_plan: &str,
    fail_after: Option<usize>,
) -> Result<usize> {
    check_bindings(storage, session, snapshot)?;
    let invocation = Uuid::new_v4();
    retention::write_audit(
        &audit.join(format!("cleanup-{invocation}.json")),
        &json!({"version":1,"session_id":session,"started_at":now_timestamp(),"confirmed_plan_id":confirmed_plan,"snapshot":snapshot}),
    )?;
    let mut progress = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(audit.join(format!("removed-{invocation}.jsonl")))?;
    progress.sync_all()?;
    sync_dir(audit)?;
    ensure!(
        fail_after != Some(0),
        "simulated retirement interruption after commit"
    );
    let Some(identity) = snapshot.directory else {
        return Ok(0);
    };
    let sessions = storage.data_dir.join("sessions");
    let path = sessions.join(session.to_string());
    let parent_file = open_dir(&sessions)?;
    let directory_file = open_dir(&path)?;
    ensure!(
        Identity::of(&parent_file.metadata()?) == snapshot.sessions
            && Identity::of(&directory_file.metadata()?) == identity,
        "retirement directory changed before unlink"
    );
    let parent_sync = parent_file.try_clone()?;
    let directory_sync = directory_file.try_clone()?;
    let parent = cap_std::fs::Dir::from_std_file(parent_file);
    let directory = cap_std::fs::Dir::from_std_file(directory_file);
    let mut removed = 0;
    for (name, state) in &snapshot.files {
        check_bindings(storage, session, snapshot)?;
        let mut file = directory.open(name)?.into_std();
        ensure!(
            stamp(&file.metadata()?) == state.identity
                && stamp(&fs::symlink_metadata(path.join(name))?) == state.identity,
            "session file identity changed before unlink"
        );
        ensure!(
            read_claim(&mut file, state.claim.bytes)? == state.claim
                && stamp(&file.metadata()?) == state.identity,
            "session file changed before unlink"
        );
        directory.remove_file(name)?;
        directory_sync.sync_all()?;
        removed += 1;
        ensure!(
            fail_after != Some(removed),
            "simulated retirement interruption after unlink"
        );
        serde_json::to_writer(&mut progress, &json!({"file":name,"claim":state.claim}))?;
        progress.write_all(b"\n")?;
        progress.sync_all()?;
    }
    check_bindings(storage, session, snapshot)?;
    parent.remove_dir(session.to_string())?;
    parent_sync.sync_all()?;
    Ok(removed)
}
