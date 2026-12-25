//! Core side of the private workbench stdio transport. It is not an ingress:
//! the supervisor owns these pipes and separately authenticates operators.
#[cfg(any(unix, windows))]
pub(crate) mod credential_frame;

use crate::{
    config::Config,
    core::Core,
    priority_stream::PriorityReceiver,
    storage::Storage,
    wire::{self, RpcError},
};
use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    task::JoinSet,
    time::timeout,
};
use tokio_util::{
    codec::{FramedRead, FramedWrite, LinesCodec},
    sync::CancellationToken,
};
use uuid::Uuid;

const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const WORK_LIMIT: usize = 32;
#[cfg(any(target_os = "linux", windows))]
const BINDING_FILE: &str = "workbench-binding.json";
#[cfg(any(target_os = "linux", windows))]
const TEMP_BINDING_PREFIX: &str = ".workbench-binding-";

#[derive(PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Directory {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl Directory {
    fn capture(path: &Path, private: bool) -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                path.is_absolute() && path.parent().is_some() && path.to_str().is_some(),
                "worker directory must be an absolute non-root UTF-8 path"
            );
            let canonical = path
                .canonicalize()
                .context("cannot resolve worker directory")?;
            ensure!(
                canonical.as_os_str() == path.as_os_str(),
                "worker directory must be canonical"
            );
            let metadata =
                std::fs::symlink_metadata(path).context("cannot inspect worker directory")?;
            ensure!(metadata.is_dir(), "worker path must name a real directory");
            if private {
                ensure!(
                    metadata.mode() & 0o777 == 0o700
                        && metadata.uid() == nix::unistd::geteuid().as_raw(),
                    "worker state directory must be owned by the worker and private (0700)"
                );
            }
            Ok(Self {
                path: canonical,
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        }
        #[cfg(windows)]
        {
            ensure!(
                path.is_absolute() && path.parent().is_some() && path.to_str().is_some(),
                "worker directory must be an absolute non-root UTF-8 path"
            );
            let canonical = crate::platform::canonicalize_normalized(path)
                .context("cannot resolve worker directory")?;
            ensure!(
                crate::platform::paths_equal(&canonical, path),
                "worker directory must be canonical"
            );
            let metadata =
                std::fs::symlink_metadata(&canonical).context("cannot inspect worker directory")?;
            ensure!(
                metadata.is_dir() && !crate::platform::is_reparse_point(&metadata),
                "worker path must name a real directory"
            );
            let _ = private;
            let (device, inode) = crate::platform::path_identity_hash(&canonical);
            Ok(Self {
                path: canonical,
                device,
                inode,
            })
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = (path, private);
            anyhow::bail!("workbench worker is supported on Linux and Windows only");
        }
    }

    fn same_object(&self, other: &Self) -> bool {
        self.device == other.device && self.inode == other.inode
    }

    fn recheck(&self, private: bool) -> Result<()> {
        ensure!(
            Self::capture(&self.path, private)? == *self,
            "worker directory identity changed during startup"
        );
        Ok(())
    }
}

#[cfg(any(target_os = "linux", windows))]
#[derive(serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedBinding {
    version: u32,
    workspace: Directory,
}

pub struct Binding {
    workspace: Directory,
    data: Directory,
    protected: Vec<Directory>,
    provider_data: Option<Directory>,
    harness_data: Option<Directory>,
    default_store: bool,
    remote_ssh: bool,
}

fn overlaps(a: &Path, b: &Path) -> bool {
    crate::platform::path_within_root(a, b) || crate::platform::path_within_root(b, a)
}

impl Binding {
    /// Ordinary workspace workers must not intersect Core-owned state. The
    /// default worker may keep the old project's in-tree state directory,
    /// but only when its own private registry is a verified direct child.
    pub fn new(
        workspace: &Path,
        data: &Path,
        protected: &[PathBuf],
        config: Option<&Path>,
        default_store: bool,
    ) -> Result<Self> {
        Self::new_inner(workspace, data, protected, config, default_store, false)
    }

