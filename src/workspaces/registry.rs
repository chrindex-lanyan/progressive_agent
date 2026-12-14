use super::{
    DefaultWorkspace, RpcError, Uuid, Value, invalid_directory, json, storage_unavailable,
};
use nix::libc;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    ffi::CString,
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Component, Path, PathBuf},
    sync::Mutex,
};

const MAX_STATE: u64 = 1024 * 1024;
const MAX_WORKSPACES: usize = 128;
const MAX_ROOTS: usize = 32;
const MAX_CHILDREN: usize = 256;
const MAX_SCANNED: usize = 4096;
const MAX_PATH_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Identity {
    pub device: u64,
    pub inode: u64,
}
impl Identity {
    fn of(md: &Metadata) -> Self {
        Self {
            device: md.dev(),
            inode: md.ino(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub id: Uuid,
    pub path: PathBuf,
    pub identity: Identity,
    pub core_id: Option<Uuid>,
    pub lifecycle: Option<Lifecycle>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<pa_plugin_protocol::workspace::SshTarget>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Lifecycle {
    pub revision: u64,
    pub archived: bool,
}
impl Record {
    pub fn location(&self) -> crate::workspace_backend::WorkspaceLocation {
        if let Some(ssh) = &self.ssh
            && let Ok(loc) = crate::workspace_backend::WorkspaceLocation::ssh(
                &ssh.connection_id,
                &ssh.remote_root,
            )
        {
            return loc;
        }
        crate::workspace_backend::WorkspaceLocation::local(self.path.clone())
    }

    pub fn row(&self, status: &str) -> Value {
        let (display_name, display_path) = if let Some(ssh) = &self.ssh {
            let tail = ssh
                .remote_root
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or("/");
            (
                format!("{tail} ({}@{})", ssh.username, ssh.host),
                format!(
                    "ssh://{}@{}:{}{}",
                    ssh.username, ssh.host, ssh.port, ssh.remote_root
                ),
            )
        } else {
            (
                name(&self.path).to_string(),
                self.path.to_string_lossy().into_owned(),
            )
        };
        let mut row = json!({
            "id": self.id,
            "name": display_name,
            "path": display_path,
            "status": status,
            "location": self.location().wire_location(),
            "archived": self.lifecycle.is_some_and(|l| l.archived),
        });
        if let Some(ssh) = &self.ssh {
            row["ssh"] = json!({
                "connection_id": ssh.connection_id,
                "host": ssh.host,
                "port": ssh.port,
                "username": ssh.username,
                "remote_root": ssh.remote_root,
            });
        }
        if self.default {
            row["default"] = json!(true);
        }
        row
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Disk {
    version: u32,
    records: Vec<Record>,
}
struct State {
    poisoned: bool,
    records: BTreeMap<Uuid, Record>,
}
struct Root {
    path: PathBuf,
    identity: Identity,
}

struct DefaultStore {
    root: PathBuf,
    root_identity: Identity,
    data: PathBuf,
    data_identity: Identity,
    id: Uuid,
}

fn path_identity(path: &Path) -> io::Result<Identity> {
    let handle = directory_handle(path)?;
    if fs::read_link(fd_path(&handle))? != path {
        return Err(mode_error());
    }
    Ok(Identity::of(&handle.metadata()?))
}

impl DefaultStore {
    fn open(default: DefaultWorkspace, registry: &Path, uid: u32) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !default.id.is_nil()
                && valid_path(&default.root)
                && default.root.parent().is_some()
                && valid_path(&default.data),
            "invalid default workspace binding"
        );
        anyhow::ensure!(
            registry == default.data.join("workspaces"),
            "default workspace registry must be under its original store"
        );
        anyhow::ensure!(
            !default.root.starts_with(&default.data),
            "default workspace must not be contained in its private store"
        );
        check_private(&default.data, uid)?;
        let root_identity = path_identity(&default.root)?;
        let data_identity = path_identity(&default.data)?;
        Ok(Self {
            root: default.root,
            root_identity,
            data: default.data,
            data_identity,
            id: default.id,
        })
    }

    fn matches(&self, record: &Record) -> bool {
        record.default
            && record.id == self.id
            && record.core_id == Some(self.id)
            && record.path == self.root
            && record.identity == self.root_identity
    }

    fn verify(&self, uid: u32) -> io::Result<()> {
        check_private(&self.data, uid)?;
        if path_identity(&self.root)? != self.root_identity
            || path_identity(&self.data)? != self.data_identity
        {
            return Err(mode_error());
        }
        Ok(())
    }
}

pub(super) struct Registry {
    pub data: PathBuf,
    workers: PathBuf,
    data_identity: Identity,
    workers_identity: Identity,
    roots: Vec<Root>,
    excluded: Vec<PathBuf>,
    default: Option<DefaultStore>,
    uid: u32,
    /// Held until the workbench's last registry reference disappears.
    lock: File,
    state: Mutex<State>,
}

impl Drop for Registry {
    fn drop(&mut self) {
        // A concurrent fork can inherit this open file description until exec
        // even with CLOEXEC. Release the lock at the owner boundary, rather
        // than leaving an immediate restart dependent on that child's timing.
        let _ = self.lock.unlock();
    }
}

fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}
fn name(path: &Path) -> &str {
    path.file_name().and_then(|s| s.to_str()).unwrap_or("/")
}
fn valid_path(path: &Path) -> bool {
    path.is_absolute()
        && path.as_os_str().len() <= MAX_PATH_BYTES
        && path
            .to_str()
            .is_some_and(|s| !s.chars().any(char::is_control))
        && path
            .components()
            .all(|c| !matches!(c, Component::ParentDir))
}
fn already_canonical(path: &Path) -> bool {
    fs::canonicalize(path).is_ok_and(|real| real.as_os_str() == path.as_os_str())
}
const DIR_FLAGS: i32 = libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
pub(super) fn directory_handle(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(DIR_FLAGS)
        .open(path)
}
pub(super) fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}
fn child_dir(dir: &File, name: &std::ffi::OsStr) -> io::Result<File> {
    let name = CString::new(name.as_bytes()).map_err(|_| mode_error())?;
    // SAFETY: dir stays open; name is a live NUL-terminated single component.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), DIR_FLAGS | libc::O_RDONLY) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful openat returned a new FD with unique ownership.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn mode_error() -> io::Error {
    io::Error::other("private workbench state required")
}
pub(super) fn check_private(path: &Path, uid: u32) -> io::Result<()> {
    check_private_directory(&fs::symlink_metadata(path)?, uid)
}
pub(super) fn check_private_directory(md: &Metadata, uid: u32) -> io::Result<()> {
    if !md.is_dir() || md.uid() != uid || md.mode() & 0o777 != 0o700 {
        return Err(mode_error());
    }
    Ok(())
}
fn create_private(path: &Path, uid: u32) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {
            File::open(path.parent().ok_or_else(mode_error)?)?.sync_all()?;
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    check_private(path, uid)
}
pub(super) fn check_file(file: &File, uid: u32) -> io::Result<Metadata> {
    let md = file.metadata()?;
    if !md.is_file() || md.uid() != uid || md.mode() & 0o777 != 0o600 || md.nlink() != 1 {
        return Err(mode_error());
    }
    Ok(md)
}
pub(super) fn no_follow() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600);
    options
}

