//! Core-owned registration and private, same-UID access to fixed-workspace workers.
mod bridge;
mod registry;
mod settings;
mod socket;
mod ssh_config;
mod strict_json;
mod worker;

use std::{
    collections::{BTreeSet, HashMap},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
    },
    time::Duration,
};

use crate::core::{
    ResetHarnessSettings, ResetIngressSettings, ResetProviderSettings, SaveIngressSettings,
    SaveProviderSettings,
};
use crate::priority_stream::PriorityReceiver;
use bridge::{Bridge, OutputFrame, dispatch_timeout, offline};
use pa_plugin_protocol::{self as wire, ClientReference, CoreEvent, RpcError};
use registry::{Lifecycle, Record, Registry};
use serde::Deserialize;
use serde_json::{Value, json};
use settings::Settings;
use tokio::{
    io::{AsyncWriteExt, BufReader},
    sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use worker::{Worker, WorkerClient, read_frame};

const QUEUE_LIMIT: usize = 128;
const ARCHIVE_PAGE_SIZE: usize = 16;
const EVENT_LIMIT: usize = 64;
const CONNECTION_LIMIT: usize = 64;
// One browser login shares a single Unix socket across tabs and concurrent read
// reconciles; keep bounded backpressure without tripping BUSY on normal bursts.
const OPERATION_LIMIT: usize = 64;
const PER_CONNECTION_LIMIT: usize = 48;
const CONNECTION_OUTPUT_LIMIT: usize = 48;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const JOB_CONTROL_REQUEST_TIMEOUT: Duration = Duration::from_secs(40);
const DISCOVERY_REQUEST_TIMEOUT: Duration = Duration::from_secs(155);
const BRIDGE_OFFLINE: i64 = -32099;
const BRIDGE_TIMEOUT: i64 = -32098;
type PendingReply = oneshot::Sender<Result<Value, RpcError>>;

#[derive(Debug, Clone, Copy)]
enum FrameError {
    Io,
    TooLarge,
    Truncated,
}

/// Prepare the parent for the implicit registry without opening a standalone store.
#[doc(hidden)]
pub fn prepare_state_parent(path: &Path) -> anyhow::Result<PathBuf> {
    crate::storage::private_dir(path)?;
    registry::check_private(path, registry::current_uid())?;
    Ok(crate::platform::canonicalize_normalized(path)?)
}

/// The standalone store selected by explicit configuration or retained legacy state.
/// Browser/native requests cannot supply or change this binding.
pub struct DefaultWorkspace {
    pub root: PathBuf,
    pub data: PathBuf,
    pub id: Uuid,
}

/// Startup ingress state loaded before starting the workspace ingress plugin.
pub struct HostIngressStartup {
    pub webui_port: Arc<AtomicU16>,
    pub base: crate::config::IngressConfig,
    pub current: crate::core::IngressInfo,
    pub source: crate::ingress_settings::IngressSource,
    pub warning: Option<String>,
}

pub struct Options {
    pub core: PathBuf,
    pub config: Option<PathBuf>,
    pub data: PathBuf,
    pub roots: Vec<PathBuf>,
    pub default_workspace: Option<DefaultWorkspace>,
    /// Startup baselines used only when the workbench has no global settings file.
    pub team_enabled_by_default: bool,
    pub blackboard_enabled_by_default: bool,
    /// Display defaults until the operator publishes a host override.
    /// Core-owned host settings directory (config.data_dir in implicit mode,
    /// or workspaces.data_dir when omitted / explicit `[workspaces]` mode).
    pub provider_data: Option<PathBuf>,
    /// Provider references from the base and startup overlay.
    pub provider_credential_paths: Vec<PathBuf>,
    /// Additional filesystem paths which cannot be included in a workspace.
    pub protected_paths: Vec<PathBuf>,
    /// Names of frontend-only environment variables never given to worker processes.
    pub remove_env: Vec<String>,
    /// Preloaded Core base configuration (falls back to loading `config` when omitted).
    pub base_config: Option<crate::config::Config>,
    /// Startup ingress overlay state loaded before starting workspace ingress.
    pub ingress_startup: Option<HostIngressStartup>,
}

fn invalid_directory() -> RpcError {
    RpcError::invalid_params(
        "directory is unavailable, outside allowed roots, or overlaps a protected workspace",
    )
}
fn storage_unavailable() -> RpcError {
    RpcError::new(wire::STORAGE_ERROR, "workbench registry unavailable")
}
fn unavailable() -> RpcError {
    RpcError::new(wire::NOT_READY, "workspace is not ready; open it and retry")
}
fn session_catalog_requires_open() -> RpcError {
    RpcError::new(
        wire::NOT_READY,
        "session catalog requires opening the workspace",
    )
    .with_data(json!({"reason":"session_catalog_requires_open"}))
}
fn busy() -> RpcError {
    RpcError::new(wire::BUSY, "workbench busy")
}

#[derive(Default)]
struct Slot {
    worker: tokio::sync::Mutex<Option<Arc<Worker>>>,
    /// Short-locked snapshot of the published live worker so settings reloads
    /// and status queries never block behind a slow or starting worker launch.
    live: Mutex<Option<Arc<Worker>>>,
    starting: AtomicBool,
    attempted: AtomicBool,
}

struct StartingGuard<'a>(&'a AtomicBool);
impl Drop for StartingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct Client {
    id: Uuid,
    closed: CancellationToken,
    // More than one generation can have a client while a worker is replaced.
    // Use generation identity so cleanup cannot discard a different binding.
    workers: Mutex<HashMap<Uuid, Arc<Worker>>>,
    subscriptions: Mutex<HashMap<Uuid, Arc<Worker>>>,
}
impl Client {
    fn new(closed: CancellationToken) -> Self {
        Self {
            id: Uuid::new_v4(),
            closed,
            workers: Mutex::default(),
            subscriptions: Mutex::default(),
        }
    }
    async fn connect(&self, worker: Arc<Worker>) -> Result<Arc<WorkerClient>, RpcError> {
        let _permit = worker
            .registration_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| busy())?;
        let client = worker.connect(self.id, &self.closed).await?;
        {
            let mut workers = self.workers.lock().unwrap();
            if !self.closed.is_cancelled() {
                workers.retain(|_, w| !w.bridge.stop.is_cancelled());
                workers.insert(worker.instance_id, worker.clone());
                return Ok(client);
            }
        }
        worker.close(self.id).await;
        Err(offline())
    }
    async fn close(&self) {
        self.closed.cancel();
        self.subscriptions.lock().unwrap().clear();
        let workers = std::mem::take(&mut *self.workers.lock().unwrap());
        futures_util::future::join_all(workers.into_values().map(|worker| async move {
            worker.close(self.id).await;
        }))
        .await;
    }
}

struct HostProviderState {
    owner: crate::provider_settings::ProviderSettings,
    registry: std::sync::RwLock<Arc<crate::providers::registry::ProviderRegistry>>,
    source: std::sync::RwLock<crate::provider_settings::CatalogSource>,
    write_lock: tokio::sync::Mutex<()>,
    poisoned: AtomicBool,
}