    pub fn new_remote(
        workspace: &Path,
        data: &Path,
        protected: &[PathBuf],
        config: Option<&Path>,
    ) -> Result<Self> {
        Self::new_inner(workspace, data, protected, config, false, true)
    }

    fn new_inner(
        workspace: &Path,
        data: &Path,
        protected: &[PathBuf],
        config: Option<&Path>,
        default_store: bool,
        remote_ssh: bool,
    ) -> Result<Self> {
        let workspace = Directory::capture(workspace, remote_ssh)?;
        let data = Directory::capture(data, true)?;
        let permissible = |path: &Path| {
            if default_store {
                !crate::platform::path_within_root(&workspace.path, path)
            } else if remote_ssh {
                !crate::platform::path_within_root(path, &workspace.path)
            } else {
                !overlaps(&workspace.path, path)
            }
        };
        ensure!(
            if remote_ssh {
                !overlaps(&workspace.path, &data.path)
            } else {
                permissible(&data.path)
            } && !workspace.same_object(&data),
            "worker data directory overlaps the workspace"
        );
        if let Some(config) = config {
            let resolved = crate::platform::canonicalize_normalized(config)
                .context("cannot resolve worker base configuration")?;
            ensure!(
                resolved.is_file(),
                "worker base configuration is not a regular file"
            );
            ensure!(
                permissible(config)
                    && permissible(&resolved)
                    && (default_store
                        || (!crate::platform::path_within_root(config, &data.path)
                            && !crate::platform::path_within_root(&resolved, &data.path))),
                "worker paths overlap a workspace or private configuration"
            );
        }
        let protected = protected
            .iter()
            .map(|path| Directory::capture(path, true))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            protected
                .iter()
                .all(|private| permissible(&private.path) && !workspace.same_object(private)),
            "workspace overlaps protected worker state"
        );
        if default_store {
            ensure!(
                protected.iter().any(|private| crate::platform::paths_equal(
                    &private.path,
                    &data.path.join("workspaces")
                )),
                "default worker requires its private workspaces registry directly below the data directory"
            );
        }
        Ok(Self {
            workspace,
            data,
            protected,
            provider_data: None,
            harness_data: None,
            default_store,
            remote_ssh,
        })
    }

    pub fn apply(&self, config: &mut Config) {
        config.workspace_dir = self.workspace.path.clone();
        config.data_dir = self.data.path.clone();
        // A worker never interprets ingress startup settings or starts an ingress.
        config.ingress = Default::default();
    }

    fn capture_shared_data(&self, path: &Path, label: &str) -> Result<Directory> {
        let directory = Directory::capture(path, true)?;
        ensure!(
            if self.default_store {
                directory == self.data
            } else if self.remote_ssh {
                !crate::platform::path_within_root(&directory.path, &self.workspace.path)
                    && !self.workspace.same_object(&directory)
            } else {
                !overlaps(&self.workspace.path, &directory.path)
                    && !self.workspace.same_object(&directory)
            },
            "worker {label} data overlaps an unprotected workspace or differs from the default store"
        );
        Ok(directory)
    }

    pub fn with_provider_data(mut self, path: Option<&Path>) -> Result<Self> {
        if let Some(path) = path {
            self.provider_data = Some(self.capture_shared_data(path, "provider")?);
        }
        Ok(self)
    }

    pub fn with_harness_data(mut self, path: Option<&Path>) -> Result<Self> {
        if let Some(path) = path {
            self.harness_data = Some(self.capture_shared_data(path, "harness")?);
        }
        Ok(self)
    }

    pub fn provider_data(&self) -> Option<&Path> {
        self.provider_data
            .as_ref()
            .map(|directory| directory.path.as_path())
    }

    pub fn harness_data(&self) -> Option<&Path> {
        self.harness_data
            .as_ref()
            .map(|directory| directory.path.as_path())
    }

    fn private_directories(&self) -> impl Iterator<Item = &Directory> {
        self.protected
            .iter()
            .chain(self.provider_data.iter())
            .chain(self.harness_data.iter())
    }

    pub fn private_paths(&self) -> impl Iterator<Item = &Path> {
        self.private_directories()
            .map(|directory| directory.path.as_path())
    }

    pub fn check_credential(&self, path: &Path) -> Result<()> {
        use crate::provider_settings::resolve_credential_reference;

        let original = std::path::absolute(path)
            .context("cannot normalize configured credential reference")?;
        let resolved = resolve_credential_reference(&original)?;
        let permissible = |path: &Path| {
            // Only the verified default state directory can contain an
            // in-workspace credential; the directory itself is not one.
            if self.default_store {
                !crate::platform::path_within_root(&self.data.path, path)
                    && (crate::platform::path_within_root(path, &self.data.path)
                        || !overlaps(&self.workspace.path, path))
            } else {
                !overlaps(&self.workspace.path, path)
            }
        };
        ensure!(
            permissible(&original)
                && permissible(&resolved)
                && (!self.default_store
                    || !crate::platform::path_within_root(&original, &self.data.path)
                    || crate::platform::path_within_root(&resolved, &self.data.path)),
            "workspace overlaps a configured credential"
        );
        Ok(())
    }

    pub fn recheck(&self) -> Result<()> {
        self.workspace.recheck(self.remote_ssh)?;
        self.data.recheck(true)?;
        for private in self.private_directories() {
            private.recheck(true)?;
        }
        Ok(())
    }

    /// Validate a saved binding before Storage is opened. A new ordinary
    /// worker is pinned now; the default worker publishes its first marker
    /// only after the legacy store's selected identity has been validated.
    pub fn pin_data_directory(&self) -> Result<()> {
        self.check_or_pin_data_directory(false)
    }

    #[cfg(target_os = "linux")]
    fn check_or_pin_data_directory(&self, publish_default: bool) -> Result<()> {
        use std::io::{ErrorKind, Read, Write};
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        use std::{fs, io};
        fn read(path: &Path) -> Result<Option<SavedBinding>> {
            let file = match fs::OpenOptions::new()
                .read(true)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                .open(path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error).context("cannot open worker binding"),
            };
            let metadata = file.metadata()?;
            ensure!(
                metadata.is_file()
                    && metadata.mode() & 0o777 == 0o600
                    && metadata.uid() == nix::unistd::geteuid().as_raw(),
                "worker binding is not a private regular file"
            );
            const MAX_BYTES: u64 = 16_384;
            let mut bytes = Vec::new();
            file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() as u64 <= MAX_BYTES,
                "worker binding exceeds size limit"
            );
            serde_json::from_slice(&bytes)
                .context("worker binding is invalid")
                .map(Some)
        }
        self.recheck()?;
        let target = self.data.path.join(BINDING_FILE);
        if let Some(old) = read(&target)? {
            // A saved device number can change across boots. The path and
            // inode still pin the binding; recheck uses the live device too.
            ensure!(
                old.version == 1
                    && old.workspace.path == self.workspace.path
                    && old.workspace.inode == self.workspace.inode,
                "worker data directory is bound to another workspace identity"
            );
            return self.recheck();
        }
        // The default worker can adopt a standalone store, but may not
        // leave a binding in it before the expected durable UUID matches.
        if self.default_store && !publish_default {
            return Ok(());
        }
        // Ordinary workers receive fresh private directories. Legacy
        // startup-only overlays are ignored and existing stores rejected.
        if !self.default_store {
            for entry in fs::read_dir(&self.data.path)? {
                let name = entry?.file_name();
                ensure!(
                    name == BINDING_FILE
                        || name == crate::workspace_settings::SETTINGS_FILE
                        || name == crate::ingress_settings::SETTINGS_FILE
                        || name.to_str().is_some_and(|n| n
                            .strip_prefix(TEMP_BINDING_PREFIX)
                            .is_some_and(|tail| Uuid::parse_str(tail).is_ok())),
                    "worker data directory contains data without a workbench binding"
                );
            }
        }
        let temporary = self
            .data
            .path
            .join(format!("{TEMP_BINDING_PREFIX}{}", Uuid::new_v4()));
        let publish = (|| -> Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&serde_json::to_vec(&SavedBinding {
                version: 1,
                workspace: Directory {
                    path: self.workspace.path.clone(),
                    device: self.workspace.device,
                    inode: self.workspace.inode,
                },
            })?)?;
            file.sync_all()?;
            match fs::hard_link(&temporary, &target) {
                Ok(()) => Ok(()),
                // Another publisher may win. Both callers validate the
                // winner before opening or creating Storage.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                Err(error) => Err(error.into()),
            }
        })();
        let _ = fs::remove_file(&temporary);
        publish?;
        fs::File::open(&self.data.path)?.sync_all()?;
        let saved = read(&target)?.context("worker binding disappeared")?;
        ensure!(
            saved.version == 1 && saved.workspace == self.workspace,
            "worker data directory is bound to another workspace identity"
        );
        self.recheck()
    }

    #[cfg(windows)]
    fn check_or_pin_data_directory(&self, publish_default: bool) -> Result<()> {
        use std::io::{ErrorKind, Read, Write};
        use std::{fs, io};
        fn read(path: &Path) -> Result<Option<SavedBinding>> {
            const MAX_BYTES: u64 = 16_384;
            let file = match crate::platform::open_no_follow_read(path) {
                Ok(file) => file,
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error).context("cannot open worker binding"),
            };
            let meta = file.metadata().context("cannot inspect worker binding")?;
            ensure!(
                meta.is_file()
                    && !crate::platform::is_reparse_point(&meta)
                    && crate::platform::file_hard_link_count(&file)? == 1,
                "worker binding is not a single-linked regular file"
            );
            crate::platform::verify_private_handle_security(&file, false)
                .context("worker binding does not have private Windows ACL permissions")?;
            let mut bytes = Vec::new();
            file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() as u64 <= MAX_BYTES,
                "worker binding exceeds size limit"
            );
            serde_json::from_slice(&bytes)
                .context("worker binding is invalid")
                .map(Some)
        }
        self.recheck()?;
        let target = self.data.path.join(BINDING_FILE);
        if let Some(old) = read(&target)? {
            ensure!(
                old.version == 1
                    && crate::platform::paths_equal(&old.workspace.path, &self.workspace.path)
                    && old.workspace.inode == self.workspace.inode,
                "worker data directory is bound to another workspace identity"
            );
            return self.recheck();
        }
        if self.default_store && !publish_default {
            return Ok(());
        }
        if !self.default_store {
            for entry in fs::read_dir(&self.data.path)? {
                let name = entry?.file_name();
                ensure!(
                    name == BINDING_FILE
                        || name == crate::workspace_settings::SETTINGS_FILE
                        || name == crate::ingress_settings::SETTINGS_FILE
                        || name.to_str().is_some_and(|n| n
                            .strip_prefix(TEMP_BINDING_PREFIX)
                            .is_some_and(|tail| Uuid::parse_str(tail).is_ok())),
                    "worker data directory contains data without a workbench binding"
                );
            }
        }
        let temporary = self
            .data
            .path
            .join(format!("{TEMP_BINDING_PREFIX}{}", Uuid::new_v4()));
        let publish = (|| -> Result<()> {
            let mut file = crate::platform::create_private_file(&temporary, false)?;
            file.write_all(&serde_json::to_vec(&SavedBinding {
                version: 1,
                workspace: Directory {
                    path: self.workspace.path.clone(),
                    device: self.workspace.device,
                    inode: self.workspace.inode,
                },
            })?)?;
            file.sync_all()?;
            drop(file);
            match fs::hard_link(&temporary, &target) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                Err(error) => Err(error.into()),
            }
        })();
        let _ = fs::remove_file(&temporary);
        publish?;
        crate::platform::sync_dir_windows(&self.data.path)?;
        let saved = read(&target)?.context("worker binding disappeared")?;
        ensure!(
            saved.version == 1 && saved.workspace == self.workspace,
            "worker data directory is bound to another workspace identity"
        );
        self.recheck()
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    fn check_or_pin_data_directory(&self, _publish_default: bool) -> Result<()> {
        anyhow::bail!("workbench worker is supported on Linux and Windows only");
    }

    pub fn persistent_workspace_id(&self, storage: &Storage) -> Result<Uuid> {
        let stored = storage.workspace_info()?;
        ensure!(
            stored["path_utf8"] == true
                && stored["workspace_dir"].as_str().is_some_and(
                    |dir| crate::platform::paths_equal(Path::new(dir), &self.workspace.path)
                ),
            "stored worker workspace does not match its configured root"
        );
        let id: Uuid = serde_json::from_value(stored["workspace_id"].clone())
            .context("invalid persistent workspace ID")?;
        if self.default_store {
            self.check_or_pin_data_directory(true)?;
        }
        Ok(id)
    }

    pub async fn serve(
        &self,
        core: Arc<Core>,
        workspace_id: Uuid,
        config: &Config,
        pipes: Pipes,
        shutdown: CancellationToken,
    ) -> Result<()> {
        // Unlike tokio::io::stdin, real asynchronous pipe endpoints do not
        // leave a blocking read keeping the runtime alive after SIGTERM.
        #[cfg(any(target_os = "linux", windows))]
        {
            let (input, output) = (pipes.input, pipes.output);
            core.recover_team_dispatches().await?;
            core.activate_services()?;
            core.start_team_coordinator().await?;
            self.recheck()?;
            core.mark_initialized()?;
            let ready = json!({"workspace_id":workspace_id, "workspace_path":self.workspace.path,
                "device":self.workspace.device, "inode":self.workspace.inode, "max_clients":config.max_clients});
            serve(&core, self, input, output, ready, shutdown).await
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = (core, workspace_id, config, pipes, shutdown);
            anyhow::bail!("workbench worker is supported on Linux and Windows only");
        }
    }
}

