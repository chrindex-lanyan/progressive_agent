//! Storage lifecycle responsibilities.
use super::*;
use crate::permission::PermissionMode;

impl Storage {
    pub fn list_all_sessions(&self) -> std::result::Result<Vec<SessionInfo>, RpcError> {
        self.check_healthy()?;
        self.list_workspace_sessions().map_err(storage_error)
    }

    pub fn list_sessions_lifecycle(
        &self,
        lifecycle: Option<SessionLifecycle>,
    ) -> std::result::Result<Vec<SessionInfo>, RpcError> {
        let mut result = Vec::new();
        for session in self.list_all_sessions()? {
            let metadata = self.session_metadata(session.id)?;
            if lifecycle.is_none_or(|wanted| metadata.lifecycle == wanted) {
                result.push(session);
            }
        }
        Ok(result)
    }

    pub fn session_metadata(
        &self,
        session: Uuid,
    ) -> std::result::Result<SessionMetadata, RpcError> {
        self.session_metadata_in_workspace(session, self.workspace_id)
    }

    pub(super) fn session_metadata_in_workspace(
        &self,
        session: Uuid,
        workspace: Uuid,
    ) -> std::result::Result<SessionMetadata, RpcError> {
        self.session_in_workspace(session, workspace)?;
        let columns = self.session_metadata_columns()?;
        let mut statement = self
            .db
            .prepare_cached(&format!(
                "SELECT {columns} FROM session_metadata m WHERE m.session_id=?1"
            ))
            .map_err(storage_error)?;
        let mut rows = statement
            .query([session.to_string()])
            .map_err(storage_error)?;
        let row = rows
            .next()
            .map_err(storage_error)?
            .ok_or_else(|| storage_error(rusqlite::Error::QueryReturnedNoRows))?;
        Self::session_metadata_from_row(row, 0, session)
    }

    pub(super) fn session_metadata_columns(&self) -> std::result::Result<String, RpcError> {
        // Only a successfully observed old schema can use the offline projection.
        // A failed header read must never replace a persisted restriction.
        let schema_version = self.try_schema_version().map_err(storage_error)?;
        let thinking = if schema_version >= 29 {
            "m.thinking_level"
        } else {
            "NULL"
        };
        let permission = if schema_version >= 33 {
            "m.permission_mode"
        } else {
            "'workspace-write'"
        };
        Ok(format!(
            "m.lifecycle,m.selection_json,m.system_prompt,m.prompt_mode,m.revision,{thinking},{permission}"
        ))
    }

    pub(super) fn session_metadata_from_row(
        row: &Row<'_>,
        offset: usize,
        session: Uuid,
    ) -> std::result::Result<SessionMetadata, RpcError> {
        let lifecycle: String = row.get(offset).map_err(storage_error)?;
        let selection: Option<String> = row.get(offset + 1).map_err(storage_error)?;
        let system_prompt: Option<String> = row.get(offset + 2).map_err(storage_error)?;
        let prompt_mode: String = row.get(offset + 3).map_err(storage_error)?;
        let revision = row.get(offset + 4).map_err(storage_error)?;
        let thinking_level: Option<String> = row.get(offset + 5).map_err(storage_error)?;
        let permission_mode = row.get(offset + 6).map_err(storage_error)?;
        let lifecycle = match lifecycle.as_str() {
            "active" => SessionLifecycle::Active,
            "archived" => SessionLifecycle::Archived,
            "deleted" => SessionLifecycle::Deleted,
            _ => return Err(storage_error("invalid persisted lifecycle")),
        };
        let prompt_mode = match prompt_mode.as_str() {
            "override" => crate::prompts::PromptMode::Override,
            "append" => crate::prompts::PromptMode::Append,
            _ => return Err(storage_error("invalid persisted prompt mode")),
        };
        if system_prompt.is_none() && prompt_mode != crate::prompts::PromptMode::Override {
            return Err(storage_error("append mode requires a persisted prompt"));
        }
        let selection = selection
            .as_deref()
            .map(decode_business::<ModelSelection>)
            .transpose()?;
        if let Some(selection) = &selection {
            validate_selection(selection)?;
        }
        if system_prompt
            .as_ref()
            .is_some_and(|prompt| prompt.len() > MAX_INPUT_BYTES)
        {
            return Err(storage_error("invalid persisted prompt length"));
        }
        if thinking_level
            .as_ref()
            .is_some_and(|level| selection.is_none() || !crate::providers::catalog::valid_id(level))
        {
            return Err(storage_error("invalid persisted thinking level"));
        }
        Ok(SessionMetadata {
            session_id: session,
            lifecycle,
            selection,
            thinking_level,
            system_prompt,
            prompt_mode,
            permission_mode: serde_json::from_value(Value::String(permission_mode))
                .map_err(storage_error)?,
            revision,
        })
    }

