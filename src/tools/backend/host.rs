//! ToolHost public entry points: construction, tool schemas, plan preparation and outcome execution.
use super::*;
use crate::tools::backend::process::CommandExecutionOptions;

struct ExecutionAdmission {
    start: StartFn,
    before_read: Option<StartFn>,
}

impl From<StartFn> for ExecutionAdmission {
    fn from(start: StartFn) -> Self {
        Self {
            start,
            before_read: None,
        }
    }
}

fn check_read_preflight(
    check: Option<StartFn>,
    cancel: &CancellationToken,
    not_after: Option<std::time::Instant>,
) -> Result<(), ToolError> {
    if let Some(check) = check {
        check_start(cancel, not_after)?;
        check()?;
        check_start(cancel, not_after)?;
    }
    Ok(())
}

fn command_summary(name: &str, scripts: &[Script], mode: Option<PermissionMode>) -> String {
    let action = if name == "job.start" {
        "Start background job with"
    } else {
        "Execute"
    };
    let isolated = scripts
        .iter()
        .filter(|script| script.sandbox_scope.is_some())
        .count();
    let mounted = scripts
        .iter()
        .filter(|script| {
            script
                .sandbox_scope
                .is_some_and(workspace_sandbox::Scope::whole_workspace_writable)
        })
        .count();
    let boundaries = scripts
        .iter()
        .map(Script::execution_boundary)
        .collect::<Vec<_>>()
        .join(", ");
    let mut summary = format!(
        "{action} {} registered command(s); {isolated} OS-isolated ({mounted} with writable project mount); execution boundary in script order: {boundaries}",
        scripts.len(),
    );
    if scripts.iter().any(|script| {
        script
            .sandbox_scope
            .is_some_and(workspace_sandbox::Scope::directory_only)
    }) {
        summary.push_str(". Some commands are limited to the working directory; the project root and its other paths are not mounted");
    }
    if scripts
        .iter()
        .any(|script| script.sandbox_scope == Some(workspace_sandbox::Scope::ReadOnlyView))
    {
        summary.push_str(". Bash uses a filtered, read-only project view, private temporary space, and no network");
    }
    if isolated != scripts.len() {
        summary.push_str(". Host commands run with the service account's host filesystem and network permissions (no OS sandbox)");
        if mode == Some(PermissionMode::DangerFullAccess) {
            summary.push_str(" under danger-full-access");
        } else {
            summary.push_str(" and require human approval");
        }
    }
    if mode == Some(PermissionMode::ReadOnly)
        && scripts.iter().any(|script| {
            script
                .sandbox_scope
                .is_some_and(workspace_sandbox::Scope::permits_workspace_writes)
        })
    {
        summary.push_str(". Workspace writes in this read-only session require one-time human approval; the Bubblewrap boundary remains in effect");
    }
    summary
}

impl ToolHost {
    pub(crate) fn ssh_definitions(&self, execute: bool, write: bool) -> Vec<Value> {
        if self.inner.root_scope.is_some() {
            return Vec::new();
        }
        let mut definitions: Vec<Value> = ["ssh.read", "ssh.list"].into_iter().map(|name| json!({"type":"function","function":{
            "name":name,"description":if name == "ssh.read" {"Read a complete UTF-8 ordinary file (up to 64KiB) using an explicitly granted SSH account. The account may read any path its server permissions allow."} else {"List at most 256 immediate directory entries using an explicitly granted SSH account; truncation is explicit. Account scope is not a client directory sandbox."},
            "parameters":{"type":"object","additionalProperties":false,"required":["connection_id","path"],"properties":{
                "connection_id":{"type":"string","minLength":1,"maxLength":64},
                "path":{"type":"string","minLength":1,"maxLength":4096,"description":"Explicit canonical-form absolute POSIX path; no expansion, recursion, or relative components."}
            }}}})).collect();
        if write {
            definitions.push(json!({"type":"function","function":{"name":"ssh.write",
                "description":"Write UTF-8 content (up to 64KiB) to one explicit absolute POSIX path using an explicitly granted SSH account. Existing regular files are replaced only after the complete content is written; create_new refuses an existing name. Directories and symlinks are refused. Account scope is not a client directory sandbox.",
                "parameters":{"type":"object","additionalProperties":false,"required":["connection_id","path","content"],"properties":{
                    "connection_id":{"type":"string","minLength":1,"maxLength":64},
                    "path":{"type":"string","minLength":1,"maxLength":4096,"description":"Explicit canonical-form absolute POSIX path; no expansion, recursion, or relative components."},
                    "content":{"type":"string","maxLength":65536,"description":"Exact UTF-8 text to write; NUL bytes are refused."},
                    "create_new":{"type":"boolean","description":"Refuse to replace an existing name instead of atomically replacing it."}
                }}}}));
        }
        if execute {
            definitions.push(json!({"type":"function","function":{"name":"ssh.exec",
                "description":"Run one explicit non-interactive command through an explicitly granted SSH account. No TTY and no stdin are provided; stdout is capped at 48KiB and stderr at 8KiB with explicit truncation. Non-zero exit is a completed result, not a transport failure.",
                "parameters":{"type":"object","additionalProperties":false,"required":["connection_id","command"],"properties":{
                    "connection_id":{"type":"string","minLength":1,"maxLength":64},
                    "command":{"type":"string","minLength":1,"maxLength":16384,"description":"One shell command line passed verbatim to the remote login shell; local shell expansion never occurs."}
                }}}}));
        }
        definitions
    }

    pub(crate) fn prepare_ssh_readonly(
        &self,
        call_id: Uuid,
        name: &str,
        arguments: Value,
        source: crate::remote_ssh::RemoteSshSource,
        connection: Arc<crate::remote_ssh::ResolvedConnection>,
    ) -> Result<PreparedTool, ToolError> {
        if self.inner.root_scope.is_some() {
            return Err(err("ssh_main_workspace_required"));
        }
        let plan = Plan::SshReadOnly(ssh_readonly::SshReadOnlyPlan::prepare(
            name, &arguments, source, connection,
        )?);
        Ok(self.seal_prepared(
            call_id,
            name,
            arguments,
            plan,
            "Read using the explicitly granted remote SSH account".into(),
        ))
    }

    pub(crate) async fn execute_ssh_readonly(
        &self,
        prepared: PreparedTool,
        execution: SshReadOnlyExecution,
    ) -> ToolOutcome {
        if self.inner.root_scope.is_some() {
            return failure(err("ssh_main_workspace_required"), "none");
        }
        if !self.matches_prepared(&prepared) {
            return failure(err("prepared_plan_changed"), "none");
        }
        let Plan::SshReadOnly(plan) = prepared.plan else {
            return failure(err("prepared_plan_changed"), "none");
        };
        self.inner
            .clone()
            .execute_ssh(super::ssh_readonly::SftpPlan::ReadOnly(plan), execution)
            .await
    }