/// Private inherited endpoints, made close-on-exec before any Core subsystem
/// can start an external process. This includes explicitly configured tools.
pub struct Pipes {
    #[cfg(target_os = "linux")]
    input: tokio::net::unix::pipe::Receiver,
    #[cfg(target_os = "linux")]
    output: tokio::net::unix::pipe::Sender,
    #[cfg(windows)]
    input: tokio::io::Stdin,
    #[cfg(windows)]
    output: tokio::io::Stdout,
}

impl Pipes {
    #[doc(hidden)]
    pub async fn read_credential_reservations(&mut self) -> Result<Vec<(PathBuf, PathBuf)>> {
        #[cfg(any(target_os = "linux", windows))]
        {
            Ok(credential_frame::read(&mut self.input).await?)
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        anyhow::bail!("workbench worker is supported on Linux and Windows only");
    }

    #[doc(hidden)]
    pub async fn read_ssh_target(&mut self) -> Result<pa_plugin_protocol::workspace::SshTarget> {
        #[cfg(any(target_os = "linux", windows))]
        {
            Ok(credential_frame::read_ssh_target(&mut self.input).await?)
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        anyhow::bail!("workbench worker is supported on Linux and Windows only");
    }

    pub fn from_stdio() -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            use nix::fcntl::{FcntlArg, FdFlag, fcntl};
            use std::os::fd::AsFd;
            use tokio::net::unix::pipe::{Receiver, Sender};
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            for fd in [stdin.as_fd(), stdout.as_fd()] {
                // No fd flags other than FD_CLOEXEC are defined on Linux.
                fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
            }
            let input = Receiver::from_owned_fd(stdin.as_fd().try_clone_to_owned()?)
                .context("worker stdin must be a pipe")?;
            let output = Sender::from_owned_fd(stdout.as_fd().try_clone_to_owned()?)
                .context("worker stdout must be a pipe")?;
            Ok(Self { input, output })
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{
                HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
            };
            use windows_sys::Win32::System::Console::{
                GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
            };
            for std_handle in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                // SAFETY: GetStdHandle only reads the process standard-handle
                // table and does not transfer ownership of the handle.
                let handle = unsafe { GetStdHandle(std_handle) };
                if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                    anyhow::bail!("private worker stdio handle is unavailable");
                }
                // SAFETY: the handle is a live process standard handle; the
                // call only clears its inheritance flag and leaves it open.
                let ok = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
                if ok == 0 {
                    return Err(std::io::Error::last_os_error())
                        .context("failed to clear inheritance on private worker stdio handle");
                }
            }
            Ok(Self {
                input: tokio::io::stdin(),
                output: tokio::io::stdout(),
            })
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        anyhow::bail!("workbench worker is supported on Linux and Windows only");
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

fn params<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, RpcError> {
    serde_json::from_value(value).map_err(|_| RpcError::invalid_params("invalid worker params"))
}

fn deserialize_patch_option<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Internal hot-reload control frame sent only by the Workbench supervisor over
/// the private worker stdio pipe after host-global settings are persisted.
#[derive(serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerReloadSettings {
    #[serde(default)]
    pub provider: bool,
    #[serde(default)]
    pub harness: bool,
    #[serde(default)]
    pub mcp: bool,
    #[serde(default)]
    pub mcp_refresh_server: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_patch_option"
    )]
    pub web_read_proxy: Option<Option<String>>,
}

