//! Workspace lifecycle is independent of session lifecycle.
use super::*;
use crate::workspace_gate::WorkspaceChange;

#[cfg(any(target_os = "linux", windows))]
impl Storage {
    /// The host's registry is a cache. Check the worker's final committed
    /// binding after shutdown, including restores whose reply never arrived.
    pub(crate) fn lock_archived_workspace(
        data: &Path,
        root: &Path,
        id: Uuid,
        revision: u64,
    ) -> Result<std::fs::File> {
        let lock_path = data.join("instance.lock");
        check_private_file(&lock_path)?;
        let lock = private_file(&lock_path)?;
        fs2::FileExt::try_lock_exclusive(&lock)?;
        let db = open::open_readonly_database(data)?;
        let saved: Vec<u8> = db.query_row(
            "SELECT b.canonical_path FROM workspace_bindings b
             JOIN workspaces w ON w.id=b.workspace_id AND w.canonical_path=b.canonical_path
             WHERE w.id=?1 AND w.lifecycle='archived' AND w.revision=?2
               AND NOT EXISTS (SELECT 1 FROM workspaces WHERE id<>?1)",
            params![id.to_string(), revision],
            |row| row.get(0),
        )?;
        ensure!(
            saved == root.as_os_str().as_encoded_bytes()
                || cfg!(windows)
                    && std::str::from_utf8(&saved)
                        .is_ok_and(|path| crate::platform::paths_equal(Path::new(path), root)),
            "workspace binding changed"
        );
        Ok(lock)
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkspaceActionArgs {
    pub workspace_id: Uuid,
    pub operation_id: Uuid,
    pub expected_revision: u64,
    pub confirm: bool,
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../tests/unit/storage/workspaces.rs"]
mod tests;

pub(crate) struct WorkspaceTransition {
    pub response: Value,
    pub sessions: Vec<Uuid>,
    pub changed: bool,
    pub guard: Option<WorkspaceChange>,
}

#[cfg(any(target_os = "linux", windows))]
pub(super) struct RootBinding {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    file: File,
}

#[cfg(any(target_os = "linux", windows))]
impl RootBinding {
    pub(super) fn capture(path: &Path) -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
                .open(path)?;
            let binding = Self {
                path: path.to_path_buf(),
                file,
            };
            binding.check(path)?;
            Ok(binding)
        }
        #[cfg(windows)]
        {
            let binding = Self {
                path: crate::platform::canonicalize_normalized(path)?,
            };
            binding.check(path)?;
            Ok(binding)
        }
    }
    fn check(&self, path: &Path) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let current = fs::symlink_metadata(path)?;
            let held = self.file.metadata()?;
            ensure!(
                path == self.path
                    && current.is_dir()
                    && !current.file_type().is_symlink()
                    && (current.dev(), current.ino()) == (held.dev(), held.ino())
                    && fs::canonicalize(path)? == path,
                "workspace root changed; restart Core before restoring"
            );
            Ok(())
        }
        #[cfg(windows)]
        {
            let current = fs::symlink_metadata(path)?;
            let canonical = crate::platform::canonicalize_normalized(path)?;
            ensure!(
                crate::platform::paths_equal(path, &self.path)
                    && current.is_dir()
                    && !crate::platform::is_reparse_point(&current)
                    && crate::platform::paths_equal(&canonical, &self.path),
                "workspace root changed; restart Core before restoring"
            );
            Ok(())
        }
    }
}

