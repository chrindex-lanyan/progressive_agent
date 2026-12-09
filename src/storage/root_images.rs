//! Private normalized image files. Generic CAS readers never enter this namespace.
use super::*;
#[cfg(test)]
use crate::root_images::RootImageRecord;
use crate::root_images::{BoundRootImage, MAX_BYTES, PrivateRootImageRef};

fn private_error() -> RpcError {
    RpcError::new(STORAGE_ERROR, "private root image storage is unavailable")
        .with_data(json!({"code":"root_image_storage_error"}))
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use cap_std::fs::{Dir, MetadataExt as _, OpenOptions as CapOptions, OpenOptionsExt as _};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    fn directory_metadata(metadata: &fs::Metadata) -> std::result::Result<(), RpcError> {
        if !metadata.is_dir()
            || metadata.uid() != unsafe { nix::libc::geteuid() }
            || metadata.permissions().mode() & 0o7777 != 0o700
        {
            return Err(private_error());
        }
        Ok(())
    }

    pub(super) fn session_dir(
        root: &Path,
        reference: &PrivateRootImageRef,
        create: bool,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Dir, RpcError> {
        check()?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
            .open(root)
            .map_err(|_| private_error())?;
        directory_metadata(&file.metadata().map_err(|_| private_error())?)?;
        let mut dir = Dir::from_std_file(file);
        for component in [
            "root-images".to_owned(),
            "v1".to_owned(),
            reference.workspace_id().to_string(),
            reference.session_id().to_string(),
        ] {
            check()?;
            if create {
                match dir.create_dir(&component) {
                    Ok(()) => {
                        dir.set_permissions(
                            &component,
                            cap_std::fs::Permissions::from_std(fs::Permissions::from_mode(0o700)),
                        )
                        .map_err(|_| private_error())?;
                        dir.open(".")
                            .and_then(|file| file.sync_all())
                            .map_err(|_| private_error())?;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(_) => return Err(private_error()),
                }
            }
            let mut options = CapOptions::new();
            options.read(true).custom_flags(
                nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC,
            );
            let child = dir
                .open_with(&component, &options)
                .map_err(|_| private_error())?
                .into_std();
            directory_metadata(&child.metadata().map_err(|_| private_error())?)?;
            dir = Dir::from_std_file(child);
        }
        check()?;
        Ok(dir)
    }

    pub(super) fn read(
        root: &Path,
        reference: &PrivateRootImageRef,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Vec<u8>, RpcError> {
        let dir = session_dir(root, reference, false, check)?;
        let name = format!("{}.png", reference.call_id());
        let mut options = CapOptions::new();
        options
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_CLOEXEC);
        check()?;
        let mut file = dir
            .open_with(&name, &options)
            .map_err(|_| private_error())?
            .into_std();
        let stamp = file.metadata().map_err(|_| private_error())?;
        if !stamp.is_file()
            || stamp.nlink() != 1
            || stamp.uid() != unsafe { nix::libc::geteuid() }
            || stamp.mode() & 0o7777 != 0o600
            || stamp.len() != reference.bytes()
            || stamp.len() > MAX_BYTES
        {
            return Err(private_error());
        }
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 65536];
        loop {
            check()?;
            let got = file.read(&mut buffer).map_err(|_| private_error())?;
            if got == 0 {
                break;
            }
            if bytes.len() + got > MAX_BYTES as usize {
                return Err(private_error());
            }
            bytes.extend_from_slice(&buffer[..got]);
        }
        check()?;
        let current = file.metadata().map_err(|_| private_error())?;
        let entry = dir.symlink_metadata(&name).map_err(|_| private_error())?;
        let same = |a: &fs::Metadata, b: &fs::Metadata| {
            a.dev() == b.dev()
                && a.ino() == b.ino()
                && a.len() == b.len()
                && a.nlink() == b.nlink()
                && a.mode() == b.mode()
                && a.mtime() == b.mtime()
                && a.mtime_nsec() == b.mtime_nsec()
                && a.ctime() == b.ctime()
                && a.ctime_nsec() == b.ctime_nsec()
        };
        if !same(&stamp, &current)
            || current.dev() != entry.dev()
            || current.ino() != entry.ino()
            || entry.file_type().is_symlink()
            || bytes.len() as u64 != reference.bytes()
            || crate::compaction::digest(&bytes) != reference.sha256()
        {
            return Err(private_error());
        }
        Ok(bytes)
    }

    #[cfg(test)]
    pub(super) fn put(
        root: &Path,
        reference: &PrivateRootImageRef,
        bytes: &[u8],
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<(), RpcError> {
        let dir = session_dir(root, reference, true, check)?;
        let name = format!("{}.png", reference.call_id());
        let temporary = format!(".pending-{}-{}", reference.call_id(), Uuid::new_v4());
        let mut options = CapOptions::new();
        options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC);
        check()?;
        let mut file = dir
            .open_with(&temporary, &options)
            .map_err(|_| private_error())?;
        let result = (|| {
            for chunk in bytes.chunks(65536) {
                check()?;
                file.write_all(chunk).map_err(|_| private_error())?;
            }
            file.sync_all().map_err(|_| private_error())?;
            check()?;
            dir.hard_link(&temporary, &dir, &name)
                .map_err(|_| private_error())?;
            dir.remove_file(&temporary).map_err(|_| private_error())?;
            dir.open(".")
                .and_then(|file| file.sync_all())
                .map_err(|_| private_error())?;
            Ok(())
        })();
        if result.is_err() && dir.symlink_metadata(&temporary).is_ok() {
            dir.remove_file(&temporary).map_err(|_| private_error())?;
            dir.open(".")
                .and_then(|file| file.sync_all())
                .map_err(|_| private_error())?;
        }
        result
    }
}

impl Storage {
    #[cfg(test)]
    pub(crate) fn put_private_root_image(
        &mut self,
        record: &RootImageRecord,
        bytes: &[u8],
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<(), RpcError> {
        self.check_healthy()?;
        check()?;
        record.validate()?;
        if record.workspace_id != self.workspace_id
            || self.get_session(record.session_id)?.workspace_id != record.workspace_id
        {
            return Err(crate::root_images::invalid());
        }
        crate::root_images::validate_normalized_png(record, bytes)?;
        check()?;
        #[cfg(target_os = "linux")]
        {
            let reference = record.private_ref()?;
            let result = linux::put(&self.data_dir, &reference, bytes, check);
            if result
                .as_ref()
                .err()
                .is_some_and(|error| error.code == STORAGE_ERROR)
            {
                self.poisoned.store(true, Ordering::Release);
            }
            result?;
            let actual = linux::read(&self.data_dir, &reference, check)?;
            crate::root_images::validate_normalized_png(record, &actual)?;
            check()?;
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        Err(private_error())
    }

    pub(crate) fn read_bound_root_image(
        &self,
        bound: &BoundRootImage,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Vec<u8>, RpcError> {
        self.check_healthy()?;
        check()?;
        let record = bound.record();
        if record.workspace_id != self.workspace_id
            || self.get_session(record.session_id)?.workspace_id != record.workspace_id
        {
            return Err(crate::root_images::invalid());
        }
        Self::read_private_root_image_at(&self.data_dir, bound, check)
    }

    pub(crate) fn read_private_root_image_at(
        root: &Path,
        bound: &BoundRootImage,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Vec<u8>, RpcError> {
        check()?;
        #[cfg(target_os = "linux")]
        {
            let bytes = linux::read(root, bound.private_ref(), check)?;
            crate::root_images::validate_normalized_png(bound.record(), &bytes)?;
            check()?;
            Ok(bytes)
        }
        #[cfg(not(target_os = "linux"))]
        Err(private_error())
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub(super) struct PrivateFile {
    pub(super) relative_path: String,
    pub(super) workspace: Uuid,
    pub(super) session: Uuid,
    pub(super) call: Uuid,
    pub(super) sha256: String,
    pub(super) bytes: u64,
    pub(super) metadata: fs::Metadata,
}

#[cfg(target_os = "linux")]
fn private_directory(path: &Path) -> std::result::Result<(), RpcError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let m = fs::symlink_metadata(path).map_err(|_| private_error())?;
    if !m.is_dir()
        || m.file_type().is_symlink()
        || m.uid() != unsafe { nix::libc::geteuid() }
        || m.permissions().mode() & 0o7777 != 0o700
    {
        return Err(private_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn canonical_id(text: &str) -> std::result::Result<Uuid, RpcError> {
    let id = Uuid::parse_str(text).map_err(|_| private_error())?;
    if id.is_nil() || id.to_string() != text {
        return Err(private_error());
    }
    Ok(id)
}

#[cfg(target_os = "linux")]
pub(super) fn inventory(
    root: &Path,
    check: &dyn Fn() -> std::result::Result<(), RpcError>,
) -> std::result::Result<Vec<PrivateFile>, RpcError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let base = root.join("root-images");
    if matches!(fs::symlink_metadata(&base), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(Vec::new());
    }
    private_directory(&base)?;
    let versions = fs::read_dir(&base)
        .map_err(|_| private_error())?
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|_| private_error())?;
    if versions.iter().any(|entry| entry.file_name() != "v1") {
        return Err(private_error());
    }
    let base = base.join("v1");
    if matches!(fs::symlink_metadata(&base), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(Vec::new());
    }
    private_directory(&base)?;
    let mut out = Vec::new();
    let mut visited = 0usize;
    for workspace in fs::read_dir(&base).map_err(|_| private_error())? {
        check()?;
        visited += 1;
        if visited > 10000 {
            return Err(private_error());
        }
        let workspace = workspace.map_err(|_| private_error())?;
        let workspace_id = canonical_id(workspace.file_name().to_str().ok_or_else(private_error)?)?;
        private_directory(&workspace.path())?;
        for session in fs::read_dir(workspace.path()).map_err(|_| private_error())? {
            check()?;
            visited += 1;
            if visited > 10000 {
                return Err(private_error());
            }
            let session = session.map_err(|_| private_error())?;
            let session_id = canonical_id(session.file_name().to_str().ok_or_else(private_error)?)?;
            private_directory(&session.path())?;
            for entry in fs::read_dir(session.path()).map_err(|_| private_error())? {
                check()?;
                let entry = entry.map_err(|_| private_error())?;
                let name = entry.file_name();
                let call = canonical_id(
                    name.to_str()
                        .and_then(|name| name.strip_suffix(".png"))
                        .ok_or_else(private_error)?,
                )?;
                let mut file = OpenOptions::new()
                    .read(true)
                    .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                    .open(entry.path())
                    .map_err(|_| private_error())?;
                let metadata = file.metadata().map_err(|_| private_error())?;
                if !metadata.is_file()
                    || metadata.nlink() != 1
                    || metadata.uid() != unsafe { nix::libc::geteuid() }
                    || metadata.mode() & 0o7777 != 0o600
                    || metadata.len() > MAX_BYTES
                {
                    return Err(private_error());
                }
                let mut bytes = Vec::new();
                let mut buffer = [0; 65536];
                loop {
                    check()?;
                    let n = file.read(&mut buffer).map_err(|_| private_error())?;
                    if n == 0 {
                        break;
                    }
                    if bytes.len() + n > MAX_BYTES as usize {
                        return Err(private_error());
                    }
                    bytes.extend_from_slice(&buffer[..n]);
                }
                let current = file.metadata().map_err(|_| private_error())?;
                let named = fs::symlink_metadata(entry.path()).map_err(|_| private_error())?;
                if current.dev() != metadata.dev()
                    || current.ino() != metadata.ino()
                    || current.len() != metadata.len()
                    || current.mtime() != metadata.mtime()
                    || current.mtime_nsec() != metadata.mtime_nsec()
                    || current.ctime() != metadata.ctime()
                    || current.ctime_nsec() != metadata.ctime_nsec()
                    || current.nlink() != 1
                    || named.dev() != current.dev()
                    || named.ino() != current.ino()
                    || named.file_type().is_symlink()
                    || bytes.len() as u64 != metadata.len()
                {
                    return Err(private_error());
                }
                out.push(PrivateFile {
                    relative_path: format!("root-images/v1/{workspace_id}/{session_id}/{call}.png"),
                    workspace: workspace_id,
                    session: session_id,
                    call,
                    sha256: crate::compaction::digest(&bytes),
                    bytes: bytes.len() as u64,
                    metadata,
                });
                if out.len() > 10000 {
                    return Err(private_error());
                }
            }
        }
    }
    check()?;
    Ok(out)
}

impl Storage {
    pub(super) fn recover_pending_root_images(&self) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let namespace = self.data_dir.join("root-images");
            if matches!(fs::symlink_metadata(&namespace), Err(error) if error.kind()==std::io::ErrorKind::NotFound)
            {
                return Ok(());
            }
            private_directory(&namespace).map_err(|e| anyhow::anyhow!(e.message))?;
            let base = namespace.join("v1");
            if matches!(fs::symlink_metadata(&base), Err(error) if error.kind()==std::io::ErrorKind::NotFound)
            {
                return Ok(());
            }
            private_directory(&base).map_err(|e| anyhow::anyhow!(e.message))?;
            let mut visited = 0usize;
            for workspace in fs::read_dir(&base)? {
                visited += 1;
                ensure!(visited <= 10000, "private recovery inventory exceeds bound");
                let workspace = workspace?;
                canonical_id(
                    workspace
                        .file_name()
                        .to_str()
                        .context("invalid private workspace")?,
                )
                .map_err(|e| anyhow::anyhow!(e.message))?;
                let path = workspace.path();
                private_directory(&path).map_err(|e| anyhow::anyhow!(e.message))?;
                for session in fs::read_dir(&path)? {
                    visited += 1;
                    ensure!(visited <= 10000, "private recovery inventory exceeds bound");
                    let session = session?;
                    canonical_id(
                        session
                            .file_name()
                            .to_str()
                            .context("invalid private session")?,
                    )
                    .map_err(|e| anyhow::anyhow!(e.message))?;
                    private_directory(&session.path()).map_err(|e| anyhow::anyhow!(e.message))?;
                    let mut changed = false;
                    for entry in fs::read_dir(session.path())? {
                        visited += 1;
                        ensure!(visited <= 10000, "private recovery inventory exceeds bound");
                        let entry = entry?;
                        let filename = entry.file_name();
                        let Some(name) = filename
                            .to_str()
                            .and_then(|name| name.strip_prefix(".pending-"))
                        else {
                            continue;
                        };
                        ensure!(
                            name.is_ascii() && name.len() == 73 && &name[36..37] == "-",
                            "invalid pending private image"
                        );
                        let call =
                            canonical_id(&name[..36]).map_err(|e| anyhow::anyhow!(e.message))?;
                        canonical_id(&name[37..]).map_err(|e| anyhow::anyhow!(e.message))?;
                        let metadata = fs::symlink_metadata(entry.path())?;
                        ensure!(
                            metadata.is_file()
                                && !metadata.file_type().is_symlink()
                                && metadata.mode() & 0o7777 == 0o600
                                && metadata.uid() == unsafe { nix::libc::geteuid() }
                                && metadata.len() <= MAX_BYTES,
                            "invalid pending private file"
                        );
                        match metadata.nlink() {
                            1 => {}
                            2 => {
                                let target = fs::symlink_metadata(
                                    session.path().join(format!("{call}.png")),
                                )?;
                                ensure!(
                                    target.is_file()
                                        && !target.file_type().is_symlink()
                                        && target.nlink() == 2
                                        && target.dev() == metadata.dev()
                                        && target.ino() == metadata.ino(),
                                    "pending private publication identity mismatch"
                                );
                            }
                            _ => anyhow::bail!("multiply linked pending private image"),
                        }
                        fs::remove_file(entry.path())?;
                        changed = true;
                    }
                    if changed {
                        sync_dir(&session.path())?;
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../tests/unit/storage/root_images.rs"]
mod tests;
