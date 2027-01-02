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

fn command_summary(
    name: &str,
    scripts: &[Script],
    mode: Option<PermissionMode>,
    escalation: Option<&CommandEscalationPlan>,
) -> String {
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
    if let Some(esc) = escalation {
        match esc.scope {
            CommandEscalation::Network => summary.push_str(
                ". Network access requested inside the Bubblewrap workspace sandbox (sensitive directory masks remain active)",
            ),
            CommandEscalation::Host => summary.push_str(
                ". One-shot masked-host Bubblewrap escalation (host filesystem and network accessible, while sensitive home directories and protected paths remain masked); requires human approval",
            ),
            CommandEscalation::HostOnce => {
                return format!(
                    "Execute once on the local host as UID {} (host_no_os_sandbox), with the account's filesystem and network permissions. Requires human approval.",
                    pa_linux_sandbox::host_env::effective_uid(),
                );
            }
        }
    }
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
        if scripts.iter().any(|script| script.allow_network) {
            summary.push_str(". Bash uses a filtered, read-only project view, private temporary space, and network access");
        } else {
            summary.push_str(". Bash uses a filtered, read-only project view, private temporary space, and no network");
        }
    }
    if isolated != scripts.len() {
        summary.push_str(". Host commands run with the service account's host filesystem and network permissions (no OS sandbox)");
        if mode == Some(PermissionMode::DangerFullAccess) && escalation.is_none() {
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
    if scripts.len() > 1 && scripts.iter().any(|s| s.continue_on_error) {
        summary.push_str(". Marked scripts can continue after nonzero exit");
    }
    summary
}

impl ToolHost {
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
            selected_read_file: None,
            read_only_external_dir: false,
            excluded_external_roots: Vec::new(),
            note_file: None,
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
    #[cfg(test)]
    pub(crate) fn disable_sandbox_for_test(&mut self) {
        Arc::get_mut(&mut self.inner)
            .expect("ToolHost must be uniquely owned before disabling sandbox")
            .sandbox_probe_ready = Some(false);
    }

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

    pub fn location(&self) -> crate::workspace_backend::WorkspaceLocation {
        crate::workspace_backend::WorkspaceLocation::local(self.inner.root_path.clone())
    }

    pub(crate) fn local_os_sandbox_available(&self) -> bool {
        workspace_sandbox::available()
    }

    pub(crate) fn snapshot_protected_paths(
        &self,
    ) -> Result<impl Fn(&Path) -> bool + use<>, ToolError> {
        let snapshot = self.inner.snapshot_live_protection()?;
        Ok(move |path: &Path| snapshot.contains(path))
    }

    pub(crate) fn expand_home_path(raw: &str) -> PathBuf {
        super::expand_home_path(raw)
    }

    pub(crate) fn outside_workspace(&self, path: &Path) -> bool {
        path.is_absolute()
            && !path.starts_with(&self.inner.root_path)
            && !path.starts_with(&self.inner.root_alias)
    }

    /// Bind one non-sensitive directory inside `$HOME` for read-only
    /// inspection (`file.list`, `file.glob`, `file.search`, `file.read`).
    pub(crate) fn selected_home_dir_reader(
        &self,
        dir: &Path,
        extra_excluded_roots: &[PathBuf],
    ) -> Result<Self, ToolError> {
        if self.inner.selected_read_file.is_some()
            || self.inner.read_only_external_dir
            || !self.outside_workspace(dir)
            || dir.as_os_str().len() > MAX_PATH
            || dir
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(err("outside_workspace"));
        }
        let Some(home) = super::user_home_dir() else {
            return Err(err("outside_workspace"));
        };
        let home_canon = std::fs::canonicalize(&home).unwrap_or_else(|_| home.clone());
        if !dir.starts_with(&home) && !dir.starts_with(&home_canon) {
            return Err(err("outside_workspace"));
        }
        check_external_file_path(dir)?;
        let canonical = dir.canonicalize().map_err(io_error)?;
        if !canonical.is_dir() {
            return Err(err("not_directory"));
        }
        if !canonical.starts_with(&home) && !canonical.starts_with(&home_canon) {
            return Err(err("outside_workspace"));
        }
        check_external_file_path(&canonical)?;
        let mut excluded_roots = Vec::new();
        for root in extra_excluded_roots {
            excluded_roots.push(root.clone());
            if let Ok(canon_root) = std::fs::canonicalize(root)
                && !excluded_roots.contains(&canon_root)
            {
                excluded_roots.push(canon_root);
            }
        }
        if excluded_roots
            .iter()
            .any(|root| dir.starts_with(root) || canonical.starts_with(root))
        {
            return Err(err("sensitive_path_denied"));
        }
        let protection = self.inner.snapshot_live_protection()?;
        if protection.contains(dir) || protection.contains(&canonical) {
            return Err(err("harness_path_protected"));
        }
        let mut reader = Self::with_root(&canonical, self.inner.settings.clone(), BTreeMap::new())?;
        {
            let inner = Arc::get_mut(&mut reader.inner).expect("new host is not shared");
            inner.protection = self.inner.protection.clone();
            inner.read_only_external_dir = true;
            inner.excluded_external_roots = excluded_roots;
        }
        // Re-verify the opened root handle after binding so a symlink swap
        // between `canonicalize` and `open_ambient_dir` cannot escape `$HOME`
        // or expose a protected/sensitive directory.
        let opened_root = &reader.inner.root_path;
        if !opened_root.starts_with(&home) && !opened_root.starts_with(&home_canon) {
            return Err(err("outside_workspace"));
        }
        reader
            .inner
            .check_handle_location(reader.inner.root.as_raw_fd(), Path::new("."))?;
        Ok(reader)
    }

    /// Bind one known ordinary file, sharing the live credential and harness exclusions.
    /// This host is used only for a single read. It is never published as a directory source.
    pub(crate) fn selected_file_reader(&self, path: &Path) -> Result<Self, ToolError> {
        if self.inner.selected_read_file.is_some()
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

    pub(crate) fn note_host(dir: &Path, note: NoteFile) -> Result<Self, ToolError> {
        let settings = ToolSettings {
            max_file_bytes: note.max_bytes(),
            ..ToolSettings::default()
        };
        let mut host = Self::with_root(dir, settings, BTreeMap::new())?;
        let inner = Arc::get_mut(&mut host.inner).ok_or_else(|| err("coordination_unavailable"))?;
        inner.note_file = Some(note);
        Ok(host)
    }

    /// Explicit user image input uses the same confined handles, protected-path
    /// rules and change detection as file.read, without interpreting bytes as text.
    pub(crate) fn read_image_source(
        &self,
        source: &crate::images::ImageSource,
    ) -> Result<Vec<u8>, ToolError> {
        source.validate().map_err(format_err)?;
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

    pub fn context_info(&self) -> Value {
        json!({"workspace_root":self.inner.root_path,"display":self.inner.root_alias,"location":self.location().wire_location(),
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
        definitions_with_sources(&self.inner.settings, &self.inner.executor_sources)
    }

    /// Read-only merged executor view for `tool.executors.discover`.
    pub fn executor_info(&self) -> Vec<Value> {
        crate::tools::discovery::executor_view(&self.inner.settings, &self.inner.executor_sources)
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
        check_start(cancel, Some(deadline))?;
        self.prepare_inner(call_id, name, arguments, Some(mode), cancel, deadline)
    }

    fn prepare_inner(
        &self,
        call_id: Uuid,
        name: &str,
        mut arguments: Value,
        mode: Option<PermissionMode>,
        cancel: &CancellationToken,
        deadline: std::time::Instant,
    ) -> Result<PreparedTool, ToolError> {
        crate::tools::cap_read_args(name, &mut arguments);
        if let Some(path) = &self.inner.selected_read_file
            && (name != "file.read"
                || arguments["path"].as_str().map(Path::new) != Some(path.as_path()))
        {
            return Err(err("outside_workspace"));
        }
        if self.inner.read_only_external_dir
            && !matches!(
                name,
                "file.list" | "file.glob" | "file.search" | "file.read"
            )
        {
            return Err(err("outside_workspace"));
        }
        if let Some(note) = self.inner.note_file
            && !note.allows(name, &arguments)
        {
            return Err(err("outside_workspace"));
        }
        // Name suggestions run through the same read admission and filtering
        // as file.list. Never broaden a selected file, note or external scope.
        let missing_read = |error: ToolError, arguments: Value| {
            if error.code != "not_found"
                || self.inner.selected_read_file.is_some()
                || self.inner.read_only_external_dir
                || self.inner.note_file.is_some()
            {
                return Err(error);
            }
            let Some(args) = ListArgs::for_missing_file(&arguments) else {
                return Err(error);
            };
            let target = self
                .inner
                .directory(args.path.as_deref().unwrap_or("."))
                .map_err(|_| error)?;
            Ok(self.seal_prepared(
                call_id,
                name,
                arguments,
                Plan::List { args, target },
                "Suggest similar filenames in the same directory".into(),
            ))
        };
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
            GIT_DIFF_TOOL => (
                Plan::GitDiff(git_diff::parse(&arguments)?),
                Risk::Allow,
                "Read Git changes".into(),
            ),
            "file.read" => {
                let a: ReadArgs = decode(&arguments)?;
                a.validate_range(s.max_file_bytes)?;
                let target = match self.inner.resolve(self.inner.relative(&a.path)?, false) {
                    Ok(target) => target,
                    Err(error) => return missing_read(error, arguments),
                };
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
                let matcher = SearchMatcher::new(
                    &a.query,
                    a.case_mode.unwrap_or(crate::tools::CaseMode::Sensitive),
                    a.mode.unwrap_or(crate::tools::SearchMode::Literal),
                )?;
                let glob = a.glob.as_deref().map(compile_glob).transpose()?;
                let exclude_patterns = a.exclude_globs.as_deref().unwrap_or_default();
                if exclude_patterns.len() > MAX_SEARCH_EXCLUDES {
                    return Err(format_err("invalid_exclude_glob"));
                }
                let exclude_globs = exclude_patterns
                    .iter()
                    .map(|pattern| {
                        compile_glob(pattern).map_err(|_| format_err("invalid_exclude_glob"))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let path = a.path.as_deref().unwrap_or(".");
                let target = match self.inner.directory(path) {
                    Ok(dir) => {
                        check_search_start_path(&dir.resolved)?;
                        SearchTarget::Directory(dir)
                    }
                    Err(e) if e.code == "not_directory" => {
                        let file = self.inner.resolve(self.inner.relative(path)?, false)?;
                        check_search_start_path(&file.resolved)?;
                        SearchTarget::File(file)
                    }
                    Err(error) => return missing_read(error, arguments),
                };
                (
                    Plan::Search {
                        args: a,
                        matcher,
                        glob,
                        exclude_globs,
                        target,
                    },
                    Risk::Allow,
                    "Search workspace UTF-8 file contents literally".into(),
                )
            }
            "file.edit" => {
                let a = EditArgs::parse(&arguments, s.max_file_bytes)?;
                if self.inner.note_file.is_some() && a.edits.iter().any(|e| e.new.contains('\0')) {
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
                if self.inner.note_file.is_some() && a.content.contains('\0') {
                    return Err(format_err("invalid_content"));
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
                let a = CommandArgs::parse(&mut arguments)?;
                a.validate_host_once(name, mode)?;
                if a.description.as_ref().is_some_and(|title| {
                    title.trim().is_empty()
                        || title.chars().count() > 80
                        || title.chars().any(char::is_control)
                }) {
                    return Err(format_err("invalid_command_description"));
                }
                let timeout_ms = a.batch_timeout_ms(name == "command.execute", s.timeout_ms)?;
                let escalation = validate_command_escalation(a.escalate, a.justification)?;
                let escalation_scope = escalation.as_ref().map(|esc| esc.scope);
                let host_once = escalation_scope == Some(CommandEscalation::HostOnce);
                let read_only = mode == Some(PermissionMode::ReadOnly);
                if read_only && escalation_scope == Some(CommandEscalation::Host) {
                    return Err(err("read_only_host_escalation_denied"));
                }
                let count = a.scripts.len();
                let mut total = 0usize;
                let mut scripts = Vec::with_capacity(count);
                let mut preflight = workspace_sandbox::BatchPreflight::default();
                let effective_sandbox_mode = if escalation_scope == Some(CommandEscalation::Network)
                    && mode == Some(PermissionMode::DangerFullAccess)
                {
                    Some(PermissionMode::WorkspaceWrite)
                } else {
                    mode
                };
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
                    let cwd = self.inner.directory(script.cwd.as_deref().unwrap_or("."))?;
                    let env = if host_once {
                        // Host account settings are supplied only at launch, never persisted.
                        BTreeMap::new()
                    } else {
                        freeze_environment(spec, script.env.unwrap_or_default(), |name| {
                            std::env::var_os(name)
                                .map(|value| {
                                    value
                                        .into_string()
                                        .map_err(|_| format_err("invalid_environment"))
                                })
                                .transpose()
                        })?
                    };
                    let program_path = std::fs::canonicalize(&spec.program)
                        .map_err(|_| err("executor_unavailable"))?;
                    let root = &self.inner.root_path;
                    // Trusted configuration paths, metadata only; never argv paths.
                    let m = std::fs::metadata(&spec.program)
                        .map_err(|_| err("executor_unavailable"))?;
                    if !m.is_file() || m.mode() & 0o111 == 0 {
                        return Err(err("executor_unavailable"));
                    }
                    let (mut risk_reasons, sandbox_scope, allow_network) = if host_once {
                        (Vec::new(), None, true)
                    } else if escalation_scope == Some(CommandEscalation::Host) {
                        // Only non-login `bash -c` uses BashMaskedHost startup
                        // receipts: `bash -lc` sources host login profiles before
                        // `$BASH_ENV`, which can alter BASH_ENV or inherit the fd.
                        let host_scope = if workspace_sandbox::bash_view_candidate(
                            &program_path,
                            &script.args,
                            &env,
                        ) && script.args.first().map(String::as_str)
                            == Some("-c")
                        {
                            workspace_sandbox::Scope::BashMaskedHost
                        } else {
                            workspace_sandbox::Scope::MaskedHost
                        };
                        let scope = preflight
                            .verify(
                                &self.inner,
                                host_scope,
                                &cwd,
                                effective_sandbox_mode,
                                true,
                                cancel,
                                end,
                            )
                            .map_err(|error| workspace_sandbox::preflight_error(error, ordinal))?;
                        (Vec::new(), Some(scope), true)
                    } else {
                        let ctx_risks = command_context_risks(&program_path, &env, root);
                        let bash = matches!(
                            effective_sandbox_mode,
                            Some(PermissionMode::ReadOnly | PermissionMode::WorkspaceWrite)
                        ) && workspace_sandbox::bash_view_candidate(
                            &program_path,
                            &script.args,
                            &env,
                        ) && ctx_risks.is_empty();
                        let sandboxed_workspace = !bash
                            && effective_sandbox_mode == Some(PermissionMode::WorkspaceWrite)
                            && workspace_sandbox::workspace_write_candidate(
                                &program_path,
                                &env,
                                root,
                            )
                            && ctx_risks.is_empty();
                        let mut risk_reasons = if bash || sandboxed_workspace {
                            // The verified Bubblewrap mount & network namespace limits
                            // this command rather than brittle per-tool argv heuristics.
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
                        let candidate = if bash {
                            Some(if read_only {
                                workspace_sandbox::Scope::ReadOnlyView
                            } else {
                                workspace_sandbox::Scope::BashWorkspace
                            })
                        } else if sandboxed_workspace {
                            use workspace_sandbox::Scope;
                            // Native Git and Git invoked from Bash must see the same
                            // checkout. The filtered read-only profile excludes .git.
                            Some(
                                match workspace_sandbox::scope(&program_path, &script.args, &env) {
                                    Some(Scope::ReadOnlyWorkspace)
                                        if program_path
                                            .file_name()
                                            .is_some_and(|name| name == "git") =>
                                    {
                                        Scope::Workspace
                                    }
                                    Some(scope) => scope,
                                    None => Scope::Workspace,
                                },
                            )
                        } else {
                            workspace_sandbox::scope(&program_path, &script.args, &env)
                        };
                        let network_escalation =
                            escalation_scope == Some(CommandEscalation::Network);
                        let sandbox_scope = if !network_escalation
                            && mode == Some(PermissionMode::DangerFullAccess)
                        {
                            risk_reasons.push("danger_full_access_host_execution".into());
                            None
                        } else if let Some(scope) = candidate.filter(|_| risk_reasons.is_empty()) {
                            match preflight.verify(
                                &self.inner,
                                scope,
                                &cwd,
                                effective_sandbox_mode,
                                network_escalation,
                                cancel,
                                end,
                            ) {
                                Ok(scope) => Some(scope),
                                Err(error)
                                    if bash
                                        || read_only
                                        || network_escalation
                                        || matches!(error.code, "cancelled" | "timeout") =>
                                {
                                    if bash && !read_only {
                                        return Err(workspace_sandbox::preflight_error(
                                            error, ordinal,
                                        ));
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
                        } else if network_escalation {
                            return Err(err("workspace_sandbox_command_not_supported"));
                        } else {
                            if mode.is_some() && candidate.is_none() {
                                risk_reasons.push("workspace_sandbox_command_not_supported".into());
                            }
                            None
                        };
                        (risk_reasons, sandbox_scope, network_escalation)
                    };
                    // Keep `risk_reasons` sorted/deduped cleanly.
                    risk_reasons.sort();
                    risk_reasons.dedup();
                    check_start(cancel, Some(deadline))?;
                    scripts.push(Script {
                        scratch: None,
                        continue_on_error: script.continue_on_error,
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
                        root_rejection: sandbox_scope
                            .and_then(|scope| preflight.root_rejection(scope)),
                        sandbox_scope,
                        host_once_uid: host_once.then(pa_linux_sandbox::host_env::effective_uid),
                        allow_network,
                    });
                }
                let summary = command_summary(name, &scripts, mode, escalation.as_ref());
                (
                    Plan::Command {
                        scripts,
                        timeout_ms,
                        mode,
                        escalation,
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
        let (risk, risk_reasons) = if self.inner.note_file == Some(NoteFile::Blackboard) {
            (Risk::Allow, vec!["session-local blackboard".into()])
        } else {
            plan_policy(&plan)
        };
        let instruction_scopes = if self.inner.selected_read_file.is_some()
            || self.inner.read_only_external_dir
            || self.inner.note_file.is_some()
        {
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
                return command_not_started(e, vec![], vec![], 0, scripts.len())
                    .with_script_ids(&prepared.arguments);
            }
            return before_start_failure(e);
        }
        if !self.matches_prepared(&prepared) {
            return failure(err("prepared_plan_changed"), "none");
        }
        let ExecutionAdmission { start, before_read } = admission;
        match prepared.plan {
            Plan::GitDiff(query) => {
                let host = Self {
                    inner: self.inner.clone(),
                };
                git_diff::execute(host, query, move || {
                    check_read_preflight(before_read, &cancel, not_after)?;
                    check_start(&cancel, not_after)?;
                    start()
                })
                .await
            }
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
                let result = if names.is_none() {
                    crate::tools::help_index(&tools)
                } else {
                    json!({"tools":tools})
                };
                ToolOutcome {
                    status: "completed".into(),
                    result,
                    effect: "none".into(),
                    artifacts: vec![],
                }
            }
            Plan::Command {
                scripts,
                timeout_ms,
                ..
            } => self
                .inner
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
                .with_script_ids(&prepared.arguments),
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
            Plan::Search {
                args,
                matcher,
                glob,
                exclude_globs,
                target,
            } => {
                let inner = self.inner.clone();
                match tokio::task::spawn_blocking(move || {
                    if let Err(error) = check_read_preflight(before_read, &cancel, not_after) {
                        return before_start_failure(error);
                    }
                    inner.search_files(
                        args,
                        matcher,
                        glob,
                        exclude_globs,
                        target,
                        crate::tools::backend::files::SearchControl {
                            cancel: &cancel,
                            start,
                            not_after,
                        },
                    )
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
