//! Trusted host paths, shared by main and attached ToolHosts.
use super::*;
use crate::provider_settings::resolve_credential_reference;

// Retain old bindings for frozen callers without allowing unbounded scans.
const MAX_PROTECTED_PATHS: usize = 8192;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ProtectedPath {
    original: PathBuf,
    registered: PathBuf,
    kind: ProtectionKind,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ProtectionKind {
    File,
    Directory,
    Credential,
    Reservation,
}

impl ProtectedPath {
    pub(super) fn existing(path: &Path) -> Result<Self, ToolError> {
        let original = std::path::absolute(path).map_err(io_error)?;
        let registered = original.canonicalize().map_err(io_error)?;
        let kind = if registered.metadata().map_err(io_error)?.is_dir() {
            ProtectionKind::Directory
        } else {
            ProtectionKind::File
        };
        Ok(Self {
            original,
            registered,
            kind,
        })
    }

    fn credential(path: &Path) -> Result<Self, ToolError> {
        let original = std::path::absolute(path).map_err(io_error)?;
        let registered = resolve_credential_reference(&original)
            .map_err(|_| err("credential_reference_unavailable"))?;
        Ok(Self {
            original,
            registered,
            kind: ProtectionKind::Credential,
        })
    }

    pub(super) fn paths(&self) -> impl Iterator<Item = &Path> {
        [self.original.as_path(), self.registered.as_path()].into_iter()
    }

    pub(super) fn credential_live(&self) -> Result<Option<PathBuf>, ToolError> {
        match self.kind {
            ProtectionKind::Credential | ProtectionKind::Reservation => self.live(),
            _ => Ok(None),
        }
    }

    pub(super) fn live(&self) -> Result<Option<PathBuf>, ToolError> {
        let result = match self.kind {
            ProtectionKind::Credential => resolve_credential_reference(&self.original),
            ProtectionKind::Reservation => match resolve_credential_reference(&self.original) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                result => result,
            },
            _ => self.original.canonicalize(),
        };
        result
            .map(Some)
            .map_err(|_| err("workspace_sandbox_protected_path_unavailable"))
    }
}

pub(super) fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

#[derive(Clone, Default)]
pub(crate) struct CredentialProtection(Arc<BTreeSet<ProtectedPath>>);

/// Effective exclusions for one native path check or admitted directory scan.
pub(super) struct ProtectionSnapshot(BTreeSet<PathBuf>);

impl ProtectionSnapshot {
    pub(super) fn contains(&self, path: &Path) -> bool {
        path.ancestors().any(|ancestor| self.0.contains(ancestor))
    }
}

#[derive(Default)]
pub(super) struct Protection {
    entries: BTreeSet<ProtectedPath>,
    pub(super) live: CredentialProtection,
    uncertain: CredentialProtection,
    generations: Vec<Weak<BTreeSet<ProtectedPath>>>,
    // An in-flight attached command keeps its own Inner alive. A retired
    // host must not indefinitely forbid a later reservation of that root.
    pub(super) attached_roots: Vec<Weak<Inner>>,
}

impl Protection {
    pub(super) fn snapshot(&self) -> BTreeSet<ProtectedPath> {
        let mut entries = self.entries.clone();
        for generation in self.generations.iter().filter_map(Weak::upgrade) {
            entries.extend(generation.iter().cloned());
        }
        entries
    }

    pub(super) fn contains(&self, path: &Path) -> bool {
        let contains = |entry: &ProtectedPath| entry.paths().any(|p| path.starts_with(p));
        self.entries.iter().any(contains)
            || self
                .generations
                .iter()
                .filter_map(Weak::upgrade)
                .any(|generation| generation.iter().any(contains))
    }

    pub(super) fn extend(&mut self, staged: BTreeSet<ProtectedPath>) -> Result<(), ToolError> {
        let additional = staged.difference(&self.entries).count();
        if additional == 0 {
            return Ok(());
        }
        if self.entries.len() + additional > MAX_PROTECTED_PATHS {
            return Err(err("credential_protection_limit"));
        }
        self.entries.extend(staged);
        Ok(())
    }

    fn escapes_private_directory(&self, path: &ProtectedPath) -> bool {
        self.entries.iter().any(|directory| {
            directory.kind == ProtectionKind::Directory
                && directory
                    .paths()
                    .any(|protected| path.original.starts_with(protected))
                && !path.registered.starts_with(&directory.registered)
        })
    }

