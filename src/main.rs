use anyhow::{Context, Result};
use clap::Parser;
use flexi_logger::{Cleanup, Criterion, Duplicate, FileSpec, Logger, Naming};
use progressive_agent::harness_settings::{
    EditableSettings, HarnessReadOnly, HarnessSettings, HarnessStartup,
};
use progressive_agent::ingress_settings::{IngressSettings, IngressSource};
use progressive_agent::provider_settings::ProviderSettings;
use progressive_agent::workspace_settings::WorkspaceSettings;
use progressive_agent::{
    config::{Config, WorkspaceSocketPath},
    core::Core,
    core::IngressInfo,
    host,
    storage::Storage,
    tools::ToolHost,
    workbench_worker::{Binding as WorkerBinding, Pipes as WorkerPipes},
};
use std::{path::PathBuf, process::ExitCode, sync::Arc};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(
    name = "progressive-agent",
    version = pa_plugin_protocol::APP_VERSION,
    about = "Start the local coding workbench. Run without arguments for the WebUI."
)]
struct Arguments {
    /// Load a TOML configuration (uses config/default.toml when present).
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// Override the Core state/data directory (e.g. ./.progressive-agent).
    #[arg(
        short = 'd',
        long,
        value_name = "DIR",
        conflicts_with_all = [
            "workspace_state",
            "workbench_worker",
            "asset_gc",
            "workspace_relocate",
            "workspace_identities",
            "workspace_rpc",
        ]
    )]
    data_dir: Option<PathBuf>,
    /// Check the startup configuration without starting the service.
    #[arg(long)]
    check_config: bool,
    /// Run multi-workspace Core without starting its GUI/ingress.
    #[arg(long, conflicts_with_all = ["check_config", "workbench_worker", "asset_gc", "workspace_relocate", "workspace_identities", "workspace_rpc"])]
    headless: bool,
    /// Ignore durable ingress-settings.json for this process so a managed shell
    /// keeps control of its loopback ingress bind, port and token contract.
    #[arg(long, conflicts_with_all = ["check_config", "headless", "workbench_worker", "asset_gc", "workspace_relocate", "workspace_identities", "workspace_rpc"])]
    no_ingress_overlay: bool,
    /// Run a standalone, single-workspace Core with a separate managed ingress.
    ///
    /// Its transport follows [ingress].transport (stdio by default; loopback if configured).
    #[arg(long, conflicts_with_all = ["headless", "workspace_state", "workbench_worker", "workspace_rpc", "check_config", "asset_gc", "workspace_relocate", "workspace_identities"])]
    legacy_single_workspace: bool,
    /// Private Core workspace state directory (alternative to the [workspaces] TOML section).
    #[arg(long, value_name = "DIR", requires = "workspace_allow_root", conflicts_with_all = ["workbench_worker", "asset_gc", "workspace_relocate", "workspace_identities", "workspace_rpc"])]
    workspace_state: Option<PathBuf>,
    /// Approved host directory for workspace selection; repeat for more roots.
    #[arg(long, value_name = "DIR", requires = "workspace_state")]
    workspace_allow_root: Vec<PathBuf>,
    /// Send one NDJSON request on stdin to a running local Core workspace socket.
    #[arg(long, value_name = "SOCKET", conflicts_with_all = ["config", "check_config", "workbench_worker", "asset_gc", "workspace_relocate", "workspace_identities"])]
    workspace_rpc: Option<PathBuf>,
    /// Run one fixed-workspace Core on a private stdin/stdout transport.
    #[arg(long, value_name = "DATA_DIR", requires = "worker_workspace", conflicts_with_all = ["check_config", "asset_gc", "workspace_relocate", "workspace_identities"])]
    workbench_worker: Option<PathBuf>,
    #[arg(long, value_name = "CANONICAL_ROOT", requires = "workbench_worker")]
    worker_workspace: Option<PathBuf>,
    /// Core-assigned immutable identity of the fixed worker (private protocol).
    #[arg(long, value_name = "UUID", requires = "workbench_worker")]
    worker_workspace_id: Option<uuid::Uuid>,
    #[arg(long, requires_all = ["workbench_worker", "worker_workspace_id"])]
    worker_default_store: bool,
    #[arg(long, value_name = "PATH", requires = "workbench_worker")]
    worker_protect_path: Vec<PathBuf>,
    #[arg(long, value_name = "PRIVATE_DIR", requires = "workbench_worker")]
    worker_provider_data: Option<PathBuf>,
    #[arg(long, value_name = "PRIVATE_DIR", requires = "workbench_worker")]
    worker_harness_data: Option<PathBuf>,
    #[arg(long, hide = true, requires = "workbench_worker")]
    worker_credential_reservation_preface: bool,
    #[arg(long, hide = true, requires = "workbench_worker")]
    worker_ssh_target_preface: bool,
    #[arg(long, value_name = "PRIVATE_DIR", requires = "workbench_worker")]
    worker_protect: Vec<PathBuf>,
    /// Host-owned workbench settings directory (private worker protocol).
    #[arg(long, value_name = "PRIVATE_DIR", requires_all = ["workbench_worker", "worker_protect"])]
    worker_global_settings_dir: Option<PathBuf>,
    #[arg(long, value_name = "DATA_DIR", conflicts_with_all = ["config", "check_config"])]
    asset_gc: Option<PathBuf>,
    /// Delete unreferenced orphan assets reported by --asset-gc.
    #[arg(long, requires = "asset_gc")]
    asset_gc_apply: bool,
    #[arg(long, value_name = "DATA_DIR", conflicts_with_all = ["config", "check_config", "asset_gc"])]
    workspace_relocate: Option<PathBuf>,
    #[arg(long = "workspace-id", requires_all = ["workspace_relocate", "relocate_path"])]
    relocate_id: Option<uuid::Uuid>,
    #[arg(long = "workspace-root", value_name = "NEW_ROOT", requires_all = ["workspace_relocate", "relocate_id"])]
    relocate_path: Option<PathBuf>,
    #[arg(long, value_name = "PLAN_SHA256", requires_all = ["workspace_relocate", "relocate_id", "relocate_path"])]
    workspace_relocate_apply: Option<String>,
    #[arg(long, value_name = "DATA_DIR", conflicts_with_all = ["config","check_config","asset_gc","workspace_relocate"])]
    workspace_identities: Option<PathBuf>,
    #[arg(
        long,
        value_name = "ROOT",
        requires = "workspace_identities",
        group = "workspace_identity_action"
    )]
    workspace_new_root: Option<PathBuf>,
    #[arg(
        long,
        value_name = "UUID",
        requires = "workspace_identities",
        group = "workspace_identity_action"
    )]
    workspace_select_id: Option<uuid::Uuid>,
    #[arg(long, value_name = "PLAN_SHA256", requires_all = ["workspace_identities","workspace_identity_action"])]
    workspace_identity_apply: Option<String>,
}
#[tokio::main]
async fn main() -> ExitCode {
    match run(Arguments::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("progressive-agent: {error:#}");
            ExitCode::FAILURE
        }
    }
}
async fn run(arguments: Arguments) -> Result<()> {
    if let Some(socket) = &arguments.workspace_rpc {
        return workspace_rpc(socket).await;
    }
    if let Some(data) = arguments.asset_gc {
        return tokio::task::spawn_blocking(move || {
            let report =
                progressive_agent::storage::maintain_assets(&data, arguments.asset_gc_apply)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("offline asset maintenance task failed")?;
    }
    if let Some(data) = arguments.workspace_relocate {
        return tokio::task::spawn_blocking(move || {
            let target = arguments
                .relocate_id
                .zip(arguments.relocate_path.as_deref());
            let report = progressive_agent::storage::relocate_workspace(
                &data,
                target,
                arguments.workspace_relocate_apply.as_deref(),
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("offline workspace relocation task failed")?;
    }
    if let Some(data) = arguments.workspace_identities {
        return tokio::task::spawn_blocking(move || {
            use progressive_agent::storage::{
                WorkspaceIdentityAction, manage_workspace_identities,
            };
            let action = if let Some(path) = arguments.workspace_new_root.as_deref() {
                Some(WorkspaceIdentityAction::New(path))
            } else {
                arguments
                    .workspace_select_id
                    .map(WorkspaceIdentityAction::Select)
            };
            let report = manage_workspace_identities(
                &data,
                action,
                arguments.workspace_identity_apply.as_deref(),
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("offline workspace identity task failed")?;
    }
    // The offline paths returned above, before this point: maintenance/replay
    // verification must never parse configuration or environment overrides.
    // Config::load reads only the allowlisted configuration names; credential
    // values (PA_PROVIDER_API_KEY, PA_DEBUG_UI_TOKEN) are never read, and
    // --check-config below performs no filesystem creation, network access or
    // service startup.
    // With no explicit --config, local command-line launches pick up
    // config/default.toml when it exists in the working directory. Internal
    // workbench workers only load the base config explicitly supplied by their
    // parent host.
    let default_config_path = if arguments.config.is_none() && arguments.workbench_worker.is_none()
    {
        let path = PathBuf::from("config/default.toml");
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => Some(path),
            Ok(_) => None,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                None
            }
            Err(error) => {
                return Err(error).with_context(|| format!("cannot inspect {}", path.display()));
            }
        }
    } else {
        None
    };
    let selected_config_path = arguments
        .config
        .as_deref()
        .or(default_config_path.as_deref());
    let worker_config_path = if arguments.workbench_worker.is_some() {
        selected_config_path
            .map(progressive_agent::platform::canonicalize_normalized)
            .transpose()
            .context("cannot resolve worker base configuration")?
    } else {
        None
    };
    let config_path = worker_config_path.as_deref().or(selected_config_path);
    let worker = if let Some(data) = arguments.workbench_worker.as_deref() {
        let ws = arguments
            .worker_workspace
            .as_deref()
            .expect("worker requires --worker-workspace");
        let binding = if arguments.worker_ssh_target_preface {
            WorkerBinding::new_remote(ws, data, &arguments.worker_protect, config_path)?
        } else {
            WorkerBinding::new(
                ws,
                data,
                &arguments.worker_protect,
                config_path,
                arguments.worker_default_store,
            )?
        };
        Some(
            binding
                .with_provider_data(arguments.worker_provider_data.as_deref())?
                .with_harness_data(arguments.worker_harness_data.as_deref())?,
        )
    } else {
        None
    };
    let (mut config, explicit_workspace, explicit_data_dir) = if let Some(worker) = &worker {
        let mut config = Config::load_with_env(config_path, |name| match name {
            "PA_DATA_DIR" | "PA_WORKSPACE_DIR" | "PA_INGRESS_CONFIG_JSON" => None,
            _ => std::env::var_os(name),
        })?;
        worker.apply(&mut config);
        (config, true, true)
    } else {
        let (mut config, origin) =
            Config::load_tracking_startup(config_path, |name| std::env::var_os(name))?;
        let mut explicit_data_dir = origin.explicit_data_dir;
        if let Some(data_dir) = &arguments.data_dir {
            let resolved = resolve_cli_data_dir(data_dir)?;
            config.data_dir = resolved.clone();
            if let Some(workspaces) = &mut config.workspaces {
                workspaces.data_dir = resolved;
            }
            explicit_data_dir = true;
        }
        (config, origin.explicit_workspace, explicit_data_dir)
    };
    if let Some(data) = &arguments.workspace_state {
        anyhow::ensure!(
            config.workspaces.is_none(),
            "select [workspaces] or CLI workspace settings, not both"
        );
        config.workspaces = Some(progressive_agent::config::WorkspaceServiceConfig {
            data_dir: data.clone(),
            allowed_roots: arguments.workspace_allow_root.clone(),
        });
    }
    // The Linux workspaces socket has a hard AF_UNIX pathname budget, but only
    // modes that bind it pay that budget: a legacy single workspace and a
    // workbench worker never create the socket. `--check-config` cannot be
    // combined with those flags, so it validates the mode it would start.
    let socket_layout = WorkspaceSocketPath::for_startup(
        worker.is_some(),
        arguments.legacy_single_workspace,
        arguments.headless,
        config.workspaces.is_some(),
        cfg!(any(target_os = "linux", windows)),
    );
    #[cfg(any(target_os = "linux", windows))]
    if worker.is_none()
        && config.workspaces.is_none()
        && !explicit_data_dir
        && (config_path.is_some() || !workspace_state_exists(&config.data_dir)?)
    {
        // Keep established legacy local workbenches in CWD when launched with
        // no config file. Otherwise, store account-scoped local state under
        // `~/.progressive-agent` (Windows: `%USERPROFILE%\.progressive-agent`)
        // so unpacked releases, `--legacy-single-workspace`, and config files
        // without an explicit `data_dir` never scatter `.progressive-agent`
        // directories across working or `config/` paths.
        if let Some(user_data) = progressive_agent::platform::default_user_data_dir() {
            config.data_dir = user_data;
        }
    }
    config.validate()?;
    config.validate_workspaces_socket_paths(socket_layout)?;
    if arguments.check_config {
        // Advisory only: a model window below the measured empty-history request
        // envelope is unusable with the default tool set, but the same model
        // can work after tools are removed, so this never fails the check.
        for diagnostic in config.context_window_diagnostics()? {
            eprintln!("progressive-agent: warning: {diagnostic}");
        }
        println!(
            "Core configuration valid; logical client limit={}. Plugin configuration is validated during startup.",
            config.max_clients
        );
        return Ok(());
    }
    if worker.is_none() {
        if arguments.legacy_single_workspace {
            anyhow::ensure!(
                config.workspaces.is_none(),
                "legacy startup cannot use [workspaces]"
            );
        } else if cfg!(any(target_os = "linux", windows))
            || config.workspaces.is_some()
            || arguments.headless
        {
            return run_workspaces(
                &config,
                config_path,
                arguments.headless,
                explicit_workspace,
                arguments.no_ingress_overlay,
            )
            .await;
        } else {
            anyhow::ensure!(
                explicit_workspace
                    || workspace_state_exists(&config.data_dir.join("storage.sqlite3"))?
                    || WorkspaceSettings::new(&config.data_dir, &config.workspace_dir)
                        .startup()
                        .1
                        == progressive_agent::workspace_settings::WorkspaceSource::Settings,
                "the multi-workspace service is available on Linux and Windows only; use --legacy-single-workspace for a standalone Core"
            );
        }
    }
    // Workspace overlay is resolved before Storage binds the path and before
    // ToolHost is built. Saving later never hot-switches this process.
    let (workspace_owner, workspace_warning) = if worker.is_none() {
        let owner = WorkspaceSettings::new(config.data_dir.clone(), config.workspace_dir.clone());
        let (workspace_effective, _, warning) = owner.startup();
        config.workspace_dir = workspace_effective;
        (Some(owner), warning)
    } else {
        (None, None)
    };
    let base_catalog = config.effective_catalog()?;
    if let Some(worker) = &worker {
        worker.recheck()?;
        for path in base_catalog.credential_file_paths() {
            worker.check_credential(path)?;
        }
        worker.pin_data_directory()?;
    }
    let mut worker_pipes = worker
        .as_ref()
        .map(|_| WorkerPipes::from_stdio())
        .transpose()?;
    let credential_reservations = if arguments.worker_credential_reservation_preface {
        worker_pipes
            .as_mut()
            .context("worker credential preface requires private stdin")?
            .read_credential_reservations()
            .await?
    } else {
        Vec::new()
    };
    let worker_ssh_target = if arguments.worker_ssh_target_preface {
        Some(
            worker_pipes
                .as_mut()
                .context("worker ssh target preface requires private stdin")?
                .read_ssh_target()
                .await?,
        )
    } else {
        None
    };
    let data_dir = config.data_dir.clone();
    let workspace = config.workspace_dir.clone();
    let expected_workspace = arguments.worker_workspace_id;
    let storage_settings = config.storage;
    let storage = tokio::task::spawn_blocking(move || match expected_workspace {
        Some(id) => {
            Storage::open_fixed_workspace_with_settings(&data_dir, &workspace, id, storage_settings)
        }
        None => Storage::open_with_settings(&data_dir, &workspace, storage_settings),
    })
    .await
    .context("storage initialization task failed")??;
    let worker_workspace_id = worker
        .as_ref()
        .map(|worker| worker.persistent_workspace_id(&storage))
        .transpose()?;
    let log_dir = config.data_dir.join("logs");
    create_log_directory(&log_dir)?;
    let _logger = Logger::try_with_str(&config.log_level)?
        .log_to_file(
            FileSpec::default()
                .directory(&log_dir)
                .basename("core")
                .suppress_timestamp(),
        )
        .duplicate_to_stderr(Duplicate::All)
        .rotate(
            Criterion::Size(10_000_000),
            Naming::Numbers,
            Cleanup::KeepLogFiles(5),
        )
        .start()?;
    if let Some(warning) = &workspace_warning {
        log::warn!("{warning}; using configured workspace");
    }
    let workspace_display =
        progressive_agent::platform::canonicalize_normalized(&config.workspace_dir)
            .context("canonicalize effective workspace directory")?
            .to_string_lossy()
            .into_owned();
    // Ingress overlay is a startup input. A valid file overrides the TOML/ENV
    // ingress before host::run; save/reset never hot-apply to this process.
    let ingress_startup = if worker.is_none() {
        let owner = IngressSettings::new(config.data_dir.clone(), config.ingress.clone());
        let (ingress_effective, source, warning) = if arguments.no_ingress_overlay {
            (config.ingress.clone(), IngressSource::Config, None)
        } else {
            let loaded = owner.startup();
            if let Some(warning) = &loaded.2 {
                log::warn!("{warning}; using configured ingress settings");
            }
            loaded
        };
        config.ingress = ingress_effective;
        Some((owner, source, warning))
    } else {
        None
    };
    // Harness overlay: TOML/ENV values are the reset baseline; a valid overlay
    // is layered on top. An unusable file is reported with a static code and
    // kept on disk while startup continues with the configured values.
    let harness_base = EditableSettings {
        runtime: progressive_agent::runtime::RuntimeSettings {
            team_enabled_by_default: false,
            blackboard_enabled_by_default: true,
            ..config.runtime.clone()
        },
        prompts: config.prompts.clone(),
        tools: config.tools.clone(),
    };
    let harness_data = worker
        .as_ref()
        .and_then(|binding| binding.harness_data())
        .unwrap_or(&config.data_dir);
    let harness_owner = HarnessSettings::new(harness_data.to_path_buf(), harness_base.clone());
    let (harness_effective, harness_source, harness_revision, harness_warning) =
        harness_owner.startup();
    let harness_read_only = HarnessReadOnly {
        data_dir: harness_data.to_string_lossy().into_owned(),
        workspace_dir: workspace_display.clone(),
        max_clients: config.max_clients,
        ingress_name: ingress_startup
            .as_ref()
            .map_or_else(String::new, |_| config.ingress.name.clone()),
    };
    let core = Core::new_with_session_defaults(
        storage,
        config.max_clients,
        worker.is_none() && config.runtime.team_enabled_by_default,
        worker.is_none() && config.runtime.blackboard_enabled_by_default,
    );
    if let Some(owner) = workspace_owner {
        core.configure_workspace_settings(owner, workspace_display)?;
    }
    if let Some((owner, source, warning)) = ingress_startup {
        core.configure_ingress_settings(
            owner,
            IngressInfo {
                name: config.ingress.name.clone(),
                command: config.ingress.command.clone(),
                args_count: config.ingress.args.len(),
                cwd: config.ingress.cwd.clone(),
                env_allowlist: config.ingress.env_allowlist.clone(),
            },
            source,
            warning,
        )?;
        core.configure_plugin_status(config.ingress.name.clone())?;
        let plugin_registry = std::sync::Arc::new(
            progressive_agent::plugin_registry::PluginRegistry::new(config.data_dir.clone()),
        );
        for warning in plugin_registry.ensure_preset_plugins(
            progressive_agent::plugin_registry::default_bundled_plugins_dir().as_deref(),
        ) {
            log::warn!("preset plugin bootstrap warning: {warning}");
        }
        let plugin_supervisor =
            progressive_agent::plugin_supervisor::PluginSupervisor::new(plugin_registry);
        plugin_supervisor.spawn_autostart();
        core.configure_plugin_supervisor(plugin_supervisor)?;
    }
    core.configure_harness(HarnessStartup {
        owner: harness_owner,
        base: harness_base,
        live_tools: harness_effective.tools.clone(),
        effective_tools: harness_effective.tools.clone(),
        source: harness_source,
        revision: harness_revision,
        warning: harness_warning,
        read_only: harness_read_only,
    })?;
    let mut tool_host = ToolHost::new(&config.workspace_dir, harness_effective.tools.clone())?;
    let mut protected_paths = vec![config.data_dir.clone()];
    if let Some(path) = arguments.config.as_ref() {
        protected_paths.push(path.clone());
    }
    if let Some(worker) = &worker {
        protected_paths.extend(worker.private_paths().map(std::path::Path::to_path_buf));
        protected_paths.extend(
            arguments
                .worker_protect_path
                .iter()
                // The entire DataDir is already protected. Don't pin an
                // individual managed key generation that may be pruned.
                .filter(|path| !path.starts_with(&config.data_dir) && path.exists())
                .cloned(),
        );
    }
    // A durable overlay inside the owned data directory takes precedence over
    // the TOML catalog. An unusable file is reported and ignored instead of
    // stopping startup: the configured catalog stays the safe fallback, and the
    // base catalog is retained so `provider.settings.reset` can restore it.
    let provider_data = worker
        .as_ref()
        .and_then(|binding| binding.provider_data())
        .unwrap_or(&config.data_dir);
    let mcp_manager =
        progressive_agent::mcp::McpManager::new(provider_data.to_path_buf(), config.mcp.clone());
    mcp_manager.spawn_connect_all_enabled();
    core.configure_mcp_manager(std::sync::Arc::clone(&mcp_manager))?;
    let mut provider_settings =
        ProviderSettings::new(provider_data.to_path_buf(), base_catalog.clone());
    let (catalog, source) = provider_settings.startup();
    if let Some(worker) = &worker {
        // The active overlay obeys the same workspace binding as the base TOML.
        for path in catalog.credential_file_paths() {
            worker.check_credential(path)?;
        }
        // Use the supervisor's original reservations, not the files a
        // freshly launched worker happened to load from disk.
        provider_settings.pin_workbench_credentials(
            &credential_reservations,
            arguments.worker_global_settings_dir.as_deref(),
        )?;
        provider_settings.check_workbench_credentials(provider_settings.base())?;
    }
    for path in &protected_paths {
        tool_host.protect(path)?;
    }
    tool_host.reserve_workbench_credentials(&credential_reservations)?;
    tool_host.protect_credentials(provider_settings.base().credential_file_paths())?;
    let mcp_token_files = config.mcp.bearer_token_file_paths();
    tool_host.protect_credentials(mcp_token_files.iter().map(std::path::PathBuf::as_path))?;
    let mut worker_plugin_supervisor: Option<
        std::sync::Arc<progressive_agent::plugin_supervisor::PluginSupervisor>,
    > = None;
    let remote_backend: Option<
        std::sync::Arc<dyn progressive_agent::workspace_backend::WorkspaceBackend>,
    > = if let Some(ssh_target) = worker_ssh_target {
        let plugin_data_dir = worker
            .as_ref()
            .and_then(|binding| binding.provider_data())
            .unwrap_or(&config.data_dir)
            .to_path_buf();
        let plugin_registry = std::sync::Arc::new(
            progressive_agent::plugin_registry::PluginRegistry::new(plugin_data_dir),
        );
        for warning in plugin_registry.ensure_preset_plugins(
            progressive_agent::plugin_registry::default_bundled_plugins_dir().as_deref(),
        ) {
            log::warn!("worker preset plugin bootstrap warning: {warning}");
        }
        let plugin_supervisor =
            progressive_agent::plugin_supervisor::PluginSupervisor::new(plugin_registry);
        core.configure_plugin_supervisor(std::sync::Arc::clone(&plugin_supervisor))?;
        worker_plugin_supervisor = Some(std::sync::Arc::clone(&plugin_supervisor));
        let (plugin_id, mut handshake) = plugin_supervisor
            .ensure_workspace_backend("ssh")
            .await
            .map_err(|err| anyhow::anyhow!("ssh workspace plugin unavailable: {}", err.message))?;
        let open_params = serde_json::json!(pa_plugin_protocol::workspace::SshOpenParams {
            target: ssh_target.clone(),
            trust_host_key_sha256: None,
            helper_binary_path: None,
            auth_secret: progressive_agent::workspace_backend::resolve_ssh_auth_secret(&ssh_target,),
        });
        match plugin_supervisor
            .call_daemon_rpc(
                &plugin_id,
                pa_plugin_protocol::workspace::METHOD_SSH_OPEN,
                open_params,
                std::time::Duration::from_secs(35),
            )
            .await
        {
            Ok(raw) => {
                match serde_json::from_value::<pa_plugin_protocol::workspace::SshOpenResult>(raw) {
                    Ok(opened)
                        if opened.state
                            == pa_plugin_protocol::workspace::RemoteWorkspaceState::Ready =>
                    {
                        handshake.capabilities = opened.capabilities;
                    }
                    Ok(opened) => {
                        log::warn!(
                            "ssh workspace {} opened without ready pa-helper ({:?}); tools will fail closed",
                            ssh_target.connection_id,
                            opened.state
                        );
                        handshake.capabilities.clear();
                    }
                    Err(err) => {
                        log::warn!(
                            "malformed ssh.open reply: {err}; degrading workspace capabilities"
                        );
                        handshake.capabilities.clear();
                    }
                }
            }
            Err(err) => {
                // ADR-094 #2: workspace and sessions still open when helper is absent/unreachable,
                // while all remote tools fail closed with explicit unavailable errors.
                log::warn!(
                    "ssh.open failed for {} ({}): {}; workspace opened with unavailable tools",
                    ssh_target.connection_id,
                    ssh_target.remote_root,
                    err.message
                );
                handshake.capabilities.clear();
            }
        }
        let location = progressive_agent::workspace_backend::WorkspaceLocation::ssh(
            &ssh_target.connection_id,
            &ssh_target.remote_root,
        )
        .map_err(|err| anyhow::anyhow!("invalid ssh workspace location: {err}"))?;
        Some(std::sync::Arc::new(
            progressive_agent::workspace_backend::PluginWorkspaceBackend::new(
                location,
                plugin_id,
                handshake,
                plugin_supervisor,
            )
            .with_ssh_target(ssh_target),
        ))
    } else {
        None
    };
    core.configure_catalog_runtime_with_backend(
        Arc::new(tool_host),
        remote_backend,
        catalog,
        Some(provider_settings),
        source,
        harness_effective.prompts.clone(),
        harness_effective.runtime.clone(),
    )
    .await?;
    core.configure_exports(config.data_dir.clone(), config.exports.clone())
        .await?;
    let cancellation = CancellationToken::new();
    let signal = cancellation.clone();
    let watch_stdin_eof = worker.is_none();
    let signal_task = tokio::spawn(async move {
        let _ = wait_for_signal(watch_stdin_eof).await;
        signal.cancel();
    });
    let result = if let Some(worker) = worker {
        worker
            .serve(
                Arc::clone(&core),
                worker_workspace_id.expect("worker was bound"),
                &config,
                worker_pipes.expect("worker has private stdio"),
                cancellation,
            )
            .await
    } else {
        host::run(&config, Arc::clone(&core), cancellation).await
    };
    if let Some(supervisor) = worker_plugin_supervisor {
        supervisor.shutdown().await;
    }
    core.shutdown();
    core.drain_runtime(
        std::time::Duration::from_millis(config.ingress.shutdown_timeout_ms)
            .saturating_add(std::time::Duration::from_secs(5)),
    )
    .await;
    mcp_manager.shutdown().await;
    signal_task.abort();
    result
}
fn workspace_state_exists(path: &std::path::Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("cannot inspect existing workspace state"),
    }
}

#[cfg(any(target_os = "linux", windows))]
fn standalone_workspace_binding(
    data: PathBuf,
    root: PathBuf,
    has_database: bool,
    explicit_workspace: bool,
    storage_settings: progressive_agent::storage::StorageSettings,
) -> Result<progressive_agent::workspaces::DefaultWorkspace> {
    let (root, saved_id) = if has_database {
        let (root, id) = Storage::existing_default_workspace(&data, &root, !explicit_workspace)
            .context("cannot read the existing standalone workspace binding; keep its root or choose separate Core data")?;
        (root, Some(id))
    } else {
        let root = progressive_agent::platform::canonicalize_normalized(&root)
            .context("cannot resolve default workspace")?;
        (root, None)
    };
    anyhow::ensure!(
        root.is_dir() && root.parent().is_some(),
        "default workspace must be an existing non-root directory"
    );
    let id = match saved_id {
        Some(id) => id,
        None => Storage::open_default_workspace_with_settings(&data, &root, storage_settings)?
            .selected_workspace_id(),
    };
    Ok(progressive_agent::workspaces::DefaultWorkspace {
        root,
        data: progressive_agent::platform::canonicalize_normalized(&data)?,
        id,
    })
}

fn resolve_cli_data_dir(path: &std::path::Path) -> Result<PathBuf> {
    use std::path::Component;

    anyhow::ensure!(!path.as_os_str().is_empty(), "--data-dir must not be empty");
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("cannot resolve relative --data-dir against current working directory")?
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

#[cfg(any(target_os = "linux", windows))]
fn normalize_dir_path(path: &std::path::Path) -> PathBuf {
    use std::path::Component;

    if let Ok(resolved) = progressive_agent::platform::canonicalize_normalized(path) {
        return resolved;
    }
    if let (Some(parent), Some(leaf)) = (path.parent(), path.file_name()) {
        let parent = if parent.as_os_str().is_empty() {
            std::path::Path::new(".")
        } else {
            parent
        };
        if let Ok(resolved_parent) = progressive_agent::platform::canonicalize_normalized(parent) {
            return resolved_parent.join(leaf);
        }
    }
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut normalized = PathBuf::new();
    for component in abs.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    for ancestor in normalized.ancestors() {
        if let Ok(resolved) = progressive_agent::platform::canonicalize_normalized(ancestor) {
            return match normalized.strip_prefix(ancestor) {
                Ok(suffix) if !suffix.as_os_str().is_empty() => resolved.join(suffix),
                _ => resolved,
            };
        }
    }
    normalized
}

#[cfg(windows)]
fn windows_default_picker_roots(home: Option<PathBuf>, extra: Option<PathBuf>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(h) = home {
        roots.push(h);
    }
    if let Some(e) = extra
        && roots.iter().all(|existing| {
            !progressive_agent::platform::path_within_root(&e, existing)
                && !progressive_agent::platform::path_within_root(existing, &e)
        })
    {
        roots.push(e);
    }
    for letter in b'C'..=b'Z' {
        if !progressive_agent::platform::is_fixed_local_drive(letter) {
            continue;
        }
        let candidate = PathBuf::from(format!("{}:\\", letter as char));
        if roots.iter().any(|existing| {
            progressive_agent::platform::path_within_root(&candidate, existing)
                || progressive_agent::platform::path_within_root(existing, &candidate)
        }) {
            continue;
        }
        if std::fs::read_dir(&candidate).is_ok()
            && let Ok(real) = progressive_agent::platform::canonicalize_normalized(&candidate)
            && real.is_dir()
        {
            roots.push(real);
        }
    }
    roots
}

#[cfg(any(target_os = "linux", windows))]
async fn run_workspaces(
    config: &Config,
    config_path: Option<&std::path::Path>,
    headless: bool,
    explicit_workspace: bool,
    ignore_ingress_overlay: bool,
) -> Result<()> {
    use progressive_agent::workspaces::{HostIngressStartup, Options, run};
    use tokio::sync::oneshot;

    let stop = CancellationToken::new();
    let signal_stop = stop.clone();
    let signal = tokio::spawn(async move {
        let _ = wait_for_signal(true).await;
        signal_stop.cancel();
    });
    let cwd = std::env::current_dir()?;
    let core = std::env::current_exe()?;
    let (data, roots, default_workspace, host_settings_dir, provider_data) = if let Some(settings) =
        &config.workspaces
    {
        (
            settings.data_dir.clone(),
            settings.allowed_roots.clone(),
            None,
            cwd.join(&settings.data_dir),
            None,
        )
    } else {
        // Use the account of the Core service, not the launch directory or a
        // browser-supplied path. Resolving a picker root does not register it.
        #[cfg(target_os = "linux")]
        let home = {
            use nix::unistd::{User, geteuid};
            User::from_uid(geteuid())
                .ok()
                .flatten()
                .map(|user| user.dir)
                .filter(|dir| dir.is_absolute())
                .and_then(|dir| dir.canonicalize().ok())
                .filter(|dir| dir.is_dir() && dir.parent().is_some())
        };
        #[cfg(windows)]
        let home = progressive_agent::platform::user_home_dir()
            .filter(|dir| dir.is_absolute())
            .and_then(|dir| progressive_agent::platform::canonicalize_normalized(&dir).ok())
            .filter(|dir| dir.is_dir() && dir.parent().is_some());

        let owner = WorkspaceSettings::new(&config.data_dir, &config.workspace_dir);
        let (root, source, warning) = owner.startup();
        if let Some(warning) = warning {
            eprintln!("progressive-agent: {warning}");
        }
        let explicit_workspace = explicit_workspace
            || source == progressive_agent::workspace_settings::WorkspaceSource::Settings;
        let has_database = workspace_state_exists(&config.data_dir.join("storage.sqlite3"))?;
        if !has_database && !explicit_workspace {
            anyhow::ensure!(
                !workspace_state_exists(&config.data_dir.join("instance.lock"))?,
                "standalone workspace state is incomplete; use a separate Core data directory"
            );
            // Keep the registry and shared host settings in their original
            // locations, without creating a standalone database or identity.
            let parent = progressive_agent::workspaces::prepare_state_parent(&config.data_dir)?;
            #[cfg(target_os = "linux")]
            let roots = home.into_iter().collect();
            #[cfg(windows)]
            let roots = windows_default_picker_roots(home, None);
            (
                parent.join("workspaces"),
                roots,
                None,
                parent.clone(),
                Some(parent),
            )
        } else {
            let configured_data = config.data_dir.clone();
            let storage_settings = config.storage;
            let workspace = tokio::task::spawn_blocking(move || {
                standalone_workspace_binding(
                    configured_data,
                    root,
                    has_database,
                    explicit_workspace,
                    storage_settings,
                )
            })
            .await
            .context("default workspace lookup task failed")??;
            let prior_root = workspace
                .root
                .parent()
                .filter(|p| p.parent().is_some())
                .unwrap_or(&workspace.root);
            #[cfg(target_os = "linux")]
            let roots = match home {
                Some(home) if !prior_root.starts_with(&home) && !home.starts_with(prior_root) => {
                    // Preserve access to already registered siblings of external projects.
                    vec![home, prior_root.to_owned()]
                }
                Some(home) => vec![home],
                None => vec![prior_root.to_owned()],
            };
            #[cfg(windows)]
            let roots = windows_default_picker_roots(home, Some(prior_root.to_owned()));
            let host_settings_dir = workspace.data.clone();
            (
                workspace.data.join("workspaces"),
                roots,
                Some(workspace),
                host_settings_dir.clone(),
                Some(host_settings_dir),
            )
        }
    };
    // Load durable ingress overlay from host_settings_dir BEFORE starting
    // workspace ingress so saved ingress-settings.json takes effect on restart,
    // unless a managed shell explicitly pins startup ingress via CLI.
    let (ingress_effective, ingress_source, ingress_warning) = if ignore_ingress_overlay {
        (config.ingress.clone(), IngressSource::Config, None)
    } else {
        let ingress_owner = IngressSettings::new(host_settings_dir.clone(), config.ingress.clone());
        let loaded = ingress_owner.startup();
        if let Some(warning) = &loaded.2 {
            eprintln!("progressive-agent: {warning}; using configured ingress settings");
        }
        loaded
    };
    let ingress_startup = HostIngressStartup {
        base: config.ingress.clone(),
        current: IngressInfo {
            name: ingress_effective.name.clone(),
            command: ingress_effective.command.clone(),
            args_count: ingress_effective.args.len(),
            cwd: ingress_effective.cwd.clone(),
            env_allowlist: ingress_effective.env_allowlist.clone(),
        },
        source: ingress_source,
        warning: ingress_warning,
    };
    let mut ingress_config = config.clone();
    ingress_config.ingress = ingress_effective;
    // Managed browser credential storage must not use an existing standalone
    // data directory. This path is never opened by a worker as its store.
    ingress_config.data_dir = data.clone();

    let configured_data = cwd.join(&config.data_dir);
    let mut protected_paths = if config.workspaces.is_some()
        && normalize_dir_path(&configured_data) == normalize_dir_path(&host_settings_dir)
    {
        Vec::new()
    } else {
        vec![configured_data]
    };
    let base_catalog = config.effective_catalog()?;
    let mut provider_credential_paths: Vec<_> = base_catalog
        .credential_file_paths()
        .map(std::path::Path::to_path_buf)
        .collect();
    // Both implicit and explicit `[workspaces]` modes share host_settings_dir.
    let (catalog, _) = ProviderSettings::new(host_settings_dir.clone(), base_catalog).startup();
    provider_credential_paths.extend(
        catalog
            .credential_file_paths()
            .map(std::path::Path::to_path_buf),
    );
    // Only pass environment names, not credential values. Non-GUI clients
    // authenticate as the local service owner and use no browser secret.
    let mut remove_env = vec![
        "PA_DEBUG_UI_TOKEN".to_owned(),
        "PA_CORE_WORKSPACE_SOCKET".to_owned(),
    ];
    if let Some(name) = ingress_config
        .ingress
        .config
        .get("token_env")
        .and_then(serde_json::Value::as_str)
        && !remove_env.iter().any(|item| item == name)
    {
        remove_env.push(name.to_owned());
    }
    if let Ok(program) = host::executable(&ingress_config) {
        protected_paths.push(
            ingress_config
                .ingress
                .cwd
                .as_deref()
                .unwrap_or(&cwd)
                .join(program),
        );
    }
    let (tx, rx) = oneshot::channel();
    let mut service = tokio::spawn(run(
        Options {
            core,
            config: config_path.map(|path| cwd.join(path)),
            data,
            roots,
            provider_data,
            provider_credential_paths,
            default_workspace,
            team_enabled_by_default: config.runtime.team_enabled_by_default,
            blackboard_enabled_by_default: config.runtime.blackboard_enabled_by_default,
            protected_paths,
            remove_env,
            base_config: Some(config.clone()),
            ingress_startup: Some(ingress_startup),
        },
        stop.clone(),
        tx,
    ));
    let result = match rx.await {
        Ok(socket) => {
            eprintln!(
                "progressive-agent: Core workspaces ready at {}",
                socket.display()
            );
            let ingress = (!headless).then(|| {
                let stop = stop.clone();
                tokio::spawn(async move {
                    host::run_workspace_ingress(&ingress_config, &socket, stop).await
                })
            });
            let result = (&mut service)
                .await
                .context("Core workspace service task failed");
            stop.cancel();
            if let Some(task) = ingress {
                let _ = task.await;
            }
            result.and_then(|result| result)
        }
        Err(_) => match (&mut service)
            .await
            .context("Core workspace service task failed")
        {
            Ok(Ok(())) if stop.is_cancelled() => Ok(()),
            Ok(Ok(())) => Err(anyhow::anyhow!(
                "Core workspace service stopped before readiness"
            )),
            Ok(Err(error)) | Err(error) => Err(error),
        },
    };
    signal.abort();
    result
}

#[cfg(any(target_os = "linux", windows))]
async fn workspace_rpc(path: &std::path::Path) -> Result<()> {
    use futures_util::{SinkExt, StreamExt};
    use pa_plugin_protocol as wire;
    use std::io::Read as _;
    use tokio_util::codec::{Framed, LinesCodec};

    let input = tokio::task::spawn_blocking(|| -> Result<String> {
        let mut input = String::new();
        std::io::stdin()
            .take(wire::MAX_FRAME_BYTES as u64 + 2)
            .read_to_string(&mut input)?;
        let line = input.trim_end_matches(['\n', '\r']);
        anyhow::ensure!(
            !line.is_empty() && line.len() <= wire::MAX_FRAME_BYTES && !line.contains(['\n', '\r']),
            "provide exactly one bounded NDJSON request on stdin"
        );
        Ok(line.to_owned())
    })
    .await??;

    #[cfg(target_os = "linux")]
    {
        use std::{
            os::unix::fs::{FileTypeExt, MetadataExt},
            path::Path,
        };
        use tokio::net::UnixStream;

        fn endpoint_id(path: &Path, uid: u32) -> Result<[(u64, u64); 2]> {
            let dir =
                std::fs::symlink_metadata(path.parent().context("Core socket has no parent")?)?;
            let socket = std::fs::symlink_metadata(path)?;
            anyhow::ensure!(
                dir.is_dir()
                    && dir.uid() == uid
                    && dir.mode() & 0o777 == 0o700
                    && socket.file_type().is_socket()
                    && socket.uid() == uid
                    && socket.mode() & 0o777 == 0o600,
                "Core workspace socket must be owned by the local user in a private directory"
            );
            Ok([(dir.dev(), dir.ino()), (socket.dev(), socket.ino())])
        }
        tokio::time::timeout(std::time::Duration::from_secs(180), async {
            let uid = nix::unistd::geteuid().as_raw();
            let identity = endpoint_id(path, uid)?;
            let stream = UnixStream::connect(path)
                .await
                .context("cannot connect to local Core workspaces")?;
            anyhow::ensure!(
                stream.peer_cred()?.uid() == uid && endpoint_id(path, uid)? == identity,
                "Core workspace socket identity changed while connecting"
            );
            let mut transport = Framed::new(
                stream,
                LinesCodec::new_with_max_length(wire::MAX_FRAME_BYTES),
            );
            transport.send(input).await?;
            let reply = transport
                .next()
                .await
                .context("Core disconnected before replying")??;
            println!("{reply}");
            Ok(())
        })
        .await
        .context("Core workspace RPC timed out")?
    }

    #[cfg(windows)]
    {
        use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
        use tokio::net::TcpStream;

        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Descriptor {
            version: u32,
            port: u16,
            token: String,
        }

        use std::io::Read;

        let parent = path.parent().context("Core socket has no parent")?;
        progressive_agent::platform::verify_private_path_security(parent, true)
            .context("Core workspace directory permissions are not private")?;
        let file = progressive_agent::platform::open_no_follow_read(path)?;
        let meta = file.metadata()?;
        anyhow::ensure!(
            meta.is_file()
                && !progressive_agent::platform::is_reparse_point(&meta)
                && meta.len() <= 2048
                && progressive_agent::platform::file_hard_link_count(&file)? == 1,
            "Core workspace endpoint descriptor is invalid"
        );
        progressive_agent::platform::verify_private_handle_security(&file, false)
            .context("Core workspace endpoint descriptor permissions are not private")?;
        let mut bytes = Vec::new();
        file.take(2049).read_to_end(&mut bytes)?;
        anyhow::ensure!(
            bytes.len() <= 2048,
            "Core workspace endpoint descriptor is invalid"
        );
        let desc: Descriptor = serde_json::from_slice(&bytes)
            .context("malformed Core workspace endpoint descriptor")?;
        anyhow::ensure!(
            desc.version == 1 && desc.port != 0 && desc.token.len() >= 32,
            "invalid Core workspace endpoint descriptor"
        );

        tokio::time::timeout(std::time::Duration::from_secs(180), async {
            let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, desc.port));
            let stream = TcpStream::connect(addr)
                .await
                .context("cannot connect to local Core workspaces")?;
            let mut transport = Framed::new(
                stream,
                LinesCodec::new_with_max_length(wire::MAX_FRAME_BYTES),
            );
            let auth = serde_json::json!({"pa_workspace_auth": desc.token}).to_string();
            transport.send(auth).await?;
            transport.send(input).await?;
            let reply = transport
                .next()
                .await
                .context("Core disconnected before replying")??;
            println!("{reply}");
            Ok(())
        })
        .await
        .context("Core workspace RPC timed out")?
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
async fn workspace_rpc(_path: &std::path::Path) -> Result<()> {
    anyhow::bail!("Core multi-workspace service is available on Linux and Windows only")
}

#[cfg(not(any(target_os = "linux", windows)))]
async fn run_workspaces(
    _config: &Config,
    _config_path: Option<&std::path::Path>,
    _headless: bool,
    _explicit_workspace: bool,
    _ignore_ingress_overlay: bool,
) -> Result<()> {
    anyhow::bail!("Core multi-workspace service is available on Linux and Windows only")
}

fn create_log_directory(path: &std::path::Path) -> Result<()> {
    if path.exists() {
        let meta = std::fs::symlink_metadata(path)?;
        anyhow::ensure!(
            meta.is_dir() && !meta.file_type().is_symlink(),
            "log directory must be a real directory"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            anyhow::ensure!(
                meta.permissions().mode() & 0o077 == 0,
                "log directory must be private (0700)"
            );
        }
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    Ok(())
}
async fn wait_for_signal(watch_stdin_eof: bool) -> Result<()> {
    #[cfg(not(windows))]
    let _ = watch_stdin_eof;
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { result=tokio::signal::ctrl_c()=>result?, _=terminate.recv()=>{} }
    }
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_logoff, ctrl_shutdown};
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType, ReadFile};
        use windows_sys::Win32::System::Console::{GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE};
        use windows_sys::Win32::System::Pipes::PeekNamedPipe;

        let mut ctrl_break = ctrl_break()?;
        let mut ctrl_close = ctrl_close()?;
        let mut ctrl_logoff = ctrl_logoff()?;
        let mut ctrl_shutdown = ctrl_shutdown()?;
        let stdin_eof = if watch_stdin_eof
            && std::env::var_os("PA_SHUTDOWN_ON_STDIN_EOF").is_some_and(|v| v == "1")
        {
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            // Use non-blocking `PeekNamedPipe` on pipe stdin instead of a blocking
            // synchronous `ReadFile` / `std::io::stdin().lock()`: in Windows `npfs.sys`,
            // a pending synchronous `ReadFile` on an anonymous pipe handle blocks
            // `GetFileInformationByHandleEx(FileNameInfo)` (used by Rust's `IsTerminal`)
            // on the same handle until the read completes, which deadlocks WebUI
            // ingress startup while Desktop holds the shutdown pipe open.
            let _ = std::thread::Builder::new()
                .name("pa-stdin-eof".into())
                .spawn(move || {
                    // SAFETY: `GetStdHandle` takes a constant standard handle selector.
                    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
                    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                        let _ = tx.send(());
                        return;
                    }
                    // SAFETY: `handle` is a valid non-null standard input handle.
                    let file_type = unsafe { GetFileType(handle) };
                    if file_type == FILE_TYPE_PIPE {
                        let mut buf = [0u8; 64];
                        while !tx.is_closed() {
                            let mut avail: u32 = 0;
                            // SAFETY: `handle` is a pipe handle and `avail` is a valid out pointer.
                            let ok = unsafe {
                                PeekNamedPipe(
                                    handle,
                                    std::ptr::null_mut(),
                                    0,
                                    std::ptr::null_mut(),
                                    &mut avail,
                                    std::ptr::null_mut(),
                                )
                            };
                            if ok == 0 {
                                break;
                            }
                            if avail > 0 {
                                let to_read = avail.min(buf.len() as u32);
                                let mut read: u32 = 0;
                                // SAFETY: `buf` has capacity `to_read` bytes and `avail > 0`
                                // ensures bytes are already buffered in the pipe.
                                let read_ok = unsafe {
                                    ReadFile(
                                        handle,
                                        buf.as_mut_ptr(),
                                        to_read,
                                        &mut read,
                                        std::ptr::null_mut(),
                                    )
                                };
                                if read_ok == 0 || read == 0 {
                                    break;
                                }
                                continue;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                    } else {
                        let mut mode: u32 = 0;
                        // SAFETY: `GetConsoleMode` queries whether `handle` is a console.
                        if unsafe { GetConsoleMode(handle, &mut mode) } != 0 {
                            // Never treat an interactive console as EOF.
                            return;
                        }
                    }
                    let _ = tx.send(());
                });
            Some(rx)
        } else {
            None
        };
        let wait_stdin_eof = async {
            if let Some(rx) = stdin_eof {
                if rx.await.is_err() {
                    std::future::pending::<()>().await;
                }
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = ctrl_break.recv() => {}
            _ = ctrl_close.recv() => {}
            _ = ctrl_logoff.recv() => {}
            _ = ctrl_shutdown.recv() => {}
            _ = wait_stdin_eof => {}
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        tokio::signal::ctrl_c().await?;
    }
    Ok(())
}

#[cfg(test)]
mod cli_tests {
    use super::{Arguments, resolve_cli_data_dir};
    use clap::Parser;
    use std::path::{Path, PathBuf};

    #[test]
    fn cli_parses_config_and_data_dir() {
        let parsed = Arguments::try_parse_from([
            "progressive-agent",
            "-c",
            "config/local.toml",
            "--data-dir",
            "./.progressive-agent",
        ])
        .unwrap();
        assert_eq!(parsed.config, Some(PathBuf::from("config/local.toml")));
        assert_eq!(parsed.data_dir, Some(PathBuf::from("./.progressive-agent")));

        let short =
            Arguments::try_parse_from(["progressive-agent", "-d", "/tmp/pa-state"]).unwrap();
        assert_eq!(short.data_dir, Some(PathBuf::from("/tmp/pa-state")));
    }

    #[test]
    fn cli_rejects_data_dir_with_workspace_state() {
        let err = Arguments::try_parse_from([
            "progressive-agent",
            "--data-dir",
            "/tmp/pa-state",
            "--workspace-state",
            "/tmp/ws-state",
            "--workspace-allow-root",
            "/tmp",
        ]);
        assert!(err.is_err());
    }

    #[test]
    fn resolve_cli_data_dir_anchors_and_normalizes_paths() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            resolve_cli_data_dir(Path::new("./.progressive-agent")).unwrap(),
            cwd.join(".progressive-agent")
        );
        #[cfg(unix)]
        assert_eq!(
            resolve_cli_data_dir(Path::new("/tmp/a/../b/.progressive-agent")).unwrap(),
            PathBuf::from("/tmp/b/.progressive-agent")
        );
        #[cfg(windows)]
        assert_eq!(
            resolve_cli_data_dir(Path::new(r"C:\tmp\a\..\b\.progressive-agent")).unwrap(),
            PathBuf::from(r"C:\tmp\b\.progressive-agent")
        );
        assert!(resolve_cli_data_dir(Path::new("")).is_err());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::normalize_dir_path;

    #[test]
    fn normalize_dir_path_matches_relative_dot_parent_and_symlink_forms() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let sub = root.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();

        let expected = root.join("state");
        assert_eq!(normalize_dir_path(&root.join("./state")), expected);
        assert_eq!(normalize_dir_path(&root.join("state")), expected);
        assert_eq!(normalize_dir_path(&sub.join("../state")), expected);
        assert_eq!(normalize_dir_path(&alias.join("state")), expected);
        assert_ne!(normalize_dir_path(&root.join("other-state")), expected);

        std::fs::create_dir(&expected).unwrap();
        assert_eq!(normalize_dir_path(&root.join("./state")), expected);
        assert_eq!(normalize_dir_path(&alias.join("state")), expected);
    }
}