impl HostProviderState {
    fn registry(&self) -> Arc<crate::providers::registry::ProviderRegistry> {
        self.registry
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn source(&self) -> crate::provider_settings::CatalogSource {
        *self
            .source
            .read()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn install(
        &self,
        registry: Arc<crate::providers::registry::ProviderRegistry>,
        source: crate::provider_settings::CatalogSource,
    ) {
        *self
            .registry
            .write()
            .unwrap_or_else(|error| error.into_inner()) = registry;
        *self
            .source
            .write()
            .unwrap_or_else(|error| error.into_inner()) = source;
    }

    fn check_available(&self, stop: &CancellationToken) -> Result<(), RpcError> {
        if stop.is_cancelled() || self.poisoned.load(Ordering::Acquire) {
            return Err(RpcError::new(
                wire::NOT_READY,
                "runtime is closing or requires recovery",
            ));
        }
        Ok(())
    }
}

struct HostHarnessMutable {
    revision: u64,
    source: crate::harness_settings::HarnessSource,
    effective: crate::harness_settings::EditableSettings,
    warning: Option<String>,
}

struct HostHarnessState {
    owner: crate::harness_settings::HarnessSettings,
    base: crate::harness_settings::EditableSettings,
    live_tools: crate::tools::ToolSettings,
    read_only: crate::harness_settings::HarnessReadOnly,
    discovered_executors: Vec<Value>,
    mutable: std::sync::RwLock<HostHarnessMutable>,
    write_lock: tokio::sync::Mutex<()>,
}

struct HostIngressState {
    webui_port: Arc<AtomicU16>,
    owner: crate::ingress_settings::IngressSettings,
    current: crate::core::IngressInfo,
    source: crate::ingress_settings::IngressSource,
    warning: Option<String>,
}

fn discover_host_executors(live_tools: &crate::tools::ToolSettings) -> Vec<Value> {
    #[cfg(any(all(target_os = "linux", not(target_env = "uclibc")), windows))]
    {
        let mut merged = live_tools.clone();
        let detected = crate::tools::discovery::discover_env();
        let sources = crate::tools::discovery::merge_discovered(&mut merged, detected);
        crate::tools::discovery::executor_view(&merged, &sources)
    }
    #[cfg(not(any(all(target_os = "linux", not(target_env = "uclibc")), windows)))]
    {
        let _ = live_tools;
        Vec::new()
    }
}

struct Host {
    clients: Mutex<HashMap<Uuid, std::sync::Weak<Client>>>,
    registry: Arc<Registry>,
    settings: Arc<Settings>,
    core: PathBuf,
    config: Option<PathBuf>,
    host_settings_dir: PathBuf,
    provider: HostProviderState,
    harness: HostHarnessState,
    ingress: HostIngressState,
    plugin_supervisor: Arc<crate::plugin_supervisor::PluginSupervisor>,
    mcp_manager: Arc<crate::mcp::McpManager>,
    provider_gen: AtomicU64,
    harness_gen: AtomicU64,
    mcp_gen: AtomicU64,
    global_gen: AtomicU64,
    proxy_write_lock: tokio::sync::Mutex<()>,
    credential_reservations: Vec<(PathBuf, PathBuf)>,
    remove_env: Vec<String>,
    slots: Mutex<HashMap<Uuid, Arc<Slot>>>,
    operations: Arc<Semaphore>,
    stop: CancellationToken,
}
impl Host {
    fn slot(&self, id: Uuid) -> Arc<Slot> {
        self.slots.lock().unwrap().entry(id).or_default().clone()
    }
    fn status(&self, id: Uuid) -> &'static str {
        let Some(slot) = self.slots.lock().unwrap().get(&id).cloned() else {
            return "stopped";
        };
        if slot.starting.load(Ordering::Acquire) {
            return "starting";
        }
        if slot
            .live
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|w| !w.bridge.stop.is_cancelled())
        {
            return "ready";
        }
        if slot.attempted.load(Ordering::Acquire) {
            "failed"
        } else {
            "stopped"
        }
    }
    fn remote_connection_state(&self, id: Uuid) -> &'static str {
        let Some(slot) = self.slots.lock().unwrap().get(&id).cloned() else {
            return "disconnected";
        };
        if slot.starting.load(Ordering::Acquire) {
            return "connecting";
        }
        if let Some(worker) = slot
            .live
            .lock()
            .unwrap()
            .as_ref()
            .filter(|w| !w.bridge.stop.is_cancelled())
        {
            return worker.connection_state();
        }
        "disconnected"
    }
    fn connection_state_with_local_ok(&self, record: &Record, local_ok: bool) -> &'static str {
        if record.ssh.is_some() {
            return self.remote_connection_state(record.id);
        }
        if !local_ok {
            return "disconnected";
        }
        let starting = self
            .slots
            .lock()
            .unwrap()
            .get(&record.id)
            .is_some_and(|slot| slot.starting.load(Ordering::Acquire));
        if starting { "connecting" } else { "connected" }
    }
    async fn ready_worker(&self, id: Uuid, launch: bool) -> Result<(Arc<Worker>, bool), RpcError> {
        if self.stop.is_cancelled() {
            return Err(unavailable());
        }
        self.registry.get(id)?;
        let slot = self.slot(id);
        let mut current = slot.worker.lock().await;
        // A deletion may have started while this open was waiting for the slot.
        let record = self.registry.get(id)?;
        if let Err(error) = self.registry.verify(&record) {
            if let Some(worker) = current.as_ref() {
                worker.bridge.disconnect();
            }
            return Err(error);
        }
        if let Some(worker) = current.as_ref()
            && !worker.bridge.stop.is_cancelled()
        {
            return Ok((worker.clone(), false));
        }
        if !launch {
            return Err(unavailable());
        }
        if let Some(worker) = current.take() {
            *slot.live.lock().unwrap() = None;
            worker.reaped.cancelled().await;
        }
        slot.starting.store(true, Ordering::Release);
        slot.attempted.store(true, Ordering::Release);
        let _starting_guard = StartingGuard(&slot.starting);
        let mut p_seen = self.provider_gen.load(Ordering::SeqCst);
        let mut h_seen = self.harness_gen.load(Ordering::SeqCst);
        let mut m_seen = self.mcp_gen.load(Ordering::SeqCst);
        let mut g_seen = self.global_gen.load(Ordering::SeqCst);
        // Send an explicit initial value, including direct, before the worker
        // starts outbound MCP connections or serves its first request.
        let mut synced_proxy = None;
        let worker = Worker::start(self, record).await?;
        loop {
            if self.stop.is_cancelled() {
                worker.bridge.disconnect();
                worker.reaped.cancelled().await;
                return Err(unavailable());
            }
            let (p_now, h_now, m_now, g_now, desired_proxy) = {
                let mut live = slot.live.lock().unwrap();
                let p_now = self.provider_gen.load(Ordering::SeqCst);
                let h_now = self.harness_gen.load(Ordering::SeqCst);
                let m_now = self.mcp_gen.load(Ordering::SeqCst);
                let g_now = self.global_gen.load(Ordering::SeqCst);
                let desired_proxy = self.settings.network.snapshot();
                if p_now == p_seen
                    && h_now == h_seen
                    && m_now == m_seen
                    && g_now == g_seen
                    && synced_proxy.as_ref() == Some(&desired_proxy)
                {
                    *live = Some(worker.clone());
                    *current = Some(worker.clone());
                    return Ok((worker, true));
                }
                (p_now, h_now, m_now, g_now, desired_proxy)
            };
            // A provider, harness, MCP, or global write committed before/during worker startup
            // (or reloading). Sync BEFORE publishing into `slot.live` so inline reload_settings
            // is the single writer for worker routes.
            let proxy_changed = g_now != g_seen || synced_proxy.as_ref() != Some(&desired_proxy);
            let proxy_update = proxy_changed.then(|| desired_proxy.clone());
            if let Err(error) = worker
                .reload_settings(
                    p_now != p_seen,
                    h_now != h_seen,
                    m_now != m_seen,
                    None,
                    proxy_update,
                )
                .await
            {
                worker.reaped.cancelled().await;
                return Err(error);
            }
            p_seen = p_now;
            h_seen = h_now;
            m_seen = m_now;
            g_seen = g_now;
            if proxy_changed {
                synced_proxy = Some(desired_proxy);
            }
        }
    }
    async fn restart_worker_if_live(&self, id: Uuid) {
        let existing = { self.slots.lock().unwrap().get(&id).cloned() };
        let Some(slot) = existing else {
            return;
        };
        let mut current = slot.worker.lock().await;
        if let Some(worker) = current.take() {
            *slot.live.lock().unwrap() = None;
            worker.bridge.disconnect();
            worker.reaped.cancelled().await;
        }
    }
    async fn delete_archived(&self, args: DeleteArchive) -> Result<Value, RpcError> {
        if !args.confirm || args.expected_revision == 0 {
            return Err(RpcError::invalid_params(
                "archive deletion requires confirmation and revision",
            ));
        }
        let id = args.workspace_id;
        self.registry
            .get(id)?
            .require_deletable(args.expected_revision)?;
        let slot = self.slot(id);
        let mut current = slot.worker.lock().await;
        self.registry
            .get(id)?
            .require_deletable(args.expected_revision)?;
        if let Some(worker) = current.as_ref() {
            *slot.live.lock().map_err(|_| unavailable())? = None;
            worker.bridge.disconnect();
            worker.reaped.cancelled().await;
            *current = None;
        }
        let registry = self.registry.clone();
        let result = tokio::task::spawn_blocking(move || {
            registry.delete_archived(id, args.expected_revision)
        })
        .await
        .map_err(|_| storage_unavailable())??;
        self.slots.lock().map_err(|_| unavailable())?.remove(&id);
        Ok(result)
    }
    async fn open(&self, id: Uuid, client: &Client) -> Result<Record, RpcError> {
        if client.closed.is_cancelled() {
            return Err(offline());
        }
        let (worker, freshly_started) = self.ready_worker(id, true).await?;
        let worker_client = client.connect(worker.clone()).await?;
        let reply = tokio::select! { biased;
            _ = client.closed.cancelled() => return Err(offline()),
            reply = worker.forward(&worker_client, wire::request("workspace-init", "workspace.get", json!({})), false, false) => reply?,
        };
        if reply["id"] != "workspace-init"
            || reply["jsonrpc"] != "2.0"
            || reply.get("error").is_some()
        {
            return Err(unavailable());
        }
        worker.observe(&reply["result"]["workspace"])?;
        let record = self.registry.get(id)?;
        if !freshly_started
            && let Some(target) = record.ssh.clone()
            && let Some(epoch) = worker.try_begin_connecting()
        {
            let reconnect_worker = worker.clone();
            tokio::spawn(async move {
                let state = match reconnect_worker
                    .ssh_reconnect(&target.connection_id, &target.remote_root, None, None)
                    .await
                {
                    Ok(res) if res.get("reconnected").and_then(Value::as_bool) == Some(true) => {
                        "connected"
                    }
                    _ => "disconnected",
                };
                reconnect_worker.finish_connecting(epoch, state);
            });
        }
        Ok(record)
    }
    async fn session_catalog_page(
        &self,
        client: &Client,
        args: SessionCatalog,
    ) -> Result<Value, RpcError> {
        let id = uuid(&args.workspace_id)?;
        let limit = args.limit.unwrap_or(50);
        let lifecycle = args.lifecycle.unwrap_or_else(|| "active".into());
        if !(1..=100).contains(&limit) || !matches!(lifecycle.as_str(), "active" | "archived") {
            return Err(RpcError::invalid_params(
                "invalid session catalog query or limits",
            ));
        }
        let query = crate::storage::ListSessionPage {
            limit: Some(limit),
            lifecycle: Some(lifecycle),
            query: None,
            cursor: args.cursor,
        };
        let registry = self.registry.clone();
        let (record, mut page, archived) = tokio::task::spawn_blocking(move || {
            let record = registry.get(id)?;
            let (page, archived) = if let Some(data) = registry.catalog_dir(&record)? {
                let core_id = record.core_id.ok_or_else(session_catalog_requires_open)?;
                crate::storage::read_workbench_session_page(&data, &record.path, core_id, query)?
                    .ok_or_else(session_catalog_requires_open)?
            } else {
                if query.cursor.is_some() {
                    return Err(RpcError::invalid_params("invalid session list cursor"));
                }
                (
                    json!({"sessions":[],"has_more":false,"next_cursor":null}),
                    false,
                )
            };
            registry.verify(&record)?;
            Ok::<_, RpcError>((record, page, archived))
        })
        .await
        .map_err(|_| storage_unavailable())??;
        if client.closed.is_cancelled() || self.stop.is_cancelled() {
            return Err(offline());
        }
        let conn_state = self.connection_state_with_local_ok(&record, true);
        let mut workspace = record.row(self.status(id), conn_state);
        workspace["archived"] = json!(archived);
        page["workspace"] = workspace;
        Ok(page)
    }
    async fn broadcast_settings_reload(
        &self,
        provider: bool,
        harness: bool,
        mcp: bool,
        mcp_refresh_server: Option<&str>,
        web_read_proxy: Option<crate::network::ProxyRoutes>,
    ) -> bool {
        if !provider && !harness && !mcp && web_read_proxy.is_none() {
            return true;
        }
        if self.stop.is_cancelled() {
            return false;
        }
        let slots: Vec<(Uuid, Arc<Slot>)> = self
            .slots
            .lock()
            .unwrap()
            .iter()
            .map(|(id, slot)| (*id, slot.clone()))
            .collect();
        let workers: Vec<(Uuid, Arc<Worker>)> = slots
            .into_iter()
            .filter_map(|(id, slot)| {
                let worker = slot.live.lock().unwrap().clone()?;
                (!worker.reaped.is_cancelled()).then_some((id, worker))
            })
            .collect();
        let outcomes =
            futures_util::future::join_all(workers.into_iter().map(|(id, worker)| {
                let web_read_proxy = web_read_proxy.clone();
                async move {
                    let result = tokio::select! {
                        biased;
                        _ = self.stop.cancelled() => return false,
                        result = worker.reload_settings(provider, harness, mcp, mcp_refresh_server.map(str::to_owned), web_read_proxy) => result,
                    };
                    match result {
                        Ok(()) => true,
                        Err(error) => {
                            log::warn!(
                                "failed to hot-reload host settings for workspace worker {id}: {}",
                                error.message
                            );
                            false
                        }
                    }
                }
            }))
            .await;
        !self.stop.is_cancelled() && outcomes.into_iter().all(|ok| ok)
    }

    fn workbench_info(&self) -> Value {
        let mut capabilities = vec![
            "workbench.info",
            "workbench.delete",
            "workbench.settings.get",
            "workbench.settings.save",
            "workbench.provider.auth",
            "workbench.provider.quota",
            "workbench.provider.settings.get",
            "workbench.provider.settings.save",
            "workbench.provider.settings.reset",
            "workbench.provider.models.discover",
            "workbench.harness.settings.get",
            "workbench.harness.settings.save",
            "workbench.harness.settings.reset",
        ];
        if crate::tools::EXECUTOR_DISCOVERY_SUPPORTED {
            capabilities.push("workbench.tool.executors.discover");
        }
        capabilities.extend([
            "workbench.ingress.settings.get",
            "workbench.ingress.settings.save",
            "workbench.ingress.settings.reset",
        ]);
        capabilities.extend(crate::plugin_registry::WORKBENCH_CAPABILITIES);
        capabilities.extend(crate::mcp::WORKBENCH_MCP_CAPABILITIES);
        json!({
            "ok": true,
            "data_dir": self.host_settings_dir.to_string_lossy(),
            "capabilities": capabilities,
        })
    }

    async fn host_provider_settings_get(&self) -> Result<Value, RpcError> {
        let _guard = self.provider.write_lock.lock().await;
        self.provider.check_available(&self.stop)?;
        let owner = self.provider.owner.clone();
        let registry = self.provider.registry();
        let source = self.provider.source();
        let plugin_registry = Arc::clone(self.plugin_supervisor.registry());
        tokio::task::spawn_blocking(move || {
            let enabled_plugins = plugin_registry.enabled_provider_plugins();
            crate::runtime::RuntimeService::host_provider_settings_get(
                &owner,
                &registry,
                source,
                &enabled_plugins,
            )
        })
        .await
        .map_err(|_| RpcError::new(wire::STORAGE_ERROR, "provider settings are unavailable"))?
    }

    async fn finish_provider_update(
        &self,
        registry: crate::providers::registry::ProviderRegistry,
        source: crate::provider_settings::CatalogSource,
        mut receipt: Value,
        referenced: BTreeSet<PathBuf>,
    ) -> Value {
        registry.inherit_services(&self.provider.registry());
        self.provider.install(Arc::new(registry), source);
        self.provider_gen.fetch_add(1, Ordering::SeqCst);
        // Reload all running workers before pruning superseded managed key files.
        if self
            .broadcast_settings_reload(true, false, false, None, None)
            .await
        {
            crate::runtime::RuntimeService::prune_managed_keys_async(
                &self.provider.owner,
                referenced,
                &mut receipt,
            )
            .await;
        } else {
            crate::runtime::RuntimeService::append_provider_warning(
                &mut receipt,
                "provider_key_cleanup_pending",
            );
        }
        receipt
    }

    async fn host_provider_settings_save(
        &self,
        args: SaveProviderSettings,
    ) -> Result<Value, RpcError> {
        self.provider.check_available(&self.stop)?;
        let _guard = self.provider.write_lock.lock().await;
        self.provider.check_available(&self.stop)?;
        let live_catalog = self.provider.registry().catalog().clone();
        let (registry, receipt, referenced) =
            crate::runtime::RuntimeService::persist_provider_save(
                &self.provider.owner,
                &live_catalog,
                Some(&self.plugin_supervisor.registry().enabled_provider_plugins()),
                args,
                None,
                || self.provider.poisoned.store(true, Ordering::Release),
            )
            .await?;
        Ok(self
            .finish_provider_update(
                registry,
                crate::provider_settings::CatalogSource::Settings,
                receipt,
                referenced,
            )
            .await)
    }

    async fn host_provider_settings_reset(
        &self,
        expected_revision: Option<String>,
    ) -> Result<Value, RpcError> {
        self.provider.check_available(&self.stop)?;
        let _guard = self.provider.write_lock.lock().await;
        self.provider.check_available(&self.stop)?;
        let (registry, receipt, referenced) =
            crate::runtime::RuntimeService::persist_provider_reset(
                &self.provider.owner,
                Some(&self.plugin_supervisor.registry().enabled_provider_plugins()),
                expected_revision,
                None,
                || self.provider.poisoned.store(true, Ordering::Release),
            )
            .await?;
        Ok(self
            .finish_provider_update(
                registry,
                crate::provider_settings::CatalogSource::Config,
                receipt,
                referenced,
            )
            .await)
    }

    async fn host_provider_models_discover(
        &self,
        client_closed: &CancellationToken,
        params: crate::providers::discovery::DiscoverModelsParams,
    ) -> Result<Value, RpcError> {
        self.provider.check_available(&self.stop)?;
        if client_closed.is_cancelled() {
            return Err(offline());
        }
        let registry = self.provider.registry();
        let cancel = client_closed.child_token();
        let _cancel_on_exit = cancel.clone().drop_guard();
        let report = registry.discover(params, cancel).await?;
        serde_json::to_value(report)
            .map_err(|_| RpcError::new(wire::CONFLICT, "provider model discovery is unavailable"))
    }

    fn host_harness_view(
        &self,
        mutable: &HostHarnessMutable,
        workspace_dir: Option<&Path>,
        saved: bool,
    ) -> Value {
        let mut read_only = self.harness.read_only.clone();
        if let Some(workspace_dir) = workspace_dir {
            read_only.workspace_dir = workspace_dir.to_string_lossy().into_owned();
        }
        crate::core::render_harness_view(
            &self.harness.base,
            &self.harness.live_tools,
            &read_only,
            mutable.revision,
            mutable.source,
            mutable.effective.runtime.clone(),
            mutable.effective.prompts.clone(),
            &mutable.effective.tools,
            mutable.warning.as_deref(),
            saved,
        )
    }

    fn host_harness_settings_get(&self, workspace_dir: Option<&Path>) -> Result<Value, RpcError> {
        let mutable = self
            .harness
            .mutable
            .read()
            .unwrap_or_else(|error| error.into_inner());
        Ok(self.host_harness_view(&mutable, workspace_dir, false))
    }

    async fn finish_harness_update(
        &self,
        revision: u64,
        source: crate::harness_settings::HarnessSource,
        effective: crate::harness_settings::EditableSettings,
        workspace_dir: Option<&Path>,
        saved: bool,
    ) -> Value {
        let view = {
            let mut mutable = self
                .harness
                .mutable
                .write()
                .unwrap_or_else(|error| error.into_inner());
            mutable.revision = revision;
            mutable.source = source;
            mutable.effective = effective;
            mutable.warning = None;
            self.host_harness_view(&mutable, workspace_dir, saved)
        };
        self.harness_gen.fetch_add(1, Ordering::SeqCst);
        let _ = self
            .broadcast_settings_reload(false, true, false, None, None)
            .await;
        view
    }

    fn harness_snapshot(&self) -> (u64, crate::harness_settings::EditableSettings) {
        let mutable = self
            .harness
            .mutable
            .read()
            .unwrap_or_else(|error| error.into_inner());
        (mutable.revision, mutable.effective.clone())
    }

    async fn host_harness_settings_save(
        &self,
        params: Value,
        workspace_dir: Option<&Path>,
    ) -> Result<Value, RpcError> {
        let (settings, expected_revision) = crate::core::parse_harness_save_args(params)?;
        if self.stop.is_cancelled() {
            return Err(RpcError::new(wire::NOT_READY, "core is stopping"));
        }
        let _guard = self.harness.write_lock.lock().await;
        if self.stop.is_cancelled() {
            return Err(RpcError::new(wire::NOT_READY, "core is stopping"));
        }
        let (current, before) = self.harness_snapshot();
        let (next, settings, changed) = crate::core::persist_harness_save(
            &self.harness.owner,
            current,
            expected_revision,
            &before,
            settings,
        )
        .await?;
        log::info!(
            "host harness settings saved; revision={next} source=settings changed={changed} outcome=ok"
        );
        Ok(self
            .finish_harness_update(
                next,
                crate::harness_settings::HarnessSource::Settings,
                settings,
                workspace_dir,
                true,
            )
            .await)
    }

    async fn host_harness_settings_reset(
        &self,
        expected_revision: Option<u64>,
        workspace_dir: Option<&Path>,
    ) -> Result<Value, RpcError> {
        if self.stop.is_cancelled() {
            return Err(RpcError::new(wire::NOT_READY, "core is stopping"));
        }
        let _guard = self.harness.write_lock.lock().await;
        if self.stop.is_cancelled() {
            return Err(RpcError::new(wire::NOT_READY, "core is stopping"));
        }
        let (current, before) = self.harness_snapshot();
        let changed = crate::core::persist_harness_reset(
            &self.harness.owner,
            current,
            expected_revision,
            &before,
            &self.harness.base,
        )
        .await?;
        log::info!(
            "host harness settings reset; revision=0 source=config changed={changed} outcome=ok"
        );
        Ok(self
            .finish_harness_update(
                0,
                crate::harness_settings::HarnessSource::Config,
                self.harness.base.clone(),
                workspace_dir,
                false,
            )
            .await)
    }

    fn live_workers(&self) -> Vec<(Uuid, Arc<Worker>)> {
        let slots: Vec<(Uuid, Arc<Slot>)> = self
            .slots
            .lock()
            .unwrap()
            .iter()
            .map(|(id, slot)| (*id, slot.clone()))
            .collect();
        slots
            .into_iter()
            .filter_map(|(id, slot)| {
                let worker = slot.live.lock().unwrap().clone()?;
                (!worker.reaped.is_cancelled()).then_some((id, worker))
            })
            .collect()
    }

    async fn ssh_plugin_rpc(
        &self,
        method: &str,
        params: Value,
        rpc_timeout: Duration,
    ) -> Result<Value, RpcError> {
        let (plugin_id, _handshake) = self
            .plugin_supervisor
            .ensure_workspace_backend("ssh")
            .await?;
        self.plugin_supervisor
            .call_daemon_rpc(&plugin_id, method, params, rpc_timeout)
            .await
    }
    async fn host_plugin_rpc(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<Value, RpcError> {
        let current = self.ingress.current.clone();
        let snapshot = crate::plugin_registry::RuntimeSnapshot {
            ingress_name: Some(current.name),
            ingress_command: current
                .command
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            ingress_args_count: current.args_count,
            ingress_cwd: current
                .cwd
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            ingress_env_allowlist: current.env_allowlist,
            ingress_state: Some("running".to_string()),
            restart_attempt: 0,
            restart_supported: false,
            bundled_dir: crate::plugin_registry::default_bundled_plugins_dir(),
            supervised: false,
            managed: HashMap::new(),
        };
        let registry = self.plugin_supervisor.registry();
        let previous = crate::plugin_registry::manifest_change(method)
            .is_some()
            .then(|| registry.enabled_provider_plugins());
        // Workspace workers may own an on-demand tool process. Reconcile a
        // running instance when its host-owned specification changes.
        let tool = matches!(
            method,
            "plugin.disable" | "plugin.uninstall" | "plugin.update" | "plugin.config.set"
        )
        .then(|| params["id"].as_str().map(str::to_owned))
        .flatten();
        let result = self
            .plugin_supervisor
            .dispatch_rpc(method, params, snapshot)
            .await?;
        if let Some(id) = &tool {
            futures_util::future::join_all(self.live_workers().into_iter().map(
                |(workspace, worker)| async move {
                    if let Err(error) = worker
                        .bridge
                        .request_with_timeout(
                            "workbench.worker.reconcile_tool",
                            json!({"id":id}),
                            REQUEST_TIMEOUT,
                        )
                        .await
                    {
                        log::warn!(
                            "tool reload failed on workspace {workspace}: {}",
                            error.code
                        );
                    }
                },
            ))
            .await;
        }
        if let Some(before) = previous {
            let current = registry.enabled_provider_plugins();
            if current == before {
                return Ok(result);
            }
            self.provider.registry().set_provider_plugins(&current);
            self.provider_gen.fetch_add(1, Ordering::SeqCst);
            if !self
                .broadcast_settings_reload(true, false, false, None, None)
                .await
            {
                log::warn!("provider plugin refresh did not reach all workers");
            }
        }
        Ok(result)
    }

    async fn host_ingress_settings_get(&self) -> Result<Value, RpcError> {
        let owner = self.ingress.owner.clone();
        let current = self.ingress.current.clone();
        let source = self.ingress.source;
        let warning = self.ingress.warning.clone();
        tokio::task::spawn_blocking(move || {
            crate::core::render_ingress_settings_view(
                &owner,
                Some(&current),
                source,
                warning.as_deref(),
            )
        })
        .await
        .map_err(|_| storage_unavailable())?
    }

    async fn host_ingress_settings_save(
        &self,
        args: SaveIngressSettings,
    ) -> Result<Value, RpcError> {
        let owner = self.ingress.owner.clone();
        let result =
            tokio::task::spawn_blocking(move || owner.save(&args.ingress, args.expected_revision))
                .await
                .map_err(|_| {
                    RpcError::new(
                        wire::STORAGE_ERROR,
                        "ingress settings could not be persisted",
                    )
                })?;
        match result {
            Ok(_) => self.host_ingress_settings_get().await,
            Err(error) => Err(crate::core::map_ingress_save_error(error)),
        }
    }

    async fn host_ingress_settings_reset(
        &self,
        args: ResetIngressSettings,
    ) -> Result<Value, RpcError> {
        let owner = self.ingress.owner.clone();
        let result = tokio::task::spawn_blocking(move || owner.reset(args.expected_revision))
            .await
            .map_err(|_| {
                RpcError::new(wire::STORAGE_ERROR, "ingress settings could not be reset")
            })?;
        match result {
            Ok(()) => self.host_ingress_settings_get().await,
            Err(error) => Err(crate::core::map_ingress_reset_error(error)),
        }
    }

    async fn shared_settings_method(
        &self,
        client: &Client,
        method: &str,
        params: Value,
        workspace_dir: Option<&Path>,
    ) -> Result<Value, RpcError> {
        // All workers share the host's installed providers. Route scoped
        // changes through the same supervisor and reload as global changes.
        if let Some(change) = crate::plugin_registry::manifest_change(method) {
            return self.host_plugin_rpc(change, params).await;
        }
        match method {
            "provider.auth" => {
                crate::providers::plugin::provider_auth(
                    self.plugin_supervisor.registry(),
                    params,
                    Some(self.provider.registry()),
                    client.closed.clone(),
                )
                .await
            }
            "provider.quota" => {
                self.provider.check_available(&self.stop)?;
                let registry = self.provider.registry();
                let report = registry
                    .quota(parse(params)?, client.closed.clone())
                    .await?;
                if !Arc::ptr_eq(&registry, &self.provider.registry()) {
                    return Err(RpcError::new(wire::CONFLICT, "provider settings changed"));
                }
                Ok(report)
            }
            "provider.settings.get" => {
                parse::<Empty>(params)?;
                self.host_provider_settings_get().await
            }
            "provider.settings.save" => {
                let args: SaveProviderSettings = parse(params)?;
                self.host_provider_settings_save(args).await
            }
            "provider.settings.reset" => {
                let args: ResetProviderSettings = parse(params)?;
                self.host_provider_settings_reset(args.expected_revision)
                    .await
            }
            "provider.models.discover" => {
                let args: crate::providers::discovery::DiscoverModelsParams = parse(params)?;
                self.host_provider_models_discover(&client.closed, args)
                    .await
            }
            "harness.settings.get" => {
                parse::<Empty>(params)?;
                self.host_harness_settings_get(workspace_dir)
            }
            "harness.settings.save" => self.host_harness_settings_save(params, workspace_dir).await,
            "harness.settings.reset" => {
                let args: ResetHarnessSettings = parse(params)?;
                self.host_harness_settings_reset(args.expected_revision, workspace_dir)
                    .await
            }
            "tool.executors.discover" => {
                parse::<Empty>(params)?;
                Ok(crate::tools::executor_discovery_response(
                    &self.harness.discovered_executors,
                    true,
                ))
            }
            "mcp.settings.get" => {
                parse::<Empty>(params)?;
                Ok(self.mcp_manager.settings_get().await)
            }
            "mcp.settings.save" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct SaveMcpSettings {
                    expected_revision: u64,
                    servers: Vec<crate::mcp::McpServerSaveInput>,
                }
                let args: SaveMcpSettings = parse(params)?;
                let view = self
                    .mcp_manager
                    .settings_save(args.expected_revision, args.servers)
                    .await?;
                self.mcp_gen.fetch_add(1, Ordering::SeqCst);
                let _ = self
                    .broadcast_settings_reload(false, false, true, None, None)
                    .await;
                Ok(view)
            }
            "mcp.settings.reset" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct ResetMcpSettings {
                    expected_revision: u64,
                }
                let args: ResetMcpSettings = parse(params)?;
                let view = self
                    .mcp_manager
                    .settings_reset(args.expected_revision)
                    .await?;
                self.mcp_gen.fetch_add(1, Ordering::SeqCst);
                let _ = self
                    .broadcast_settings_reload(false, false, true, None, None)
                    .await;
                Ok(view)
            }
            "mcp.server.refresh" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct RefreshMcpServer {
                    #[serde(default)]
                    server_id: Option<String>,
                    #[serde(default)]
                    draft: Option<crate::mcp::McpServerSaveInput>,
                }
                let args: RefreshMcpServer = parse(params)?;
                let saved_id = if args.draft.is_none() {
                    args.server_id.clone()
                } else {
                    None
                };
                let res = self
                    .mcp_manager
                    .refresh_or_probe(args.server_id.as_deref(), args.draft)
                    .await?;
                if let Some(id) = saved_id {
                    self.mcp_gen.fetch_add(1, Ordering::SeqCst);
                    let _ = self
                        .broadcast_settings_reload(false, false, true, Some(id.as_str()), None)
                        .await;
                }
                Ok(res)
            }
            _ => Err(RpcError::new(-32601, "workbench method not found")),
        }
    }

    async fn host_method(
        &self,
        client: &Client,
        name: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        if client.closed.is_cancelled() || self.stop.is_cancelled() {
            return Err(offline());
        }
        if let Some(shared) = name
            .strip_prefix("workbench.")
            .filter(|method| is_shared_settings_method(method))
        {
            return self
                .shared_settings_method(client, shared, params, None)
                .await;
        }
        match name {
            "workbench.info" => {
                parse::<Empty>(params)?;
                Ok(self.workbench_info())
            }
            "workbench.settings.get" | "workbench.settings.save" => {
                let patch = if name == "workbench.settings.save" {
                    Some(parse::<settings::Save>(params)?)
                } else {
                    parse::<Empty>(params)?;
                    None
                };
                // Reads refresh desktop routes too. Publish any change in
                // the same order to live workers, without touching sessions.
                let _guard = self.proxy_write_lock.lock().await;
                let settings = self.settings.clone();
                let before = settings.network.snapshot();
                let view = tokio::task::spawn_blocking(move || {
                    let snapshot = match patch {
                        Some(args) => settings.save(args),
                        None => settings.get(),
                    }?;
                    Ok::<_, RpcError>(settings.view(snapshot))
                })
                .await
                .map_err(|_| storage_unavailable())??;
                let routes = self.settings.network.snapshot();
                if before != routes {
                    self.global_gen.fetch_add(1, Ordering::SeqCst);
                    let _ = self
                        .broadcast_settings_reload(false, false, false, None, Some(routes))
                        .await;
                }
                Ok(view)
            }
            "workbench.ingress.settings.get" => {
                parse::<Empty>(params)?;
                self.host_ingress_settings_get().await
            }
            "workbench.ingress.settings.save" => {
                let args: SaveIngressSettings = parse(params)?;
                self.host_ingress_settings_save(args).await
            }
            "workbench.ingress.settings.reset" => {
                let args: ResetIngressSettings = parse(params)?;
                self.host_ingress_settings_reset(args).await
            }
            "workbench.plugin.list" => self.host_plugin_rpc("plugin.list", params).await,
            "workbench.plugin.get" => self.host_plugin_rpc("plugin.get", params).await,
            "workbench.plugin.inspect" => self.host_plugin_rpc("plugin.inspect", params).await,
            "workbench.plugin.config.get" => {
                self.host_plugin_rpc("plugin.config.get", params).await
            }
            "workbench.plugin.config.set" => {
                self.host_plugin_rpc("plugin.config.set", params).await
            }
            "workbench.plugin.check" => self.host_plugin_rpc("plugin.check", params).await,
            "workbench.plugin.start" => self.host_plugin_rpc("plugin.start", params).await,
            "workbench.plugin.stop" => self.host_plugin_rpc("plugin.stop", params).await,
            "workbench.plugin.reload" => self.host_plugin_rpc("plugin.reload", params).await,
            "workbench.plugin.logs" => self.host_plugin_rpc("plugin.logs", params).await,
            "workbench.capabilities.manifest" => {
                self.host_plugin_rpc("capabilities.manifest", params).await
            }
            "workbench.delete" => self.delete_archived(parse(params)?).await,
            "workbench.list" => {
                let args: WorkspaceList = parse(params)?;
                let registry = self.registry.clone();
                let (listed, next) = tokio::task::spawn_blocking(move || {
                    let mut listed = Vec::new();
                    let mut size = 0;
                    let mut last = None;
                    for record in registry.list(args.after, args.archived_only)? {
                        // Bound each wire response, not the number of registered projects.
                        let mut row = record.row("stopped", "disconnected");
                        size += serde_json::to_vec(&row)
                            .map_err(|_| storage_unavailable())?
                            .len()
                            + 128;
                        if size > wire::MAX_FRAME_BYTES / 2
                            || (args.archived_only && listed.len() == ARCHIVE_PAGE_SIZE)
                        {
                            return Ok::<_, RpcError>((listed, last));
                        }
                        if args.archived_only && !record.default && !record.deleting {
                            row["usage"] = registry.archive_usage(&record).unwrap_or(Value::Null);
                        }
                        let local_ok = record.ssh.is_some() || registry.verify(&record).is_ok();
                        last = Some(record.id);
                        listed.push((record, local_ok, row));
                    }
                    Ok((listed, None))
                })
                .await
                .map_err(|_| storage_unavailable())??;
                let rows: Vec<_> = listed
                    .into_iter()
                    .map(|(r, local_ok, mut row)| {
                        row["connection_state"] =
                            json!(self.connection_state_with_local_ok(&r, local_ok));
                        row["status"] = json!(self.status(r.id));
                        row
                    })
                    .collect();
                let mut result = json!({"workspaces": rows});
                if let Some(id) = next {
                    result["next_after"] = json!(id);
                }
                Ok(result)
            }
            "workbench.sessions.page" => self.session_catalog_page(client, parse(params)?).await,
            "workbench.browse" => {
                let args: Browse = parse(params)?;
                let registry = self.registry.clone();
                tokio::task::spawn_blocking(move || registry.browse(args.directory.as_deref()))
                    .await
                    .map_err(|_| storage_unavailable())?
            }
            "workbench.add" => {
                let args: Add = parse(params)?;
                let registry = self.registry.clone();
                let row = tokio::task::spawn_blocking(move || registry.add(&args.directory))
                    .await
                    .map_err(|_| storage_unavailable())??;
                let row = self.open(row.id, client).await?;
                if row.lifecycle.is_some_and(|life| life.archived) {
                    return Err(RpcError::new(
                        wire::CONFLICT,
                        "workspace is archived; open and restore it explicitly",
                    ));
                }
                let conn = self.connection_state_with_local_ok(&row, true);
                Ok(json!({"workspace":row.row("ready", conn)}))
            }
            "workbench.open" => {
                let args: Open = parse(params)?;
                let row = self.open(uuid(&args.workspace_id)?, client).await?;
                let conn = self.connection_state_with_local_ok(&row, true);
                Ok(json!({"workspace":row.row("ready", conn)}))
            }
            "workbench.ssh.config" => {
                parse::<Empty>(params)?;
                tokio::task::spawn_blocking(ssh_config::discover)
                    .await
                    .map_err(|_| storage_unavailable())
            }
            "workbench.ssh.probe" => {
                let mut args: pa_plugin_protocol::workspace::SshProbeParams = parse(params)?;
                if args.auth_secret.is_none() {
                    args.auth_secret =
                        crate::workspace_backend::resolve_ssh_auth_secret(&args.target);
                }
                self.ssh_plugin_rpc(
                    pa_plugin_protocol::workspace::METHOD_SSH_PROBE,
                    json!(args),
                    Duration::from_secs(35),
                )
                .await
            }
            "workbench.ssh.browse" => {
                let mut args: pa_plugin_protocol::workspace::SshBrowseParams = parse(params)?;
                if args.auth_secret.is_none() {
                    args.auth_secret =
                        crate::workspace_backend::resolve_ssh_auth_secret(&args.target);
                }
                self.ssh_plugin_rpc(
                    pa_plugin_protocol::workspace::METHOD_SSH_BROWSE,
                    json!(args),
                    Duration::from_secs(30),
                )
                .await
            }
            "workbench.ssh.install_helper" => {
                let (target_workspace_id, mut args) =
                    resolve_install_helper_params(&self.registry, params)?;
                if args.auth_secret.is_none() {
                    args.auth_secret =
                        crate::workspace_backend::resolve_ssh_auth_secret(&args.target);
                }
                let conn_id = args.target.connection_id.clone();
                let remote_root = args.target.remote_root.clone();
                let trust = args.trust_host_key_sha256.clone();
                let helper_path = args.helper_binary_path.clone();
                let mut res = self
                    .ssh_plugin_rpc(
                        pa_plugin_protocol::workspace::METHOD_SSH_INSTALL_HELPER,
                        json!(args),
                        Duration::from_secs(90),
                    )
                    .await?;
                // Reconnect the targeted workspace (starting its worker if needed) and
                // refresh capabilities on any other live SSH worker matching this connection.
                let mut target_reconnected = false;
                let mut reconnect_state: Option<Value> = None;
                let mut reconnect_detail: Option<Value> = None;
                if let Some(id) = target_workspace_id {
                    match self.ready_worker(id, true).await {
                        Ok((worker, _)) => {
                            let epoch = worker.begin_connecting();
                            match worker
                                .ssh_reconnect(
                                    &conn_id,
                                    &remote_root,
                                    trust.clone(),
                                    helper_path.clone(),
                                )
                                .await
                            {
                                Ok(reply)
                                    if reply.get("reconnected").and_then(Value::as_bool)
                                        == Some(true) =>
                                {
                                    worker.finish_connecting(epoch, "connected");
                                    target_reconnected = true;
                                }
                                Ok(reply) => {
                                    worker.finish_connecting(epoch, "disconnected");
                                    reconnect_state = reply.get("state").cloned();
                                    reconnect_detail = reply.get("detail").cloned();
                                }
                                Err(err) => {
                                    worker.finish_connecting(epoch, "disconnected");
                                    reconnect_detail = Some(json!(err.message));
                                }
                            }
                        }
                        Err(err) => {
                            reconnect_detail = Some(json!(err.message));
                        }
                    }
                }
                let live = self.live_workers();
                let _ =
                    futures_util::future::join_all(live.into_iter().filter_map(|(wid, worker)| {
                        if target_workspace_id == Some(wid) {
                            return None;
                        }
                        let conn_id = conn_id.clone();
                        let trust = trust.clone();
                        let helper_path = helper_path.clone();
                        Some(async move {
                            if let Ok(reply) =
                                worker.ssh_reconnect(&conn_id, "", trust, helper_path).await
                                && reply.get("reconnected").and_then(Value::as_bool) == Some(true)
                            {
                                worker.set_connection_state("connected");
                            }
                        })
                    }))
                    .await;
                if let Some(id) = target_workspace_id
                    && let Some(obj) = res.as_object_mut()
                {
                    obj.insert("workspace_id".into(), json!(id));
                    obj.insert("reconnected".into(), json!(target_reconnected));
                    if !target_reconnected {
                        if let Some(st) = reconnect_state {
                            obj.insert("reconnect_state".into(), st);
                        }
                        if let Some(detail) = reconnect_detail {
                            obj.insert("reconnect_detail".into(), detail);
                        }
                    }
                }
                Ok(res)
            }
            "workbench.ssh.status" => {
                let host_res = self
                    .ssh_plugin_rpc(
                        pa_plugin_protocol::workspace::METHOD_SSH_STATUS,
                        params.clone(),
                        Duration::from_secs(15),
                    )
                    .await;
                let live = self.live_workers();
                let worker_replies =
                    futures_util::future::join_all(live.into_iter().map(|(_, worker)| {
                        let params = params.clone();
                        async move { worker.ssh_status(params).await.ok().flatten() }
                    }))
                    .await;
                let mut sessions: Vec<Value> = Vec::new();
                let mut seen: std::collections::HashSet<(String, String)> =
                    std::collections::HashSet::new();
                let mut collect = |val: &Value| {
                    if let Some(arr) = val.get("sessions").and_then(Value::as_array) {
                        for item in arr {
                            let cid = item
                                .get("connection_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let root = item
                                .get("remote_root")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            if seen.insert((cid, root)) {
                                sessions.push(item.clone());
                            }
                        }
                    }
                };
                if let Ok(ref v) = host_res {
                    collect(v);
                }
                for v in worker_replies.into_iter().flatten() {
                    collect(&v);
                }
                if sessions.is_empty()
                    && let Err(err) = host_res
                {
                    return Err(err);
                }
                Ok(json!({ "sessions": sessions }))
            }
            "workbench.ssh.close" => {
                let host_res = self
                    .ssh_plugin_rpc(
                        pa_plugin_protocol::workspace::METHOD_SSH_CLOSE,
                        params.clone(),
                        Duration::from_secs(15),
                    )
                    .await;
                let live = self.live_workers();
                let worker_replies =
                    futures_util::future::join_all(live.into_iter().map(|(_, worker)| {
                        let params = params.clone();
                        async move {
                            let reply = worker.ssh_close(params).await.ok().flatten();
                            if reply
                                .as_ref()
                                .and_then(|v| v.get("closed"))
                                .and_then(Value::as_u64)
                                .is_some_and(|n| n > 0)
                            {
                                worker.set_connection_state("disconnected");
                            }
                            reply
                        }
                    }))
                    .await;
                let mut closed: u64 = host_res
                    .as_ref()
                    .ok()
                    .and_then(|v| v.get("closed").and_then(Value::as_u64))
                    .unwrap_or(0);
                for v in worker_replies.into_iter().flatten() {
                    closed =
                        closed.saturating_add(v.get("closed").and_then(Value::as_u64).unwrap_or(0));
                }
                if closed == 0
                    && let Err(err) = host_res
                {
                    return Err(err);
                }
                Ok(json!({ "closed": closed }))
            }
            "workbench.ssh.reconnect" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct SshReconnect {
                    workspace_id: String,
                    #[serde(default)]
                    trust_host_key_sha256: Option<String>,
                    #[serde(default)]
                    helper_binary_path: Option<String>,
                }
                let args: SshReconnect = parse(params)?;
                let id = uuid(&args.workspace_id)?;
                let record = self.registry.get(id)?;
                if record.lifecycle.is_some_and(|life| life.archived) {
                    return Err(RpcError::new(
                        wire::CONFLICT,
                        "workspace is archived; open and restore it explicitly",
                    ));
                }
                let Some(ref target) = record.ssh else {
                    return Err(RpcError::invalid_params(
                        "workspace is not an SSH remote workspace",
                    ));
                };
                let (worker, _) = self.ready_worker(id, true).await?;
                let epoch = worker.begin_connecting();
                let reply = worker
                    .ssh_reconnect(
                        &target.connection_id,
                        &target.remote_root,
                        args.trust_host_key_sha256,
                        args.helper_binary_path,
                    )
                    .await;
                let mut reply = match reply {
                    Ok(reply) => {
                        let reconnected =
                            reply.get("reconnected").and_then(Value::as_bool) == Some(true);
                        worker.finish_connecting(
                            epoch,
                            if reconnected {
                                "connected"
                            } else {
                                "disconnected"
                            },
                        );
                        reply
                    }
                    Err(err) => {
                        worker.finish_connecting(epoch, "disconnected");
                        return Err(err);
                    }
                };
                if let Some(obj) = reply.as_object_mut() {
                    obj.insert("workspace_id".into(), json!(id));
                } else {
                    reply = json!({ "workspace_id": id, "reconnected": false });
                }
                Ok(reply)
            }
            "workbench.add_ssh" => {
                let target: pa_plugin_protocol::workspace::SshTarget = parse(params)?;
                target.validate().map_err(|code| {
                    RpcError::invalid_params(format!("invalid ssh target: {code}"))
                        .with_data(json!({"code": code}))
                })?;
                let registry = self.registry.clone();
                let row = tokio::task::spawn_blocking(move || registry.add_ssh(target))
                    .await
                    .map_err(|_| storage_unavailable())??;
                self.restart_worker_if_live(row.id).await;
                let row = self.open(row.id, client).await?;
                if row.lifecycle.is_some_and(|life| life.archived) {
                    return Err(RpcError::new(
                        wire::CONFLICT,
                        "workspace is archived; open and restore it explicitly",
                    ));
                }
                let conn = self.connection_state_with_local_ok(&row, true);
                Ok(json!({"workspace": row.row("ready", conn)}))
            }
            _ => Err(RpcError::new(-32601, "workbench method not found")),
        }
    }
    async fn dispatch_scoped_host_method(
        &self,
        client: &Client,
        id: Uuid,
        request: Value,
    ) -> Result<Value, RpcError> {
        if client.closed.is_cancelled() || self.stop.is_cancelled() {
            return Err(offline());
        }
        if !valid_request(&request) {
            return Err(RpcError::new(-32600, "invalid request"));
        }
        let (worker, _) = self.ready_worker(id, false).await?;
        let _worker_client = client.connect(worker).await?;
        let record = self.registry.get(id)?;
        let method = request["method"].as_str().unwrap_or_default();
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        let req_id = request.get("id").cloned();
        let result = self
            .shared_settings_method(
                client,
                method,
                params,
                record.ssh.is_none().then_some(record.path.as_path()),
            )
            .await;
        let Some(req_id) = req_id else {
            return Ok(Value::Null);
        };
        Ok(match result {
            Ok(value) => wire::success(req_id, value),
            Err(error) => wire::failure(req_id, error),
        })
    }
    async fn dispatch_worker(
        &self,
        client: &Client,
        id: Uuid,
        request: Value,
    ) -> Result<Value, RpcError> {
        if client.closed.is_cancelled() {
            return Err(offline());
        }
        let (worker, _) = self.ready_worker(id, false).await?;
        let worker_client = client.connect(worker.clone()).await?;
        // Hold the same slot as deletion until a restore/archive receipt has
        // updated the registry. A stale delete must not stop a restored worker.
        let changing = changes_lifecycle(&request);
        let observe = changing || request["method"] == "workspace.get";
        let slot = changing.then(|| self.slot(id));
        let _transition = if let Some(slot) = &slot {
            Some(slot.worker.lock().await)
        } else {
            None
        };
        let reply = tokio::select! { biased;
            _ = client.closed.cancelled(), if !changing => return Err(offline()),
            reply = worker.forward(
                &worker_client,
                request,
                self.settings.team_enabled(),
                self.settings.blackboard_enabled(),
            ) => reply?,
        };
        if observe && let Some(value) = reply.get("result").and_then(|r| r.get("workspace")) {
            worker.observe(value)?;
        }
        Ok(reply)
    }
    async fn business(&self, client: &Client, scope: Option<Uuid>, request: Value) -> Value {
        if let Some(id) = scope {
            if !(request.is_object()
                || request
                    .as_array()
                    .is_some_and(|a| !a.is_empty() && a.len() <= wire::MAX_BATCH_ITEMS))
            {
                return wire::failure(Value::Null, RpcError::new(-32600, "invalid request"));
            }
            if request
                .as_array()
                .map_or_else(|| blocked(&request), |a| a.iter().any(blocked))
            {
                return scoped_failure(
                    &request,
                    RpcError::new(-32600, "request is invalid in this workspace scope"),
                );
            }
            if let Some(items) = request.as_array()
                && items
                    .iter()
                    .any(|item| host_intercepted_scoped(item) || changes_lifecycle(item))
            {
                let mut responses = Vec::new();
                for item in items.iter().cloned() {
                    let item_id = request_id(&item);
                    let reply = if host_intercepted_scoped(&item) {
                        self.dispatch_scoped_host_method(client, id, item)
                            .await
                            .unwrap_or_else(|error| wire::failure(item_id, error))
                    } else if !item.is_object() {
                        wire::failure(
                            Value::Null,
                            RpcError::new(-32600, "request must be an object"),
                        )
                    } else {
                        self.dispatch_worker(client, id, item)
                            .await
                            .unwrap_or_else(|error| wire::failure(item_id, error))
                    };
                    if !reply.is_null() {
                        responses.push(reply);
                    }
                }
                return if responses.is_empty() {
                    Value::Null
                } else {
                    Value::Array(responses)
                };
            }
            let id_in_request = request_id(&request);
            if host_intercepted_scoped(&request) {
                return self
                    .dispatch_scoped_host_method(client, id, request)
                    .await
                    .unwrap_or_else(|error| wire::failure(id_in_request, error));
            }
            self.dispatch_worker(client, id, request)
                .await
                .unwrap_or_else(|error| wire::failure(id_in_request, error))
        } else {
            if !valid_request(&request) {
                return scoped_failure(
                    &request,
                    RpcError::new(-32600, "invalid workbench request"),
                );
            }
            let name = request["method"].as_str().unwrap_or_default();
            if !name.starts_with("workbench.") {
                return scoped_failure(
                    &request,
                    RpcError::invalid_params("workspace scope required"),
                );
            }
            // Unscoped host operations never execute as notifications.
            let Some(id) = request.get("id").cloned() else {
                return Value::Null;
            };
            let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
            match self.host_method(client, name, params).await {
                Ok(value) => wire::success(id, value),
                Err(error) => wire::failure(id, error),
            }
        }
    }
    async fn shut_down(&self) {
        self.stop.cancel();
        self.plugin_supervisor.shutdown().await;
        self.mcp_manager.shutdown().await;
        let slots: Vec<_> = self.slots.lock().unwrap().values().cloned().collect();
        futures_util::future::join_all(slots.into_iter().map(|slot| async move {
            if let Some(worker) = slot.worker.lock().await.take() {
                *slot.live.lock().unwrap() = None;
                worker.reaped.cancelled().await;
            }
        }))
        .await;
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Browse {
    directory: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Add {
    directory: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Open {
    workspace_id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceList {
    after: Option<Uuid>,
    #[serde(default)]
    archived_only: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteArchive {
    workspace_id: Uuid,
    expected_revision: u64,
    confirm: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionCatalog {
    workspace_id: String,
    limit: Option<usize>,
    lifecycle: Option<String>,
    cursor: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(default, deserialize_with = "present_string")]
    workspace_id: Option<String>,
    request: Value,
}
fn present_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}
fn parse<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params)
        .map_err(|_| RpcError::invalid_params("invalid workbench parameters"))
}
fn uuid(text: &str) -> Result<Uuid, RpcError> {
    Uuid::parse_str(text)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == text)
        .ok_or_else(|| RpcError::invalid_params("invalid workspace id"))
}
fn blocked(item: &Value) -> bool {
    item.get("method").and_then(Value::as_str).is_some_and(|m| {
        m.starts_with("workbench.")
            || m.starts_with("workspace.settings.")
            || m.starts_with("ingress.settings.")
    })
}
fn is_shared_settings_method(method: &str) -> bool {
    crate::plugin_registry::manifest_change(method).is_some()
        || matches!(
            method,
            "provider.auth"
                | "provider.quota"
                | "provider.settings.get"
                | "provider.settings.save"
                | "provider.settings.reset"
                | "provider.models.discover"
                | "harness.settings.get"
                | "harness.settings.save"
                | "harness.settings.reset"
                | "tool.executors.discover"
                | "mcp.settings.get"
                | "mcp.settings.save"
                | "mcp.settings.reset"
                | "mcp.server.refresh"
        )
}
fn changes_lifecycle(item: &Value) -> bool {
    matches!(
        item.get("method").and_then(Value::as_str),
        Some("workspace.archive" | "workspace.restore")
    )
}
fn host_intercepted_scoped(item: &Value) -> bool {
    item.get("method")
        .and_then(Value::as_str)
        .is_some_and(is_shared_settings_method)
}
fn valid_request(value: &Value) -> bool {
    wire::validate_request(value).is_ok()
        && value.get("result").is_none()
        && value.get("error").is_none()
}
fn request_id(value: &Value) -> Value {
    value
        .get("id")
        .filter(|id| wire::valid_id(id))
        .cloned()
        .unwrap_or(Value::Null)
}
fn scoped_failure(request: &Value, error: RpcError) -> Value {
    wire::failure(request_id(request), error)
}

fn normalize_protected(path: &Path) -> io::Result<(PathBuf, PathBuf)> {
    // Reserve missing leaves too, but never treat a dangling alias as one.
    let path = std::path::absolute(path)?;
    if !crate::provider_settings::valid_workbench_reference_name(&path) {
        return Err(io::Error::other("invalid protected path"));
    }
    let target = crate::provider_settings::resolve_credential_reference(&path)?;
    Ok((path, target))
}
fn canonical_file(path: &Path) -> anyhow::Result<PathBuf> {
    let path = crate::platform::canonicalize_normalized(path)?;
    anyhow::ensure!(path.is_file(), "workbench protected path is not a file");
    Ok(path)
}

/// Own the Core's native workspaces endpoint and its worker lifetime.
/// The path is reported only after the socket is bound, private and usable.
pub async fn run(
    options: Options,
    stop: CancellationToken,
    ready: oneshot::Sender<PathBuf>,
) -> anyhow::Result<()> {
    let core = canonical_file(&options.core)
        .map_err(|_| anyhow::anyhow!("workbench executable is not a readable file"))?;
    let config = options
        .config
        .as_deref()
        .map(canonical_file)
        .transpose()
        .map_err(|_| anyhow::anyhow!("workbench base configuration is not a readable file"))?;
    let explicit_registry = options.default_workspace.is_none() && options.provider_data.is_none();
    let mut excluded = Vec::new();
    // Explicit registries reserve the whole configuration directory as before.
    // An implicit registry may have a config file in the account's home; only
    // that file (below) is protected so sibling project directories remain usable.
    if explicit_registry && let Some(config) = &config {
        excluded.push(
            config
                .parent()
                .ok_or_else(|| anyhow::anyhow!("workbench base configuration has no parent"))?
                .to_owned(),
        );
    }
    let managed_keys_in_registry = if explicit_registry {
        let data_parent = options
            .data
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let data_leaf = options
            .data
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("private workbench state required"))?;
        Some(
            crate::platform::canonicalize_normalized(data_parent)?
                .join(data_leaf)
                .join(crate::provider_settings::MANAGED_KEY_DIR),
        )
    } else {
        None
    };
    let mut credential_reservations = BTreeSet::new();
    for (path, provider_credential) in options
        .protected_paths
        .iter()
        .chain([&options.core])
        .chain(options.config.iter())
        .map(|path| (path, false))
        .chain(
            options
                .provider_credential_paths
                .iter()
                .map(|path| (path, true)),
        )
    {
        let (original, target) = normalize_protected(path)
            .map_err(|_| anyhow::anyhow!("invalid protected workbench path"))?;
        if provider_credential {
            credential_reservations.insert((original.clone(), target.clone()));
        }
        // In explicit `[workspaces]` mode, host_settings_dir == registry.data so
        // managed provider keys live strictly inside `<data>/provider-keys/`.
        // Registry::open already excludes `<data>` itself, so avoid falsely
        // rejecting `<data>` as overlapping its own managed keys on restart.
        let managed_inside_registry = provider_credential
            && managed_keys_in_registry.as_ref().is_some_and(|dir| {
                !crate::platform::paths_equal(&original, dir)
                    && !crate::platform::paths_equal(&target, dir)
                    && crate::platform::path_within_root(&original, dir)
                    && crate::platform::path_within_root(&target, dir)
            });
        if !managed_inside_registry {
            if original != target {
                excluded.push(target);
            }
            excluded.push(original);
        }
    }
    let registry = Arc::new(Registry::open(
        &options.data,
        options.roots,
        excluded,
        options.default_workspace,
    )?);
    let host_settings_dir = match options.provider_data.as_deref() {
        Some(path) => crate::platform::canonicalize_normalized(path)?,
        None => registry.data.clone(),
    };
    let base_config = match options.base_config {
        Some(cfg) => cfg,
        None => crate::config::Config::load_with_env(config.as_deref(), |name| match name {
            "PA_DATA_DIR" | "PA_WORKSPACE_DIR" | "PA_INGRESS_CONFIG_JSON" => None,
            _ => std::env::var_os(name),
        })?,
    };
    let ingress = match options.ingress_startup {
        Some(startup) => HostIngressState {
            webui_port: startup.webui_port,
            owner: crate::ingress_settings::IngressSettings::new(
                host_settings_dir.clone(),
                startup.base,
            ),
            current: startup.current,
            source: startup.source,
            warning: startup.warning,
        },
        None => {
            let owner = crate::ingress_settings::IngressSettings::new(
                host_settings_dir.clone(),
                base_config.ingress.clone(),
            );
            let (effective, source, warning) = owner.startup();
            let current = crate::core::IngressInfo {
                name: effective.name,
                command: effective.command,
                args_count: effective.args.len(),
                cwd: effective.cwd,
                env_allowlist: effective.env_allowlist,
            };
            HostIngressState {
                webui_port: Arc::default(),
                owner,
                current,
                source,
                warning,
            }
        }
    };
    let base_catalog = base_config.effective_catalog()?;
    let mut provider_owner =
        crate::provider_settings::ProviderSettings::new(host_settings_dir.clone(), base_catalog);
    let credential_reservations: Vec<_> = credential_reservations.into_iter().collect();
    provider_owner.pin_workbench_credentials(&credential_reservations, Some(&registry.data))?;
    let (startup_catalog, startup_catalog_source) = provider_owner.startup();
    provider_owner
        .check_workbench_credentials(&startup_catalog)
        .map_err(|error| anyhow::anyhow!(error.message))?;
    let provider_registry = Arc::new(
        crate::providers::registry::ProviderRegistry::new(startup_catalog)
            .map_err(|error| anyhow::anyhow!(error.message))?,
    );
    let provider = HostProviderState {
        owner: provider_owner,
        registry: std::sync::RwLock::new(provider_registry),
        source: std::sync::RwLock::new(startup_catalog_source),
        write_lock: tokio::sync::Mutex::new(()),
        poisoned: AtomicBool::new(false),
    };
    let harness_base = crate::harness_settings::EditableSettings {
        runtime: crate::runtime::RuntimeSettings {
            team_enabled_by_default: false,
            blackboard_enabled_by_default: true,
            ..base_config.runtime.clone()
        },
        prompts: base_config.prompts.clone(),
        tools: base_config.tools.clone(),
    };
    let harness_owner = crate::harness_settings::HarnessSettings::new(
        host_settings_dir.clone(),
        harness_base.clone(),
    );
    let (harness_effective, harness_source, harness_revision, harness_warning) =
        harness_owner.startup();
    let live_tools = harness_effective.tools.clone();
    let discovered_executors = discover_host_executors(&live_tools);
    let harness_read_only = crate::harness_settings::HarnessReadOnly {
        data_dir: host_settings_dir.to_string_lossy().into_owned(),
        workspace_dir: String::new(),
        max_clients: base_config.max_clients,
        ingress_name: ingress.current.name.clone(),
    };
    let harness = HostHarnessState {
        owner: harness_owner,
        base: harness_base,
        live_tools,
        read_only: harness_read_only,
        discovered_executors,
        mutable: std::sync::RwLock::new(HostHarnessMutable {
            revision: harness_revision,
            source: harness_source,
            effective: harness_effective,
            warning: harness_warning,
        }),
        write_lock: tokio::sync::Mutex::new(()),
    };
    let settings = Arc::new(Settings::open(
        registry.clone(),
        options.team_enabled_by_default,
        options.blackboard_enabled_by_default,
        base_config.storage,
        |name| std::env::var_os(name).is_some(),
    ));
    provider.registry().bind_network(&settings.network);
    let mcp_manager = crate::mcp::McpManager::with_network(
        host_settings_dir.clone(),
        base_config.mcp.clone(),
        settings.network.clone(),
    );
    let (listener, socket) = socket::bind(&registry).await?;
    let host = Arc::new(Host {
        clients: Mutex::default(),
        registry,
        settings,
        core,
        config,
        plugin_supervisor: {
            let plugin_registry = Arc::new(crate::plugin_registry::PluginRegistry::new(
                host_settings_dir.clone(),
            ));
            for warning in plugin_registry.ensure_preset_plugins(
                crate::plugin_registry::default_bundled_plugins_dir().as_deref(),
            ) {
                log::warn!("preset plugin bootstrap warning: {warning}");
            }
            // The host handles model discovery even before the first worker starts.
            provider
                .registry()
                .set_provider_plugins(&plugin_registry.enabled_provider_plugins());
            crate::plugin_supervisor::PluginSupervisor::new(plugin_registry)
        },
        mcp_manager,
        host_settings_dir,
        provider,
        harness,
        ingress,
        provider_gen: AtomicU64::new(0),
        harness_gen: AtomicU64::new(0),
        mcp_gen: AtomicU64::new(0),
        global_gen: AtomicU64::new(0),
        proxy_write_lock: tokio::sync::Mutex::new(()),
        credential_reservations,
        remove_env: options.remove_env,
        slots: Mutex::default(),
        operations: Arc::new(Semaphore::new(OPERATION_LIMIT)),
        stop: stop.child_token(),
    });
    // Drop the path first on shutdown, before the registry lock is released.
    let auth_token = socket.auth_token();
    let _socket = socket;
    if ready.send(_socket.path.clone()).is_err() {
        return Ok(());
    }
    host.plugin_supervisor.spawn_autostart();
    host.mcp_manager.spawn_connect_all_enabled();
    let limit = Arc::new(Semaphore::new(CONNECTION_LIMIT));
    let mut clients = JoinSet::new();
    let outcome = loop {
        tokio::select! { biased;
            _ = host.stop.cancelled() => break Ok(()),
            _ = clients.join_next(), if !clients.is_empty() => {},
            stream = listener.accept() => match stream {
                Ok((stream, _)) => {
                    if !socket::is_same_uid(&stream) { continue; }
                    if let Ok(permit) = limit.clone().try_acquire_owned() {
                        let host = host.clone();
                        let auth_token = auth_token.clone();
                        clients.spawn(async move {
                            serve(stream, host, auth_token, permit).await;
                        });
                    }
                },
                Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted) => {},
                Err(error) => break Err(error.into()),
            },
        }
    };
    host.stop.cancel();
    drop(listener);
    while clients.join_next().await.is_some() {}
    host.shut_down().await;
    outcome
}

