//! Storage business responsibilities.
use super::*;
use crate::{
    document_uploads::{self, DocumentUploadSource, InputDocument, LoadedDocument},
    images::{InputImageSource, LoadedImage},
};

#[derive(Default)]
pub(crate) struct InputConsumption {
    expected: HashMap<Uuid, Uuid>,
}

impl InputConsumption {
    pub(crate) fn observe(&mut self, snapshot: &JournalEvent) -> std::result::Result<(), RpcError> {
        if snapshot.kind != "request.snapshot" {
            return Ok(());
        }
        for id in snapshot_input_ids(snapshot)? {
            if self
                .expected
                .insert(id, snapshot.event_id)
                .is_some_and(|previous| previous != snapshot.event_id)
            {
                return Err(RpcError::new(
                    CONFLICT,
                    "input appears in conflicting snapshots",
                ));
            }
        }
        Ok(())
    }
}

pub(crate) struct PreparedAttachmentInput {
    record: InputRecord,
    encoded: String,
}

#[derive(Debug)]
pub(crate) enum AttachmentPersistError {
    DefiniteRejected(RpcError),
    Indeterminate(RpcError),
}

impl AttachmentPersistError {
    pub(crate) fn into_rpc(self) -> RpcError {
        match self {
            Self::DefiniteRejected(error) | Self::Indeterminate(error) => error,
        }
    }
}

fn snapshot_input_ids(snapshot: &JournalEvent) -> std::result::Result<Vec<Uuid>, RpcError> {
    serde_json::from_value(
        snapshot
            .payload
            .get("input_ids")
            .cloned()
            .unwrap_or(Value::Null),
    )
    .map_err(|_| RpcError::invalid_params("snapshot.input_ids must be a UUID array"))
}

impl Storage {
    pub fn enqueue_input(
        &mut self,
        session: Uuid,
        operation: Uuid,
        content: &str,
    ) -> std::result::Result<InputRecord, RpcError> {
        self.enqueue_input_with_images(session, operation, content, Vec::new())
    }

    /// An accepted operation owns its original image bytes. Check this before
    /// reading paths so a retry cannot silently replace them with changed files.
    pub(crate) fn existing_image_input(
        &self,
        session: Uuid,
        operation: Uuid,
        content: &str,
        sources: &[InputImageSource],
    ) -> std::result::Result<Option<InputRecord>, RpcError> {
        self.existing_attachment_input(session, operation, content, sources, &[])
    }

    pub(crate) fn existing_attachment_input(
        &self,
        session: Uuid,
        operation: Uuid,
        content: &str,
        sources: &[InputImageSource],
        documents: &[DocumentUploadSource],
    ) -> std::result::Result<Option<InputRecord>, RpcError> {
        self.get_session(session)?;
        if operation.is_nil() || content.trim().is_empty() || content.len() > MAX_INPUT_BYTES {
            return Err(RpcError::invalid_params(
                "input must be nonblank, at most 128 KiB, with a nonnil operation_id",
            ));
        }
        crate::images::validate_input_sources(sources).map_err(RpcError::invalid_params)?;
        let old = self.db.query_row(
            "SELECT id,session_id,operation_id,content,created_at,consumed_by,origin,images_json FROM inputs WHERE operation_id=?1",
            [operation.to_string()], input_row).optional().map_err(storage_error)?;
        if let Some(mut old) = old {
            if old.session_id == session {
                old.documents = input_documents::document_rows(&self.db, session, Some(old.id))?
                    .remove(&old.id)
                    .unwrap_or_default();
            }
            if old.session_id == session
                && old.content == content
                && old.origin == InputOrigin::User
                && old
                    .images
                    .iter()
                    .map(|image| &image.source)
                    .eq(sources.iter())
                && old
                    .documents
                    .iter()
                    .map(|document| document.upload_id)
                    .eq(documents.iter().map(|source| source.upload_id))
            {
                return Ok(Some(old));
            }
            return Err(RpcError::new(
                CONFLICT,
                "input operation_id has different parameters",
            ));
        }
        document_uploads::validate_sources(documents).map_err(RpcError::invalid_params)?;
        self.require_active(session)?;
        self.check_new_operation(operation)?;
        Ok(None)
    }