    pub(crate) fn prepare_ssh_exec(
        &self,
        call_id: Uuid,
        name: &str,
        arguments: Value,
        source: crate::remote_ssh::RemoteSshSource,
        connection: Arc<crate::remote_ssh::ResolvedConnection>,
    ) -> Result<PreparedTool, ToolError> {
        if self.inner.root_scope.is_some() {
            return Err(err("ssh_main_workspace_required"));
        }
        let plan = Plan::SshExec(ssh_readonly::SshExecPlan::prepare(
            name, &arguments, source, connection,
        )?);
        Ok(self.seal_prepared(
            call_id,
            name,
            arguments,
            plan,
            "Execute one command using the explicitly granted remote SSH account".into(),
        ))
    }

    pub(crate) async fn execute_ssh_exec(
        &self,
        prepared: PreparedTool,
        execution: SshReadOnlyExecution,
    ) -> ToolOutcome {
        if self.inner.root_scope.is_some() {
            return failure(err("ssh_main_workspace_required"), "none");
        }
        if !self.matches_prepared(&prepared) {
            return failure(err("prepared_plan_changed"), "none");
        }
        let Plan::SshExec(plan) = prepared.plan else {
            return failure(err("prepared_plan_changed"), "none");
        };
        self.inner.clone().execute_ssh_exec(plan, execution).await
    }
    pub(crate) fn prepare_ssh_write(
        &self,
        call_id: Uuid,
        name: &str,
        arguments: Value,
        source: crate::remote_ssh::RemoteSshSource,
        connection: Arc<crate::remote_ssh::ResolvedConnection>,
    ) -> Result<PreparedTool, ToolError> {
        if self.inner.root_scope.is_some() {
            return Err(err("ssh_main_workspace_required"));
        }
        let plan = Plan::SshWrite(ssh_readonly::SshWritePlan::prepare(
            name, &arguments, source, connection,
        )?);
        Ok(self.seal_prepared(
            call_id,
            name,
            arguments,
            plan,
            "Write using the explicitly granted remote SSH account".into(),
        ))
    }

    pub(crate) async fn execute_ssh_write(
        &self,
        prepared: PreparedTool,
        execution: SshReadOnlyExecution,
    ) -> ToolOutcome {
        if self.inner.root_scope.is_some() {
            return failure(err("ssh_main_workspace_required"), "none");
        }
        if !self.matches_prepared(&prepared) {
            return failure(err("prepared_plan_changed"), "none");
        }
        let Plan::SshWrite(plan) = prepared.plan else {
            return failure(err("prepared_plan_changed"), "none");
        };
        self.inner
            .clone()
            .execute_ssh(super::ssh_readonly::SftpPlan::Write(plan), execution)
            .await
    }
    pub fn new(workspace: &Path, mut settings: ToolSettings) -> Result<Self, ToolError> {
        settings.validate().map_err(|error| err(error.code()))?;
        // Runtime-only supplement: never persisted and never replaces an
        // explicitly configured executor. Unsupported platforms merge nothing.
        let detected = if crate::tools::EXECUTOR_DISCOVERY_SUPPORTED {
            crate::tools::discovery::discover_env()
        } else {
            Vec::new()
        };
        let executor_sources = crate::tools::discovery::merge_discovered(&mut settings, detected);
        Self::with_root(workspace, settings, executor_sources)
    }

    fn with_root(
        workspace: &Path,
        settings: ToolSettings,
        executor_sources: BTreeMap<String, &'static str>,
    ) -> Result<Self, ToolError> {
        // The one ambient operation establishes the trusted root capability.
        // No user file is ever reopened through an ambient absolute path.
        let root_path = std::fs::canonicalize(workspace).map_err(io_error)?;
        let root =
            Dir::open_ambient_dir(&root_path, cap_std::ambient_authority()).map_err(io_error)?;
        let root_alias = if workspace.is_absolute() {
            workspace.to_path_buf()
        } else {
            std::env::current_dir().map_err(io_error)?.join(workspace)
        };
        let inner = Arc::new(Inner {
            root_scope: None,
            selected_read_file: None,
            root_document_read: false,
            root_image_read: false,
            root,
            root_path,
            root_alias,
            protection: Arc::default(),
            settings,
            executor_sources,
            host_id: Uuid::new_v4(),
            #[cfg(test)]
            spawn_hook: None,
            #[cfg(test)]
            sandbox_probe_ready: None,
            #[cfg(test)]
            search_interleave_hook: Mutex::new(None),
            #[cfg(test)]
            search_snapshot_hook: Mutex::new(None),
            #[cfg(test)]
            list_reads: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            content_reads: std::sync::atomic::AtomicUsize::new(0),
        });
        inner.check_handle_location(inner.root.as_raw_fd(), Path::new("."))?;
        Ok(Self { inner })
    }

    /// Add a host-owned file/directory before sharing this ToolHost.
    /// These restrictions supplement, never replace, workspace confinement.
    pub fn protect(&mut self, path: &Path) -> Result<(), ToolError> {
        let entry = ProtectedPath::existing(path)?;
        let inner = Arc::get_mut(&mut self.inner).ok_or_else(|| err("host_already_shared"))?;
        inner
            .protection
            .write()
            .map_err(|_| err("coordination_unavailable"))?
            .extend(BTreeSet::from([entry]))
    }
    /// Trusted workspace root for the separate read-only instruction loader.
    /// This does not expose the ToolHost capability or widen ordinary tools.
    pub fn workspace_root(&self) -> &Path {
        &self.inner.root_path
    }

    pub(crate) fn snapshot_protected_paths(
        &self,
    ) -> Result<impl Fn(&Path) -> bool + use<>, ToolError> {
        let snapshot = self.inner.snapshot_live_protection()?;
        Ok(move |path: &Path| snapshot.contains(path))
    }

    pub(crate) fn outside_workspace(&self, path: &Path) -> bool {
        path.is_absolute()
            && !path.starts_with(&self.inner.root_path)
            && !path.starts_with(&self.inner.root_alias)
    }