#[derive(Clone, Copy)]
enum OutputPriority {
    Control,
    Event,
}
#[derive(Clone)]
struct Output {
    control: mpsc::Sender<Vec<u8>>,
    events: mpsc::Sender<Vec<u8>>,
}
impl Output {
    fn new() -> (Self, PriorityReceiver<Vec<u8>>) {
        let (control, control_rx) = mpsc::channel::<Vec<u8>>(CONNECTION_OUTPUT_LIMIT);
        let (events, event_rx) = mpsc::channel::<Vec<u8>>(CONNECTION_OUTPUT_LIMIT);
        (
            Self { control, events },
            PriorityReceiver::new(control_rx, event_rx),
        )
    }
    fn enqueue(&self, closed: &CancellationToken, priority: OutputPriority, frame: Value) -> bool {
        let Some(data) = encode(frame) else {
            closed.cancel();
            return false;
        };
        let sender = match priority {
            OutputPriority::Control => &self.control,
            OutputPriority::Event => &self.events,
        };
        if sender.try_send(data).is_ok() {
            return true;
        }
        closed.cancel();
        false
    }
}
fn encode(frame: Value) -> Option<Vec<u8>> {
    let mut data = crate::workbench_worker::output_line(frame)?.into_bytes();
    data.push(b'\n');
    Some(data)
}