    pub(crate) fn enqueue_input_with_images(
        &mut self,
        session: Uuid,
        operation: Uuid,
        content: &str,
        images: Vec<crate::images::InputImage>,
    ) -> std::result::Result<InputRecord, RpcError> {
        crate::images::validate_inputs(&images).map_err(RpcError::invalid_params)?;
        let sources: Vec<_> = images.iter().map(|image| image.source.clone()).collect();
        if let Some(old) = self.existing_image_input(session, operation, content, &sources)? {
            if old.images == images {
                return Ok(old);
            }
            return Err(RpcError::new(
                CONFLICT,
                "input operation_id has different images",
            ));
        }
        // Only committed immutable objects can become durable input references.
        for image in &images {
            let bytes = self.read_asset(&image.asset)?;
            image.inline(&bytes).map_err(|_| {
                RpcError::new(CONFLICT, "input image asset does not match its metadata")
            })?;
        }
        let prepared =
            self.prepare_attachment_input(session, operation, content, images, Vec::new())?;
        self.insert_prepared_attachment_input(prepared)
    }

    pub(crate) fn require_image_upload_session(
        &self,
        session: Uuid,
    ) -> std::result::Result<(), RpcError> {
        self.require_active(session)
    }

    pub(crate) fn image_upload_was_used(
        &self,
        upload: Uuid,
    ) -> std::result::Result<bool, RpcError> {
        self.check_healthy()?;
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM inputs JOIN json_each(inputs.images_json) AS image
             WHERE CASE WHEN image.type='object' THEN json_extract(image.value,'$.source.upload_id') END=?1)",
                [upload.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)
    }

    #[cfg(test)]
    pub(crate) fn prepare_loaded_image_input(
        &self,
        session: Uuid,
        operation: Uuid,
        content: &str,
        loaded: &[LoadedImage],
    ) -> std::result::Result<PreparedAttachmentInput, RpcError> {
        self.prepare_loaded_attachment_input(session, operation, content, loaded, &[])
    }

    pub(crate) fn prepare_loaded_attachment_input(
        &self,
        session: Uuid,
        operation: Uuid,
        content: &str,
        images: &[LoadedImage],
        documents: &[LoadedDocument],
    ) -> std::result::Result<PreparedAttachmentInput, RpcError> {
        let images = images.iter().map(LoadedImage::metadata).collect::<Vec<_>>();
        crate::images::validate_inputs(&images).map_err(RpcError::invalid_params)?;
        let documents = documents
            .iter()
            .map(LoadedDocument::metadata)
            .collect::<Vec<_>>();
        document_uploads::validate_documents(&documents).map_err(RpcError::invalid_params)?;
        self.prepare_attachment_input(session, operation, content, images, documents)
    }

    fn prepare_attachment_input(
        &self,
        session: Uuid,
        operation: Uuid,
        content: &str,
        images: Vec<crate::images::InputImage>,
        documents: Vec<InputDocument>,
    ) -> std::result::Result<PreparedAttachmentInput, RpcError> {
        let encoded = serde_json::to_string(&images).map_err(storage_error)?;
        if encoded.len() > 32768 {
            return Err(RpcError::invalid_params(
                "image input metadata exceeds 32 KiB",
            ));
        }
        let record = InputRecord {
            origin: InputOrigin::User,
            id: Uuid::new_v4(),
            session_id: session,
            operation_id: operation,
            content: content.into(),
            created_at: now_timestamp(),
            consumed_by: None,
            images,
            documents,
        };
        Ok(PreparedAttachmentInput { record, encoded })
    }

    fn insert_prepared_attachment_input(
        &mut self,
        prepared: PreparedAttachmentInput,
    ) -> std::result::Result<InputRecord, RpcError> {
        let PreparedAttachmentInput { record, encoded } = prepared;
        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            tx.execute(
                "INSERT INTO inputs(id,session_id,operation_id,content,created_at,images_json) VALUES (?1,?2,?3,?4,?5,?6)",
                params![record.id.to_string(),record.session_id.to_string(),record.operation_id.to_string(),
                        record.content,record.created_at,encoded],
            ).map_err(storage_error)?;
            for (ordinal, image) in record.images.iter().enumerate() {
                tx.execute("INSERT INTO session_asset_sources(session_id,kind,source_id,ordinal,sha256,bytes,media_type)
                    VALUES (?1,'input_image',?2,?3,?4,?5,?6)",params![record.session_id.to_string(),record.id.to_string(),ordinal,
                    image.asset.sha256,image.asset.bytes,image.media_type]).map_err(storage_error)?;
            }
            input_documents::insert(&tx, &record).map_err(storage_error)?;
            tx.commit().map_err(storage_error)?;
            Ok(record)
        })();
        self.business_result(result)
    }

    #[cfg(test)]
    pub(crate) fn persist_loaded_image_input(
        &mut self,
        prepared: PreparedAttachmentInput,
        loaded: &[LoadedImage],
    ) -> std::result::Result<InputRecord, RpcError> {
        self.persist_loaded_attachment_input(prepared, loaded, &[])
            .map_err(AttachmentPersistError::into_rpc)
    }

    /// Hold Store through publication and one SQL transaction. The caller
    /// settles every claimed upload with the same verified outcome.
    pub(crate) fn persist_loaded_attachment_input(
        &mut self,
        prepared: PreparedAttachmentInput,
        images: &[LoadedImage],
        documents: &[LoadedDocument],
    ) -> std::result::Result<InputRecord, AttachmentPersistError> {
        let operation = prepared.record.operation_id;
        let input_id = prepared.record.id;
        let mut created = Vec::new();
        for bytes in images
            .iter()
            .map(|item| &item.bytes)
            .chain(documents.iter().map(|item| &item.bytes))
        {
            match self.put_asset_marked(bytes) {
                Ok((asset, Some(identity))) => created.push((asset, identity)),
                Ok((_, None)) => {}
                Err(error) => return Err(AttachmentPersistError::Indeterminate(error)),
            }
        }
        match self.insert_prepared_attachment_input(prepared) {
            Ok(record) => Ok(record),
            Err(error) => {
                // A transaction still open or an unreadable connection cannot
                // prove the publication is unreferenced.
                if self.db.is_autocommit() {
                    let accepted = self.db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM inputs WHERE operation_id=?1 AND id=?2)",
                        params![operation.to_string(), input_id.to_string()],
                        |row| row.get::<_, bool>(0),
                    );
                    if matches!(accepted, Ok(false)) {
                        self.rollback_new_input_assets(&created)
                            .map_err(AttachmentPersistError::Indeterminate)?;
                        return Err(AttachmentPersistError::DefiniteRejected(error));
                    }
                }
                Err(AttachmentPersistError::Indeterminate(error))
            }
        }
    }

    pub fn list_inputs(&self, session: Uuid) -> std::result::Result<Vec<InputRecord>, RpcError> {
        self.input_records(session, false)
    }

    fn input_records(
        &self,
        session: Uuid,
        pending_only: bool,
    ) -> std::result::Result<Vec<InputRecord>, RpcError> {
        self.get_session(session)?;
        // Offline readers can open earlier databases without migrating them.
        let version = self.schema_version();
        let images = if version >= 24 { "images_json" } else { "'[]'" };
        let filter = if pending_only {
            "AND consumed_by IS NULL"
        } else {
            ""
        };
        let query = format!(
            "SELECT id,session_id,operation_id,content,created_at,consumed_by,origin,{images}
             FROM inputs WHERE session_id=?1 {filter} ORDER BY rowid"
        );
        let mut stmt = self.db.prepare_cached(&query).map_err(storage_error)?;
        let mut inputs = stmt
            .query_map([session.to_string()], input_row)
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        if version >= 25 {
            let mut documents = if pending_only {
                input_documents::pending_document_rows(&self.db, session)?
            } else {
                input_documents::document_rows(&self.db, session, None)?
            };
            for input in &mut inputs {
                input.documents = documents.remove(&input.id).unwrap_or_default();
                if !input.documents.is_empty() && input.origin != InputOrigin::User {
                    return Err(storage_error("documents outside direct user input"));
                }
            }
            if !documents.is_empty() {
                return Err(storage_error("input document references a missing input"));
            }
        }
        Ok(inputs)
    }

    pub(crate) fn state_input_window(
        &self,
        session: Uuid,
        limit: u32,
    ) -> std::result::Result<(Vec<InputRecord>, u64), RpcError> {
        let key = session.to_string();
        let total = self
            .db
            .query_row(
                "SELECT count(*) FROM inputs WHERE session_id=?1 AND consumed_by IS NULL",
                [&key],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        // Runtime opens a migrated database; the legacy offline reader above
        // still handles earlier schema versions.
        // Queue UI shows 240 characters; one extra allows it to render its
        // existing ellipsis. Do not load document records into the preview.
        let mut stmt = self.db.prepare(
            "SELECT id,session_id,operation_id,substr(content,1,241),created_at,consumed_by,origin,images_json
             FROM inputs WHERE session_id=?1 AND consumed_by IS NULL ORDER BY rowid LIMIT ?2"
        ).map_err(storage_error)?;
        let rows = stmt
            .query_map(params![key, limit], input_row)
            .map_err(storage_error)?;
        let mut inputs = Vec::new();
        let mut remaining_bytes: usize = 256 * 1024 - 2; // JSON brackets plus one separator per row below
        for row in rows {
            let input = row.map_err(storage_error)?;
            let bytes = serde_json::to_vec(&input).map_err(storage_error)?.len() + 1;
            let Some(remaining) = remaining_bytes.checked_sub(bytes) else {
                break;
            };
            remaining_bytes = remaining;
            inputs.push(input);
        }
        Ok((inputs, total))
    }

    pub(crate) fn pending_question(
        &self,
        session: Uuid,
    ) -> std::result::Result<Option<super::QuestionRecord>, RpcError> {
        let id = self.db.query_row(
            "SELECT id FROM user_questions WHERE session_id=?1 AND status='pending' ORDER BY rowid DESC LIMIT 1",
            [session.to_string()],
            |row| uuid_column(row, 0),
        ).optional().map_err(storage_error)?;
        id.map(|id| self.find_question(session, id)).transpose()
    }

    pub(crate) fn has_pending_inputs(&self, session: Uuid) -> std::result::Result<bool, RpcError> {
        self.get_session(session)?;
        self.db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM inputs WHERE session_id=?1 AND consumed_by IS NULL)",
            )
            .map_err(storage_error)?
            .query_row([session.to_string()], |row| row.get(0))
            .map_err(storage_error)
    }

    pub fn pending_inputs(&self, session: Uuid) -> std::result::Result<Vec<InputRecord>, RpcError> {
        let mut inputs = self.input_records(session, true)?;
        // Direct input precedes team and job notifications, preserving row order in each group.
        inputs.sort_by_key(|input| !input.origin.is_direct());
        Ok(inputs)
    }

    pub fn consume_inputs(
        &mut self,
        session: Uuid,
        ids: &[Uuid],
        snapshot_event_id: Uuid,
    ) -> std::result::Result<(), RpcError> {
        self.require_active(session)?;
        let snapshot = self
            .event_status(session, snapshot_event_id)?
            .ok_or_else(|| {
                RpcError::new(CONFLICT, "input consumption requires a committed snapshot")
            })?;
        if snapshot.kind != "request.snapshot" {
            return Err(RpcError::new(
                CONFLICT,
                "input consumption requires request.snapshot",
            ));
        }
        let included: HashSet<_> = snapshot_input_ids(&snapshot)?.into_iter().collect();
        if ids.iter().any(|id| !included.contains(id)) {
            return Err(RpcError::new(
                CONFLICT,
                "snapshot does not contain every consumed input",
            ));
        }
        for &id in ids {
            self.verify_input_document_consumption(session, id, Some(&snapshot))?;
        }
        let result = (|| -> std::result::Result<(), RpcError> {
            let tx = self.db.transaction().map_err(storage_error)?;
            for id in ids {
                let changed = tx.execute(
                    "UPDATE inputs SET consumed_by=?1 WHERE id=?2 AND session_id=?3 AND (consumed_by IS NULL OR consumed_by=?1)",
                    params![snapshot_event_id.to_string(),id.to_string(),session.to_string()]
                ).map_err(storage_error)?;
                if changed != 1 {
                    return Err(RpcError::new(
                        CONFLICT,
                        "input is missing, foreign, or consumed by another snapshot",
                    ));
                }
            }
            tx.commit().map_err(storage_error)
        })();
        self.business_result(result)
    }

    /// Repair the SQL side of a committed snapshot during startup. An
    /// archived workspace or session still has to agree with its journal.
    pub(crate) fn reconcile_input_consumption(
        &mut self,
        session: Uuid,
    ) -> std::result::Result<(), RpcError> {
        let mut facts = InputConsumption::default();
        self.visit_observed_journal(session, |event| facts.observe(event))?;
        self.reconcile_observed_inputs(session, facts)
    }

    pub(crate) fn reconcile_observed_inputs(
        &mut self,
        session: Uuid,
        facts: InputConsumption,
    ) -> std::result::Result<(), RpcError> {
        self.get_session(session)?;
        let mut expected = facts.expected;
        let mut pending = Vec::new();
        let mut documents = input_documents::document_rows(&self.db, session, None)?;
        let mut document_consumers = Vec::with_capacity(documents.len());
        {
            let mut query = self
                .db
                .prepare("SELECT id,consumed_by FROM inputs WHERE session_id=?1")
                .map_err(storage_error)?;
            let mut rows = query.query([session.to_string()]).map_err(storage_error)?;
            while let Some(row) = rows.next().map_err(storage_error)? {
                let input = uuid_column(row, 0).map_err(storage_error)?;
                let consumed = row.get::<_, Option<String>>(1).map_err(storage_error)?;
                let snapshot = expected.remove(&input);
                if documents.remove(&input).is_some() {
                    document_consumers.push((input, snapshot));
                }
                match (consumed.as_deref(), snapshot) {
                    (None, None) => {}
                    (None, Some(snapshot)) => pending.push((input, snapshot)),
                    (Some(stored), Some(snapshot)) if stored == snapshot.to_string() => {}
                    _ => {
                        return Err(RpcError::new(
                            CONFLICT,
                            "input consumption disagrees with its committed snapshot",
                        ));
                    }
                }
            }
        }
        if !expected.is_empty() {
            return Err(RpcError::new(
                CONFLICT,
                "committed snapshot references a missing or foreign input",
            ));
        }
        if !documents.is_empty() {
            return Err(storage_error("input document references a missing input"));
        }
        for (input, snapshot) in document_consumers {
            let consumer = snapshot
                .map(|id| {
                    self.committed_event_in(session, id)
                        .map_err(storage_error)?
                        .ok_or_else(|| {
                            RpcError::new(CONFLICT, "document consumer snapshot is unavailable")
                        })
                })
                .transpose()?;
            self.verify_input_document_consumption(session, input, consumer.as_ref())?;
        }
        if pending.is_empty() {
            return Ok(());
        }

        let result = (|| {
            let tx = self.db.transaction().map_err(storage_error)?;
            for (input, snapshot) in pending {
                let changed = tx.execute(
                    "UPDATE inputs SET consumed_by=?1 WHERE id=?2 AND session_id=?3 AND consumed_by IS NULL",
                    params![snapshot.to_string(), input.to_string(), session.to_string()],
                ).map_err(storage_error)?;
                if changed != 1 {
                    return Err(RpcError::new(
                        CONFLICT,
                        "input changed during consumption recovery",
                    ));
                }
            }
            tx.commit().map_err(storage_error)
        })();
        self.business_result(result)
    }

    pub fn controls(&self, session: Uuid) -> std::result::Result<SessionControls, RpcError> {
        Ok(self.controls_versioned(session)?.controls)
    }

    pub fn controls_versioned(
        &self,
        session: Uuid,
    ) -> std::result::Result<VersionedControls, RpcError> {
        self.get_session(session)?;
        Ok(self.db.query_row(
            "SELECT revision,user_stopped,budget_exhausted,needs_review FROM session_controls WHERE session_id=?1",
            [session.to_string()], |row| Ok(VersionedControls {
                revision: row.get(0)?,
                controls: SessionControls {
                    user_stopped: row.get(1)?, budget_exhausted: row.get(2)?, needs_review: row.get(3)?,
                },
            })
        ).optional().map_err(storage_error)?.unwrap_or_default())
    }

    /// Atomically commit the entire coordinator snapshot only if strictly newer.
    /// The caller must allocate revisions AND freeze all flags in one short lock.
    /// A stale/equal submission changes no column, even if it arrives last.
    pub fn commit_controls_if_newer(
        &mut self,
        session: Uuid,
        snapshot: VersionedControls,
    ) -> std::result::Result<bool, RpcError> {
        self.get_session(session)?;
        let revision = i64::try_from(snapshot.revision)
            .ok()
            .filter(|revision| *revision > 0)
            .ok_or_else(|| {
                RpcError::invalid_params("control revision must be a positive SQLite integer")
            })?;
        let result = self.db.execute(
            "INSERT INTO session_controls(session_id,revision,user_stopped,budget_exhausted,needs_review)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(session_id) DO UPDATE SET
                revision=excluded.revision,user_stopped=excluded.user_stopped,
                budget_exhausted=excluded.budget_exhausted,needs_review=excluded.needs_review
             WHERE session_controls.revision < excluded.revision",
            params![session.to_string(), revision, snapshot.controls.user_stopped,
                snapshot.controls.budget_exhausted, snapshot.controls.needs_review],
        ).map(|changed| changed == 1).map_err(storage_error);
        self.business_result(result)
    }

    pub fn set_control(
        &mut self,
        session: Uuid,
        flag: ControlFlag,
        value: bool,
    ) -> std::result::Result<SessionControls, RpcError> {
        self.get_session(session)?;
        let column = match flag {
            ControlFlag::UserStopped => "user_stopped",
            ControlFlag::BudgetExhausted => "budget_exhausted",
            ControlFlag::NeedsReview => "needs_review",
        };
        // Compatibility API for standalone callers. Runtime uses versioned snapshots.
        // Bump the durable revision atomically without touching unrelated flags.
        let sql = format!(
            "INSERT INTO session_controls(session_id,{column},revision) VALUES (?1,?2,1)
            ON CONFLICT(session_id) DO UPDATE SET {column}=excluded.{column},
                revision=session_controls.revision+1"
        );
        let result = self
            .db
            .execute(&sql, params![session.to_string(), value])
            .map_err(storage_error);
        self.business_result(result)?;
        self.controls(session)
    }

    pub fn set_session_status(
        &mut self,
        session: Uuid,
        status: &str,
    ) -> std::result::Result<(), RpcError> {
        self.get_session(session)?;
        if status.trim().is_empty() || status.len() > 64 {
            return Err(RpcError::invalid_params(
                "session status must contain 1..64 bytes",
            ));
        }
        let result = self
            .db
            .execute(
                "UPDATE sessions SET status=?1,updated_at=?2 WHERE id=?3 AND workspace_id=?4",
                params![
                    status,
                    now_timestamp(),
                    session.to_string(),
                    self.workspace_id.to_string()
                ],
            )
            .map(|_| ())
            .map_err(storage_error);
        self.business_result(result)
    }

    pub fn create_run(
        &mut self,
        session: Uuid,
        run_id: Uuid,
    ) -> std::result::Result<RunRecord, RpcError> {
        self.get_session(session)?;
        if run_id.is_nil() {
            return Err(RpcError::invalid_params("nil run id"));
        }
        if let Some(old) = self.find_run(run_id).map_err(storage_error)? {
            if old.session_id == session {
                return Ok(old);
            }
            return Err(RpcError::new(CONFLICT, "run_id belongs to another session"));
        }
        self.require_active(session)?;
        if self.unfinished_run(session)?.is_some() {
            return Err(RpcError::new(
                CONFLICT,
                "session already has an unfinished run",
            ));
        }
        let record = RunRecord {
            id: run_id,
            session_id: session,
            status: "active".into(),
            reason: None,
            created_at: now_timestamp(),
            finished_at: None,
            steps: 0,
            requests: 0,
        };
        let result = self
            .db
            .execute(
                "INSERT INTO runs(id,session_id,status,created_at) VALUES (?1,?2,'active',?3)",
                params![run_id.to_string(), session.to_string(), record.created_at],
            )
            .map(|_| record)
            .map_err(storage_error);
        self.business_result(result)
    }

    pub fn update_run(
        &mut self,
        run_id: Uuid,
        status: &str,
        steps: u64,
        requests: u64,
        reason: Option<&str>,
    ) -> std::result::Result<RunRecord, RpcError> {
        self.check_healthy()?;
        let mut record = self
            .find_run(run_id)
            .map_err(storage_error)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "run not found"))?;
        self.get_session(record.session_id)?;
        if !terminal_run(status) && !matches!(status, "active" | "waiting_approval") {
            return Err(RpcError::invalid_params("invalid run status"));
        }
        if steps > i64::MAX as u64 || requests > i64::MAX as u64 {
            return Err(RpcError::invalid_params(
                "run counters exceed SQLite integer range",
            ));
        }
        if terminal_run(&record.status) {
            if record.status == status
                && record.steps == steps
                && record.requests == requests
                && record.reason.as_deref() == reason
            {
                return Ok(record);
            }
            return Err(RpcError::new(CONFLICT, "terminal run is immutable"));
        }
        if steps < record.steps || requests < record.requests {
            return Err(RpcError::new(CONFLICT, "run counters cannot decrease"));
        }
        record.status = status.into();
        record.steps = steps;
        record.requests = requests;
        record.reason = reason.map(str::to_owned);
        record.finished_at = terminal_run(status).then(now_timestamp);
        let result = self.db.execute(
            "UPDATE runs SET status=?1,steps=?2,requests=?3,reason=?4,finished_at=?5 WHERE id=?6",
            params![record.status,steps,requests,record.reason,record.finished_at,run_id.to_string()]
        ).map(|_| record).map_err(storage_error);
        self.business_result(result)
    }

    pub(crate) fn unfinished_run(
        &self,
        session: Uuid,
    ) -> std::result::Result<Option<RunRecord>, RpcError> {
        self.db
            .prepare_cached(
                "SELECT id,session_id,status,reason,created_at,finished_at,steps,requests
                 FROM runs WHERE session_id=?1 AND status IN ('active','waiting_approval')",
            )
            .map_err(storage_error)?
            .query_row([session.to_string()], run_row)
            .optional()
            .map_err(storage_error)
    }

    pub(crate) fn run_in_session(
        &self,
        session: Uuid,
        run: Uuid,
    ) -> std::result::Result<Option<RunRecord>, RpcError> {
        self.get_session(session)?;
        Ok(self
            .find_run(run)
            .map_err(storage_error)?
            .filter(|record| record.session_id == session))
    }

    pub fn list_runs(&self, session: Uuid) -> std::result::Result<Vec<RunRecord>, RpcError> {
        self.get_session(session)?;
        let mut stmt = self.db.prepare(
            "SELECT id,session_id,status,reason,created_at,finished_at,steps,requests FROM runs WHERE session_id=?1 ORDER BY rowid"
        ).map_err(storage_error)?;
        let rows = stmt
            .query_map([session.to_string()], run_row)
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    /// Inspect the latest run, not the latest failed run: a later outcome
    /// supersedes an earlier context pause. An already journaled input has
    /// crossed a run boundary and must not turn an idempotent submit into a retry.
    pub(crate) fn context_retry_run_reason(
        &self,
        session: Uuid,
        input: Option<Uuid>,
    ) -> std::result::Result<Option<String>, RpcError> {
        self.get_session(session)?;
        if let Some(input) = input
            && self
                .indexed_event_owner(input)
                .map_err(storage_error)?
                .is_some()
        {
            return Ok(None);
        }
        self.db
            .prepare_cached(
                "SELECT CASE WHEN status='failed' THEN reason END FROM runs
                 WHERE session_id=?1 ORDER BY rowid DESC LIMIT 1",
            )
            .map_err(storage_error)?
            .query_row([session.to_string()], |row| row.get(0))
            .optional()
            .map(Option::flatten)
            .map_err(storage_error)
    }

    pub(crate) fn state_run_window(
        &self,
        session: Uuid,
        limit: u32,
        active: Option<Uuid>,
    ) -> std::result::Result<(Vec<RunRecord>, u64, u64), RpcError> {
        let key = session.to_string();
        let (rounds, steps) = self
            .db
            .query_row(
                "SELECT count(*),coalesce(sum(steps),0) FROM runs WHERE session_id=?1",
                [&key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(storage_error)?;
        let mut stmt = self
            .db
            .prepare(
                "SELECT id,session_id,status,reason,created_at,finished_at,steps,requests
             FROM runs WHERE session_id=?1 ORDER BY rowid DESC LIMIT ?2",
            )
            .map_err(storage_error)?;
        let mut runs = stmt
            .query_map(params![key, limit], run_row)
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        // An older live owner still needs to be visible. Replace the oldest
        // window row rather than expand the window or reorder the recent tail.
        if let Some(active) = active.filter(|id| !runs.iter().any(|run| run.id == *id))
            && let Some(run) = self
                .find_run(active)
                .map_err(storage_error)?
                .filter(|run| run.session_id == session)
        {
            if runs.len() == limit as usize {
                runs.pop();
            }
            runs.push(run);
        }
        runs.reverse();
        Ok((runs, rounds, steps))
    }

    pub(super) fn find_run(&self, id: Uuid) -> Result<Option<RunRecord>> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT id,session_id,status,reason,created_at,finished_at,steps,requests
                 FROM runs WHERE id=?1",
            )?
            .query_row([id.to_string()], run_row)
            .optional()?)
    }

    pub fn create_approval(
        &mut self,
        id: Uuid,
        session: Uuid,
        call_id: Uuid,
        request: Value,
    ) -> std::result::Result<ApprovalRecord, RpcError> {
        self.get_session(session)?;
        if id.is_nil() || call_id.is_nil() {
            return Err(RpcError::invalid_params("nil approval or call id"));
        }
        if let Some(old) = self.find_approval(id).map_err(storage_error)? {
            if old.session_id == session && old.call_id == call_id && old.request == request {
                return Ok(old);
            }
            return Err(RpcError::new(
                CONFLICT,
                "approval id has different parameters",
            ));
        }
        self.require_active(session)?;
        let exists = self
            .db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM approvals WHERE call_id=?1)",
                [call_id.to_string()],
                |row| row.get::<_, bool>(0),
            )
            .map_err(storage_error)?;
        if exists {
            return Err(RpcError::new(CONFLICT, "call already has an approval"));
        }
        let request_json = serde_json::to_string(&request).map_err(storage_error)?;
        if request_json.len() > MAX_LINE_BYTES {
            return Err(RpcError::invalid_params("approval request exceeds 1 MiB"));
        }
        let digest = value_digest(&request).map_err(storage_error)?;
        let now = now_timestamp();
        let record = ApprovalRecord {
            id,
            session_id: session,
            call_id,
            request,
            status: "pending".into(),
            reason: None,
            created_at: now.clone(),
            updated_at: now,
        };
        let result = self.db.execute(
            "INSERT INTO approvals(id,session_id,call_id,request_json,request_digest,status,created_at,updated_at)
             VALUES (?1,?2,?3,?4,?5,'pending',?6,?6)",
            params![id.to_string(),session.to_string(),call_id.to_string(),request_json,digest,record.created_at]
        ).map(|_| record).map_err(storage_error);
        self.business_result(result)
    }

    pub fn decide_approval(
        &mut self,
        id: Uuid,
        approved: bool,
        reason: &str,
    ) -> std::result::Result<ApprovalRecord, RpcError> {
        self.check_healthy()?;
        let mut record = self
            .find_approval(id)
            .map_err(storage_error)?
            .ok_or_else(|| RpcError::new(NOT_FOUND, "approval not found"))?;
        self.get_session(record.session_id)?;
        let status = if approved { "approved" } else { "denied" };
        if record.status != "pending" {
            if record.status == status {
                return Ok(record);
            }
            return Err(RpcError::new(CONFLICT, "approval decision is irreversible"));
        }
        if approved {
            self.require_active(record.session_id)?;
        }
        record.status = status.into();
        record.reason = Some(reason.into());
        record.updated_at = now_timestamp();
        let result = self.db.execute("UPDATE approvals SET status=?1,reason=?2,updated_at=?3 WHERE id=?4 AND status='pending'",
            params![status,reason,record.updated_at,id.to_string()]).map(|_| record).map_err(storage_error);
        self.business_result(result)
    }

    pub fn list_approvals(
        &self,
        session: Uuid,
    ) -> std::result::Result<Vec<ApprovalRecord>, RpcError> {
        self.get_session(session)?;
        let mut stmt = self.db.prepare(
            "SELECT id,session_id,call_id,request_json,status,reason,created_at,updated_at,request_digest FROM approvals WHERE session_id=?1 ORDER BY rowid"
        ).map_err(storage_error)?;
        let rows = stmt
            .query_map([session.to_string()], approval_row)
            .map_err(storage_error)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    pub(crate) fn has_pending_approval(
        &self,
        session: Uuid,
    ) -> std::result::Result<bool, RpcError> {
        self.get_session(session)?;
        self.db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM approvals WHERE session_id=?1 AND status='pending')",
            )
            .map_err(storage_error)?
            .query_row([session.to_string()], |row| row.get(0))
            .map_err(storage_error)
    }

    pub(crate) fn pending_approval_ids(
        &self,
        session: Uuid,
    ) -> std::result::Result<Vec<Uuid>, RpcError> {
        self.get_session(session)?;
        self.db
            .prepare_cached(
                "SELECT id FROM approvals WHERE session_id=?1 AND status='pending' ORDER BY rowid",
            )
            .map_err(storage_error)?
            .query_map([session.to_string()], |row| uuid_column(row, 0))
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)
    }

    pub(crate) fn approval_in_session(
        &self,
        session: Uuid,
        id: Uuid,
    ) -> std::result::Result<Option<ApprovalRecord>, RpcError> {
        self.get_session(session)?;
        Ok(self
            .find_approval(id)
            .map_err(storage_error)?
            .filter(|record| record.session_id == session))
    }

    // Only bounded scalar fields cross the storage boundary; the historical
    // request body (which may be nearly 1 MiB per row) is never materialized.
    pub(crate) fn approval_history_page(
        &self,
        session: Uuid,
        before: Option<i64>,
    ) -> std::result::Result<(Vec<serde_json::Value>, Option<i64>), RpcError> {
        const LIMIT: usize = 50;
        self.get_session(session)?;
        let mut stmt = self
            .db
            .prepare(
                "SELECT rowid,id,call_id,status,created_at,updated_at,
                    substr(request_json ->> '$.plan.name',1,120),
                    substr(request_json ->> '$.plan.risk',1,16)
             FROM approvals WHERE session_id=?1 AND status<>'pending'
                    AND (?2 IS NULL OR rowid<?2) ORDER BY rowid DESC LIMIT ?3",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![session.to_string(), before, LIMIT + 1], |row| {
                let ordinal: i64 = row.get(0)?;
                let text = |index| row.get::<_, String>(index);
                Ok((
                    ordinal,
                    serde_json::json!({"id":text(1)?,"session_id":session,"call_id":text(2)?,
                "status":text(3)?,"created_at":text(4)?,"updated_at":text(5)?,
                "source":"human","request":{"phase":"human","tool":row.get::<_, Option<String>>(6)?,
                           "risk":row.get::<_, Option<String>>(7)?}}),
                ))
            })
            .map_err(storage_error)?;
        let mut rows = rows
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        let next = if rows.len() > LIMIT {
            rows.pop();
            rows.last().map(|row| row.0)
        } else {
            None
        };
        Ok((rows.into_iter().map(|(_, summary)| summary).collect(), next))
    }

    pub(super) fn find_approval(&self, id: Uuid) -> Result<Option<ApprovalRecord>> {
        Ok(self.db.query_row(
            "SELECT id,session_id,call_id,request_json,status,reason,created_at,updated_at,request_digest FROM approvals WHERE id=?1",
            [id.to_string()], approval_row).optional()?)
    }
}