async fn client_control(
    core: &Core,
    binding: &Binding,
    instance: Uuid,
    method: &str,
    value: Value,
) -> Result<Value, RpcError> {
    match method {
        "workbench.client.open" => {
            params::<Empty>(value)?;
            core.handle(
                instance,
                "client.open",
                json!({"key": Uuid::new_v4().to_string()}),
            )
            .await
        }
        "workbench.client.close" => {
            let reference: wire::ClientReference = params(value)?;
            core.handle(instance, "client.close", json!(reference))
                .await?;
            Ok(json!({}))
        }
        "workbench.worker.reconcile_tool" => {
            let id = value["id"]
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("missing tool plugin ID"))?;
            core.reconcile_worker_tool(id).await;
            Ok(json!({}))
        }
        "workbench.worker.reload_settings" => {
            let args: WorkerReloadSettings = params(value)?;
            binding.recheck().map_err(|_| {
                RpcError::new(
                    wire::STORAGE_ERROR,
                    "worker binding identity changed during settings reload",
                )
            })?;
            if args.provider {
                core.reload_provider_settings_from_disk(|path| {
                    binding.check_credential(path).map_err(|_| {
                        RpcError::invalid_params("workspace overlaps a configured credential")
                    })
                })
                .await?;
            }
            if args.harness {
                core.reload_harness_settings_from_disk().await?;
            }
            if args.mcp || args.mcp_refresh_server.is_some() {
                core.reload_mcp_settings_from_disk(args.mcp_refresh_server.as_deref())
                    .await?;
            }
            if let Some(proxy) = args.web_read_proxy {
                core.set_web_read_proxy(proxy);
            }
            Ok(json!({}))
        }
        _ => Err(RpcError::new(-32601, "unknown worker method")),
    }
}

