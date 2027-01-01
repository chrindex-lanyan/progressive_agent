//! Shared AGENTS.md file access for the Linux host and SSH helper.
//! Only the host supplies a user file. Project reads stay relative to the
//! workspace and return the bytes used for prompt rendering and hashing.
use cap_std::ambient_authority;
use cap_std::fs::{Dir, Metadata, MetadataExt, OpenOptions, OpenOptionsExt};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt as StdMetadataExt;
use std::path::{Component, Path, PathBuf};

struct Workspace {
    root: Dir,
    root_path: PathBuf,
}

pub const MAX_INSTRUCTION_FILE_BYTES: usize = 16 * 1024;
pub const MAX_INSTRUCTION_TOTAL_BYTES: usize = 32 * 1024;
pub const MAX_INSTRUCTION_SOURCES: usize = 8;
pub const MAX_INSTRUCTION_SCOPE_DIRS: usize = 8;
const PROJECT_INSTRUCTION_PATH: &str = "AGENTS.md";

pub type ReadError = (&'static str, Option<String>);
fn diagnostic(code: &'static str, source: Option<String>) -> ReadError {
    (code, source)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    size: u64,
    mode: u32,
    links: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

fn stamp_cap(metadata: &Metadata) -> FileStamp {
    FileStamp {
        dev: metadata.dev(),
        ino: metadata.ino(),
        size: metadata.len(),
        mode: metadata.mode(),
        links: metadata.nlink(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    }
}

fn stamp_std(metadata: &std::fs::Metadata) -> FileStamp {
    FileStamp {
        dev: metadata.dev(),
        ino: metadata.ino(),
        size: metadata.len(),
        mode: metadata.mode(),
        links: metadata.nlink(),
        modified: (metadata.mtime(), metadata.mtime_nsec()),
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    }
}

fn read_bounded<R: Read>(reader: &mut R, max: usize) -> Result<Vec<u8>, &'static str> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let count = reader.read(&mut buffer).map_err(|_| "unreadable")?;
        if count == 0 {
            break;
        }
        if bytes.len().saturating_add(count) > max {
            return Err("file_too_large");
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    Ok(bytes)
}

fn file_content(bytes: Vec<u8>) -> Result<String, &'static str> {
    let text = String::from_utf8(bytes).map_err(|_| "not_utf8")?;
    if text.contains('\0') {
        return Err("nul_byte");
    }
    Ok(text)
}

fn read_regular_in_dir(
    directory: &Dir,
    relative: &Path,
    expected: &Path,
    expected_stamp: Option<FileStamp>,
    source: &str,
) -> Result<Option<String>, ReadError> {
    let Some(name) = relative.file_name() else {
        return Err(diagnostic("unreadable", Some(source.to_owned())));
    };
    let metadata = match directory.symlink_metadata(name) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(diagnostic("unreadable", Some(source.to_owned()))),
    };
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(diagnostic("not_regular_file", Some(source.to_owned())));
    }
    if metadata.len() > MAX_INSTRUCTION_FILE_BYTES as u64 {
        return Err(diagnostic("file_too_large", Some(source.to_owned())));
    }
    if let Some(expected_stamp) = expected_stamp
        && stamp_cap(&metadata) != expected_stamp
    {
        return Err(diagnostic("conflict", Some(source.to_owned())));
    }
    let options = {
        let mut options = OpenOptions::new();
        options
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        options
    };
    let mut file = match directory.open_with(name, &options) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && expected_stamp.is_none() => {
            return Ok(None);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(diagnostic("conflict", Some(source.to_owned())));
        }
        Err(_) => return Err(diagnostic("unreadable", Some(source.to_owned()))),
    };
    let actual = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .map_err(|_| diagnostic("unreadable", Some(source.to_owned())))?;
    if actual != expected {
        return Err(diagnostic("path_escape", Some(source.to_owned())));
    }
    let before = file
        .metadata()
        .map_err(|_| diagnostic("unreadable", Some(source.to_owned())))?;
    if stamp_cap(&before) != stamp_cap(&metadata) {
        return Err(diagnostic("conflict", Some(source.to_owned())));
    }
    let bytes = read_bounded(&mut file, MAX_INSTRUCTION_FILE_BYTES)
        .map_err(|code| diagnostic(code, Some(source.to_owned())))?;
    let after = file
        .metadata()
        .map_err(|_| diagnostic("unreadable", Some(source.to_owned())))?;
    let final_actual = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .map_err(|_| diagnostic("conflict", Some(source.to_owned())))?;
    if final_actual != expected
        || stamp_cap(&before) != stamp_cap(&after)
        || bytes.len() as u64 != after.len()
    {
        return Err(diagnostic("conflict", Some(source.to_owned())));
    }
    match file_content(bytes) {
        Ok(content) => Ok(Some(content)),
        Err(code) => Err(diagnostic(code, Some(source.to_owned()))),
    }
}

