use super::*;
use crate::permission::PermissionMode;

impl Storage {
    pub(crate) fn fork_session(
        &mut self,
        operation_id: Uuid,
        source: Uuid,
        through: Option<Uuid>,
        team_enabled: bool,
        blackboard_enabled: bool,
    ) -> std::result::Result<SessionInfo, RpcError> {
        self.check_healthy()?;
        self.check_retired_operation(operation_id)?;
        if let Some(previous) = self.find_operation(operation_id).map_err(storage_error)? {
            let origin = &previous.event.payload["fork"];
            if previous.workspace_id != self.workspace_id
                || origin["session_id"] != json!(source)
                || (origin["latest"] == true) != through.is_none()
                || through.is_some_and(|id| origin["event_id"] != json!(id))
            {
                return Err(RpcError::new(CONFLICT, "operation_id already used"));
            }
            return self.get_session(previous.session_id);
        }
        self.check_noncreation_operation(operation_id)?;
        self.require_workspace_active()?;
        let metadata = self.session_metadata(source)?;
        if metadata.lifecycle == SessionLifecycle::Deleted {
            return Err(RpcError::new(NOT_FOUND, "session not found"));
        }
        let title = normalized_title(&format!(
            "分支 · {}",
            self.get_session(source)?
                .title
                .chars()
                .take(507)
                .collect::<String>()
        ))?;
        let (anchor, history) = crate::runtime::fork::history(self, source, through)?;
        let digest = creation_digest(self.workspace_id, &title, metadata.selection.as_ref())
            .map_err(storage_error)?;
        let (session, mut op) = self.new_session_operation(
            operation_id,
            title,
            metadata.selection,
            true,
            false,
            digest,
        )?;
        let read_only = metadata.permission_mode == PermissionMode::ReadOnly;
        op.event.payload["fork"] = json!({"session_id":source,"event_id":anchor,"latest":through.is_none(),
            "read_only":read_only,"thinking_level":metadata.thinking_level});
        op.event.checksum = Some(event_digest(&op.event).map_err(storage_error)?);
        // Keep the new row uncommitted until the entire prefix has a durable
        // journal and index. A partial branch must never be visible or resumed.
        let tx = self
            .prepare_transaction(&session, &op, team_enabled, blackboard_enabled)
            .map_err(storage_error)?;
        tx.execute(
            "UPDATE session_metadata SET permission_mode=?1,thinking_level=?2 WHERE session_id=?3",
            params![
                if read_only {
                    "read-only"
                } else {
                    "workspace-write"
                },
                metadata.thinking_level,
                session.id.to_string()
            ],
        )
        .map_err(storage_error)?;
        let path = self.journal_path(session.id);
        let boundary = (|| -> Result<_> {
            private_dir(path.parent().context("missing session directory")?)?;
            let mut file = std::io::BufWriter::new(private_file(&path)?);
            let mut line = Vec::new();
            for (index, mut event) in std::iter::once(op.event.clone()).chain(history).enumerate() {
                if index != 0 {
                    event.session_id = session.id;
                    event.seq = (index + 1).to_string();
                    event.checksum = Some(event_digest(&event)?);
                }
                line.clear();
                serde_json::to_writer(&mut line, &event)?;
                line.push(b'\n');
                ensure!(
                    line.len() <= MAX_LINE_BYTES,
                    "forked event exceeds journal limit"
                );
                file.write_all(&line)?;
            }
            file.flush()?;
            drop(file);
            self.finish_operation_journal(&op, &tx, &self.boundaries, false)
        })()
        .map_err(storage_error)?;
        tx.commit().map_err(|error| {
            self.poisoned.store(true, Ordering::Release);
            operation_error(operation_id, "unknown", error)
        })?;
        self.boundaries.insert(session.id, boundary);
        Ok(session)
    }
}