async fn serve(
    stream: socket::Stream,
    host: Arc<Host>,
    auth_token: Option<String>,
    _permit: OwnedSemaphorePermit,
) {
    let peer_pid = socket::peer_pid(&stream);
    let (input, mut writer) = stream.into_split();
    let mut reader = BufReader::new(input);
    let authenticated = tokio::select! {
        biased;
        _ = host.stop.cancelled() => false,
        ok = socket::authenticate_reader(&mut reader, auth_token.as_deref()) => ok,
    };
    if !authenticated {
        return;
    }
    let closed = host.stop.child_token();
    let client = Arc::new(Client::new(closed.clone()));
    host.clients
        .lock()
        .unwrap()
        .insert(client.id, Arc::downgrade(&client));
    let (output, mut frames) = Output::new();
    let writer_closed = closed.clone();
    let writer_task = tokio::spawn(async move {
        loop {
            let next = tokio::select! { biased;
                _ = writer_closed.cancelled() => break,
                next = frames.recv() => next,
            };
            let Some(frame) = next else {
                break;
            };
            let result = tokio::select! { biased;
                _ = writer_closed.cancelled() => break,
                result = tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(&frame)) => result,
            };
            if !matches!(result, Ok(Ok(()))) {
                break;
            }
        }
        writer_closed.cancel();
    });
    let limit = Arc::new(Semaphore::new(PER_CONNECTION_LIMIT));
    let mut requests = JoinSet::new();
    // One reader owns an entire frame; a partial line cannot be cancelled by a
    // completed request. Reap completed tasks between frames instead.
    loop {
        let frame = tokio::select! { biased;
            _ = closed.cancelled() => break,
            frame = read_frame(&mut reader) => frame,
        };
        let Ok(Some(frame)) = frame else {
            break;
        };
        while requests.try_join_next().is_some() {}
        let Ok(value) = strict_json::parse(&frame) else {
            output.enqueue(
                &closed,
                OutputPriority::Control,
                wire::failure(Value::Null, RpcError::new(-32700, "parse error")),
            );
            continue;
        };
        if !valid_request(&value)
            || value.as_object().is_some_and(|o| {
                o.keys()
                    .any(|k| !matches!(k.as_str(), "jsonrpc" | "method" | "id" | "params"))
            })
        {
            output.enqueue(
                &closed,
                OutputPriority::Control,
                scoped_failure(&value, RpcError::new(-32600, "invalid workbench envelope")),
            );
            continue;
        }
        // No requests without acknowledgement: in particular a notification
        // may not mutate the registry or install an untracked subscription.
        let Some(id) = value.get("id").cloned() else {
            continue;
        };
        let (Ok(local), Ok(global)) = (
            limit.clone().try_acquire_owned(),
            host.operations.clone().try_acquire_owned(),
        ) else {
            output.enqueue(&closed, OutputPriority::Control, wire::failure(id, busy()));
            continue;
        };
        let host = host.clone();
        let client = client.clone();
        let output = output.clone();
        requests.spawn(async move {
            let (_local, _global) = (local, global);
            handle(&host, &client, &output, id, value, peer_pid).await;
        });
    }
    // Closing the stream revokes only this logical client. Accepted worker
    // opens must finish their registration handshake, and close on cancellation.
    closed.cancel();
    host.clients.lock().unwrap().remove(&client.id);
    drop(reader);
    let _ = writer_task.await;
    let closing = client.close();
    tokio::join!(closing, async {
        while requests.join_next().await.is_some() {}
    });
}