async fn ssh_control(core: &Arc<Core>, method: &str, value: Value) -> Result<Value, RpcError> {
    match method {
        "workbench.worker.ssh_status" => Ok(core
            .workspace_ssh_status(value)
            .await?
            .unwrap_or(Value::Null)),
        "workbench.worker.ssh_close" => Ok(core
            .workspace_ssh_close(value)
            .await?
            .unwrap_or(Value::Null)),
        "workbench.worker.ssh_reconnect" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct ReconnectArgs {
                connection_id: String,
                remote_root: String,
                #[serde(default)]
                trust_host_key_sha256: Option<String>,
                #[serde(default)]
                helper_binary_path: Option<String>,
            }
            let args: ReconnectArgs = params(value)?;
            core.workspace_ssh_reconnect(
                args.connection_id,
                args.remote_root,
                args.trust_host_key_sha256,
                args.helper_binary_path,
            )
            .await
        }
        _ => Err(RpcError::new(-32601, "unknown worker method")),
    }
}

fn default_blackboard_enabled() -> bool {
    true
}

/// This frame is only accepted over the private supervisor pipes. Neither
/// public session.create nor the generic plugin forward accepts this policy bit.
#[derive(serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkspaceForward {
    #[serde(default)]
    pub webui_port: u16,
    pub client_ref: Uuid,
    pub request: Value,
    pub team_enabled_by_default: bool,
    #[serde(default = "default_blackboard_enabled")]
    pub blackboard_enabled_by_default: bool,
    #[serde(default)]
    pub workspace_id: Option<Uuid>,
}