impl Storage {
    fn workspace_management_supported(&self) -> std::result::Result<(), RpcError> {
        if !(21..=DATABASE_SCHEMA_VERSION).contains(&self.schema_version()) {
            return Err(RpcError::new(
                crate::wire::NOT_READY,
                "workspace lifecycle requires a supported schema from 21 onward",
            ));
        }
        Ok(())
    }
    pub(crate) fn require_workspace_active(&self) -> std::result::Result<(), RpcError> {
        self.check_healthy()?;
        let active: bool = self
            .db
            .query_row(
                "SELECT lifecycle='active' FROM workspaces WHERE id=?1",
                [self.workspace_id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        if !active || !self.workspace_gate.is_active() {
            return Err(RpcError::new(CONFLICT, "workspace is archived or changing")
                .with_data(json!({"section":"workspace","code":"workspace_inactive"})));
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn selected_workspace_id(&self) -> Uuid {
        self.workspace_id
    }

    pub(crate) fn workspace_info(&self) -> std::result::Result<Value, RpcError> {
        self.check_healthy()?;
        self.workspace_management_supported()?;
        let (path, lifecycle, revision): (Vec<u8>, String, u64) = self
            .db
            .query_row(
                "SELECT canonical_path,lifecycle,revision FROM workspaces WHERE id=?1",
                [self.workspace_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(storage_error)?;
        Ok(
            json!({"workspace_id":self.workspace_id,"workspace_dir":String::from_utf8_lossy(&path),
            "location":crate::workspace_backend::WorkspaceLocation::LOCAL_WIRE,
            "path_utf8":std::str::from_utf8(&path).is_ok(),"lifecycle":lifecycle,"revision":revision,
            "execution_available":self.workspace_gate.is_active()}),
        )
    }

    pub(crate) fn workspace_list(
        &self,
        lifecycle: Option<&str>,
    ) -> std::result::Result<Value, RpcError> {
        self.check_healthy()?;
        self.workspace_management_supported()?;
        if lifecycle.is_some_and(|v| !matches!(v, "active" | "archived")) {
            return Err(RpcError::invalid_params("unknown workspace lifecycle"));
        }
        let mut q = self.db.prepare("SELECT id,canonical_path,lifecycle,revision FROM workspaces WHERE (?1 IS NULL OR lifecycle=?1) ORDER BY id LIMIT 10001").map_err(storage_error)?;
        let mut rows = q.query([lifecycle]).map_err(storage_error)?;
        let mut items = Vec::new();
        while let Some(row) = rows.next().map_err(storage_error)? {
            if items.len() == 10000 {
                return Err(RpcError::new(
                    CONFLICT,
                    "workspace list exceeds supported bound",
                ));
            }
            let id = uuid_column(row, 0).map_err(storage_error)?;
            let path: Vec<u8> = row.get(1).map_err(storage_error)?;
            items.push(json!({"workspace_id":id,"workspace_dir":String::from_utf8_lossy(&path),"path_utf8":std::str::from_utf8(&path).is_ok(),
                "lifecycle":row.get::<_,String>(2).map_err(storage_error)?,"revision":row.get::<_,u64>(3).map_err(storage_error)?,"current":id==self.workspace_id}));
        }
        Ok(
            json!({"workspaces":items,"current_workspace_id":self.workspace_id,"management_scope":"current_workspace"}),
        )
    }

    fn workspace_busy(&self) -> std::result::Result<Value, RpcError> {
        let id = self.workspace_id.to_string();
        let mut result = json!({"merges": 0});
        for (key, sql) in [
            (
                "runs",
                "SELECT count(*) FROM runs r JOIN sessions s ON s.id=r.session_id WHERE s.workspace_id=?1 AND r.status IN ('active','waiting_approval')",
            ),
            (
                "members",
                "SELECT count(*) FROM team_member_runs r JOIN teams t ON t.id=r.team_id JOIN sessions s ON s.id=t.root_session_id WHERE s.workspace_id=?1 AND r.status='running'",
            ),
            (
                "dispatches",
                "SELECT count(*) FROM team_task_dispatches d JOIN teams t ON t.id=d.team_id JOIN sessions s ON s.id=t.root_session_id WHERE s.workspace_id=?1 AND d.status IN ('dispatched','running')",
            ),
            (
                "jobs",
                "SELECT count(*) FROM background_jobs j JOIN sessions s ON s.id=j.session_id WHERE s.workspace_id=?1 AND j.status IN ('starting','running','cancelling')",
            ),
            (
                "pending_creations",
                "SELECT count(*) FROM operations WHERE workspace_id=?1 AND state!='completed'",
            ),
            (
                "pending_audits",
                "SELECT count(*) FROM business_audits WHERE workspace_id=?1 AND state!='completed'",
            ),
        ] {
            result[key] = json!(
                self.db
                    .query_row(sql, [&id], |r| r.get::<_, u64>(0))
                    .map_err(storage_error)?
            );
        }
        Ok(result)
    }

    fn validate_workspace_restore(&self) -> std::result::Result<(), RpcError> {
        #[cfg(any(target_os = "linux", windows))]
        {
            let path: Vec<u8> = self
                .db
                .query_row(
                    "SELECT canonical_path FROM workspaces WHERE id=?1",
                    [self.workspace_id.to_string()],
                    |r| r.get(0),
                )
                .map_err(storage_error)?;
            let occupied: Option<Uuid> = self.db.query_row(
                "SELECT id FROM workspaces WHERE canonical_path=?1 AND id!=?2 AND lifecycle='active' LIMIT 1",
                params![&path,self.workspace_id.to_string()], |r| uuid_column(r,0),
            ).optional().map_err(storage_error)?;
            #[cfg(windows)]
            let occupied = match occupied {
                Some(id) => Some(id),
                None => {
                    let mut found = None;
                    if let Ok(wanted) = std::str::from_utf8(&path) {
                        let mut stmt = self
                            .db
                            .prepare(
                                "SELECT id, canonical_path FROM workspaces WHERE id!=?1 AND lifecycle='active'",
                            )
                            .map_err(storage_error)?;
                        let mut rows = stmt
                            .query([self.workspace_id.to_string()])
                            .map_err(storage_error)?;
                        while let Some(row) = rows.next().map_err(storage_error)? {
                            let stored_bytes: Vec<u8> = row.get(1).map_err(storage_error)?;
                            if let Ok(stored) = std::str::from_utf8(&stored_bytes)
                                && crate::platform::paths_equal(
                                    Path::new(stored),
                                    Path::new(wanted),
                                )
                            {
                                found = Some(uuid_column(row, 0).map_err(storage_error)?);
                                break;
                            }
                        }
                    }
                    found
                }
            };
            if let Some(id) = occupied {
                return Err(RpcError::new(CONFLICT,"workspace path already has another active identity")
                    .with_data(json!({"section":"workspace","code":"workspace_path_occupied","workspace_id":id})));
            }
            let text = std::str::from_utf8(&path)
                .map_err(|_| RpcError::new(CONFLICT, "workspace root must be UTF-8"))?;
            let owner =
                crate::workspace_settings::WorkspaceSettings::new(&self.data_dir, Path::new(text));
            let validated = owner.validate_user_path(text).map_err(|e| {
                RpcError::new(CONFLICT, format!("workspace root is invalid: {}", e.code()))
            })?;
            if !crate::platform::paths_equal(Path::new(&validated), Path::new(text)) {
                return Err(RpcError::new(
                    CONFLICT,
                    "workspace canonical path changed; use offline relocation",
                ));
            }
            let held = self
                .workspace_root
                .as_ref()
                .ok_or_else(|| RpcError::new(CONFLICT, "workspace root is not bound"))?;
            held.check(Path::new(text)).map_err(|_| {
                RpcError::new(
                    CONFLICT,
                    "workspace root changed; restart Core or use offline relocation",
                )
            })?;
            Ok(())
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        Err(RpcError::new(
            CONFLICT,
            "workspace lifecycle is currently supported on Linux and Windows only",
        ))
    }

    /// The returned guard keeps execution closed until the caller invalidates
    /// in-memory session controls and revokes session-bound Grants.
    pub(crate) fn change_workspace(
        &mut self,
        args: WorkspaceActionArgs,
        archived: bool,
        actor: &str,
    ) -> std::result::Result<WorkspaceTransition, RpcError> {
        self.check_healthy()?;
        self.workspace_management_supported()?;
        if args.workspace_id != self.workspace_id || args.workspace_id.is_nil() {
            return Err(RpcError::new(
                NOT_FOUND,
                "workspace is not the current identity",
            ));
        }
        if !args.confirm
            || args.operation_id.is_nil()
            || args.expected_revision == 0
            || args.expected_revision > i64::MAX as u64
        {
            return Err(RpcError::invalid_params(
                "confirm, operation_id and a valid expected_revision are required",
            ));
        }
        let digest = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&json!({"args":args,"archived":archived,"actor":actor}))
                    .map_err(storage_error)?
            )
        );
        let old: Option<(String, String)> = self
            .db
            .query_row(
                "SELECT digest,result_json FROM workspace_actions WHERE operation_id=?1",
                [args.operation_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(storage_error)?;
        if let Some((prior, response)) = old {
            if prior != digest {
                return Err(RpcError::new(
                    CONFLICT,
                    "operation_id has different workspace action parameters",
                ));
            }
            let _ready = self.workspace_gate.observe()?;
            return Ok(WorkspaceTransition {
                response: serde_json::from_str(&response).map_err(storage_error)?,
                sessions: Vec::new(),
                changed: false,
                guard: None,
            });
        }
        self.check_new_operation(args.operation_id)?;
        let mut guard = self.workspace_gate.begin_change()?;
        let before = self.workspace_info()?;
        let revision = before["revision"]
            .as_u64()
            .ok_or_else(|| storage_error("invalid workspace revision"))?;
        if revision != args.expected_revision {
            return Err(RpcError::new(CONFLICT, "workspace revision changed")
                .with_data(json!({"section":"workspace","code":"workspace_revision_mismatch"})));
        }
        let changed = (before["lifecycle"] == "archived") != archived;
        let sessions = {
            let mut query = self
                .db
                .prepare("SELECT id FROM sessions WHERE workspace_id=?1 ORDER BY id LIMIT 10001")
                .map_err(storage_error)?;
            query
                .query_map([self.workspace_id.to_string()], |row| uuid_column(row, 0))
                .map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage_error)?
        };
        if sessions.len() > 10000 {
            return Err(RpcError::new(
                CONFLICT,
                "workspace session inventory exceeds supported bound",
            ));
        }
        if changed {
            let busy = self.workspace_busy()?;
            if busy
                .as_object()
                .is_none_or(|v| v.values().any(|n| n.as_u64().is_none_or(|n| n != 0)))
            {
                return Err(RpcError::new(
                    crate::wire::BUSY,
                    "workspace has active execution, recovery or a pending merge",
                )
                .with_data(json!({"section":"workspace","code":"workspace_busy","busy":busy})));
            }
            if !archived {
                self.validate_workspace_restore()?;
            }
            if revision == i64::MAX as u64 {
                return Err(RpcError::new(CONFLICT, "workspace revision exhausted"));
            }
        }
        let lifecycle = if archived { "archived" } else { "active" };
        let mut info = before;
        info["lifecycle"] = json!(lifecycle);
        info["revision"] = json!(revision + u64::from(changed));
        info["execution_available"] = json!(!archived);
        let response = json!({"workspace":info,"operation_id":args.operation_id,"changed":changed,"requires_resume":true});
        let result = (|| {
            let tx = self
                .db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(storage_error)?;
            if changed {
                if archived {
                    let exhausted:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM session_controls c JOIN sessions s ON s.id=c.session_id WHERE s.workspace_id=?1 AND c.revision=9223372036854775807)",[self.workspace_id.to_string()],|r|r.get(0)).map_err(storage_error)?;
                    if exhausted {
                        return Err(RpcError::new(
                            CONFLICT,
                            "session control revision exhausted",
                        ));
                    }
                    tx.execute("INSERT INTO session_controls(session_id,revision,user_stopped,budget_exhausted,needs_review)
                        SELECT id,1,1,0,0 FROM sessions WHERE workspace_id=?1
                        ON CONFLICT(session_id) DO UPDATE SET user_stopped=1,revision=session_controls.revision+1",[self.workspace_id.to_string()]).map_err(storage_error)?;
                }
                let count=tx.execute("UPDATE workspaces SET lifecycle=?1,revision=revision+1 WHERE id=?2 AND revision=?3",params![lifecycle,self.workspace_id.to_string(),revision]).map_err(storage_error)?;
                if count != 1 {
                    return Err(RpcError::new(CONFLICT, "workspace changed before commit"));
                }
            }
            tx.execute("INSERT INTO workspace_actions(operation_id,workspace_id,digest,actor,result_json,created_at) VALUES(?1,?2,?3,?4,?5,?6)",
                params![args.operation_id.to_string(),self.workspace_id.to_string(),digest,actor,serde_json::to_string(&response).map_err(storage_error)?,now_timestamp()]).map_err(storage_error)?;
            tx.commit().map_err(storage_error)
        })();
        self.business_result(result)?;
        self.history_index.remove_workspace(self.workspace_id);
        guard.committed(archived)?;
        Ok(WorkspaceTransition {
            response,
            sessions,
            changed,
            guard: Some(guard),
        })
    }
}