async fn handle(
    host: &Host,
    client: &Client,
    output: &Output,
    id: Value,
    mut value: Value,
    _peer_pid: Option<u32>,
) {
    let params = value["params"].take();
    let result = match value["method"].as_str() {
        Some("workbench.request") => match parse::<Request>(params) {
            Ok(args) => match args.workspace_id.as_deref().map(uuid).transpose() {
                Ok(scope) => Ok(host.business(client, scope, args.request).await),
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        },
        Some("workbench.subscribe") => match subscribe(host, client, params).await {
            Ok(subscribed) => {
                if output.enqueue(
                    &client.closed,
                    OutputPriority::Control,
                    wire::success(id, json!({})),
                ) && let Some((id, worker, rx)) = subscribed
                {
                    tokio::spawn(send_events(
                        id,
                        worker.bridge.stop.clone(),
                        rx,
                        client.closed.clone(),
                        output.clone(),
                    ));
                }
                return;
            }
            Err(error) => Err(error),
        },
        _ => Err(RpcError::new(-32601, "workbench envelope method not found")),
    };
    let frame = match result {
        Ok(value) => wire::success(id, value),
        Err(error) => wire::failure(id, error),
    };
    output.enqueue(&client.closed, OutputPriority::Control, frame);
}

async fn subscribe(
    host: &Host,
    client: &Client,
    params: Value,
) -> Result<Option<(Uuid, Arc<Worker>, broadcast::Receiver<Value>)>, RpcError> {
    let args: Open = parse(params)?;
    let id = uuid(&args.workspace_id)?;
    let (worker, _) = host.ready_worker(id, false).await?;
    let worker_client = client.connect(worker.clone()).await?;
    let mut subscriptions = client.subscriptions.lock().unwrap();
    if client.closed.is_cancelled() {
        return Err(offline());
    }
    if subscriptions
        .get(&id)
        .is_some_and(|existing| Arc::ptr_eq(existing, &worker))
    {
        return Ok(None);
    }
    let rx = worker_client.events.subscribe();
    subscriptions.insert(id, worker.clone());
    Ok(Some((id, worker, rx)))
}
async fn send_events(
    id: Uuid,
    worker: CancellationToken,
    mut rx: broadcast::Receiver<Value>,
    closed: CancellationToken,
    output: Output,
) {
    loop {
        let event = tokio::select! { biased;
            _ = closed.cancelled() => break,
            _ = worker.cancelled() => break,
            result = rx.recv() => match result {
                Ok(event) => event,
                // Require the client to reconcile after falling behind rather
                // than hiding a gap in workspace-scoped event delivery.
                Err(broadcast::error::RecvError::Lagged(_)) => { closed.cancel(); break; },
                Err(broadcast::error::RecvError::Closed) => break,
            },
        };
        if !output.enqueue(
            &closed,
            OutputPriority::Event,
            wire::notification("workbench.event", json!({"workspace_id":id,"event":event})),
        ) {
            break;
        }
    }
}

fn resolve_install_helper_params(
    registry: &Registry,
    params: Value,
) -> Result<
    (
        Option<Uuid>,
        pa_plugin_protocol::workspace::SshInstallHelperParams,
    ),
    RpcError,
> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct WorkspaceInstallHelper {
        workspace_id: String,
        confirm_install: bool,
        #[serde(default)]
        trust_host_key_sha256: Option<String>,
        #[serde(default)]
        helper_binary_path: Option<String>,
    }
    if params.get("workspace_id").is_some() && params.get("target").is_none() {
        let req: WorkspaceInstallHelper = parse(params)?;
        if !req.confirm_install {
            return Err(RpcError::invalid_params(
                "confirm_install must be true to install or upgrade pa-helper",
            ));
        }
        let id = uuid(&req.workspace_id)?;
        let record = registry.get(id)?;
        if record.lifecycle.is_some_and(|life| life.archived) {
            return Err(RpcError::new(
                wire::CONFLICT,
                "workspace is archived; open and restore it explicitly",
            ));
        }
        let Some(target) = record.ssh else {
            return Err(RpcError::invalid_params(
                "workspace is not an SSH remote workspace",
            ));
        };
        Ok((
            Some(id),
            pa_plugin_protocol::workspace::SshInstallHelperParams {
                target,
                confirm_install: true,
                trust_host_key_sha256: req.trust_host_key_sha256,
                helper_binary_path: req.helper_binary_path,
                auth_secret: None,
            },
        ))
    } else {
        Ok((
            None,
            parse::<pa_plugin_protocol::workspace::SshInstallHelperParams>(params)?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pa_plugin_protocol::workspace::{SshAuthRef, SshTarget};

    fn sample_ssh_target() -> SshTarget {
        SshTarget {
            connection_id: "lanyan@192.168.3.32:22".into(),
            host: "192.168.3.32".into(),
            port: 22,
            username: "lanyan".into(),
            remote_root: "/home/lanyan/github/andren".into(),
            auth: SshAuthRef::KeyFile {
                path: "/home/user/.ssh/id_ed25519".into(),
                passphrase_env: None,
            },
            timeout_ms: None,
        }
    }

    #[test]
    fn resolve_install_helper_params_validates_workspace_id_and_preserves_target_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let root = tmp.path().join("workspaces");
        let local_dir = root.join("local_proj");
        std::fs::create_dir_all(&local_dir).unwrap();

        let reg = Registry::open(&data, vec![root], vec![], None).unwrap();
        let local_rec = reg.add(&local_dir.to_string_lossy()).unwrap();
        let ssh_rec = reg.add_ssh(sample_ssh_target()).unwrap();

        // confirm_install=false must be rejected (ADR-094).
        let err = resolve_install_helper_params(
            &reg,
            json!({ "workspace_id": ssh_rec.id, "confirm_install": false }),
        )
        .unwrap_err();
        assert_eq!(err.code, -32602);

        // Local workspace must be rejected.
        let err = resolve_install_helper_params(
            &reg,
            json!({ "workspace_id": local_rec.id, "confirm_install": true }),
        )
        .unwrap_err();
        assert_eq!(err.code, -32602);

        // Active SSH workspace with confirm_install=true resolves registered target.
        let (wid, parsed) = resolve_install_helper_params(
            &reg,
            json!({
                "workspace_id": ssh_rec.id,
                "confirm_install": true,
                "trust_host_key_sha256": "SHA256:test"
            }),
        )
        .unwrap();
        assert_eq!(wid, Some(ssh_rec.id));
        assert!(parsed.confirm_install);
        assert_eq!(parsed.target.connection_id, "lanyan@192.168.3.32:22");
        assert_eq!(parsed.target.remote_root, "/home/lanyan/github/andren");
        assert_eq!(parsed.trust_host_key_sha256.as_deref(), Some("SHA256:test"));

        // Archived SSH workspace must be rejected with CONFLICT.
        reg.observe(
            ssh_rec.id,
            ssh_rec.id,
            Lifecycle {
                revision: 1,
                archived: true,
            },
        )
        .unwrap();
        let err = resolve_install_helper_params(
            &reg,
            json!({ "workspace_id": ssh_rec.id, "confirm_install": true }),
        )
        .unwrap_err();
        assert_eq!(err.code, wire::CONFLICT);

        // Legacy explicit target payload still parses with target_workspace_id = None.
        let (wid, parsed) = resolve_install_helper_params(
            &reg,
            json!({
                "target": sample_ssh_target(),
                "confirm_install": true
            }),
        )
        .unwrap();
        assert_eq!(wid, None);
        assert!(parsed.confirm_install);
    }
}