impl Registry {
    pub fn open(
        data: &Path,
        roots: Vec<PathBuf>,
        mut excluded: Vec<PathBuf>,
        default: Option<DefaultWorkspace>,
    ) -> anyhow::Result<Self> {
        // SAFETY: geteuid is a side-effect-free libc query and accepts no pointers.
        let uid = unsafe { libc::geteuid() };
        anyhow::ensure!(roots.len() <= MAX_ROOTS, "too many allowed roots");
        let parent = data
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let leaf = data.file_name().ok_or_else(mode_error)?;
        let data = fs::canonicalize(parent)?.join(leaf);
        anyhow::ensure!(
            valid_path(&data) && excluded.iter().all(|path| !path.starts_with(&data)),
            "workbench state overlaps protected paths"
        );
        // Validate the trusted default binding before creating anything.
        let default = default
            .map(|value| DefaultStore::open(value, &data, uid))
            .transpose()?;
        // Never turn a standalone DataDir into the registry implicitly, even
        // if it is not the legacy data_dir named in the supplied configuration.
        // Treat symlinks and incomplete stores as occupied, without touching them.
        for entry in ["storage.sqlite3", "instance.lock"] {
            match fs::symlink_metadata(data.join(entry)) {
                Ok(_) => anyhow::bail!("workbench data directory contains a standalone Core store"),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        create_private(&data, uid)?;
        let workers = data.join("workers");
        create_private(&workers, uid)?;
        let data_identity = Identity::of(&directory_handle(&data)?.metadata()?);
        let workers_identity = Identity::of(&directory_handle(&workers)?.metadata()?);
        let lock = no_follow()
            .read(true)
            .write(true)
            .create(true)
            .open(data.join("registry.lock"))?;
        check_file(&lock, uid)?;
        lock.try_lock()
            .map_err(|_| anyhow::anyhow!("workbench state is in use"))?;
        if let Some(default) = &default {
            excluded.push(default.data.clone());
        }
        excluded.push(data.clone());
        let mut checked_roots: Vec<Root> = Vec::new();
        for path in roots {
            let path = fs::canonicalize(path)?;
            let md = fs::metadata(&path)?;
            if !md.is_dir() {
                anyhow::bail!(
                    "invalid workbench root: {} is not a directory",
                    path.display()
                );
            }
            if !valid_path(&path) {
                anyhow::bail!(
                    "invalid workbench root: {} is not a usable absolute path",
                    path.display()
                );
            }
            if let Some(blocker) = excluded.iter().find(|p| path.starts_with(p)) {
                anyhow::bail!(
                    "invalid workbench root: {} is inside the protected path {}; choose an allowed root outside the state data, configuration or Core installation paths",
                    path.display(),
                    blocker.display()
                );
            }
            let identity = Identity::of(&md);
            if checked_roots.iter().any(|r| r.path == path) {
                continue;
            }
            anyhow::ensure!(
                checked_roots
                    .iter()
                    .all(|r| r.identity != identity && !overlap(&r.path, &path)),
                "allowed roots overlap"
            );
            checked_roots.push(Root { path, identity });
        }
        checked_roots.sort_by(|a, b| a.path.cmp(&b.path));
        let records = Self::load(&data, uid)?;
        let registry = Self {
            data,
            workers,
            data_identity,
            workers_identity,
            roots: checked_roots,
            excluded,
            default,
            uid,
            lock,
            state: Mutex::new(State {
                records,
                poisoned: false,
            }),
        };
        registry.refresh_workspace_devices();
        registry.register_default()?;
        Ok(registry)
    }
    fn refresh_workspace_devices(&self) {
        // Linux may renumber a device between boots. Re-pin saved paths with
        // the same inode; subsequent checks use the full live device/inode.
        let mut state = self.state.lock().unwrap();
        let mut identities: HashSet<_> = state.records.values().map(|r| r.identity).collect();
        for record in state.records.values_mut() {
            let current = if record.default {
                self.default
                    .as_ref()
                    .filter(|default| default.root == record.path)
                    .map(|default| default.root_identity)
            } else {
                record.path.to_str().and_then(|path| {
                    let (path, identity, _) = self.locate(path).ok()?;
                    (path == record.path).then_some(identity)
                })
            };
            if let Some(current) = current
                && current.inode == record.identity.inode
                && identities.insert(current)
            {
                identities.remove(&record.identity);
                record.identity = current;
            }
        }
    }
    fn register_default(&self) -> anyhow::Result<()> {
        let mut state = self.state.lock().unwrap();
        let saved = state.records.values().find(|record| record.default);
        match (&self.default, saved) {
            (None, None) => Ok(()),
            (Some(default), Some(record)) if default.matches(record) => Ok(()),
            (Some(default), None) => {
                anyhow::ensure!(
                    state.records.len() < MAX_WORKSPACES
                        && state.records.values().all(|record| record.id != default.id
                            && record.core_id != Some(default.id)
                            && record.identity != default.root_identity
                            && !overlap(&record.path, &default.root)),
                    "default workspace conflicts with an existing registry entry"
                );
                let record = Record {
                    id: default.id,
                    path: default.root.clone(),
                    identity: default.root_identity,
                    core_id: Some(default.id),
                    lifecycle: None,
                    default: true,
                    ssh: None,
                };
                let mut records = state.records.clone();
                records.insert(record.id, record);
                self.commit(&mut state, records)
                    .map_err(|_| anyhow::anyhow!("could not persist the default workspace"))
            }
            _ => anyhow::bail!("default workspace directory or stored identity changed"),
        }
    }

    pub(super) fn socket_directory(&self) -> io::Result<File> {
        self.verify_private_dirs()?;
        let handle = directory_handle(&self.data)?;
        if Identity::of(&handle.metadata()?) != self.data_identity
            || fs::read_link(fd_path(&handle))? != self.data
        {
            return Err(mode_error());
        }
        Ok(handle)
    }

    pub(super) fn verify_private_dirs(&self) -> io::Result<()> {
        for (path, identity) in [
            (&self.data, self.data_identity),
            (&self.workers, self.workers_identity),
        ] {
            check_private(path, self.uid)?;
            let handle = directory_handle(path)?;
            if Identity::of(&handle.metadata()?) != identity
                || fs::read_link(fd_path(&handle))? != *path
            {
                return Err(mode_error());
            }
        }
        Ok(())
    }
    fn load(data: &Path, uid: u32) -> anyhow::Result<BTreeMap<Uuid, Record>> {
        let file = match no_follow().read(true).open(data.join("registry.json")) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(
            check_file(&file, uid)?.len() <= MAX_STATE,
            "registry too large"
        );
        let mut bytes = Vec::new();
        file.take(MAX_STATE + 1).read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() as u64 <= MAX_STATE, "registry too large");
        let value =
            super::strict_json::parse(&bytes).map_err(|_| anyhow::anyhow!("invalid registry"))?;
        let disk: Disk = serde_json::from_value(value)?;
        anyhow::ensure!(
            disk.version == 1 && disk.records.len() <= MAX_WORKSPACES,
            "invalid registry version or size"
        );
        let mut records = BTreeMap::<Uuid, Record>::new();
        let mut identities = HashSet::new();
        let mut core_ids = HashSet::new();
        let mut found_default = false;
        for record in disk.records {
            anyhow::ensure!(
                !record.id.is_nil()
                    && valid_path(&record.path)
                    && identities.insert(record.identity)
                    && record
                        .core_id
                        .is_none_or(|id| !id.is_nil() && core_ids.insert(id))
                    && (record.lifecycle.is_none() || record.core_id.is_some())
                    && (!record.default
                        || (record.core_id == Some(record.id)
                            && !found_default
                            && record.ssh.is_none()))
                    && record
                        .ssh
                        .as_ref()
                        .is_none_or(|s| s.validate().is_ok()
                            && record.path.starts_with(data.join("ssh-roots")))
                    && records
                        .values()
                        .all(|other| !overlap(&other.path, &record.path))
                    && !records.contains_key(&record.id),
                "invalid workspace registry record"
            );
            found_default |= record.default;
            records.insert(record.id, record);
        }
        Ok(records)
    }
    fn commit(&self, state: &mut State, records: BTreeMap<Uuid, Record>) -> Result<(), RpcError> {
        if state.poisoned {
            return Err(storage_unavailable());
        }
        self.verify_private_dirs()
            .map_err(|_| storage_unavailable())?;
        let disk = Disk {
            version: 1,
            records: records.values().cloned().collect(),
        };
        let bytes = serde_json::to_vec(&disk).map_err(|_| storage_unavailable())?;
        if bytes.len() as u64 > MAX_STATE {
            return Err(storage_unavailable());
        }
        let temp = self.data.join(format!(".registry-{}.tmp", Uuid::new_v4()));
        let mut renamed = false;
        let result = (|| -> io::Result<()> {
            let mut file = no_follow().create_new(true).write(true).open(&temp)?;
            check_file(&file, self.uid)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temp, self.data.join("registry.json"))?;
            renamed = true;
            File::open(&self.data)?.sync_all()
        })();
        if result.is_err() {
            if renamed {
                state.poisoned = true;
            } else {
                let _ = fs::remove_file(&temp);
            }
            return Err(storage_unavailable());
        }
        state.records = records;
        Ok(())
    }
    fn matching_root(&self, path: &Path) -> Option<&Root> {
        self.roots.iter().find(|r| path.starts_with(&r.path))
    }
    fn root_handle(&self, root: &Root) -> io::Result<File> {
        let handle = directory_handle(&root.path)?;
        if Identity::of(&handle.metadata()?) != root.identity
            || fs::read_link(fd_path(&handle))? != root.path
        {
            return Err(mode_error());
        }
        Ok(handle)
    }
    fn locate(&self, directory: &str) -> Result<(PathBuf, Identity, File), RpcError> {
        let input = Path::new(directory);
        if !valid_path(input) {
            return Err(invalid_directory());
        }
        let root = self.matching_root(input).ok_or_else(invalid_directory)?;
        // Canonical aliases are permitted within the same configured root. Walk
        // the canonical components from a pinned root with no-follow opens, not
        // by enumerating a path that can be swapped for a symlink afterwards.
        let path = fs::canonicalize(input).map_err(|_| invalid_directory())?;
        if !valid_path(&path) || self.excluded.iter().any(|p| path.starts_with(p)) {
            return Err(invalid_directory());
        }
        let relative = path
            .strip_prefix(&root.path)
            .map_err(|_| invalid_directory())?;
        let mut handle = self.root_handle(root).map_err(|_| invalid_directory())?;
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(invalid_directory());
            };
            handle = child_dir(&handle, name).map_err(|_| invalid_directory())?;
        }
        if fs::read_link(fd_path(&handle)).map_err(|_| invalid_directory())? != path {
            return Err(invalid_directory());
        }
        let identity = Identity::of(&handle.metadata().map_err(|_| invalid_directory())?);
        Ok((path, identity, handle))
    }
    fn selectable(
        &self,
        path: &Path,
        identity: Identity,
        records: &BTreeMap<Uuid, Record>,
    ) -> bool {
        if let Some(default) = &self.default
            && path == default.root
            && identity == default.root_identity
        {
            return records.get(&default.id).is_some_and(|record| {
                default.matches(record) && !record.lifecycle.is_some_and(|l| l.archived)
            });
        }
        !self.excluded.iter().any(|p| overlap(p, path))
            && records.values().all(|other| {
                if other.path == path {
                    other.identity == identity && !other.lifecycle.is_some_and(|l| l.archived)
                } else {
                    other.identity != identity && !overlap(&other.path, path)
                }
            })
    }
    pub fn browse(&self, directory: Option<&str>) -> Result<Value, RpcError> {
        let (current, parent, directories, selectable) = if let Some(path) = directory {
            let (path, identity, handle) = self.locate(path)?;
            let root = self.matching_root(&path).ok_or_else(invalid_directory)?;
            let mut children = Vec::new();
            for (index, item) in fs::read_dir(fd_path(&handle))
                .map_err(|_| invalid_directory())?
                .enumerate()
            {
                if index >= MAX_SCANNED {
                    return Err(too_many_dirs());
                }
                let item = item.map_err(|_| invalid_directory())?;
                let child = path.join(item.file_name());
                if item.file_type().map_err(|_| invalid_directory())?.is_dir()
                    && valid_path(&child)
                    && !self.excluded.iter().any(|p| child.starts_with(p))
                {
                    if children.len() == MAX_CHILDREN {
                        return Err(too_many_dirs());
                    }
                    children.push(child);
                }
            }
            // Fail if the path we just listed was replaced in the meantime.
            self.check_path(&path, identity)?;
            children.sort();
            let selectable = self.selectable(&path, identity, &self.state.lock().unwrap().records);
            let parent = if path == root.path {
                None
            } else {
                path.parent().map(Path::to_path_buf)
            };
            (Some(path), parent, children, selectable)
        } else {
            (
                None,
                None,
                self.roots
                    .iter()
                    .filter(|r| self.root_handle(r).is_ok())
                    .map(|r| r.path.clone())
                    .collect(),
                false,
            )
        };
        let children: Vec<_> = directories
            .iter()
            .map(|path| json!({"path":path,"name":name(path)}))
            .collect();
        Ok(
            json!({"current":current,"parent":parent,"directories":children,"selectable":selectable}),
        )
    }
    pub fn list(&self) -> Result<Vec<Record>, RpcError> {
        let state = self.state.lock().unwrap();
        if state.poisoned {
            return Err(storage_unavailable());
        }
        Ok(state.records.values().cloned().collect())
    }
    pub fn get(&self, id: Uuid) -> Result<Record, RpcError> {
        let state = self.state.lock().unwrap();
        if state.poisoned {
            return Err(storage_unavailable());
        }
        state
            .records
            .get(&id)
            .cloned()
            .ok_or_else(|| RpcError::new(-32004, "workspace not found"))
    }
    pub fn add(&self, directory: &str) -> Result<Record, RpcError> {
        // A default already supplied by the trusted Core may be reused by
        // its exact path even if it is not inside the configured picker roots.
        // This is not an alternate registration path; the existing pinned
        // row/store must be intact and its lifecycle is still checked.
        if let Some(default) = &self.default
            && Path::new(directory) == default.root
        {
            let row = self.get(default.id)?;
            self.verify(&row)?;
            if row.lifecycle.is_some_and(|l| l.archived) {
                return Err(archived_conflict());
            }
            return Ok(row);
        }
        let (path, identity, _handle) = self.locate(directory)?;
        let mut state = self.state.lock().unwrap();
        if state.poisoned {
            return Err(storage_unavailable());
        }
        self.check_path(&path, identity)?;
        if let Some(existing) = state.records.values().find(|record| record.path == path)
            && existing.identity == identity
            && existing.lifecycle.is_some_and(|l| l.archived)
        {
            return Err(archived_conflict());
        }
        if !self.selectable(&path, identity, &state.records) {
            return Err(invalid_directory());
        }
        if let Some(record) = state.records.values().find(|record| record.path == path) {
            return Ok(record.clone());
        }
        if state.records.len() == MAX_WORKSPACES {
            return Err(RpcError::new(-32001, "workspace registry full"));
        }
        let id = Uuid::new_v4();
        let record = Record {
            id,
            path,
            identity,
            core_id: Some(id),
            lifecycle: None,
            default: false,
            ssh: None,
        };
        let mut next = state.records.clone();
        next.insert(id, record.clone());
        self.commit(&mut state, next)?;
        Ok(record)
    }
    pub fn check_path(&self, path: &Path, identity: Identity) -> Result<(), RpcError> {
        let (resolved, actual, _handle) =
            self.locate(path.to_str().ok_or_else(invalid_directory)?)?;
        if resolved != path || actual != identity {
            return Err(invalid_directory());
        }
        Ok(())
    }
    fn ssh_roots_dir(&self) -> PathBuf {
        self.data.join("ssh-roots")
    }

    pub fn add_ssh(
        &self,
        mut target: pa_plugin_protocol::workspace::SshTarget,
    ) -> Result<Record, RpcError> {
        target
            .validate()
            .map_err(|code| RpcError::invalid_params(format!("invalid ssh target: {code}")))?;
        let trimmed = target.remote_root.trim_end_matches('/');
        target.remote_root = if trimmed.is_empty() {
            "/".to_string()
        } else {
            trimmed.to_string()
        };

        let mut state = self.state.lock().unwrap();
        if state.poisoned {
            return Err(storage_unavailable());
        }
        self.verify_private_dirs()
            .map_err(|_| storage_unavailable())?;

        if let Some(existing) = state.records.values().find(|rec| {
            rec.ssh.as_ref().is_some_and(|s| {
                s.connection_id == target.connection_id && s.remote_root == target.remote_root
            })
        }) {
            if existing.lifecycle.is_some_and(|l| l.archived) {
                return Err(archived_conflict());
            }
            if existing.ssh.as_ref() == Some(&target) {
                return Ok(existing.clone());
            }
            let mut updated = existing.clone();
            updated.ssh = Some(target);
            let mut next = state.records.clone();
            next.insert(updated.id, updated.clone());
            self.commit(&mut state, next)?;
            return Ok(updated);
        }

        if state.records.len() == MAX_WORKSPACES {
            return Err(RpcError::new(-32001, "workspace registry full"));
        }
        let id = Uuid::new_v4();
        let ssh_roots = self.ssh_roots_dir();
        create_private(&ssh_roots, self.uid).map_err(|_| storage_unavailable())?;
        let stub = ssh_roots.join(id.to_string());
        create_private(&stub, self.uid).map_err(|_| storage_unavailable())?;
        let path = fs::canonicalize(&stub).map_err(|_| storage_unavailable())?;
        let identity = path_identity(&path).map_err(|_| storage_unavailable())?;
        let record = Record {
            id,
            path,
            identity,
            core_id: Some(id),
            lifecycle: None,
            default: false,
            ssh: Some(target),
        };
        let mut next = state.records.clone();
        next.insert(id, record.clone());
        self.commit(&mut state, next)?;
        Ok(record)
    }

    pub fn verify(&self, record: &Record) -> Result<(), RpcError> {
        self.verify_private_dirs()
            .map_err(|_| storage_unavailable())?;
        if record.ssh.is_some() {
            let roots = self.ssh_roots_dir();
            if !record.path.starts_with(&roots) {
                return Err(invalid_directory());
            }
            check_private(&record.path, self.uid).map_err(|_| invalid_directory())?;
            let actual = path_identity(&record.path).map_err(|_| invalid_directory())?;
            if actual != record.identity {
                return Err(invalid_directory());
            }
            return Ok(());
        }
        if record.default {
            return self
                .default
                .as_ref()
                .filter(|default| default.matches(record))
                .ok_or_else(invalid_directory)?
                .verify(self.uid)
                .map_err(|_| invalid_directory());
        }
        if self.excluded.iter().any(|p| overlap(p, &record.path)) {
            return Err(invalid_directory());
        }
        self.check_path(&record.path, record.identity)
    }
    /// Sensitive paths contained in the default project are still outside
    /// the tool boundary. Do not pass the project root or an ancestor: that
    /// would hide the whole project instead of just the private paths.
    pub fn protected_in_default<'a>(
        &'a self,
        root: &'a Path,
    ) -> impl Iterator<Item = &'a Path> + 'a {
        self.excluded
            .iter()
            .map(PathBuf::as_path)
            .filter(move |path| {
                *path != root && path.starts_with(root) && !path.starts_with(&self.data)
            })
    }
    fn worker_data_path(&self, id: Uuid) -> PathBuf {
        self.default
            .as_ref()
            .filter(|store| store.id == id)
            .map_or_else(
                || self.workers.join(id.to_string()),
                |store| store.data.clone(),
            )
    }

    /// Locate a registered store without creating a directory or starting a worker.
    pub(super) fn catalog_dir(&self, record: &Record) -> Result<Option<PathBuf>, RpcError> {
        self.verify(record)?;
        let path = self.worker_data_path(record.id);
        match fs::symlink_metadata(&path) {
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && !record.default
                    && record.lifecycle.is_none() =>
            {
                return Ok(None);
            }
            Err(_) => return Err(storage_unavailable()),
            Ok(_) => {}
        }
        check_private(&path, self.uid).map_err(|_| storage_unavailable())?;
        if !already_canonical(&path) {
            return Err(storage_unavailable());
        }
        Ok(Some(path))
    }

    pub fn worker_dir(&self, id: Uuid) -> anyhow::Result<PathBuf> {
        self.verify_private_dirs()?;
        let path = self.worker_data_path(id);
        if let Some(default) = &self.default
            && default.id == id
        {
            default.verify(self.uid)?;
            return Ok(path);
        }
        create_private(&path, self.uid)?;
        anyhow::ensure!(already_canonical(&path), "worker data path was replaced");
        Ok(path)
    }
    pub fn bind(&self, id: Uuid, core_id: Uuid) -> Result<(), RpcError> {
        let mut state = self.state.lock().unwrap();
        if state.poisoned {
            return Err(storage_unavailable());
        }
        let record = state.records.get(&id).ok_or_else(storage_unavailable)?;
        if core_id.is_nil()
            || state
                .records
                .values()
                .any(|r| r.id != id && r.core_id == Some(core_id))
        {
            return Err(storage_unavailable());
        }
        if let Some(expected) = record.core_id {
            return if expected == core_id {
                Ok(())
            } else {
                Err(RpcError::new(-32099, "workspace worker identity changed"))
            };
        }
        let mut next = state.records.clone();
        next.get_mut(&id).unwrap().core_id = Some(core_id);
        self.commit(&mut state, next)
    }
    pub fn observe(&self, id: Uuid, core_id: Uuid, lifecycle: Lifecycle) -> Result<(), RpcError> {
        let mut state = self.state.lock().unwrap();
        if state.poisoned {
            return Err(storage_unavailable());
        }
        let record = state.records.get(&id).ok_or_else(storage_unavailable)?;
        if record.core_id != Some(core_id) {
            return Err(storage_unavailable());
        }
        if let Some(old) = record.lifecycle {
            if lifecycle == old || lifecycle.revision < old.revision {
                return Ok(());
            }
            if lifecycle.revision == old.revision {
                return Err(storage_unavailable());
            }
        }
        let mut next = state.records.clone();
        next.get_mut(&id).unwrap().lifecycle = Some(lifecycle);
        self.commit(&mut state, next)
    }
}
fn archived_conflict() -> RpcError {
    RpcError::new(
        pa_plugin_protocol::CONFLICT,
        "workspace is archived; open it to inspect or restore it explicitly",
    )
}
fn too_many_dirs() -> RpcError {
    RpcError::new(
        -32001,
        "too many directories to list; configure a narrower allowed root",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_restart_releases_lock_while_duplicate_descriptor_is_still_open() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("state");
        let open = || Registry::open(&data, Vec::new(), Vec::new(), None);
        let first = open().unwrap();
        // As with fork-before-exec, clone keeps the same open file description.
        let inherited = first.lock.try_clone().unwrap();
        assert!(
            open().is_err(),
            "an active owner still excludes a second registry"
        );
        drop(first);
        let second = open().expect("an unrelated descriptor must not delay restart");
        drop(inherited);
        assert!(
            open().is_err(),
            "closing the inherited fd cannot unlock the new owner"
        );
        drop(second);
        assert!(open().is_ok());
    }
}