    /// Commit timestamp of the archive action that currently owns the session's
    /// lifecycle, derived from the frozen session-action audits that startup
    /// already checks against `session_metadata`. A retention window must be
    /// measured from this immutable fact; a mutable copy could be reset by a
    /// database edit without any journal evidence.
    pub fn session_archived_at(
        &self,
        session: Uuid,
    ) -> std::result::Result<Option<String>, RpcError> {
        self.check_healthy()?;
        let lifecycle = self.session_metadata(session)?.lifecycle;
        self.archived_at_for(session, lifecycle)
    }

    /// Same derivation for a caller that already read the metadata row.
    pub(super) fn archived_at_for(
        &self,
        session: Uuid,
        lifecycle: SessionLifecycle,
    ) -> std::result::Result<Option<String>, RpcError> {
        if lifecycle != SessionLifecycle::Archived {
            return Ok(None);
        }
        // The last lifecycle transition is the one that owns the current state;
        // ordering by rowid matches the fold `validate_metadata_history` checks.
        let derived: Option<(Option<String>, Option<String>)> = self
            .db
            .query_row(
                "SELECT json_extract(result_json,'$.action.type'),json_extract(result_json,'$.created_at')
                 FROM business_audits
                 WHERE session_id=?1 AND kind='session_action' AND json_valid(result_json)
                   AND json_extract(result_json,'$.action.type') IN ('archive','restore','delete')
                 ORDER BY rowid DESC LIMIT 1",
                [session.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(storage_error)?;
        match derived {
            Some((Some(action), Some(created_at)))
                if action == "archive"
                    && chrono::DateTime::parse_from_rfc3339(&created_at).is_ok() =>
            {
                Ok(Some(created_at))
            }
            // Fail closed: an archived row without its frozen action means the
            // materialized metadata and the journal evidence disagree.
            _ => Err(storage_error(
                "archived session has no validated archive action",
            )),
        }
    }

    pub(super) fn require_active(&self, session: Uuid) -> std::result::Result<(), RpcError> {
        self.require_workspace_active()?;
        if self.session_metadata(session)?.lifecycle != SessionLifecycle::Active {
            return Err(RpcError::new(CONFLICT, "session is not active"));
        }
        Ok(())
    }

    pub(super) fn require_active_in_workspace(
        &self,
        session: Uuid,
        workspace: Uuid,
    ) -> std::result::Result<(), RpcError> {
        if workspace == self.workspace_id {
            return self.require_active(session);
        }
        self.check_healthy()?;
        let active: bool = self
            .db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM workspaces WHERE id=?1 AND lifecycle='active')",
                [workspace.to_string()],
                |r| r.get(0),
            )
            .map_err(storage_error)?;
        if !active
            || self
                .session_metadata_in_workspace(session, workspace)?
                .lifecycle
                != SessionLifecycle::Active
        {
            return Err(RpcError::new(
                CONFLICT,
                "source workspace or session is not active",
            ));
        }
        Ok(())
    }