    fn private_child(&self, path: &Path, root: &Path) -> bool {
        self.entries.iter().any(|entry| {
            entry.kind == ProtectionKind::Directory
                && entry.paths().any(|protected| {
                    path != protected && path.starts_with(protected) && !root.starts_with(protected)
                })
        })
    }
}

impl Inner {
    pub(super) fn protection(
        &self,
    ) -> Result<std::sync::RwLockReadGuard<'_, Protection>, ToolError> {
        self.protection
            .read()
            .map_err(|_| err("coordination_unavailable"))
    }

    pub(super) fn snapshot_live_protection(&self) -> Result<ProtectionSnapshot, ToolError> {
        let registered = self.protection()?.snapshot();
        // Resolve each credential reference once, after dropping the registry lock.
        let mut paths = BTreeSet::new();
        let mut references = BTreeMap::new();
        for entry in &registered {
            paths.extend(entry.paths().map(Path::to_path_buf));
            match entry.kind {
                ProtectionKind::Credential => {
                    references.insert(&entry.original, entry);
                }
                ProtectionKind::Reservation => {
                    // A reservation may tolerate a missing alias; an active
                    // credential with the same reference must remain fail-closed.
                    references.entry(&entry.original).or_insert(entry);
                }
                _ => {}
            }
        }
        for entry in references.into_values() {
            paths.extend(entry.live()?);
        }
        Ok(ProtectionSnapshot(paths))
    }
}

impl ToolHost {
    /// Register process-lifetime base and SSH credential references.
    pub fn protect_credentials<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> Result<(), ToolError> {
        let staged = self.stage_credential_protection(paths)?;
        self.inner
            .protection
            .write()
            .map_err(|_| err("coordination_unavailable"))?
            .extend(staged.0.iter().cloned().collect())
    }

    /// The supervisor already verified both names. A reservation remains an
    /// exclusion even after the reference is retired or absent from new catalogs.
    #[doc(hidden)]
    pub fn reserve_workbench_credentials(
        &self,
        paths: &[(PathBuf, PathBuf)],
    ) -> Result<(), ToolError> {
        let entries = paths.iter().map(|(original, registered)| ProtectedPath {
            original: original.clone(),
            registered: registered.clone(),
            kind: ProtectionKind::Reservation,
        });
        self.inner
            .protection
            .write()
            .map_err(|_| err("coordination_unavailable"))?
            .extend(entries.collect())
    }

    pub(crate) fn publish_credential_protection(&self, staged: CredentialProtection) {
        self.inner
            .protection
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .live = staged;
    }

    pub(crate) fn retain_uncertain_credential_protection(&self, staged: CredentialProtection) {
        self.inner
            .protection
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .uncertain = staged;
    }

    /// Stage credential references before publishing a catalog. Refuse a new
    /// overlap with any exposed root unless the path is already inside an
    /// excluded private directory. Never inspect or open credential contents.
    pub(crate) fn stage_credential_protection<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a Path>,
    ) -> Result<CredentialProtection, ToolError> {
        let staged = paths
            .into_iter()
            .map(ProtectedPath::credential)
            .collect::<Result<BTreeSet<_>, _>>()?;
        if staged.is_empty() {
            return Ok(CredentialProtection::default());
        }
        let mut protection = self
            .inner
            .protection
            .write()
            .map_err(|_| err("coordination_unavailable"))?;
        protection
            .attached_roots
            .retain(|host| host.strong_count() > 0);
        let active = protection
            .attached_roots
            .iter()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        let roots = || {
            [&self.inner.root_path, &self.inner.root_alias]
                .into_iter()
                .chain(
                    active
                        .iter()
                        .flat_map(|host| [&host.root_path, &host.root_alias]),
                )
        };
        // Validate the entire batch before excluding anything.
        if staged.iter().any(|entry| {
            protection.escapes_private_directory(entry)
                || entry.paths().any(|path| {
                    overlaps(path, Path::new("/usr"))
                        || roots().any(|root| {
                            overlaps(root, path) && !protection.private_child(path, root)
                        })
                })
        }) {
            return Err(err("credential_reference_overlaps_exposed_path"));
        }
        protection
            .generations
            .retain(|generation| generation.strong_count() > 0);
        if protection.generations.len() >= MAX_PROTECTED_PATHS
            || protection.snapshot().union(&staged).count() > MAX_PROTECTED_PATHS
        {
            return Err(err("credential_protection_limit"));
        }
        let staged = Arc::new(staged);
        protection.generations.push(Arc::downgrade(&staged));
        Ok(CredentialProtection(staged))
    }
}