    /// Bind one known ordinary file, sharing the live credential and harness exclusions.
    /// This host is used only for a single read. It is never published as a directory source.
    pub(crate) fn selected_file_reader(&self, path: &Path) -> Result<Self, ToolError> {
        if self.inner.root_scope.is_some()
            || self.inner.selected_read_file.is_some()
            || !self.outside_workspace(path)
            || path.as_os_str().len() > MAX_PATH
            || path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(err("outside_workspace"));
        }
        check_external_file_path(path)?;
        let canonical = path.canonicalize().map_err(io_error)?;
        check_external_file_path(&canonical)?;
        let protection = self.inner.snapshot_live_protection()?;
        if protection.contains(path) || protection.contains(&canonical) {
            return Err(err("harness_path_protected"));
        }
        let parent = path.parent().ok_or_else(|| format_err("invalid_path"))?;
        let mut reader = Self::with_root(
            parent,
            self.inner.settings.clone(),
            self.inner.executor_sources.clone(),
        )?;
        let inner = Arc::get_mut(&mut reader.inner).expect("new host is not shared");
        inner.protection = self.inner.protection.clone();
        inner.selected_read_file = Some(path.to_path_buf());
        Ok(reader)
    }

    /// Explicit user image input uses the same confined handles, protected-path
    /// rules and change detection as file.read, without interpreting bytes as text.
    pub(crate) fn read_image_source(
        &self,
        source: &crate::images::ImageSource,
    ) -> Result<Vec<u8>, ToolError> {
        source.validate().map_err(format_err)?;
        if self.inner.root_scope.is_some() {
            return Err(err("image_source_requires_main_workspace"));
        }
        let path = Path::new(&source.path);
        if self.outside_workspace(path) {
            return self.selected_file_reader(path)?.read_image_source(source);
        }
        if self
            .inner
            .selected_read_file
            .as_deref()
            .is_some_and(|selected| selected != path)
        {
            return Err(err("outside_workspace"));
        }
        let bound = self
            .inner
            .settings
            .max_file_bytes
            .min(crate::images::MAX_IMAGE_BYTES);
        let target = self
            .inner
            .resolve(self.inner.relative(&source.path)?, false)?;
        let dir = self.inner.verify(&target, false)?;
        let mut file = open_existing(&self.inner, &dir, &target, bound)?;
        self.inner
            .check_handle_location(file.as_raw_fd(), &target.resolved)?;
        let (bytes, _) = snapshot(&mut file, bound, &CancellationToken::new())?;
        self.inner
            .check_handle_location(file.as_raw_fd(), &target.resolved)?;
        self.inner.verify(&target, false)?;
        Ok(bytes)
    }

    fn root_read_settings(&self) -> ToolSettings {
        let mut settings = self.inner.settings.clone();
        settings.max_file_bytes = settings.max_file_bytes.min(4 * 1024 * 1024);
        settings.max_output_bytes = settings.max_output_bytes.min(64 * 1024);
        settings.preview_bytes = settings
            .preview_bytes
            .min(8192)
            .min(settings.max_output_bytes);
        settings
    }

    pub(crate) fn root_definitions(&self, scope: crate::workspace_roots::RootScope) -> Vec<Value> {
        definitions_for(&self.root_read_settings())
            .into_iter()
            .filter(|d| {
                d["function"]["name"]
                    .as_str()
                    .is_some_and(|name| scope.allows(name))
            })
            .collect()
    }

    /// An explicit Core root grant may create another confined host. Preserve
    /// every protected path, reject overlap, and independently enforce the
    /// selected permissions inside prepare even if runtime dispatch is wrong.
    pub(crate) fn attached_root(
        &self,
        root: &Path,
        scope: crate::workspace_roots::RootScope,
    ) -> Result<Self, ToolError> {
        self.attached_root_with_options(root, scope, false, false)
    }

    pub(crate) fn attached_root_with_document_read(
        &self,
        root: &Path,
        scope: crate::workspace_roots::RootScope,
    ) -> Result<Self, ToolError> {
        self.attached_root_with_options(root, scope, true, false)
    }

    pub(crate) fn attached_root_with_image_read(
        &self,
        root: &Path,
        scope: crate::workspace_roots::RootScope,
        document_read: bool,
    ) -> Result<Self, ToolError> {
        self.attached_root_with_options(root, scope, document_read, true)
    }

    fn attached_root_with_options(
        &self,
        root: &Path,
        scope: crate::workspace_roots::RootScope,
        document_read: bool,
        image_read: bool,
    ) -> Result<Self, ToolError> {
        if self.inner.root_scope.is_some() {
            return Err(err("root_cannot_delegate"));
        }
        let mut host = Self::new(root, self.root_read_settings())?;
        let inner = Arc::get_mut(&mut host.inner).ok_or_else(|| err("host_already_shared"))?;
        let mut protection = self
            .inner
            .protection
            .write()
            .map_err(|_| err("coordination_unavailable"))?;
        if inner.root_path.parent().is_none() || overlaps(&inner.root_path, &self.inner.root_path) {
            return Err(err("root_overlap"));
        }
        for entry in protection.snapshot() {
            let overlaps_root =
                |path| overlaps(path, &inner.root_path) || overlaps(path, &inner.root_alias);
            if entry.paths().any(overlaps_root)
                || entry
                    .credential_live()?
                    .as_deref()
                    .is_some_and(overlaps_root)
            {
                return Err(err("root_overlap"));
            }
        }
        inner.protection = Arc::clone(&self.inner.protection);
        inner.root_scope = Some(scope);
        inner.root_document_read = document_read;
        inner.root_image_read = image_read;
        #[cfg(test)]
        {
            // Inherit the fixture override before publishing a weak reference.
            inner.sandbox_probe_ready = self.inner.sandbox_probe_ready;
        }
        protection
            .attached_roots
            .retain(|host| host.strong_count() > 0);
        protection.attached_roots.push(Arc::downgrade(&host.inner));
        Ok(host)
    }

    pub(crate) fn root_instructions(
        &self,
        scopes: &std::collections::BTreeSet<PathBuf>,
    ) -> Result<crate::instructions::InstructionLoad, ToolError> {
        if !self.inner.root_scope.is_some_and(|scope| scope.effects()) {
            return Err(err("attached_root_scope_required"));
        }
        self.inner
            .check_handle_location(self.inner.root.as_raw_fd(), Path::new("."))?;
        for path in scopes {
            check_sensitive(path)?;
        }
        let result =
            crate::instructions::load_in_dir(&self.inner.root, &self.inner.root_path, scopes);
        self.inner
            .check_handle_location(self.inner.root.as_raw_fd(), Path::new("."))?;
        Ok(result)
    }

    pub fn context_info(&self) -> Value {
        json!({"workspace_root":self.inner.root_path,"display":self.inner.root_alias,
                "os":std::env::consts::OS,"arch":std::env::consts::ARCH,
                "backend":"linux_cap_std","supported":true,"os_sandbox":false,
                 "local_command_os_sandbox_available":workspace_sandbox::available(),
                 "local_command_os_sandbox_protection_issue":self.inner.verify_sandbox_protected_paths().err().map(|e| e.code),
                "limits":{"timeout_ms":self.inner.settings.timeout_ms,"max_file_bytes":self.inner.settings.max_file_bytes,
                    "max_output_bytes":self.inner.settings.max_output_bytes,"max_list_entries":MAX_LIST_ENTRIES},
                "executors":self.inner.settings.executors.iter().map(|(name, spec)| json!({
                    "name":name,"program":spec.program,"env_allowlist":spec.env_allowlist})).collect::<Vec<_>>(),
                "environment":"unlisted environment cleared; explicitly allowlisted host values frozen, safe per-item overrides; values omitted here",
                "limitations":["only eligible local commands use the Linux workspace sandbox; manual commands may be unconfined",
                    "conditional publication coordinates in-process writers, not external editors"]})
    }
    pub fn definitions(&self) -> Vec<Value> {
        if let Some(scope) = self.inner.root_scope {
            return self.root_definitions(scope);
        }
        definitions_for(&self.inner.settings)
    }

    /// Read-only merged executor view for `tool.executors.discover`.
    pub fn executor_info(&self) -> Vec<Value> {
        crate::tools::discovery::executor_view(&self.inner.settings, &self.inner.executor_sources)
    }
    pub(crate) fn document_upload_limit(&self) -> Option<usize> {
        Some(self.inner.settings.max_file_bytes.min(documents::MAX_INPUT))
    }

    pub(crate) fn document_inspect_id(&self, arguments: &Value) -> Result<Option<Uuid>, ToolError> {
        let args: documents::InspectArgs = decode(arguments)?;
        args.validate()?;
        args.document_id()
    }

    pub(crate) fn prepare_root_image_read(
        &self,
        call_id: Uuid,
        root_id: Uuid,
        arguments: Value,
        source: RootImageSourceGate<'_>,
    ) -> Result<PreparedTool, ToolError> {
        if self.inner.root_scope.is_some() && !self.inner.root_image_read {
            return Err(err("workspace_root_scope_required"));
        }
        let plan = Plan::RootImageRead(root_images::RootImagePlan::prepare(
            &self.inner,
            root_id,
            &arguments,
            source,
        )?);
        Ok(self.seal_prepared(
            call_id,
            crate::workspace_roots::IMAGE_READ_TOOL,
            arguments,
            plan,
            "Read an image in the bound workspace root".into(),
        ))
    }

    pub(crate) async fn execute_root_image_read(
        &self,
        prepared: PreparedTool,
        options: RootImageExecution,
    ) -> Result<Vec<u8>, ToolError> {
        if self.inner.root_scope.is_some() && !self.inner.root_image_read {
            return Err(err("workspace_root_scope_required"));
        }
        if !self.matches_prepared(&prepared) {
            return Err(err("prepared_plan_changed"));
        }
        let Plan::RootImageRead(plan) = prepared.plan else {
            return Err(err("prepared_plan_changed"));
        };
        self.inner.clone().read_root_image(plan, options).await
    }

    pub(crate) fn prepare_root_document_inspect(
        &self,
        call_id: Uuid,
        root_id: Uuid,
        arguments: Value,
        source: RootDocumentSourceGate<'_>,
    ) -> Result<PreparedTool, ToolError> {
        if !self.inner.root_document_read {
            return Err(err("workspace_root_scope_required"));
        }
        if root_id.is_nil() {
            return Err(format_err("invalid_root_arguments"));
        }
        let args: documents::InspectArgs = decode(&arguments)?;
        args.validate()?;
        let path = args.root_relative_path()?;
        let not_after = source
            .not_after
            .min(std::time::Instant::now() + Duration::from_secs(2));
        documents::check_root_document(source.check, source.cancel, not_after)?;
        let target = self.inner.resolve(self.inner.relative(path)?, false)?;
        documents::check_root_document(source.check, source.cancel, not_after)?;
        let launch = documents::Launch::freeze(&self.inner.settings)?;
        documents::check_root_document(source.check, source.cancel, not_after)?;
        let plan = Plan::RootDocumentInspect(documents::RootDocumentPlan {
            args,
            root_id,
            target,
            launch,
            source_not_after: not_after,
        });
        Ok(self.seal_prepared(
            call_id,
            "document.inspect",
            arguments,
            plan,
            "Inspect a document in the explicitly granted root".into(),
        ))
    }

    pub(crate) async fn execute_root_document_inspect(
        &self,
        prepared: PreparedTool,
        options: RootDocumentExecution,
    ) -> Result<RootDocumentInspection, ToolError> {
        if !self.inner.root_document_read {
            return Err(err("workspace_root_scope_required"));
        }
        if !self.matches_prepared(&prepared) {
            return Err(err("prepared_plan_changed"));
        }
        let Plan::RootDocumentInspect(plan) = prepared.plan else {
            return Err(err("prepared_plan_changed"));
        };
        self.inner
            .clone()
            .inspect_root_document(plan, options)
            .await
    }

    pub(crate) fn prepare_bound_document_inspect(
        &self,
        call_id: Uuid,
        arguments: Value,
        bound: crate::document_uploads::BoundDocument,
        read: ReadBoundDocument,
    ) -> Result<PreparedTool, ToolError> {
        if self.inner.root_scope.is_some() {
            return Err(err("document_attachment_unavailable"));
        }
        let args: documents::InspectArgs = decode(&arguments)?;
        args.validate()?;
        if args.document_id()? != Some(bound.document.document_id)
            || args.format() != bound.document.format.as_str()
            || bound.document.asset.bytes
                > self.inner.settings.max_file_bytes.min(documents::MAX_INPUT) as u64
        {
            return Err(err("document_attachment_unavailable"));
        }
        args.verify_digest(&bound.document.asset.sha256)?;
        let launch = documents::Launch::freeze(&self.inner.settings)?;
        let plan = Plan::BoundDocumentInspect {
            args,
            bound,
            read,
            launch,
        };
        Ok(self.seal_prepared(
            call_id,
            "document.inspect",
            arguments,
            plan,
            "Read a bounded document attachment from this main session".into(),
        ))
    }

    pub fn prepare(
        &self,
        call_id: Uuid,
        name: &str,
        arguments: Value,
    ) -> Result<PreparedTool, ToolError> {
        self.prepare_with_limits(
            call_id,
            name,
            arguments,
            &CancellationToken::new(),
            std::time::Instant::now() + Duration::from_millis(self.inner.settings.timeout_ms),
        )
    }

    // Runtime callers invoke this on a blocking worker, with their turn fence.
    pub(crate) fn prepare_with_limits(
        &self,
        call_id: Uuid,
        name: &str,
        arguments: Value,
        cancel: &CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<PreparedTool, ToolError> {
        self.prepare_inner(call_id, name, arguments, None, cancel, deadline)
    }

    pub(crate) fn prepare_with_mode(
        &self,
        call_id: Uuid,
        name: &str,
        arguments: Value,
        mode: PermissionMode,
        cancel: &CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<PreparedTool, ToolError> {
        if self.inner.root_scope.is_some() {
            return Err(err("workspace_root_scope_required"));
        }
        check_start(cancel, Some(deadline))?;
        self.prepare_inner(call_id, name, arguments, Some(mode), cancel, deadline)
    }

    fn prepare_inner(
        &self,
        call_id: Uuid,
        name: &str,
        arguments: Value,
        mode: Option<PermissionMode>,
        cancel: &CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<PreparedTool, ToolError> {
        if let Some(path) = &self.inner.selected_read_file
            && (!matches!(name, "file.read" | "document.inspect")
                || arguments["path"].as_str().map(Path::new) != Some(path.as_path()))
        {
            return Err(err("outside_workspace"));
        }
        if self
            .inner
            .root_scope
            .is_some_and(|scope| !scope.allows(name))
        {
            return Err(err(
                if self.inner.root_scope == Some(crate::workspace_roots::RootScope::Read) {
                    "attached_root_read_only"
                } else {
                    "attached_root_scope_required"
                },
            ));
        }
        let s = &self.inner.settings;
        let (plan, _risk, summary) = match name {
            SYSTEM_TIME_TOOL => {
                if !arguments.as_object().is_some_and(serde_json::Map::is_empty) {
                    return Err(format_err("invalid_arguments"));
                }
                (
                    Plan::GetSystemTime,
                    Risk::Allow,
                    "Read host system time".into(),
                )
            }
            "document.capabilities" => {
                let _: documents::EmptyArgs = decode(&arguments)?;
                let launch = documents::Launch::freeze(s)?;
                (
                    Plan::DocumentCapabilities { launch },
                    Risk::Allow,
                    "Inspect local document plugin dependencies and operations".into(),
                )
            }
            "document.inspect" => {
                let args: documents::InspectArgs = decode(&arguments)?;
                args.validate()?;
                let path = args
                    .path
                    .as_deref()
                    .ok_or_else(|| err("document_attachment_unavailable"))?;
                let target = self.inner.resolve(self.inner.relative(path)?, false)?;
                let launch = documents::Launch::freeze(s)?;
                (
                    Plan::DocumentInspect {
                        args,
                        target,
                        launch,
                    },
                    Risk::Allow,
                    "Read a bounded document snapshot with the local plugin".into(),
                )
            }
            "document.write" => {
                let args: document_write_args::WriteArgs = decode(&arguments)?;
                args.validate()?;
                let target = self.inner.resolve(self.inner.relative(&args.path)?, true)?;
                if target.entry.is_some() {
                    return Err(err("conflict"));
                }
                let source = args
                    .source
                    .as_ref()
                    .map(|path| self.inner.resolve(self.inner.relative(path)?, false))
                    .transpose()?;
                let launch = documents::Launch::freeze(s)?;
                (
                    Plan::DocumentWrite {
                        args,
                        target,
                        source,
                        launch,
                    },
                    Risk::Ask,
                    "Create a document or edited copy at a new workspace path".into(),
                )
            }
            "file.read" => {
                let a: ReadArgs = decode(&arguments)?;
                let byte_range = a.offset.is_some() || a.limit.is_some();
                let valid_line = |n| (1..=s.max_file_bytes).contains(&n);
                if (byte_range && a.line_mode())
                    || (a.metadata_only && (byte_range || a.line_mode()))
                    || a.start_line.is_some_and(|n| !valid_line(n))
                    || a.end_line
                        .is_some_and(|n| !valid_line(n) || n < a.start_line.unwrap_or(1))
                    || a.offset.unwrap_or(0) > s.max_file_bytes
                    || a.limit.is_some_and(|n| n == 0 || n > s.max_file_bytes)
                {
                    return Err(format_err("invalid_range"));
                }
                let target = self.inner.resolve(self.inner.relative(&a.path)?, false)?;
                (
                    Plan::Read { args: a, target },
                    Risk::Allow,
                    "Read a workspace UTF-8 file".into(),
                )
            }
            "file.list" => {
                let a: ListArgs = decode(&arguments)?;
                if a.offset.unwrap_or(0) > MAX_LIST_SCAN
                    || a.limit.is_some_and(|n| n == 0 || n > MAX_LIST_ENTRIES)
                {
                    return Err(format_err("invalid_range"));
                }
                let target = self.inner.directory(a.path.as_deref().unwrap_or("."))?;
                (
                    Plan::List { args: a, target },
                    Risk::Allow,
                    "List a workspace directory".into(),
                )
            }
            "file.glob" => {
                let a: GlobArgs = decode(&arguments)?;
                let offset = a.offset.unwrap_or(0);
                let limit = a.limit.unwrap_or(GLOB_DEFAULT_LIMIT);
                if offset > MAX_SEARCH_OFFSET || limit == 0 || limit > MAX_GLOB_ENTRIES {
                    return Err(format_err("invalid_range"));
                }
                let pattern = compile_glob(&a.pattern)?;
                let target = self.inner.directory(a.path.as_deref().unwrap_or("."))?;
                check_search_start_path(&target.resolved)?;
                (
                    Plan::Glob {
                        args: a,
                        pattern,
                        target,
                    },
                    Risk::Allow,
                    "Glob workspace paths recursively".into(),
                )
            }
            "file.search" => {
                let a: SearchArgs = decode(&arguments)?;
                let offset = a.offset.unwrap_or(0);
                let limit = a.limit.unwrap_or(SEARCH_DEFAULT_LIMIT);
                let context = a.context_lines.unwrap_or(SEARCH_DEFAULT_CONTEXT);
                if offset > MAX_SEARCH_OFFSET
                    || limit == 0
                    || limit > SEARCH_LIMIT
                    || context > MAX_SEARCH_CONTEXT
                {
                    return Err(format_err("invalid_range"));
                }
                validate_search_query(&a.query)?;
                let glob = a.glob.as_deref().map(compile_glob).transpose()?;
                let target = self.inner.directory(a.path.as_deref().unwrap_or("."))?;
                check_search_start_path(&target.resolved)?;
                (
                    Plan::Search {
                        args: a,
                        glob,
                        target,
                    },
                    Risk::Allow,
                    "Search workspace UTF-8 file contents literally".into(),
                )
            }
            "file.edit" => {
                let a: EditArgs = decode(&arguments)?;
                if a.expected_sha256.len() != 64
                    || !a
                        .expected_sha256
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    return Err(format_err("expected_sha256_required"));
                }
                if a.edits.is_empty()
                    || a.edits.len() > MAX_EDITS
                    || a.edits.iter().any(|e| e.old.is_empty())
                    || a.edits
                        .iter()
                        .map(|e| e.old.len().saturating_add(e.new.len()))
                        .try_fold(0usize, |sum, n| sum.checked_add(n))
                        .is_none_or(|n| n > s.max_file_bytes)
                {
                    return Err(format_err("invalid_edits"));
                }
                let target = self.inner.resolve(self.inner.relative(&a.path)?, false)?;
                if target.entry.as_ref().is_some_and(|m| m.mode & 0o222 == 0) {
                    return Err(err("read_only_target"));
                }
                (
                    Plan::Edit { args: a, target },
                    Risk::Ask,
                    "Conditionally edit a workspace UTF-8 file".into(),
                )
            }
            "file.write" => {
                let a: WriteArgs = decode(&arguments)?;
                if a.content.len() > s.max_file_bytes {
                    return Err(format_err("content_too_large"));
                }
                if a.create_new {
                    if a.expected_sha256.is_some() {
                        return Err(format_err("create_with_version"));
                    }
                } else if !a.expected_sha256.as_ref().is_some_and(|v| {
                    v.len() == 64
                        && v.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                }) {
                    return Err(format_err("expected_sha256_required"));
                }
                let target = self
                    .inner
                    .resolve(self.inner.relative(&a.path)?, a.create_new)?;
                if target.entry.as_ref().is_some_and(|m| m.mode & 0o222 == 0) {
                    return Err(err("read_only_target"));
                }
                let summary = format!(
                    "Write {} UTF-8 bytes ({})",
                    a.content.len(),
                    if a.create_new {
                        "new file"
                    } else {
                        "conditional update"
                    }
                );
                (Plan::Write { args: a, target }, Risk::Ask, summary)
            }
            "command.execute" | "job.start" => {
                let a: CommandArgs = decode(&arguments)?;
                if a.description.as_ref().is_some_and(|title| {
                    title.trim().is_empty()
                        || title.chars().count() > 80
                        || title.chars().any(char::is_control)
                }) {
                    return Err(format_err("invalid_command_description"));
                }
                let timeout_ms = a.timeout_ms.unwrap_or(s.timeout_ms);
                if a.scripts.is_empty()
                    || a.scripts.len() > MAX_SCRIPTS
                    || timeout_ms == 0
                    || timeout_ms > s.timeout_ms
                {
                    return Err(format_err("invalid_batch"));
                }
                let count = a.scripts.len();
                let mut total = 0usize;
                let mut scripts = Vec::with_capacity(count);
                let mut preflight = workspace_sandbox::BatchPreflight::default();
                let read_only = mode == Some(PermissionMode::ReadOnly);
                let end =
                    deadline.min(std::time::Instant::now() + Duration::from_millis(timeout_ms));
                for (ordinal, script) in a.scripts.into_iter().enumerate() {
                    check_start(cancel, Some(deadline))?;
                    let spec = registered_executor(s, &script.executor)?;
                    if script.args.len() > MAX_ARGS {
                        return Err(format_err("argv_too_large"));
                    }
                    total += script.executor.len();
                    for arg in &script.args {
                        if arg.len() > MAX_ARG || arg.contains('\0') {
                            return Err(format_err("invalid_argv"));
                        }
                        total += arg.len();
                    }
                    if total > MAX_ARG_BYTES {
                        return Err(format_err("argv_too_large"));
                    }
                    let item_timeout = script.timeout_ms.unwrap_or(timeout_ms);
                    if item_timeout == 0 || item_timeout > s.timeout_ms {
                        return Err(format_err("invalid_item_timeout"));
                    }
                    let cwd = self.inner.directory(script.cwd.as_deref().unwrap_or("."))?;
                    let env = freeze_environment(spec, script.env.unwrap_or_default(), |name| {
                        std::env::var_os(name)
                            .map(|value| {
                                value
                                    .into_string()
                                    .map_err(|_| format_err("invalid_environment"))
                            })
                            .transpose()
                    })?;
                    let program_path = std::fs::canonicalize(&spec.program)
                        .map_err(|_| err("executor_unavailable"))?;
                    let root = &self.inner.root_path;
                    let bash = self.inner.root_scope.is_none()
                        && matches!(
                            mode,
                            Some(PermissionMode::ReadOnly | PermissionMode::WorkspaceWrite)
                        )
                        && workspace_sandbox::bash_view_candidate(
                            &program_path,
                            &script.args,
                            &env,
                        )
                        && command_context_risks(&program_path, &env, root).is_empty();
                    let mut risk_reasons = if bash {
                        // The selected mount, not script token heuristics, limits this Bash item.
                        Vec::new()
                    } else {
                        command_risks(
                            &program_path,
                            &script.args,
                            &env,
                            &cwd,
                            root,
                            &*self.inner.protection()?,
                        )
                    };
                    // Trusted configuration paths, metadata only; never argv paths.
                    let m = std::fs::metadata(&spec.program)
                        .map_err(|_| err("executor_unavailable"))?;
                    if !m.is_file() || m.mode() & 0o111 == 0 {
                        return Err(err("executor_unavailable"));
                    }
                    let candidate = if bash {
                        Some(if read_only {
                            workspace_sandbox::Scope::ReadOnlyView
                        } else {
                            workspace_sandbox::Scope::BashWorkspace
                        })
                    } else {
                        workspace_sandbox::scope(&program_path, &script.args, &env)
                    };
                    let sandbox_scope = if mode == Some(PermissionMode::DangerFullAccess) {
                        risk_reasons.push("danger_full_access_host_execution".into());
                        None
                    } else if let Some(scope) = candidate.filter(|_| risk_reasons.is_empty()) {
                        match preflight.verify(
                            &self.inner,
                            scope,
                            &cwd,
                            mode.is_none(),
                            cancel,
                            end,
                        ) {
                            Ok(scope) => Some(scope),
                            Err(error)
                                if bash
                                    || read_only
                                    || matches!(error.code, "cancelled" | "timeout") =>
                            {
                                if bash
                                    && !read_only
                                    && let Some(hint) =
                                        workspace_sandbox::bash_writable_rejection_hint(error.code)
                                {
                                    return Err(error.with_command_preflight(ordinal, hint));
                                }
                                return Err(error);
                            }
                            Err(error) => {
                                // This is a distinct, explicitly human-only plan. A
                                // frozen sandboxed plan never takes this route at launch.
                                risk_reasons.push(error.code.into());
                                None
                            }
                        }
                    } else if read_only {
                        return Err(err("read_only_command_requires_verified_sandbox"));
                    } else {
                        if mode.is_some() && candidate.is_none() {
                            risk_reasons.push("workspace_sandbox_command_not_supported".into());
                        }
                        None
                    };
                    check_start(cancel, Some(deadline))?;
                    scripts.push(Script {
                        spec: spec.clone(),
                        args: script.args,
                        program_id: (m.dev(), m.ino()),
                        program_stamp: (
                            m.len(),
                            m.mode(),
                            m.mtime(),
                            m.mtime_nsec(),
                            m.ctime(),
                            m.ctime_nsec(),
                        ),
                        program_path,
                        cwd,
                        timeout_ms: item_timeout,
                        env,
                        risk_reasons,
                        sandbox_scope,
                    });
                }
                let summary = command_summary(name, &scripts, mode);
                (
                    Plan::Command {
                        scripts,
                        timeout_ms,
                        mode,
                    },
                    Risk::Ask, // Final route is derived from the frozen plan below.
                    summary,
                )
            }
            "help" => {
                let a: HelpArgs = decode(&arguments)?;
                if a.names.as_ref().is_some_and(|v| {
                    v.len() > NAMES.len() || v.iter().any(|name| !NAMES.contains(&name.as_str()))
                }) {
                    return Err(format_err("unknown_tool"));
                }
                (
                    Plan::Help { names: a.names },
                    Risk::Allow,
                    "List registered tool definitions".into(),
                )
            }
            _ => return Err(format_err("unknown_tool")),
        };
        Ok(self.seal_prepared(call_id, name, arguments, plan, summary))
    }

    fn seal_prepared(
        &self,
        call_id: Uuid,
        name: &str,
        arguments: Value,
        plan: Plan,
        summary: String,
    ) -> PreparedTool {
        let (risk, risk_reasons) = plan_policy(&plan);
        let instruction_scopes = if self.inner.selected_read_file.is_some() {
            Vec::new()
        } else {
            instruction_scopes(&plan)
        };
        let mut p = PreparedTool {
            call_id,
            name: name.into(),
            arguments,
            instruction_scopes,
            risk,
            risk_reasons,
            summary,
            digest: String::new(),
            plan,
            host_id: self.inner.host_id,
            seal: String::new(),
            _credential_protection: self
                .inner
                .protection
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .live
                .clone(),
        };
        p.seal = seal(&p);
        p.digest = p.seal.clone();
        p
    }
    fn matches_prepared(&self, prepared: &PreparedTool) -> bool {
        prepared.host_id == self.inner.host_id
            && prepared.digest == prepared.seal
            && seal(prepared) == prepared.seal
    }

    pub async fn execute(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        start: StartFn,
    ) -> ToolOutcome {
        self.execute_inner(prepared, cancel, start.into(), None, None, None)
            .await
    }

    /// Execute within the absolute active-turn deadline frozen by Core.
    /// This is an additional start gate, not a replacement for one-shot admission.
    pub async fn execute_with_deadline(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        start: StartFn,
        not_after: std::time::Instant,
    ) -> ToolOutcome {
        self.execute_inner(prepared, cancel, start.into(), Some(not_after), None, None)
            .await
    }

    /// Add a shared deny-only revocation gate without granting admission.
    /// The caller owns the flag; tools only load it and never clear it.
    pub async fn execute_with_deadline_and_revocation(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        start: StartFn,
        not_after: std::time::Instant,
        revoked: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> ToolOutcome {
        self.execute_revocable(prepared, cancel, start.into(), not_after, revoked)
            .await
    }

    /// Check the bound read grant on the blocking worker before touching metadata.
    /// This preflight is deny-only and does not replace content admission.
    pub(crate) async fn execute_bound_root_read(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        start: StartFn,
        not_after: std::time::Instant,
        revoked: Arc<AtomicBool>,
        check: StartFn,
    ) -> ToolOutcome {
        if !matches!(
            &prepared.plan,
            Plan::Read { .. } | Plan::List { .. } | Plan::Glob { .. } | Plan::Search { .. }
        ) {
            return before_start_failure(err("workspace_root_not_granted"));
        }
        let metadata_revoked = revoked.clone();
        let before_read: StartFn = Box::new(move || {
            if metadata_revoked.load(Ordering::Acquire) {
                return Err(err("admission_revoked"));
            }
            check()
        });
        self.execute_revocable(
            prepared,
            cancel,
            ExecutionAdmission {
                start,
                before_read: Some(before_read),
            },
            not_after,
            revoked,
        )
        .await
    }

    async fn execute_revocable(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        admission: ExecutionAdmission,
        not_after: std::time::Instant,
        revoked: Arc<AtomicBool>,
    ) -> ToolOutcome {
        let ExecutionAdmission { start, before_read } = admission;
        let root_revoked = revoked.clone();
        let start: StartFn = Box::new(move || {
            // Load at actual root admission, including inside file workers.
            // No Storage lock or I/O is needed while holding a file lock.
            if root_revoked.load(Ordering::Acquire) {
                return Err(err("admission_revoked"));
            }
            start()
        });
        self.execute_inner(
            prepared,
            cancel,
            ExecutionAdmission { start, before_read },
            Some(not_after),
            Some(revoked),
            None,
        )
        .await
    }

    pub async fn execute_background(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        start: StartFn,
        revoked: Arc<AtomicBool>,
        output: OutputFn,
    ) -> ToolOutcome {
        self.execute_background_observed(
            prepared,
            cancel,
            start,
            revoked,
            output,
            Arc::new(ProcessTracker::new()),
        )
        .await
    }

    pub(crate) async fn execute_background_observed(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        start: StartFn,
        revoked: Arc<AtomicBool>,
        output: OutputFn,
        observer: Arc<ProcessTracker>,
    ) -> ToolOutcome {
        self.execute_observed(prepared, cancel, start, None, revoked, (output, observer))
            .await
    }

    /// Observe a single execution without discarding its frozen foreground deadline.
    pub(crate) async fn execute_observed(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
        revoked: Arc<AtomicBool>,
        observation: (OutputFn, Arc<ProcessTracker>),
    ) -> ToolOutcome {
        if let Plan::Command { scripts, .. } = &prepared.plan {
            observation.1.prepare_scripts(scripts.len());
        }
        self.execute_inner(
            prepared,
            cancel,
            start.into(),
            not_after,
            Some(revoked),
            Some(observation),
        )
        .await
    }

    async fn execute_inner(
        &self,
        prepared: PreparedTool,
        cancel: CancellationToken,
        admission: ExecutionAdmission,
        not_after: Option<std::time::Instant>,
        revoked: Option<Arc<AtomicBool>>,
        background: Option<(OutputFn, Arc<ProcessTracker>)>,
    ) -> ToolOutcome {
        if let Err(e) = check_start(&cancel, not_after) {
            if let Plan::Command { scripts, .. } = &prepared.plan {
                return command_not_started(e, vec![], vec![], 0, scripts.len());
            }
            return before_start_failure(e);
        }
        if !self.matches_prepared(&prepared) {
            return failure(err("prepared_plan_changed"), "none");
        }
        let ExecutionAdmission { start, before_read } = admission;
        match prepared.plan {
            Plan::GetSystemTime => {
                if let Err(error) = start() {
                    return failure(error, "none");
                }
                let utc = chrono::Utc::now();
                let local = utc.with_timezone(&chrono::Local);
                ToolOutcome {
                    status: "completed".into(),
                    result: json!({
                        "utc": utc.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
                        "local": local.to_rfc3339(),
                        "utc_offset_seconds": local.offset().local_minus_utc(),
                    }),
                    effect: "none".into(),
                    artifacts: vec![],
                }
            }
            Plan::DocumentCapabilities { launch } => {
                if let Err(error) = start() {
                    return failure(error, "none");
                }
                self.inner
                    .document_capabilities(launch, cancel, not_after)
                    .await
            }
            Plan::DocumentInspect {
                args,
                target,
                launch,
            } => {
                self.inner
                    .clone()
                    .inspect_document(args, target, launch, cancel, start, not_after)
                    .await
            }
            Plan::SshReadOnly(_) | Plan::SshExec(_) | Plan::SshWrite(_) => {
                failure(err("ssh_authority_required"), "none")
            }
            Plan::RootDocumentInspect(_) | Plan::RootImageRead(_) => {
                failure(err("workspace_root_scope_required"), "none")
            }
            Plan::BoundDocumentInspect {
                args,
                bound,
                read,
                launch,
            } => {
                self.inner
                    .clone()
                    .inspect_bound_document(args, bound, read, launch, cancel, start, not_after)
                    .await
            }
            Plan::DocumentWrite {
                args,
                target,
                source,
                launch,
            } => {
                self.inner
                    .clone()
                    .write_document(args, (target, source), launch, cancel, start, not_after)
                    .await
            }
            Plan::Help { names } => {
                if let Err(e) = check_start(&cancel, not_after) {
                    return before_start_failure(e);
                }
                if let Err(e) = start() {
                    return failure(e, "none");
                }
                let tools: Vec<Value> = self
                    .definitions()
                    .into_iter()
                    .filter(|d| {
                        names
                            .as_ref()
                            .is_none_or(|ns| ns.iter().any(|n| d["function"]["name"] == n.as_str()))
                    })
                    .collect();
                ToolOutcome {
                    status: "completed".into(),
                    result: json!({"tools":tools}),
                    effect: "none".into(),
                    artifacts: vec![],
                }
            }
            Plan::Command {
                scripts,
                timeout_ms,
                ..
            } => {
                self.inner
                    .clone()
                    .commands(
                        scripts,
                        timeout_ms,
                        cancel,
                        CommandExecutionOptions {
                            start,
                            not_after,
                            revoked,
                            background,
                        },
                    )
                    .await
            }
            Plan::List { args, target } => {
                let inner = self.inner.clone();
                match tokio::task::spawn_blocking(move || {
                    if let Err(error) = check_read_preflight(before_read, &cancel, not_after) {
                        return before_start_failure(error);
                    }
                    inner.list_directory(args, target, &cancel, start, not_after)
                })
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => failure(err("worker_lost"), "unknown"),
                }
            }
            Plan::Glob {
                args,
                pattern,
                target,
            } => {
                let inner = self.inner.clone();
                match tokio::task::spawn_blocking(move || {
                    if let Err(error) = check_read_preflight(before_read, &cancel, not_after) {
                        return before_start_failure(error);
                    }
                    inner.glob_files(args, pattern, target, &cancel, start, not_after)
                })
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => failure(err("worker_lost"), "unknown"),
                }
            }
            Plan::Search { args, glob, target } => {
                let inner = self.inner.clone();
                match tokio::task::spawn_blocking(move || {
                    if let Err(error) = check_read_preflight(before_read, &cancel, not_after) {
                        return before_start_failure(error);
                    }
                    inner.search_files(args, glob, target, &cancel, start, not_after)
                })
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => failure(err("worker_lost"), "unknown"),
                }
            }
            plan @ (Plan::Read { .. } | Plan::Write { .. } | Plan::Edit { .. }) => {
                let target = match &plan {
                    Plan::Read { target, .. }
                    | Plan::Write { target, .. }
                    | Plan::Edit { target, .. } => target,
                    _ => unreachable!(),
                };
                let lock = match target_lock(target) {
                    Ok(v) => v,
                    Err(e) => return failure(e, "none"),
                };
                let guard = tokio::select! { biased;
                    _ = cancel.cancelled() => return cancelled("none"),
                    _ = wait_deadline(not_after) => return failure(err("timeout"), "none"),
                    guard = lock.lock_owned() => guard,
                };
                let inner = self.inner.clone();
                // Admission happens inside the actual blocking worker, never
                // before it waits in Tokio's blocking queue.
                match tokio::task::spawn_blocking(move || {
                    let _guard = guard;
                    if let Err(e) = check_start(&cancel, not_after) {
                        return before_start_failure(e);
                    }
                    match plan {
                        Plan::Read { args, target } => {
                            if let Err(error) =
                                check_read_preflight(before_read, &cancel, not_after)
                            {
                                return before_start_failure(error);
                            }
                            inner.read_file(args, target, &cancel, start, not_after)
                        }
                        Plan::Write { args, target } => {
                            inner.write_file(args, None, target, &cancel, start, not_after)
                        }
                        Plan::Edit { args, target } => {
                            let write = WriteArgs {
                                path: args.path,
                                content: String::new(),
                                expected_sha256: Some(args.expected_sha256),
                                create_new: false,
                            };
                            inner.write_file(
                                write,
                                Some(args.edits),
                                target,
                                &cancel,
                                start,
                                not_after,
                            )
                        }
                        _ => unreachable!(),
                    }
                })
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => failure(err("worker_lost"), "unknown"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bound_root_read_checks_cancel_and_deadline_again_before_lookup() {
        let workspace = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let tools = ToolHost::new(workspace.path(), ToolSettings::default()).unwrap();
        let host = tools
            .attached_root(root.path(), crate::workspace_roots::RootScope::Read)
            .unwrap();
        let leaf = root.path().join("prepared.txt");

        for expected in ["cancelled", "timeout"] {
            std::fs::write(&leaf, "read must not start").unwrap();
            let plan = host
                .prepare(Uuid::new_v4(), "file.read", json!({"path":"prepared.txt"}))
                .unwrap();
            std::fs::remove_file(&leaf).unwrap();

            let cancel = CancellationToken::new();
            let worker_cancel = cancel.clone();
            let entered = Arc::new(AtomicBool::new(false));
            let worker_entered = entered.clone();
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            let result = host
                .execute_bound_root_read(
                    plan,
                    cancel,
                    Box::new(|| panic!("content admission should not start")),
                    deadline,
                    Arc::new(AtomicBool::new(false)),
                    Box::new(move || {
                        worker_entered.store(true, Ordering::Release);
                        if expected == "cancelled" {
                            worker_cancel.cancel();
                        } else {
                            while std::time::Instant::now() < deadline {
                                std::thread::sleep(
                                    deadline.saturating_duration_since(std::time::Instant::now()),
                                );
                            }
                        }
                        Ok(())
                    }),
                )
                .await;
            assert!(entered.load(Ordering::Acquire));
            // A metadata lookup before the second check would return not_found.
            assert_eq!(result.result["code"], expected);
            assert_eq!(result.effect, "none");
        }
    }
}
