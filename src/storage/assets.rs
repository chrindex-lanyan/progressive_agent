//! Storage assets responsibilities.
use super::*;

impl Storage {
    /// Finish interrupted no-clobber publication while the instance lock is held.
    /// Only our private temporary name may be removed; unrelated hard links
    /// continue to fail the normal single-link integrity check.
    pub(super) fn recover_pending_assets(&self) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let directory = self.asset_directory();
            for path in [self.data_dir.join("assets"), directory.clone()] {
                let metadata = match fs::symlink_metadata(&path) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(error) => return Err(error.into()),
                };
                ensure!(
                    metadata.is_dir() && !metadata.file_type().is_symlink(),
                    "invalid asset directory"
                );
                check_mode(&metadata, &path, 0o700)?;
            }
            let mut changed = false;
            for entry in fs::read_dir(&directory)? {
                let entry = entry?;
                let name = entry.file_name();
                let Some(suffix) = name
                    .to_str()
                    .and_then(|name| name.strip_prefix(".pending-"))
                else {
                    continue;
                };
                let Ok(id) = Uuid::parse_str(suffix) else {
                    continue;
                };
                if id.to_string() != suffix || id.get_version_num() != 4 {
                    continue;
                }
                let path = entry.path();
                let metadata = fs::symlink_metadata(&path)?;
                ensure!(
                    metadata.is_file() && !metadata.file_type().is_symlink(),
                    "invalid pending asset"
                );
                check_mode(&metadata, &path, 0o600)?;
                match metadata.nlink() {
                    1 => {} // Interrupted before publication: no committed name references it.
                    2 => {
                        ensure!(
                            metadata.len() <= MAX_ASSET_BYTES as u64,
                            "pending asset exceeds 16 MiB"
                        );
                        let mut bytes = Vec::new();
                        File::open(&path)?
                            .take(MAX_ASSET_BYTES as u64 + 1)
                            .read_to_end(&mut bytes)?;
                        ensure!(
                            bytes.len() as u64 == metadata.len(),
                            "pending asset length mismatch"
                        );
                        let digest = format!("{:x}", Sha256::digest(&bytes));
                        let target = directory.join(digest);
                        let published = fs::symlink_metadata(&target)?;
                        ensure!(
                            published.is_file()
                                && !published.file_type().is_symlink()
                                && published.dev() == metadata.dev()
                                && published.ino() == metadata.ino()
                                && published.nlink() == 2,
                            "pending asset does not match its published inode"
                        );
                        check_mode(&published, &target, 0o600)?;
                    }
                    _ => anyhow::bail!("refusing multiply linked pending asset"),
                }
                fs::remove_file(&path)?;
                changed = true;
            }
            if changed {
                sync_dir(&directory)?;
            }
        }
        Ok(())
    }

    pub fn put_asset(&mut self, bytes: &[u8]) -> std::result::Result<AssetRef, RpcError> {
        self.put_asset_marked(bytes).map(|(asset, _)| asset)
    }

    pub(super) fn put_asset_marked(
        &mut self,
        bytes: &[u8],
    ) -> std::result::Result<(AssetRef, Option<fs::Metadata>), RpcError> {
        self.check_healthy()?;
        if bytes.len() > MAX_ASSET_BYTES {
            return Err(RpcError::invalid_params("asset exceeds 16 MiB"));
        }
        let reference = AssetRef {
            sha256: format!("{:x}", Sha256::digest(bytes)),
            bytes: bytes.len() as u64,
        };
        let result = (|| -> Result<Option<fs::Metadata>> {
            let directory = self.asset_directory();
            private_dir(&self.data_dir.join("assets"))?;
            private_dir(&directory)?;
            let target = directory.join(&reference.sha256);
            if fs::symlink_metadata(&target).is_ok() {
                self.read_asset_inner(&reference)?;
                File::open(&target)?.sync_all()?;
                sync_dir(&directory)?;
                return Ok(None);
            }
            let temporary = directory.join(format!(".pending-{}", Uuid::new_v4()));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            let owned = file.metadata()?;
            // Atomic no-clobber publication; unlike rename this cannot replace an existing asset.
            fs::hard_link(&temporary, &target)?;
            fs::remove_file(&temporary)?;
            sync_dir(&directory)?;
            sync_dir(&self.data_dir.join("assets"))?;
            sync_dir(&self.data_dir)?;
            self.read_asset_inner(&reference)?;
            Ok(Some(owned))
        })();
        match result {
            Ok(created) => Ok((reference, created)),
            Err(error) => {
                self.poisoned.store(true, Ordering::Release);
                Err(storage_error(error))
            }
        }
    }

    pub(super) fn rollback_new_input_assets(
        &mut self,
        created: &[(AssetRef, fs::Metadata)],
    ) -> std::result::Result<(), RpcError> {
        if created.is_empty() {
            return Ok(());
        }
        let result = (|| -> Result<()> {
            let directory = self.asset_directory();
            for (asset, expected) in created {
                let target = directory.join(&asset.sha256);
                let current = fs::symlink_metadata(&target)?;
                ensure!(
                    current.is_file()
                        && !current.file_type().is_symlink()
                        && current.len() == expected.len(),
                    "new image asset changed before rollback"
                );
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    ensure!(
                        current.dev() == expected.dev()
                            && current.ino() == expected.ino()
                            && current.nlink() == 1,
                        "new image asset identity changed before rollback"
                    );
                }
                self.read_asset_inner(asset)?;
                fs::remove_file(&target)?;
            }
            sync_dir(&directory)?;
            Ok(())
        })();
        self.business_result(result.map_err(storage_error))
    }

    pub fn read_asset(&self, reference: &AssetRef) -> std::result::Result<Vec<u8>, RpcError> {
        self.check_healthy()?;
        self.read_asset_inner(reference).map_err(storage_error)
    }

    pub fn validate_asset_reference(reference: &AssetRef) -> std::result::Result<(), RpcError> {
        if reference.sha256.len() != 64
            || !reference
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || reference.bytes > MAX_ASSET_BYTES as u64
        {
            return Err(RpcError::invalid_params(
                "asset reference requires a lowercase SHA-256 and at most 16 MiB",
            ));
        }
        Ok(())
    }

    /// Caller references are not proof that an asset was already committed.
    /// Unknown hashes and incorrect claimed lengths are ordinary lookup errors.
    pub fn read_requested_asset(
        &self,
        reference: &AssetRef,
    ) -> std::result::Result<Vec<u8>, RpcError> {
        self.check_healthy()?;
        Self::validate_asset_reference(reference)?;
        let path = self.asset_directory().join(&reference.sha256);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(value) => value,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(RpcError::new(
                    NOT_FOUND,
                    "asset not found; temporary exports require their export_id",
                ));
            }
            Err(error) => return Err(storage_error(error)),
        };
        if !metadata.is_file()
            || metadata.file_type().is_symlink()
            || metadata.len() > MAX_ASSET_BYTES as u64
        {
            return Err(RpcError::new(
                STORAGE_ERROR,
                "asset storage integrity failure",
            ));
        }
        let actual = AssetRef {
            sha256: reference.sha256.clone(),
            bytes: metadata.len(),
        };
        let bytes = self.read_asset(&actual)?;
        if reference.bytes != actual.bytes {
            return Err(RpcError::new(
                CONFLICT,
                "asset reference length does not match the object",
            ));
        }
        Ok(bytes)
    }

    pub(super) fn asset_directory(&self) -> PathBuf {
        self.data_dir
            .join("assets")
            .join(self.workspace_id.to_string())
    }

    pub(super) fn read_asset_inner(&self, reference: &AssetRef) -> Result<Vec<u8>> {
        self.read_asset_controlled(reference, &|| Ok(()))
    }
    pub(super) fn read_asset_controlled(
        &self,
        reference: &AssetRef,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<u8>> {
        self.read_asset_in_workspace_controlled(reference, self.workspace_id, check)
    }

    pub(super) fn read_asset_in_workspace_controlled(
        &self,
        reference: &AssetRef,
        workspace: Uuid,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Vec<u8>> {
        Self::read_asset_at(&self.data_dir, workspace, reference, check, true)
    }

    /// Immutable address space captured from the verified session; callers must
    /// hold the workspace observation lease while using it.
    pub(crate) fn transcript_assets(&self) -> TranscriptAssets {
        TranscriptAssets(self.data_dir.clone(), self.workspace_id)
    }

    fn read_asset_at(
        data_dir: &Path,
        workspace: Uuid,
        reference: &AssetRef,
        check: &dyn Fn() -> Result<()>,
        collect: bool,
    ) -> Result<Vec<u8>> {
        check()?;
        ensure!(!workspace.is_nil(), "invalid asset workspace");
        ensure!(
            reference.sha256.len() == 64
                && reference
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "invalid asset digest"
        );
        ensure!(
            reference.bytes <= MAX_ASSET_BYTES as u64,
            "asset exceeds 16 MiB"
        );
        let directory = data_dir.join("assets").join(workspace.to_string());
        // Check the exact source directory without fallback or writes on a read.
        for path in [data_dir.join("assets"), directory.clone()] {
            let metadata = fs::symlink_metadata(&path)?;
            ensure!(
                metadata.is_dir() && !metadata.file_type().is_symlink(),
                "invalid asset directory"
            );
            check_mode(&metadata, &path, 0o700)?;
        }
        let path = directory.join(&reference.sha256);
        check_private_file(&path)?;
        let file = File::open(&path)?;
        ensure!(
            file.metadata()?.len() == reference.bytes,
            "asset length mismatch"
        );
        let mut bytes = Vec::new();
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut limited = file.take(MAX_ASSET_BYTES as u64 + 1);
        let mut chunk = [0u8; 65536];
        loop {
            check()?;
            let count = limited.read(&mut chunk)?;
            if count == 0 {
                break;
            }
            hasher.update(&chunk[..count]);
            size += count as u64;
            if collect {
                bytes.extend_from_slice(&chunk[..count]);
            }
        }
        ensure!(
            size == reference.bytes && format!("{:x}", hasher.finalize()) == reference.sha256,
            "asset content digest mismatch"
        );
        Ok(bytes)
    }
}

pub(crate) struct TranscriptAssets(PathBuf, Uuid);

impl TranscriptAssets {
    pub(crate) fn read(&self, reference: &AssetRef) -> std::result::Result<Vec<u8>, RpcError> {
        Storage::read_asset_at(&self.0, self.1, reference, &|| Ok(()), true).map_err(storage_error)
    }

    pub(crate) fn verify(&self, reference: &AssetRef) -> std::result::Result<(), RpcError> {
        Storage::read_asset_at(&self.0, self.1, reference, &|| Ok(()), false)
            .map(drop)
            .map_err(storage_error)
    }
}