async fn forward(core: &Core, instance: Uuid, value: Value) -> Result<Value, RpcError> {
    let frame: WorkspaceForward = params(value)?;
    core.set_webui_port(frame.webui_port);
    if let Some(workspace) = frame.workspace_id {
        core.bind_workbench_route(workspace)?;
    }
    core.dispatch_from_workspace_host(
        instance,
        wire::ForwardRequest {
            client_ref: frame.client_ref,
            request: frame.request,
        },
        frame.team_enabled_by_default,
        frame.blackboard_enabled_by_default,
    )
    .await
}

fn response(id: Value, result: Result<Value, RpcError>) -> Value {
    match result {
        Ok(value) => wire::success(id, value),
        Err(error) => wire::failure(id, error),
    }
}

/// Encode either Workbench hop after its routing envelope has been added.
pub(crate) fn output_line(mut frame: Value) -> Option<String> {
    let line = frame.to_string();
    if line.len() <= wire::MAX_FRAME_BYTES {
        return Some(line);
    }
    if let Some(id) = frame.get_mut("id") {
        return Some(wire::response_too_large_line(id.take()));
    }

    // Retain the existing client/workspace route and ask the subscriber to
    // reconcile. Only a real state notification can carry lifecycle evidence.
    let event = frame.pointer_mut("/params/event")?;
    let params = &event["params"];
    let session_id = params["session_id"]
        .as_str()
        .or_else(|| params["session"]["id"].as_str())?;
    let mut hint = json!({"session_id":session_id});
    if event["method"] == "session.state"
        && let Some(lifecycle) = params["metadata"]["lifecycle"].as_str()
        && let Some(revision) = params["metadata"]["revision"].as_u64()
    {
        hint["metadata"] = json!({"lifecycle":lifecycle,"revision":revision});
    }
    *event = wire::notification("session.state", hint);
    let line = frame.to_string();
    (line.len() <= wire::MAX_FRAME_BYTES).then_some(line)
}