impl Workspace {
    fn open(root: &Path) -> Result<Self, ReadError> {
        let root_path =
            std::fs::canonicalize(root).map_err(|_| diagnostic("invalid_workspace", None))?;
        let metadata =
            std::fs::metadata(&root_path).map_err(|_| diagnostic("invalid_workspace", None))?;
        if !metadata.is_dir() {
            return Err(diagnostic("invalid_workspace", None));
        }
        let root = Dir::open_ambient_dir(&root_path, ambient_authority())
            .map_err(|_| diagnostic("invalid_workspace", None))?;
        let actual = std::fs::read_link(format!("/proc/self/fd/{}", root.as_raw_fd()))
            .map_err(|_| diagnostic("invalid_workspace", None))?;
        let opened = root
            .dir_metadata()
            .map_err(|_| diagnostic("invalid_workspace", None))?;
        if actual != root_path || opened.dev() != metadata.dev() || opened.ino() != metadata.ino() {
            return Err(diagnostic("invalid_workspace", None));
        }
        Ok(Self { root, root_path })
    }

    fn verify_dir(&self, directory: &Dir, relative: &Path) -> Result<(), ReadError> {
        let actual = std::fs::read_link(format!("/proc/self/fd/{}", directory.as_raw_fd()))
            .map_err(|_| diagnostic("unreadable", Some(relative.to_string_lossy().into_owned())))?;
        if actual != self.root_path.join(relative) {
            return Err(diagnostic(
                "path_escape",
                Some(relative.to_string_lossy().into_owned()),
            ));
        }
        Ok(())
    }

    fn open_dir(&self, relative: &Path) -> Result<Option<Dir>, ReadError> {
        let mut prefix = PathBuf::new();
        for component in relative.components() {
            let Component::Normal(part) = component else {
                return Err(diagnostic("invalid_scope_path", None));
            };
            prefix.push(part);
            match self.root.symlink_metadata(&prefix) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(diagnostic(
                        "path_escape",
                        Some(relative.to_string_lossy().into_owned()),
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(_) => {
                    return Err(diagnostic(
                        "unreadable",
                        Some(relative.to_string_lossy().into_owned()),
                    ));
                }
            }
        }
        let directory = match self.root.open_dir(relative) {
            Ok(directory) => directory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => {
                return Err(diagnostic(
                    "unreadable",
                    Some(relative.to_string_lossy().into_owned()),
                ));
            }
        };
        self.verify_dir(&directory, relative)?;
        Ok(Some(directory))
    }

    fn read_in_dir(
        &self,
        directory: &Dir,
        relative: &Path,
        source: &str,
    ) -> Result<Option<String>, ReadError> {
        let expected = self.root_path.join(relative);
        read_regular_in_dir(directory, relative, &expected, None, source)
    }
}

fn validate_user_path(path: &Path) -> Result<(), ReadError> {
    if path.as_os_str().is_empty() || !path.is_absolute() || path.to_string_lossy().contains('\0') {
        return Err(diagnostic("invalid_user_path", None));
    }
    let mut saw_root = false;
    for component in path.components() {
        match component {
            Component::RootDir if !saw_root => saw_root = true,
            Component::Normal(_) if saw_root => {}
            _ => return Err(diagnostic("invalid_user_path", None)),
        }
    }
    if !saw_root || path.file_name().is_none() {
        return Err(diagnostic("invalid_user_path", None));
    }
    let normalized: PathBuf = path.components().collect();
    if normalized != path {
        return Err(diagnostic("invalid_user_path", None));
    }
    Ok(())
}

fn open_user_parent(path: &Path, label: &str) -> Result<Option<Dir>, ReadError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| diagnostic("invalid_user_path", None))?;
    let metadata = match std::fs::symlink_metadata(parent) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(diagnostic("unreadable", Some(label.to_owned()))),
    };
    if metadata.file_type().is_symlink() {
        return Err(diagnostic("path_escape", Some(label.to_owned())));
    }
    if !metadata.is_dir() {
        return Err(diagnostic("not_regular_file", Some(label.to_owned())));
    }
    let canonical = std::fs::canonicalize(parent)
        .map_err(|_| diagnostic("unreadable", Some(label.to_owned())))?;
    if canonical != parent {
        return Err(diagnostic("path_escape", Some(label.to_owned())));
    }
    let directory = Dir::open_ambient_dir(parent, ambient_authority())
        .map_err(|_| diagnostic("unreadable", Some(label.to_owned())))?;
    let actual = std::fs::read_link(format!("/proc/self/fd/{}", directory.as_raw_fd()))
        .map_err(|_| diagnostic("unreadable", Some(label.to_owned())))?;
    if actual != parent {
        return Err(diagnostic("path_escape", Some(label.to_owned())));
    }
    let opened = directory
        .dir_metadata()
        .map_err(|_| diagnostic("unreadable", Some(label.to_owned())))?;
    let before = stamp_std(&metadata);
    if opened.dev() != before.dev || opened.ino() != before.ino {
        return Err(diagnostic("conflict", Some(label.to_owned())));
    }
    Ok(Some(directory))
}

