//! Import declared image files from the plugin's private artifact spool.
use super::*;
use crate::{images, tools::Artifact};
use cap_std::{ambient_authority, fs::Dir};
use sha2::{Digest, Sha256};
use std::io::Read;
use uuid::Uuid;

fn invalid() -> RpcError {
    RpcError::invalid_params("invalid plugin image artifact")
}

pub(super) fn import(data: &Path, names: Value) -> Result<(Vec<Artifact>, Vec<Value>), RpcError> {
    let names = names
        .as_array()
        .filter(|a| a.len() <= images::MAX_IMAGES)
        .ok_or_else(invalid)?;
    let mut artifacts = Vec::new();
    let mut meta = Vec::new();
    if names.is_empty() {
        return Ok((artifacts, meta));
    }
    let root = Dir::open_ambient_dir(data, ambient_authority()).map_err(|_| invalid())?;
    if !root.symlink_metadata("artifacts").is_ok_and(|m| m.is_dir()) {
        return Err(invalid());
    }
    let dir = root.open_dir("artifacts").map_err(|_| invalid())?;
    let mut remaining = images::MAX_TOTAL_IMAGE_BYTES as u64;
    for name in names {
        let name = name.as_str().ok_or_else(invalid)?;
        let (stem, extension) = name.rsplit_once('.').ok_or_else(invalid)?;
        if !matches!(extension, "png" | "jpg" | "jpeg")
            || Uuid::parse_str(stem).is_err()
            || !dir.symlink_metadata(name).is_ok_and(|m| m.is_file())
        {
            return Err(invalid());
        }
        let file = dir.open(name).map_err(|_| invalid())?.into_std();
        let stat = file.metadata().map_err(|_| invalid())?;
        #[cfg(unix)]
        let single = std::os::unix::fs::MetadataExt::nlink(&stat) == 1;
        #[cfg(windows)]
        let single = crate::platform::file_hard_link_count(&file).is_ok_and(|n| n == 1);
        if !single || !stat.is_file() || stat.len() > remaining {
            return Err(invalid());
        }
        let mut bytes = Vec::with_capacity(stat.len() as usize);
        file.take(remaining + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| invalid())?;
        remaining = remaining
            .checked_sub(bytes.len() as u64)
            .ok_or_else(invalid)?;
        let info = images::inspect_artifact(&bytes).map_err(|_| invalid())?;
        if (extension == "png") != (info.media_type == "image/png") {
            return Err(invalid());
        }
        meta.push(json!({
            "artifact_index": artifacts.len(),
            "media_type": info.media_type,
            "width": info.width,
            "height": info.height,
            "bytes": bytes.len(),
        }));
        artifacts.push(Artifact {
            sha256: format!("{:x}", Sha256::digest(&bytes)),
            media_type: info.media_type.to_owned(),
            bytes,
        });
        let _ = dir.remove_file(name);
    }
    Ok((artifacts, meta))
}
