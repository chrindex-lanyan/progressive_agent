//! File operations shared by the four Core settings overlays. Callers own
//! parsing, revision checks, locks and the decision to activate new settings.

use std::fs;
#[cfg(not(windows))]
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use uuid::Uuid;

#[derive(Debug)]
pub(crate) enum Error {
    Unreadable,
    Insecure,
    Oversized,
    WriteFailed,
    // The rename or removal succeeded, but syncing its directory failed.
    DurabilityUnknown,
}

impl Error {
    pub(crate) fn kind(self) -> &'static str {
        match self {
            Self::Unreadable => "unreadable",
            Self::Insecure => "insecure",
            Self::Oversized => "oversized",
            Self::WriteFailed => "write_failed",
            Self::DurabilityUnknown => "durability_unknown",
        }
    }

    // Owners without a separate durability fence report an ordinary write failure.
    pub(crate) fn kind_without_durability(self) -> &'static str {
        match self {
            Self::DurabilityUnknown => Self::WriteFailed.kind(),
            error => error.kind(),
        }
    }
}

pub(crate) fn read(path: &Path, max_bytes: usize) -> Result<Option<Vec<u8>>, Error> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Error::Unreadable),
    };
    if !metadata.is_file() || crate::platform::is_reparse_point(&metadata) {
        return Err(Error::Insecure);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 || metadata.mode() & 0o077 != 0 {
            return Err(Error::Insecure);
        }
    }
    if metadata.len() > max_bytes as u64 {
        return Err(Error::Oversized);
    }
    #[cfg(windows)]
    let bytes = {
        use std::io::Read;
        let file = crate::platform::open_no_follow_read(path).map_err(|_| Error::Unreadable)?;
        let open_meta = file.metadata().map_err(|_| Error::Unreadable)?;
        if !open_meta.is_file()
            || crate::platform::is_reparse_point(&open_meta)
            || crate::platform::file_hard_link_count(&file).map_err(|_| Error::Unreadable)? != 1
            || crate::platform::verify_private_handle_security(&file, false).is_err()
        {
            return Err(Error::Insecure);
        }
        if open_meta.len() > max_bytes as u64 {
            return Err(Error::Oversized);
        }
        let mut bytes = Vec::new();
        file.take(max_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Error::Unreadable)?;
        bytes
    };
    #[cfg(not(windows))]
    let bytes = fs::read(path).map_err(|_| Error::Unreadable)?;
    if bytes.len() > max_bytes {
        return Err(Error::Oversized);
    }
    Ok(Some(bytes))
}

pub(crate) fn publish(
    data_dir: &Path,
    name: &str,
    temporary_prefix: &str,
    max_bytes: usize,
    bytes: &[u8],
) -> Result<(), Error> {
    if bytes.len() > max_bytes {
        return Err(Error::Oversized);
    }
    ensure_private_dir(data_dir)?;
    let temporary = data_dir.join(format!("{temporary_prefix}{}", Uuid::new_v4()));
    let result = write_private(&temporary, bytes).and_then(|()| {
        crate::platform::replace_file(&temporary, &data_dir.join(name))
            .map_err(|_| Error::WriteFailed)
    });
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result?;
    sync_dir(data_dir).map_err(|_| Error::DurabilityUnknown)
}

pub(crate) fn reset(data_dir: &Path, name: &str) -> Result<(), Error> {
    match fs::remove_file(data_dir.join(name)) {
        Ok(()) => sync_dir(data_dir).map_err(|_| Error::DurabilityUnknown),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(Error::WriteFailed),
    }
}

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    #[cfg(windows)]
    let mut file =
        crate::platform::create_private_file(path, false).map_err(|_| Error::WriteFailed)?;
    #[cfg(not(windows))]
    let mut file = {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path).map_err(|_| Error::WriteFailed)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|_| Error::WriteFailed)?;
        }
        file
    };
    file.write_all(bytes).map_err(|_| Error::WriteFailed)?;
    file.sync_all().map_err(|_| Error::WriteFailed)
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<(), Error> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.is_dir() || crate::platform::is_reparse_point(&metadata) {
                return Err(Error::Insecure);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.mode() & 0o077 != 0 {
                    return Err(Error::Insecure);
                }
            }
            #[cfg(windows)]
            {
                if crate::platform::verify_private_path_security(path, true).is_err() {
                    return Err(Error::Insecure);
                }
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(path).map_err(|_| Error::WriteFailed)?;
            #[cfg(windows)]
            crate::platform::apply_private_dacl(path, true).map_err(|_| Error::WriteFailed)?;
            Ok(())
        }
        Err(_) => Err(Error::Unreadable),
    }
}

pub(crate) fn sync_dir(path: &Path) -> Result<(), Error> {
    #[cfg(unix)]
    {
        fs::File::open(path)
            .and_then(|directory| directory.sync_all())
            .map_err(|_| Error::WriteFailed)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}