pub fn read_user_file(path: &Path, label: &str) -> Result<Option<String>, ReadError> {
    validate_user_path(path)?;
    let Some(parent) = open_user_parent(path, label)? else {
        return Ok(None);
    };
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(diagnostic("unreadable", Some(label.to_owned()))),
    };
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(diagnostic("not_regular_file", Some(label.to_owned())));
    }
    if metadata.len() > MAX_INSTRUCTION_FILE_BYTES as u64 {
        return Err(diagnostic("file_too_large", Some(label.to_owned())));
    }
    let canonical = match std::fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(diagnostic("unreadable", Some(label.to_owned()))),
    };
    if canonical != path {
        return Err(diagnostic("path_escape", Some(label.to_owned())));
    }
    let Some(name) = path.file_name() else {
        return Err(diagnostic("invalid_user_path", None));
    };
    read_regular_in_dir(
        &parent,
        Path::new(name),
        path,
        Some(stamp_std(&metadata)),
        label,
    )
}

/// Read the root and the ancestors of the observed directories in one pass.
pub fn read_project(
    root: &Path,
    scopes: &[impl AsRef<Path>],
) -> Result<Vec<(String, String)>, ReadError> {
    if scopes.len() > MAX_INSTRUCTION_SCOPE_DIRS {
        return Err(diagnostic("too_many_scope_dirs", None));
    }
    let workspace = Workspace::open(root)?;
    let mut loaded = Vec::new();
    if let Some(content) = workspace.read_in_dir(
        &workspace.root,
        Path::new(PROJECT_INSTRUCTION_PATH),
        PROJECT_INSTRUCTION_PATH,
    )? {
        loaded.push((PROJECT_INSTRUCTION_PATH.to_owned(), content));
    }
    let mut candidates = BTreeSet::new();
    let mut opened_scopes = BTreeMap::new();
    for scope in scopes {
        let scope = scope.as_ref();
        let Some(directory) = workspace.open_dir(scope)? else {
            // A missing scope directory contributes no loadable files.
            continue;
        };
        // Keep the exact capability used for the existence check. The read
        // below must not reopen a replacement at the same pathname.
        opened_scopes.insert(scope.to_path_buf(), directory);
        let mut prefix = PathBuf::new();
        for component in scope.components() {
            let Component::Normal(part) = component else {
                return Err(diagnostic("invalid_scope_path", None));
            };
            prefix.push(part);
            candidates.insert(prefix.clone());
        }
    }
    let mut ordered: Vec<PathBuf> = candidates.into_iter().collect();
    ordered.sort_by(|left, right| {
        let left_depth = left.components().count();
        let right_depth = right.components().count();
        left_depth
            .cmp(&right_depth)
            .then_with(|| left.as_os_str().cmp(right.as_os_str()))
    });

    for directory in ordered {
        let opened = match opened_scopes.remove(&directory) {
            Some(directory) => Some(directory),
            None => workspace.open_dir(&directory)?,
        };
        let Some(handle) = opened else {
            continue;
        };
        let path = directory.join(PROJECT_INSTRUCTION_PATH);
        let display = path.to_string_lossy().into_owned();
        if let Some(content) = workspace.read_in_dir(&handle, &path, &display)? {
            loaded.push((display, content));
            if loaded.len() > MAX_INSTRUCTION_SOURCES {
                return Err(diagnostic("too_many_sources", None));
            }
        }
    }
    if loaded.iter().map(|(_, text)| text.len()).sum::<usize>() > MAX_INSTRUCTION_TOTAL_BYTES {
        return Err(diagnostic("aggregate_budget_exceeded", None));
    }
    Ok(loaded)
}