    pub(crate) fn require_no_active_run(&self, session: Uuid) -> std::result::Result<(), RpcError> {
        self.get_session(session)?;
        let active: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=?1 AND status IN ('active','waiting_approval'))",
            [session.to_string()], |r| r.get(0),
        ).map_err(storage_error)?;
        if active {
            return Err(RpcError::new(
                CONFLICT,
                "session has an active or waiting approval run",
            ));
        }
        Ok(())
    }

    pub(super) fn check_retired_operation(
        &self,
        operation: Uuid,
    ) -> std::result::Result<(), RpcError> {
        let retired: bool = self.db.query_row("SELECT EXISTS(SELECT 1 FROM retired_operation_ids WHERE id=?1 UNION ALL SELECT 1 FROM session_retirements WHERE operation_id=?1 OR session_id=?1)", [operation.to_string()], |r| r.get(0)).map_err(storage_error)?;
        if retired {
            return Err(RpcError::new(
                CONFLICT,
                "operation_id belongs to a retired session",
            ));
        }
        Ok(())
    }

    pub(super) fn check_noncreation_operation(
        &self,
        operation: Uuid,
    ) -> std::result::Result<(), RpcError> {
        self.check_retired_operation(operation)?;
        // Progress operation identities are committed journal facts. The verified
        // cache is rebuilt on open, so later business operations cannot reuse them.
        if self
            .committed_event(operation)
            .map_err(storage_error)?
            .is_some_and(|event| event.kind == "progress.updated")
        {
            return Err(RpcError::new(
                CONFLICT,
                "operation_id belongs to a progress update",
            ));
        }
        let used: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM business_audits WHERE operation_id=?1 UNION ALL SELECT 1 FROM inputs WHERE operation_id=?1 UNION ALL SELECT 1 FROM verification_aliases WHERE operation_id=?1 UNION ALL SELECT 1 FROM team_messages WHERE id=?1 UNION ALL SELECT 1 FROM background_jobs WHERE id=?1 UNION ALL SELECT 1 FROM user_question_answer_operations WHERE operation_id=?1 UNION ALL SELECT 1 FROM workspace_actions WHERE operation_id=?1)",
            [operation.to_string()], |r| r.get(0),
        ).map_err(storage_error)?;
        if used {
            return Err(RpcError::new(
                CONFLICT,
                "operation_id belongs to another operation",
            ));
        }
        Ok(())
    }

    pub(super) fn check_new_operation(&self, operation: Uuid) -> std::result::Result<(), RpcError> {
        if operation.is_nil() {
            return Err(RpcError::invalid_params("nil operation_id"));
        }
        self.check_noncreation_operation(operation)?;
        if self
            .find_operation(operation)
            .map_err(storage_error)?
            .is_some()
        {
            return Err(RpcError::new(
                CONFLICT,
                "operation_id belongs to a creation operation",
            ));
        }
        Ok(())
    }

    pub(super) fn find_business_audit(
        &self,
        operation: Uuid,
    ) -> std::result::Result<Option<BusinessAudit>, RpcError> {
        self.db.query_row(
            "SELECT operation_id,workspace_id,session_id,kind,call_id,event_id,result_json,draft_json,state
             FROM business_audits WHERE operation_id=?1 OR operation_id=(SELECT canonical_operation_id FROM verification_aliases WHERE operation_id=?1)",
            [operation.to_string()], |r| Ok(BusinessAudit {
                operation_id: uuid_column(r,0)?, workspace_id: uuid_column(r,1)?, session_id: uuid_column(r,2)?,
                kind:r.get(3)?, call_id:optional_uuid_column(r,4)?, event_id:uuid_column(r,5)?,
                result_json:r.get(6)?, draft_json:r.get(7)?, state:r.get(8)?,
            }),
        ).optional().map_err(storage_error)
    }

    pub fn session_action_status(
        &self,
        operation: Uuid,
    ) -> std::result::Result<Option<SessionActionRecord>, RpcError> {
        self.check_healthy()?;
        let Some(audit) = self.find_business_audit(operation)? else {
            return Ok(None);
        };
        if audit.workspace_id != self.workspace_id || audit.kind != "session_action" {
            return Err(RpcError::new(
                CONFLICT,
                "operation_id belongs to another scope or operation",
            ));
        }
        self.get_session(audit.session_id)?;
        Ok(Some(decode_business(&audit.result_json)?))
    }

    pub fn apply_session_action(
        &mut self,
        session: Uuid,
        operation: Uuid,
        action: SessionAction,
    ) -> std::result::Result<SessionActionRecord, RpcError> {
        self.apply_session_action_inner(session, operation, action, false)
    }

    /// Only the runtime calls this, after checking history and the admitted model
    /// under this same Store lock. Lifecycle and prompt changes remain exclusive.
    pub(crate) fn apply_live_session_settings(
        &mut self,
        session: Uuid,
        operation: Uuid,
        action: SessionAction,
    ) -> std::result::Result<SessionActionRecord, RpcError> {
        if !matches!(
            action,
            SessionAction::SelectModel { .. } | SessionAction::SetThinkingLevel { .. }
        ) {
            return Err(RpcError::invalid_params("not a live session setting"));
        }
        self.apply_session_action_inner(session, operation, action, true)
    }

    fn apply_session_action_inner(
        &mut self,
        session: Uuid,
        operation: Uuid,
        action: SessionAction,
        live: bool,
    ) -> std::result::Result<SessionActionRecord, RpcError> {
        self.get_session(session)?;
        validate_action(&action)?;
        if let Some(old) = self.session_action_status(operation)? {
            if old.session_id != session || old.action != action {
                return Err(RpcError::new(
                    CONFLICT,
                    "session action operation has different parameters",
                ));
            }
            self.finish_business_audit(operation)?;
            return Ok(old);
        }
        self.check_new_operation(operation)?;
        if !live {
            self.require_no_active_run(session)?;
        }
        let mut metadata = self.session_metadata(session)?;
        match &action {
            SessionAction::Archive => metadata.lifecycle = SessionLifecycle::Archived,
            SessionAction::Delete => metadata.lifecycle = SessionLifecycle::Deleted,
            SessionAction::Restore => metadata.lifecycle = SessionLifecycle::Active,
            SessionAction::SelectModel { selection } => {
                self.require_active(session)?;
                if metadata.selection.as_ref() != Some(selection) {
                    metadata.thinking_level = None;
                }
                metadata.selection = Some(selection.clone());
            }
            SessionAction::SetThinkingLevel {
                level,
                expected_revision,
            } => {
                self.require_active(session)?;
                check_thinking_revision(&metadata, *expected_revision)?;
                if metadata.selection.is_none() {
                    return Err(RpcError::new(
                        CONFLICT,
                        "select a model before changing its thinking level",
                    ));
                }
                metadata.thinking_level = level.clone();
            }
            SessionAction::SetPrompt { prompt, mode } => {
                self.require_active(session)?;
                metadata.system_prompt = prompt.clone();
                metadata.prompt_mode = *mode;
            }
            SessionAction::SetPermissionMode {
                mode,
                expected_revision,
                ..
            } => {
                self.require_active(session)?;
                check_permission_revision(&metadata, *expected_revision)?;
                metadata.permission_mode = *mode;
            }
        }
        metadata.revision = metadata
            .revision
            .checked_add(1)
            .filter(|v| *v <= i64::MAX as u64)
            .ok_or_else(|| storage_error("session metadata revision exhausted"))?;
        let record = SessionActionRecord {
            operation_id: operation,
            session_id: session,
            action,
            metadata,
            event_id: Uuid::new_v4(),
            created_at: now_timestamp(),
        };
        let draft = action_draft(&record);
        let result = (|| -> std::result::Result<(), RpcError> {
            let result_json = serde_json::to_string(&record).map_err(storage_error)?;
            let draft_json = serde_json::to_string(&draft).map_err(storage_error)?;
            let selection_json = record
                .metadata
                .selection
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(storage_error)?;
            let tx = self.db.transaction().map_err(storage_error)?;
            let changed = tx.execute(
                "UPDATE session_metadata SET lifecycle=?1,selection_json=?2,system_prompt=?3,prompt_mode=?4,revision=?5,thinking_level=?8,permission_mode=?9 WHERE session_id=?6 AND revision=?7",
                params![lifecycle_name(record.metadata.lifecycle),selection_json,record.metadata.system_prompt,if record.metadata.prompt_mode == crate::prompts::PromptMode::Append { "append" } else { "override" },record.metadata.revision,session.to_string(),record.metadata.revision-1,record.metadata.thinking_level,permission_mode_name(record.metadata.permission_mode)],
            ).map_err(storage_error)?;
            if changed != 1 {
                return Err(storage_error("session metadata revision changed"));
            }
            tx.execute("INSERT INTO business_audits(operation_id,workspace_id,session_id,kind,event_id,result_json,draft_json,state)
                VALUES (?1,?2,?3,'session_action',?4,?5,?6,'prepared')",
                params![operation.to_string(),self.workspace_id.to_string(),session.to_string(),record.event_id.to_string(),result_json,draft_json],
            ).map_err(storage_error)?;
            tx.commit().map_err(storage_error)
        })();
        self.business_result(result)?;
        self.finish_business_audit(operation)?;
        Ok(record)
    }

    pub fn list_verifications(
        &self,
        session: Uuid,
    ) -> std::result::Result<Vec<VerificationRecord>, RpcError> {
        self.get_session(session)?;
        let mut stmt = self.db.prepare("SELECT result_json FROM business_audits WHERE workspace_id=?1 AND session_id=?2 AND kind='verification' ORDER BY rowid").map_err(storage_error)?;
        let rows = stmt
            .query_map(
                params![self.workspace_id.to_string(), session.to_string()],
                |r| r.get::<_, String>(0),
            )
            .map_err(storage_error)?;
        rows.map(|row| decode_business(&row.map_err(storage_error)?))
            .collect()
    }

    pub fn verification_status(
        &self,
        session: Uuid,
        operation: Uuid,
    ) -> std::result::Result<Option<VerificationRecord>, RpcError> {
        self.get_session(session)?;
        let Some(audit) = self.find_business_audit(operation)? else {
            return Ok(None);
        };
        if audit.workspace_id != self.workspace_id
            || audit.session_id != session
            || audit.kind != "verification"
        {
            return Err(RpcError::new(
                CONFLICT,
                "verification operation belongs to another scope or operation",
            ));
        }
        Ok(Some(decode_business(&audit.result_json)?))
    }

    pub(super) fn require_verification_fence(
        &self,
        session: Uuid,
    ) -> std::result::Result<(), RpcError> {
        self.require_active(session)?;
        self.require_no_active_run(session)?;
        if !self.controls(session)?.user_stopped {
            return Err(RpcError::new(
                CONFLICT,
                "operator verification requires the durable user stop fence",
            ));
        }
        Ok(())
    }

    pub(super) fn validate_primary(
        &self,
        session: Uuid,
        call: Uuid,
        primary: Uuid,
    ) -> std::result::Result<(), RpcError> {
        let event = self.event_status(session, primary)?.ok_or_else(|| {
            RpcError::new(CONFLICT, "verification requires a committed primary result")
        })?;
        let expected_call = serde_json::to_value(call).map_err(storage_error)?;
        let unknown = event.payload.get("effect").and_then(Value::as_str) == Some("unknown")
            || matches!(
                event.payload.get("status").and_then(Value::as_str),
                Some("unknown" | "outcome_unknown")
            );
        if event.kind != "tool.result"
            || event.payload.get("call_id") != Some(&expected_call)
            || !unknown
            || event
                .payload
                .get("primary_result_event_id")
                .is_some_and(|id| id != &json!(primary))
        {
            return Err(RpcError::new(
                CONFLICT,
                "verification requires the matching unknown tool.result",
            ));
        }
        Ok(())
    }

    pub fn record_verification(
        &mut self,
        session: Uuid,
        operation: Uuid,
        call_id: Uuid,
        primary_event_id: Uuid,
        resolution: VerificationResolution,
        evidence: &str,
    ) -> std::result::Result<VerificationRecord, RpcError> {
        self.get_session(session)?;
        if operation.is_nil()
            || call_id.is_nil()
            || primary_event_id.is_nil()
            || evidence.trim().is_empty()
            || evidence.len() > 16 * 1024
        {
            return Err(RpcError::invalid_params(
                "verification requires nonnil IDs and nonblank evidence of at most 16 KiB",
            ));
        }
        let matches = |old: &VerificationRecord| {
            old.session_id == session
                && old.call_id == call_id
                && old.primary_event_id == primary_event_id
                && old.resolution == resolution
                && old.evidence == evidence
        };
        if let Some(old) = self.verification_status(session, operation)? {
            if !matches(&old) {
                return Err(RpcError::new(
                    CONFLICT,
                    "verification operation has different parameters",
                ));
            }
            self.finish_business_audit(old.operation_id)?;
            return Ok(old);
        }
        self.check_new_operation(operation)?;
        self.require_verification_fence(session)?;
        if let Some(old) = self
            .list_verifications(session)?
            .into_iter()
            .find(|r| r.call_id == call_id)
        {
            if !matches(&old) {
                return Err(RpcError::new(
                    CONFLICT,
                    "call already has a different final verification",
                ));
            }
            self.finish_business_audit(old.operation_id)?;
            let result = self.db.execute("INSERT INTO verification_aliases(operation_id,canonical_operation_id) VALUES (?1,?2)",
                params![operation.to_string(),old.operation_id.to_string()]).map(|_| ()).map_err(storage_error);
            self.business_result(result)?;
            return Ok(old);
        }
        self.validate_primary(session, call_id, primary_event_id)?;
        let record = VerificationRecord {
            operation_id: operation,
            session_id: session,
            call_id,
            primary_event_id,
            resolution,
            evidence: evidence.into(),
            created_at: now_timestamp(),
            event_id: Uuid::new_v4(),
            input_id: Uuid::new_v4(),
        };
        let draft = verification_draft(&record);
        let result = (|| -> std::result::Result<(), RpcError> {
            let result_json = serde_json::to_string(&record).map_err(storage_error)?;
            let draft_json = serde_json::to_string(&draft).map_err(storage_error)?;
            let tx = self.db.transaction().map_err(storage_error)?;
            tx.execute("INSERT INTO business_audits(operation_id,workspace_id,session_id,kind,call_id,event_id,result_json,draft_json,state)
                VALUES (?1,?2,?3,'verification',?4,?5,?6,?7,'prepared')",
                params![operation.to_string(),self.workspace_id.to_string(),session.to_string(),call_id.to_string(),record.event_id.to_string(),result_json,draft_json],
            ).map_err(storage_error)?;
            tx.execute("INSERT INTO inputs(id,session_id,operation_id,content,created_at,origin) VALUES (?1,?2,?3,?4,?5,'operator_verification')",
                params![record.input_id.to_string(),session.to_string(),operation.to_string(),verification_content(&record),record.created_at],
            ).map_err(storage_error)?;
            tx.commit().map_err(storage_error)
        })();
        self.business_result(result)?;
        self.finish_business_audit(operation)?;
        Ok(record)
    }

    pub(super) fn finish_business_audit(
        &mut self,
        operation: Uuid,
    ) -> std::result::Result<(), RpcError> {
        let result = self.finish_business_audit_inner(operation);
        // SQL preparation has already committed: even a before-write append rejection
        // leaves durable business state requiring recovery, so fail closed.
        if result.is_err() {
            self.poisoned.store(true, Ordering::Release);
        }
        result
    }

    pub(super) fn finish_business_audit_inner(
        &mut self,
        operation: Uuid,
    ) -> std::result::Result<(), RpcError> {
        let audit = self
            .find_business_audit(operation)?
            .ok_or_else(|| storage_error("business audit missing"))?;
        let owner = self.get_session(audit.session_id)?;
        if owner.workspace_id != audit.workspace_id || audit.workspace_id != self.workspace_id {
            return Err(storage_error("business audit scope mismatch"));
        }
        let mut legacy_default_prompt_mode = false;
        let expected = match audit.kind.as_str() {
            "session_action" => {
                self.history_index
                    .remove_session(audit.workspace_id, audit.session_id);
                let raw_result: Value = decode_business(&audit.result_json)?;
                let record: SessionActionRecord = decode_business(&audit.result_json)?;
                validate_action(&record.action)?;
                if record.operation_id != audit.operation_id
                    || record.session_id != audit.session_id
                    || record.event_id != audit.event_id
                    || record.metadata.session_id != audit.session_id
                    || record.metadata.revision == 0
                    || audit.call_id.is_some()
                {
                    return Err(storage_error("session action identity mismatch"));
                }
                legacy_default_prompt_mode = record.metadata.prompt_mode
                    == crate::prompts::PromptMode::Override
                    && raw_result["metadata"].get("prompt_mode").is_none();
                action_draft(&record)
            }
            "verification" => {
                let record: VerificationRecord = decode_business(&audit.result_json)?;
                if record.operation_id != audit.operation_id
                    || record.session_id != audit.session_id
                    || record.event_id != audit.event_id
                    || Some(record.call_id) != audit.call_id
                    || record.evidence.trim().is_empty()
                    || record.evidence.len() > 16 * 1024
                {
                    return Err(storage_error("verification identity mismatch"));
                }
                self.validate_primary(record.session_id, record.call_id, record.primary_event_id)?;
                let input = self
                    .list_inputs(record.session_id)?
                    .into_iter()
                    .find(|r| r.id == record.input_id)
                    .ok_or_else(|| storage_error("verification inbox is missing"))?;
                if input.operation_id != record.operation_id
                    || input.origin != InputOrigin::OperatorVerification
                    || input.content != verification_content(&record)
                    || input.created_at != record.created_at
                {
                    return Err(storage_error(
                        "verification inbox differs from prepared record",
                    ));
                }
                verification_draft(&record)
            }
            _ => return Err(storage_error("unsupported business audit kind")),
        };
        let draft: EventDraft = decode_business(&audit.draft_json)?;
        let actual = serde_json::to_value(&draft).map_err(storage_error)?;
        let mut expected_value = serde_json::to_value(&expected).map_err(storage_error)?;
        if legacy_default_prompt_mode
            && actual["payload"]["metadata"].get("prompt_mode").is_none()
            && let Some(metadata) = expected_value["payload"]["metadata"].as_object_mut()
        {
            metadata.remove("prompt_mode");
        }
        if actual != expected_value {
            return Err(storage_error("prepared business audit draft mismatch"));
        }
        if audit.state == "completed" {
            let event = self
                .event_status(audit.session_id, audit.event_id)?
                .ok_or_else(|| storage_error("completed business audit lost its event"))?;
            if event.kind != draft.kind
                || event.created_at != draft.created_at
                || event.payload != draft.payload
            {
                return Err(storage_error(
                    "completed business audit differs from journal",
                ));
            }
            return Ok(());
        }
        if audit.state != "prepared" {
            return Err(storage_error("invalid business audit state"));
        }
        match self.append(draft) {
            AppendOutcome::Committed(_) => {}
            AppendOutcome::RejectedBeforeWrite(_) | AppendOutcome::Indeterminate { .. } => {
                return Err(storage_error(
                    "prepared business audit requires restart and recovery",
                ));
            }
        }
        let changed = self.db.execute("UPDATE business_audits SET state='completed' WHERE operation_id=?1 AND state='prepared'",
            [audit.operation_id.to_string()]).map_err(storage_error)?;
        if changed != 1 {
            return Err(storage_error("prepared business audit disappeared"));
        }
        Ok(())
    }

    pub(super) fn validate_metadata_history(&self, session: Uuid) -> Result<()> {
        let creation = self
            .operation_for_session(session)?
            .context("missing creation operation")?;
        let mut expected = SessionMetadata {
            session_id: session,
            lifecycle: SessionLifecycle::Active,
            selection: creation_selection(&creation.event)?,
            thinking_level: None,
            system_prompt: None,
            prompt_mode: crate::prompts::PromptMode::Override,
            permission_mode: PermissionMode::default(),
            revision: 0,
        };
        let mut stmt = self.db.prepare("SELECT result_json FROM business_audits WHERE session_id=?1 AND kind='session_action' ORDER BY rowid")?;
        let rows = stmt.query_map([session.to_string()], |r| r.get::<_, String>(0))?;
        for row in rows {
            let record: SessionActionRecord = decode_business(&row?)?;
            validate_action(&record.action)?;
            match &record.action {
                SessionAction::Archive => expected.lifecycle = SessionLifecycle::Archived,
                SessionAction::Delete => expected.lifecycle = SessionLifecycle::Deleted,
                SessionAction::Restore => expected.lifecycle = SessionLifecycle::Active,
                SessionAction::SelectModel { selection } => {
                    ensure!(
                        expected.lifecycle == SessionLifecycle::Active,
                        "settings changed outside active lifecycle"
                    );
                    if expected.selection.as_ref() != Some(selection) {
                        expected.thinking_level = None;
                    }
                    expected.selection = Some(selection.clone());
                }
                SessionAction::SetThinkingLevel {
                    level,
                    expected_revision,
                } => {
                    if expected_revision.is_some() {
                        check_thinking_revision(&expected, *expected_revision)?;
                    }
                    ensure!(
                        expected.lifecycle == SessionLifecycle::Active
                            && expected.selection.is_some(),
                        "invalid session thinking change"
                    );
                    expected.thinking_level = level.clone();
                }
                SessionAction::SetPrompt { prompt, mode } => {
                    ensure!(
                        expected.lifecycle == SessionLifecycle::Active,
                        "settings changed outside active lifecycle"
                    );
                    expected.system_prompt = prompt.clone();
                    expected.prompt_mode = *mode;
                }
                SessionAction::SetPermissionMode {
                    mode,
                    expected_revision,
                    ..
                } => {
                    ensure!(
                        expected.lifecycle == SessionLifecycle::Active,
                        "permission changed outside active lifecycle"
                    );
                    check_permission_revision(&expected, *expected_revision)?;
                    expected.permission_mode = *mode;
                }
            }
            expected.revision = expected
                .revision
                .checked_add(1)
                .context("metadata revision overflow")?;
            ensure!(
                record.metadata == expected,
                "frozen session action metadata mismatch"
            );
        }
        ensure!(
            self.session_metadata(session)? == expected,
            "materialized session metadata differs from frozen operations"
        );
        Ok(())
    }

    pub(super) fn reconcile_business_audits(&mut self) -> Result<()> {
        let rows = {
            let mut stmt = self
                .db
                .prepare("SELECT operation_id,workspace_id FROM business_audits ORDER BY rowid")?;
            let rows = stmt.query_map([], |r| Ok((uuid_column(r, 0)?, uuid_column(r, 1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        // Validate materialized metadata against frozen creation plus typed actions.
        // This is validation only: never reapply an old operation to current state.
        let sessions = {
            let mut stmt = self
                .db
                .prepare("SELECT id,workspace_id FROM sessions ORDER BY id")?;
            let rows = stmt.query_map([], |r| Ok((uuid_column(r, 0)?, uuid_column(r, 1)?)))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let metadata_count: i64 =
            self.db
                .query_row("SELECT count(*) FROM session_metadata", [], |r| r.get(0))?;
        ensure!(
            usize::try_from(metadata_count)? == sessions.len(),
            "session metadata cardinality mismatch"
        );
        let workspace = self.workspace_id;
        for (session, owner) in sessions {
            self.workspace_id = owner;
            let result = self.validate_metadata_history(session);
            self.workspace_id = workspace;
            result?;
        }
        let bad_alias: bool = self.db.query_row("SELECT EXISTS(SELECT 1 FROM verification_aliases a JOIN business_audits b ON b.operation_id=a.canonical_operation_id WHERE b.kind!='verification')", [], |r| r.get(0))?;
        ensure!(!bad_alias, "invalid verification operation alias");
        for (operation, owner) in rows {
            // Startup visits all stored workspaces, just as creation reconciliation does.
            self.workspace_id = owner;
            let result = self.finish_business_audit(operation);
            self.workspace_id = workspace;
            result?;
        }
        Ok(())
    }
}