#[cfg(test)]
mod ssh_registry_tests {
    use super::*;
    use pa_plugin_protocol::workspace::{SshAuthRef, SshTarget};

    #[test]
    fn ssh_record_persists_verifies_and_formats_remote_row() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("workspaces");
        let root = tmp.path().join("projects");
        fs::create_dir_all(&root).unwrap();

        let reg = Registry::open(&data, vec![root.clone()], Vec::new(), None).unwrap();
        let target = SshTarget {
            connection_id: "prod-1".into(),
            host: "10.0.0.8".into(),
            port: 2222,
            username: "deploy".into(),
            remote_root: "/srv/app/".into(),
            auth: SshAuthRef::KeyFile {
                path: "/home/u/.ssh/id_ed25519".into(),
                passphrase_env: None,
            },
            timeout_ms: Some(15_000),
        };
        let rec = reg.add_ssh(target.clone()).unwrap();
        assert_eq!(rec.location().wire_location(), "remote");
        assert!(rec.verify_check_dir(&data));
        reg.verify(&rec).unwrap();

        let row = rec.row("ready");
        assert_eq!(row["location"], "remote");
        assert_eq!(row["path"], "ssh://deploy@10.0.0.8:2222/srv/app");
        assert_eq!(row["name"], "app (deploy@10.0.0.8)");
        assert_eq!(row["ssh"]["connection_id"], "prod-1");
        assert!(row["ssh"].get("auth").is_none());

        // Re-adding same connection_id + remote_root with updated port updates in place
        let mut updated_target = target;
        updated_target.port = 2200;
        let rec2 = reg.add_ssh(updated_target).unwrap();
        assert_eq!(rec2.id, rec.id);
        assert_eq!(rec2.ssh.as_ref().unwrap().port, 2200);

        // Reloading registry from disk preserves SSH record cleanly
        drop(reg);
        let reloaded = Registry::open(&data, vec![root], Vec::new(), None).unwrap();
        let loaded = reloaded.get(rec.id).unwrap();
        assert_eq!(loaded.location().wire_location(), "remote");
        assert_eq!(loaded.ssh.as_ref().unwrap().port, 2200);
        reloaded.verify(&loaded).unwrap();
    }

    trait VerifyHelper {
        fn verify_check_dir(&self, data: &Path) -> bool;
    }
    impl VerifyHelper for Record {
        fn verify_check_dir(&self, data: &Path) -> bool {
            self.path.starts_with(data.join("ssh-roots")) && self.path.is_dir()
        }
    }
}
