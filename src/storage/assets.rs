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
        #[cfg(windows)]
        {
            let directory = self.asset_directory();
            for path in [self.data_dir.join("assets"), directory.clone()] {
                let metadata = match fs::symlink_metadata(&path) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(error) => return Err(error.into()),
                };
                ensure!(
                    metadata.is_dir() && !crate::platform::is_reparse_point(&metadata),
                    "invalid asset directory"
                );
            }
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
                    metadata.is_file() && !crate::platform::is_reparse_point(&metadata),
                    "invalid pending asset"
                );
                fs::remove_file(&path)?;
            }
        }
        Ok(())
    }

    fn remember_publication(
        &mut self,
        reference: &AssetRef,
        version: Option<journal::TranscriptFileVersion>,
    ) {
        // A same-tick rewrite could otherwise inherit the first publication's
        // timestamp. Only remember generations already stable at verification.
        if let Some(version) = version.filter(journal::TranscriptFileVersion::reusable) {
            if self.published_assets.len() == MAX_PAGE_PROOFS {
                self.published_assets.pop_front();
            }
            self.published_assets
                .push_back((reference.sha256.clone(), version));
        }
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
            if let Ok(named) = fs::symlink_metadata(&target) {
                // The digest names immutable bytes. Only reuse a publication
                // made by this store while its file generation still matches.
                check_private_file_metadata(&target, &named)?;
                let version = journal::transcript_metadata_version(&target, &named)?;
                if let Some(v) = &version
                    && self
                        .published_assets
                        .iter()
                        .any(|(hash, old)| hash == &reference.sha256 && old == v)
                {
                    return Ok(None);
                }
                let file = open_private_asset(&target, &named)?;
                verify_asset_contents(
                    file,
                    reference.bytes,
                    &reference.sha256,
                    &|| Ok(()),
                    |_, _| {},
                )?;
                #[cfg(unix)]
                File::open(&target)?.sync_all()?;
                sync_dir(&directory)?;
                self.remember_publication(&reference, version);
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
            drop(file);
            // Atomic no-clobber publication; unlike rename this cannot replace an existing asset.
            fs::hard_link(&temporary, &target)?;
            fs::remove_file(&temporary)?;
            sync_dir(&directory)?;
            sync_dir(&self.data_dir.join("assets"))?;
            sync_dir(&self.data_dir)?;
            // The new name is a hard link to the private file we just wrote
            // and synced. No second pass over the request body is needed.
            let named = fs::symlink_metadata(&target)?;
            check_private_file_metadata(&target, &named)?;
            ensure!(named.len() == reference.bytes, "asset length mismatch");
            self.remember_publication(
                &reference,
                journal::transcript_metadata_version(&target, &named)?,
            );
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

    pub fn read_requested_asset(
        &self,
        reference: &AssetRef,
    ) -> std::result::Result<Vec<u8>, RpcError> {
        self.check_healthy()?;
        self.workspace_assets()
            .requested_page(reference, 0, MAX_ASSET_BYTES)
            .map(|(bytes, _)| bytes)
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

    /// Owned address space; does not carry SQLite access or authorization.
    pub(crate) fn workspace_assets(&self) -> WorkspaceAssets {
        WorkspaceAssets {
            data_dir: self.data_dir.clone(),
            workspace: self.workspace_id,
            pages: self.asset_pages.clone(),
        }
    }

    fn read_asset_at(
        data_dir: &Path,
        workspace: Uuid,
        reference: &AssetRef,
        check: &dyn Fn() -> Result<()>,
        collect: bool,
    ) -> Result<Vec<u8>> {
        check()?;
        ensure!(
            Self::validate_asset_reference(reference).is_ok(),
            "invalid stored asset reference"
        );
        let path = asset_path(data_dir, workspace, &reference.sha256)?;
        let named = fs::symlink_metadata(&path)?;
        let file = open_private_asset(&path, &named)?;
        let mut bytes = Vec::new();
        verify_asset_contents(
            file,
            reference.bytes,
            &reference.sha256,
            check,
            |_, block| {
                if collect {
                    bytes.extend_from_slice(block);
                }
            },
        )?;
        Ok(bytes)
    }
}

pub(crate) const ASSET_BLOCK_BYTES: usize = 64 * 1024;
const MAX_PAGE_PROOFS: usize = 16;

type FileVersion = (u64, u64, u64, i64, i64, i64, i64);

fn file_version(m: &fs::Metadata) -> Option<FileVersion> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((
            m.dev(),
            m.ino(),
            m.len(),
            m.ctime(),
            m.ctime_nsec(),
            m.mtime(),
            m.mtime_nsec(),
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        None
    }
}

fn asset_path(data_dir: &Path, workspace: Uuid, digest: &str) -> Result<PathBuf> {
    ensure!(!workspace.is_nil(), "invalid asset workspace");
    Ok(data_dir
        .join("assets")
        .join(workspace.to_string())
        .join(digest))
}

pub(super) fn check_asset_metadata(path: &Path, named: &fs::Metadata) -> Result<()> {
    check_private_file_metadata(path, named)?;
    // The exact asset workspace and its parent must both be real private directories.
    for directory in path.ancestors().skip(1).take(2) {
        let metadata = fs::symlink_metadata(directory)?;
        ensure!(metadata.is_dir(), "invalid asset directory");
        check_mode(&metadata, directory, 0o700)?;
    }
    Ok(())
}

fn open_private_asset(path: &Path, named: &fs::Metadata) -> Result<File> {
    check_asset_metadata(path, named)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    check_private_file_metadata(path, &opened)?;
    ensure!(
        opened.len() == named.len() && file_version(&opened) == file_version(named),
        "asset changed during open"
    );
    Ok(file)
}

fn verify_asset_contents(
    mut file: File,
    len: u64,
    digest: &str,
    check: &dyn Fn() -> Result<()>,
    mut visit: impl FnMut(usize, &[u8]),
) -> Result<()> {
    ensure!(file.metadata()?.len() == len, "asset length mismatch");
    let mut hash = Sha256::new();
    let mut buffer = [0; ASSET_BLOCK_BYTES];
    let len = len as usize;
    for start in (0..len).step_by(ASSET_BLOCK_BYTES) {
        check()?;
        let block = &mut buffer[..(len - start).min(ASSET_BLOCK_BYTES)];
        file.read_exact(block)?;
        hash.update(&*block);
        visit(start, block);
    }
    check()?;
    ensure!(
        file.read(&mut buffer[..1])? == 0 && format!("{:x}", hash.finalize()) == digest,
        "asset content digest mismatch"
    );
    Ok(())
}

struct VerifiedPages {
    digest: String,
    version: FileVersion,
    blocks: Arc<[[u8; 32]]>,
}

/// Bounded verification only, never an authority (at most 128 KiB of hashes).
#[derive(Default)]
pub(super) struct AssetPages {
    proofs: std::sync::Mutex<std::collections::VecDeque<VerifiedPages>>,
    #[cfg(test)]
    full_reads: std::sync::atomic::AtomicUsize,
}

pub(crate) struct WorkspaceAssets {
    data_dir: PathBuf,
    workspace: Uuid,
    pages: Arc<AssetPages>,
}

impl WorkspaceAssets {
    pub(crate) fn read(&self, reference: &AssetRef) -> std::result::Result<Vec<u8>, RpcError> {
        Storage::read_asset_at(&self.data_dir, self.workspace, reference, &|| Ok(()), true)
            .map_err(storage_error)
    }

    pub(crate) fn verify(&self, reference: &AssetRef) -> std::result::Result<(), RpcError> {
        Storage::read_asset_at(&self.data_dir, self.workspace, reference, &|| Ok(()), false)
            .map(drop)
            .map_err(storage_error)
    }

    /// The caller authorizes the reference before reading, without holding Storage here.
    pub(crate) fn requested_page(
        &self,
        reference: &AssetRef,
        offset: u64,
        limit: usize,
    ) -> std::result::Result<(Vec<u8>, u64), RpcError> {
        self.read_page(reference, offset, limit, false, &|| Ok(()))
    }

    fn read_page(
        &self,
        reference: &AssetRef,
        offset: u64,
        limit: usize,
        document: bool,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<(Vec<u8>, u64), RpcError> {
        check()?;
        Storage::validate_asset_reference(reference).map_err(|error| {
            if document {
                storage_error(error)
            } else {
                error
            }
        })?;
        let path =
            asset_path(&self.data_dir, self.workspace, &reference.sha256).map_err(storage_error)?;
        let named = match fs::symlink_metadata(&path) {
            Ok(value) => value,
            Err(error) if !document && error.kind() == std::io::ErrorKind::NotFound => {
                return Err(RpcError::new(
                    NOT_FOUND,
                    "asset not found; temporary exports require their export_id",
                ));
            }
            Err(error) => return Err(storage_error(error)),
        };
        let len = named.len();
        if document && len != reference.bytes {
            return Err(storage_error("asset length mismatch"));
        }
        if len > MAX_ASSET_BYTES as u64 {
            return Err(storage_error("asset exceeds 16 MiB"));
        }
        let file = open_private_asset(&path, &named).map_err(storage_error)?;
        let version = file_version(&named);
        let proof = version.and_then(|version| {
            let mut proofs = self.pages.proofs.lock().ok()?;
            let index = proofs
                .iter()
                .position(|p| p.digest == reference.sha256 && p.version == version)?;
            let proof = proofs.remove(index)?;
            let blocks = proof.blocks.clone();
            proofs.push_back(proof);
            Some(blocks)
        });
        // Unknown/changed file: verify the object before classifying a bad claimed
        // size as a caller conflict, as on the whole-asset reader.
        let check_range = || {
            if reference.bytes != len {
                return Err(RpcError::new(
                    CONFLICT,
                    "asset reference length does not match the object",
                ));
            }
            if offset > len || (document && offset == len) {
                return Err(RpcError::invalid_params(if document {
                    "grant download offset is outside content"
                } else {
                    "asset offset is outside content"
                }));
            }
            Ok(())
        };
        let start = offset.min(len) as usize;
        let range = start..start.saturating_add(limit).min(len as usize);
        let mut page = Vec::with_capacity(range.len());
        let mut blocks = Vec::new();
        let check_io = || check().map_err(anyhow::Error::new);
        let page_error =
            |error: anyhow::Error| error.downcast::<RpcError>().unwrap_or_else(storage_error);
        if let Some(proof) = &proof {
            check_range()?;
            read_verified_page(file, len as usize, &range, proof, &mut page, &check_io)
                .map_err(page_error)?;
        } else {
            #[cfg(test)]
            self.pages.full_reads.fetch_add(1, Ordering::Relaxed);
            verify_asset_contents(file, len, &reference.sha256, &check_io, |start, block| {
                if version.is_some() {
                    blocks.push(Sha256::digest(block).into());
                }
                append_overlap(&mut page, &range, start, block);
            })
            .map_err(page_error)?;
            check_range()?;
        }
        let current = fs::symlink_metadata(&path).map_err(storage_error)?;
        check_private_file_metadata(&path, &current).map_err(storage_error)?;
        if len != current.len() || version != file_version(&current) {
            return Err(storage_error("asset changed during read"));
        }
        if let Some(version) = version
            && proof.is_none()
            && let Ok(mut proofs) = self.pages.proofs.lock()
        {
            proofs.retain(|p| p.digest != reference.sha256);
            if proofs.len() == MAX_PAGE_PROOFS {
                proofs.pop_front();
            }
            proofs.push_back(VerifiedPages {
                digest: reference.sha256.clone(),
                version,
                blocks: blocks.into(),
            });
        }
        check()?;
        Ok((page, len))
    }

    #[cfg(test)]
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn page_full_reads(&self) -> usize {
        self.pages.full_reads.load(Ordering::Relaxed)
    }
}

// Seek once and authenticate just the covered blocks. In particular, a write
// within the filesystem's timestamp tick cannot yield unverified page bytes.
pub(crate) fn read_verified_page(
    mut file: impl Read + Seek,
    len: usize,
    range: &std::ops::Range<usize>,
    hashes: &[[u8; 32]],
    page: &mut Vec<u8>,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    if !range.is_empty() {
        let first = range.start / ASSET_BLOCK_BYTES;
        file.seek(SeekFrom::Start((first * ASSET_BLOCK_BYTES) as u64))?;
        let mut buffer = [0; ASSET_BLOCK_BYTES];
        for block in first..range.end.div_ceil(ASSET_BLOCK_BYTES) {
            check()?;
            let start = block * ASSET_BLOCK_BYTES;
            let stop = (start + ASSET_BLOCK_BYTES).min(len);
            let bytes = &mut buffer[..stop - start];
            file.read_exact(bytes)?;
            let digest: [u8; 32] = Sha256::digest(&*bytes).into();
            ensure!(
                hashes.get(block) == Some(&digest),
                "asset content digest mismatch"
            );
            append_overlap(page, range, start, bytes);
        }
    }
    Ok(())
}

fn append_overlap(page: &mut Vec<u8>, range: &std::ops::Range<usize>, start: usize, block: &[u8]) {
    let from = range.start.saturating_sub(start);
    let to = range.end.saturating_sub(start).min(block.len());
    if from < to {
        page.extend_from_slice(&block[from..to]);
    }
}