async fn serve(
    core: &Arc<Core>,
    binding: &Binding,
    input: impl AsyncRead + Unpin,
    output: impl AsyncWrite + Unpin + Send + 'static,
    ready: Value,
    shutdown: CancellationToken,
) -> Result<()> {
    let instance = Uuid::new_v4();
    let mut input = FramedRead::new(
        input,
        LinesCodec::new_with_max_length(wire::MAX_FRAME_BYTES),
    );
    let mut output = FramedWrite::new(
        output,
        LinesCodec::new_with_max_length(wire::MAX_FRAME_BYTES),
    );
    timeout(
        WRITE_TIMEOUT,
        output.send(wire::notification("workbench.ready", ready).to_string()),
    )
    .await
    .context("worker ready write timed out")?
    .context("worker ready write failed")?;
    let (control_tx, control_rx) = mpsc::channel::<Value>(64);
    let (event_tx, event_rx) = mpsc::channel::<Value>(64);
    let mut queue = PriorityReceiver::new(control_rx, event_rx);
    let disconnected = CancellationToken::new();
    let writer_cancel = disconnected.clone();
    let writer = tokio::spawn(async move {
        loop {
            let next = tokio::select! { biased;
                _ = writer_cancel.cancelled() => None,
                value = queue.recv() => value,
            };
            let Some(value) = next else {
                break;
            };
            let Some(line) = output_line(value) else {
                continue;
            };
            if !matches!(timeout(WRITE_TIMEOUT, output.send(line)).await, Ok(Ok(()))) {
                writer_cancel.cancel();
                break;
            }
        }
    });
    let mut global = core.events();
    let mut targeted = core.client_events();
    let mut pending = JoinSet::<Value>::new();
    let result = loop {
        tokio::select! {
            _ = shutdown.cancelled() => break Ok(()),
            _ = disconnected.cancelled() => break Err(anyhow::anyhow!("worker output connection closed")),
            joined = pending.join_next(), if !pending.is_empty() => {
                let value = match joined {
                    Some(Ok(value)) => value,
                    Some(Err(_)) => break Err(anyhow::anyhow!("worker request task failed")),
                    None => continue,
                };
                if control_tx.send(value).await.is_err() {
                    break Err(anyhow::anyhow!("worker output connection closed"));
                }
            }
            event = global.recv() => {
                if let Ok(mut event) = event {
                    // The private workbench transport only forwards operator clients.
                    crate::providers::anthropic::scope_preview_event(&mut event, true);
                    for client_ref in core.references(instance) {
                        let _ = event_tx.try_send(wire::notification("workbench.event", json!(wire::CoreEvent { client_ref, event:event.clone() })));
                    }
                }
            }
            event = targeted.recv() => {
                if let Ok(event) = event && core.references(instance).contains(&event.client_ref) {
                    let _ = event_tx.try_send(wire::notification("workbench.event", json!(event)));
                }
            }
            frame = input.next() => {
                let line = match frame {
                    None => break Ok(()),
                    Some(Ok(line)) => line,
                    Some(Err(_)) => break Err(anyhow::anyhow!("invalid or oversized worker request frame")),
                };
                let packet: Value = match serde_json::from_str(&line) {
                    Ok(packet) => packet,
                    Err(_) => break Err(anyhow::anyhow!("invalid JSON in worker transport")),
                };
                let id = packet.get("id").filter(|id| wire::valid_id(id) && !id.is_null()).cloned();
                let validation = wire::validate_request(&packet).and_then(|()| {
                    if id.is_none() { Err(RpcError::new(-32600, "worker requests require a non-null id")) } else { Ok(()) }
                });
                let id = id.unwrap_or(Value::Null);
                let value = if let Err(error) = validation { wire::failure(id, error) } else {
                    let method = packet["method"].as_str().expect("validated worker request");
                    let value = packet.get("params").cloned().unwrap_or_else(|| json!({}));
                    if method == "workbench.forward" {
                        if pending.len() < WORK_LIMIT {
                            let core = Arc::clone(core);
                            pending.spawn(async move {
                                response(id, forward(&core, instance, value).await)
                            });
                            continue;
                        }
                        wire::failure(id, RpcError::new(-32042, "worker has too many in-flight requests"))
                    } else if matches!(
                        method,
                        "workbench.worker.ssh_reconnect"
                            | "workbench.worker.ssh_status"
                            | "workbench.worker.ssh_close"
                    ) {
                        // Run slow SSH network/plugin control RPCs concurrently off the
                        // serve loop so client opens, settings reloads, and offline
                        // session reads never stall behind an unreachable remote host.
                        if pending.len() < WORK_LIMIT {
                            let core = Arc::clone(core);
                            let method_owned = method.to_owned();
                            pending.spawn(async move {
                                response(id, ssh_control(&core, &method_owned, value).await)
                            });
                            continue;
                        }
                        wire::failure(id, RpcError::new(-32042, "worker has too many in-flight requests"))
                    } else {
                        // Open/close/reload are serialized in the control stream. Once
                        // a closing reply is sent later requests cannot use it.
                        response(
                            id,
                            client_control(core, binding, instance, method, value).await,
                        )
                    }
                };
                if control_tx.send(value).await.is_err() { break Err(anyhow::anyhow!("worker output connection closed")); }
            }
        }
    };
    pending.shutdown().await;
    core.clear_instance(instance);
    disconnected.cancel();
    writer.abort();
    let _ = writer.await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_state_retains_lifecycle_and_client_route() {
        let client_ref = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let event = wire::notification(
            "session.state",
            json!({"session":{"id":session_id}, "metadata":{
                "lifecycle":"archived", "revision":3, "system_prompt":"x".repeat(wire::MAX_FRAME_BYTES)
            }}),
        );
        let encoded = output_line(wire::notification(
            "workbench.event",
            json!(wire::CoreEvent { client_ref, event }),
        ))
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&encoded).unwrap(),
            wire::notification(
                "workbench.event",
                json!(wire::CoreEvent {
                    client_ref,
                    event: wire::notification(
                        "session.state",
                        json!({
                            "session_id":session_id, "metadata":{"lifecycle":"archived", "revision":3}
                        })
                    ),
                })
            )
        );
    }
}
