//! Indexed ownership and provenance of immutable uploaded input documents.
use super::*;
use crate::document_uploads::{self, BoundDocument, DocumentFormat, InputDocument};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentSource {
    session_id: Uuid,
    expected_sha256: String,
    #[serde(default, deserialize_with = "present")]
    document_id: Option<Uuid>,
    #[serde(default, deserialize_with = "present")]
    event_id: Option<Uuid>,
    #[serde(default, deserialize_with = "present")]
    artifact_index: Option<usize>,
}

pub(super) fn source_unavailable() -> RpcError {
    RpcError::new(NOT_FOUND, "document source unavailable")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentsPage {
    session_id: Uuid,
    #[serde(default, deserialize_with = "present")]
    cursor: Option<String>,
    #[serde(default, deserialize_with = "present")]
    limit: Option<usize>,
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    decoder: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(decoder).map(Some)
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Anchor {
    row: i64,
    input: Uuid,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    version: u8,
    workspace: Uuid,
    session: Uuid,
    upper: Anchor,
    after: Anchor,
    ordinal: u8,
}

fn bad_cursor() -> RpcError {
    RpcError::invalid_params("invalid input document cursor or limit")
}

fn canonical_uuid(row: &Row<'_>, column: usize) -> rusqlite::Result<Uuid> {
    let raw: String = row.get(column)?;
    let value = Uuid::parse_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)?;
    if value.is_nil() || value.to_string() != raw {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(value)
}

fn document_row(row: &Row<'_>, offset: usize) -> rusqlite::Result<InputDocument> {
    let name: String = row.get(offset + 2)?;
    let format = DocumentFormat::parse(&name).ok_or(rusqlite::Error::InvalidQuery)?;
    let document = InputDocument {
        document_id: canonical_uuid(row, offset)?,
        upload_id: canonical_uuid(row, offset + 1)?,
        format,
        media_type: format.media_type().into(),
        asset: AssetRef {
            sha256: row.get(offset + 3)?,
            bytes: row.get(offset + 4)?,
        },
    };
    document_uploads::validate_documents(std::slice::from_ref(&document))
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(document)
}

pub(super) fn insert(tx: &Transaction<'_>, record: &InputRecord) -> rusqlite::Result<()> {
    for (ordinal, document) in record.documents.iter().enumerate() {
        tx.execute(
            "INSERT INTO input_documents(session_id,input_id,ordinal,document_id,upload_id,format,sha256,bytes)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![record.session_id.to_string(),record.id.to_string(),ordinal,
                document.document_id.to_string(),document.upload_id.to_string(),document.format.as_str(),
                document.asset.sha256,document.asset.bytes],
        )?;
    }
    Ok(())
}

pub(super) fn document_rows(
    db: &Connection,
    session: Uuid,
    input: Option<Uuid>,
) -> std::result::Result<BTreeMap<Uuid, Vec<InputDocument>>, RpcError> {
    let sql = if input.is_some() {
        "SELECT input_id,ordinal,document_id,upload_id,format,sha256,bytes
         FROM input_documents WHERE session_id=?1 AND input_id=?2 ORDER BY ordinal"
    } else {
        "SELECT input_id,ordinal,document_id,upload_id,format,sha256,bytes
         FROM input_documents WHERE session_id=?1 ORDER BY input_id,ordinal"
    };
    let mut statement = db.prepare_cached(sql).map_err(storage_error)?;
    let rows = if let Some(input) = input {
        statement.query(params![session.to_string(), input.to_string()])
    } else {
        statement.query([session.to_string()])
    }
    .map_err(storage_error)?;
    collect_documents(rows)
}

pub(super) fn pending_document_rows(
    db: &Connection,
    session: Uuid,
) -> std::result::Result<BTreeMap<Uuid, Vec<InputDocument>>, RpcError> {
    // Drive the join from the pending queue, independent of the number of old attachments.
    let mut stmt = db
        .prepare_cached(
            "SELECT d.input_id,d.ordinal,d.document_id,d.upload_id,d.format,d.sha256,d.bytes
             FROM inputs i CROSS JOIN input_documents d
             WHERE i.session_id=?1 AND i.consumed_by IS NULL
               AND d.input_id=i.id AND d.session_id=i.session_id
             ORDER BY i.rowid,d.ordinal",
        )
        .map_err(storage_error)?;
    collect_documents(stmt.query([session.to_string()]).map_err(storage_error)?)
}

fn collect_documents(
    mut rows: rusqlite::Rows<'_>,
) -> std::result::Result<BTreeMap<Uuid, Vec<InputDocument>>, RpcError> {
    let mut documents = BTreeMap::<Uuid, Vec<InputDocument>>::new();
    while let Some(row) = rows.next().map_err(storage_error)? {
        let id = canonical_uuid(row, 0).map_err(storage_error)?;
        let ordinal: usize = row.get(1).map_err(storage_error)?;
        let items = documents.entry(id).or_default();
        if ordinal != items.len() || ordinal >= document_uploads::MAX_DOCUMENTS {
            return Err(storage_error("invalid input document ordinal"));
        }
        items.push(document_row(row, 2).map_err(storage_error)?);
    }
    for items in documents.values() {
        document_uploads::validate_documents(items).map_err(storage_error)?;
    }
    Ok(documents)
}

// Owned provenance lets an operator download check detached input text without
// holding Storage. The same validator still checks the immutable input/snapshot.
pub(super) struct ConsumedDocumentEvidence {
    input: InputRecord,
    source: JournalEvent,
    snapshot: JournalEvent,
}

impl ConsumedDocumentEvidence {
    pub(super) fn verify(
        &self,
        read: &dyn Fn(&AssetRef) -> std::result::Result<Vec<u8>, RpcError>,
    ) -> std::result::Result<(), RpcError> {
        verify_source(&self.input, &self.source, Some(&self.snapshot), read)
    }
}

/// Reused by online consume, startup reconciliation, reads, and preservation
/// verification. The exact consumer is supplied by the caller's SQL binding.
pub(crate) fn verify_source(
    input: &InputRecord,
    source: &JournalEvent,
    snapshot: Option<&JournalEvent>,
    read: &dyn Fn(&AssetRef) -> std::result::Result<Vec<u8>, RpcError>,
) -> std::result::Result<(), RpcError> {
    let invalid = || RpcError::new(CONFLICT, "input document provenance differs");
    document_uploads::validate_documents(&input.documents).map_err(|_| invalid())?;
    let payload = &source.payload;
    let at = |value: &Value| {
        value
            .as_str()
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
    };
    let input_at =
        chrono::DateTime::parse_from_rfc3339(&input.created_at).map_err(|_| invalid())?;
    if input.documents.is_empty()
        || input.origin != InputOrigin::User
        || source.kind != "user.message"
        || source.session_id != input.session_id
        || source.event_id != input.id
        || payload["input_id"] != json!(input.id)
        || payload["operation_id"] != json!(input.operation_id)
        || payload["origin"] != "user"
        || payload["rendering_version"] != 1
        || payload["timezone"] != "UTC"
        || at(&payload["created_at"]) != Some(input_at)
        || payload["documents"] != json!(input.documents)
    {
        return Err(invalid());
    }
    let original = match (
        payload.get("original_content"),
        payload.get("original_content_asset"),
    ) {
        (Some(Value::String(text)), None) => text.clone(),
        (None, Some(reference)) => {
            let reference: AssetRef =
                serde_json::from_value(reference.clone()).map_err(|_| invalid())?;
            if reference.bytes > MAX_INPUT_BYTES as u64 {
                return Err(invalid());
            }
            String::from_utf8(crate::projection::verified_asset(read, &reference)?)
                .map_err(|_| invalid())?
        }
        _ => return Err(invalid()),
    };
    if original != input.content {
        return Err(invalid());
    }
    if let Some(snapshot) = snapshot {
        let source_seq = source.seq.parse::<u64>().map_err(|_| invalid())?;
        let snapshot_seq = snapshot.seq.parse::<u64>().map_err(|_| invalid())?;
        if snapshot.kind != "request.snapshot"
            || snapshot.session_id != input.session_id
            || input.consumed_by.is_some_and(|id| id != snapshot.event_id)
            || snapshot.payload["purpose"] != "main"
            || source_seq >= snapshot_seq
            || snapshot.payload["input_ids"]
                .as_array()
                .is_none_or(|ids| ids.iter().filter(|id| **id == json!(input.id)).count() != 1)
        {
            return Err(invalid());
        }
    } else if input.consumed_by.is_some() {
        return Err(invalid());
    }
    Ok(())
}

pub(crate) fn verify_history(
    session: Uuid,
    inputs: &[InputRecord],
    history: &[JournalEvent],
    read: &dyn Fn(&AssetRef) -> std::result::Result<Vec<u8>, RpcError>,
    check_document: &mut dyn FnMut(&AssetRef) -> std::result::Result<(), RpcError>,
) -> std::result::Result<(), RpcError> {
    let invalid = || RpcError::new(CONFLICT, "input document history differs");
    let events = history
        .iter()
        .map(|event| (event.event_id, event))
        .collect::<HashMap<_, _>>();
    let document_inputs = inputs
        .iter()
        .filter(|input| !input.documents.is_empty())
        .collect::<Vec<_>>();
    let known_inputs = document_inputs
        .iter()
        .map(|input| input.id)
        .collect::<HashSet<_>>();
    if known_inputs.len() != document_inputs.len() {
        return Err(invalid());
    }
    let mut consumers = HashMap::new();
    if !known_inputs.is_empty() {
        for event in history
            .iter()
            .filter(|event| event.kind == "request.snapshot")
        {
            let listed: Vec<Uuid> = serde_json::from_value(event.payload["input_ids"].clone())
                .map_err(|_| invalid())?;
            for id in listed.into_iter().filter(|id| known_inputs.contains(id)) {
                if consumers.insert(id, event).is_some() {
                    return Err(invalid());
                }
            }
        }
    }
    let mut ids = HashSet::new();
    let mut uploads = HashSet::new();
    for input in document_inputs {
        if input.session_id != session || input.origin != InputOrigin::User {
            return Err(invalid());
        }
        document_uploads::validate_documents(&input.documents).map_err(|_| invalid())?;
        let consumer = consumers.get(&input.id).copied();
        if input
            .consumed_by
            .is_some_and(|id| consumer.is_none_or(|event| event.event_id != id))
        {
            return Err(invalid());
        }
        match events.get(&input.id) {
            Some(source) => verify_source(input, source, consumer, read)?,
            None if consumer.is_none() => {}
            None => return Err(invalid()),
        }
        for document in &input.documents {
            if !ids.insert(document.document_id) || !uploads.insert(document.upload_id) {
                return Err(invalid());
            }
            check_document(&document.asset)?;
        }
    }
    for event in history {
        if event.payload.get("documents").is_some()
            && (event.kind != "user.message" || !known_inputs.contains(&event.event_id))
        {
            return Err(invalid());
        }
    }
    Ok(())
}

impl Storage {
    pub(crate) fn document_upload_was_used(
        &self,
        upload: Uuid,
    ) -> std::result::Result<bool, RpcError> {
        self.check_healthy()?;
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM input_documents WHERE upload_id=?1)",
                [upload.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)
    }

    pub(crate) fn has_input_documents(&self, session: Uuid) -> std::result::Result<bool, RpcError> {
        self.get_session(session)?;
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM input_documents WHERE session_id=?1)",
                [session.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)
    }

    pub(crate) fn has_consumed_input_documents(
        &self,
        session: Uuid,
    ) -> std::result::Result<bool, RpcError> {
        self.get_session(session)?;
        self.db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM input_documents d JOIN inputs i
             ON i.id=d.input_id AND i.session_id=d.session_id WHERE d.session_id=?1
             AND i.origin='user' AND i.consumed_by IS NOT NULL)",
                [session.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)
    }

    /// Accept the first schema expansion only where it can coexist with
    /// frozen protected main snapshots. Called before claiming or publishing.
    pub(crate) fn check_first_document_contract(
        &self,
        session: Uuid,
    ) -> std::result::Result<(), RpcError> {
        if self.has_input_documents(session)? {
            return Ok(());
        }
        // create_run precedes the main tool prefix, so this also covers a
        // protected prefix that is prepared before its durable snapshot.
        if self.unfinished_run(session)?.is_some() {
            return Err(document_uploads::contract_rejected(
                "active_run",
                "请等待当前运行结束后发送首批文档附件",
            ));
        }
        let journal = self.verified_journal(session).map_err(storage_error)?;
        for snapshot in journal
            .iter()
            .filter(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        {
            let config: crate::providers::chat::ProviderConfig =
                serde_json::from_value(snapshot.payload["provider_config"].clone())
                    .map_err(|_| storage_error("invalid frozen main provider configuration"))?;
            if !crate::providers::continuation::enabled(&config) {
                continue;
            }
            let reference: AssetRef =
                serde_json::from_value(snapshot.payload["tool_registry_asset"].clone())
                    .map_err(|_| storage_error("missing protected main tool registry"))?;
            let tools: Vec<Value> = serde_json::from_slice(&self.read_asset(&reference)?)
                .map_err(|_| storage_error("invalid protected main tool registry"))?;
            if !crate::tools::document_inspect_has_attachment_source(&tools) {
                return Err(document_uploads::contract_rejected(
                    "protected_snapshot_path_only",
                    "请在新会话中发送文档附件",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn verify_input_document_consumption(
        &self,
        session: Uuid,
        id: Uuid,
        snapshot: Option<&JournalEvent>,
    ) -> std::result::Result<(), RpcError> {
        let Some(documents) = document_rows(&self.db, session, Some(id))?.remove(&id) else {
            return Ok(());
        };
        let mut input = self.db.query_row(
            "SELECT id,session_id,operation_id,content,created_at,consumed_by,origin,images_json
             FROM inputs WHERE session_id=?1 AND id=?2",params![session.to_string(),id.to_string()],input_row,
        ).map_err(storage_error)?;
        input.documents = documents;
        if let Some(source) = self
            .committed_event_in(session, id)
            .map_err(storage_error)?
        {
            verify_source(&input, &source, snapshot, &|reference| {
                self.read_asset(reference)
            })?;
        } else if snapshot.is_some() || input.consumed_by.is_some() {
            return Err(RpcError::new(
                CONFLICT,
                "consumed document input source is unavailable",
            ));
        }
        Ok(())
    }

    pub(crate) fn bind_consumed_input_document(
        &self,
        session: Uuid,
        document: Uuid,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<BoundDocument, RpcError> {
        let (bound, evidence) = self.consumed_document_evidence(session, document, check)?;
        evidence.verify(&|reference| self.read_document_asset(reference, check))?;
        check()?;
        Ok(bound)
    }

    pub(super) fn consumed_document_evidence(
        &self,
        session: Uuid,
        document: Uuid,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<(BoundDocument, ConsumedDocumentEvidence), RpcError> {
        check()?;
        self.require_active(session)?;
        let unavailable = document_uploads::unavailable;
        if document.is_nil() {
            return Err(unavailable());
        }
        let mut input = self.db.query_row(
            "SELECT i.id,i.session_id,i.operation_id,i.content,i.created_at,i.consumed_by,i.origin,i.images_json
             FROM input_documents d JOIN inputs i ON i.id=d.input_id AND i.session_id=d.session_id
             WHERE d.session_id=?1 AND d.document_id=?2 AND i.origin='user' AND i.consumed_by IS NOT NULL",
            params![session.to_string(),document.to_string()],input_row
        ).optional().map_err(storage_error)?.ok_or_else(unavailable)?;
        let consumed_by = input.consumed_by.ok_or_else(unavailable)?;
        input.documents = document_rows(&self.db, session, Some(input.id))?
            .remove(&input.id)
            .ok_or_else(unavailable)?;
        let source = self
            .committed_event_in(session, input.id)
            .map_err(storage_error)?
            .ok_or_else(unavailable)?;
        let snapshot = self
            .committed_event_in(session, consumed_by)
            .map_err(storage_error)?
            .ok_or_else(unavailable)?;
        let document = input
            .documents
            .iter()
            .find(|item| item.document_id == document)
            .cloned()
            .ok_or_else(unavailable)?;
        Ok((
            BoundDocument {
                workspace_id: self.workspace_id,
                session_id: session,
                input_id: input.id,
                consumed_by,
                document,
            },
            ConsumedDocumentEvidence {
                input,
                source,
                snapshot,
            },
        ))
    }

    pub(super) fn read_document_asset(
        &self,
        reference: &AssetRef,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Vec<u8>, RpcError> {
        check()?;
        let bytes = self
            .read_asset_controlled(reference, &|| check().map_err(anyhow::Error::new))
            .map_err(|error| match error.downcast::<RpcError>() {
                Ok(error) => error,
                Err(error) => storage_error(error),
            })?;
        check()?;
        Ok(bytes)
    }

    pub(crate) fn read_bound_input_document(
        &self,
        bound: &BoundDocument,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Vec<u8>, RpcError> {
        let current =
            self.bind_consumed_input_document(bound.session_id, bound.document.document_id, check)?;
        if current != *bound {
            return Err(document_uploads::unavailable());
        }
        self.read_document_asset(&bound.document.asset, check)
    }

    /// Operator-only source binding. Acceptance is sufficient even while
    /// this direct user input is queued and has no source journal event.
    pub(crate) fn session_document_source(&self, args: DocumentSource) -> Result<Value, RpcError> {
        let invalid = || RpcError::invalid_params("invalid document source binding");
        if args.session_id.is_nil() || !document_uploads::sha256_valid(&args.expected_sha256) {
            return Err(invalid());
        }
        self.require_active(args.session_id)
            .map_err(|error| match error.code {
                NOT_FOUND | CONFLICT => source_unavailable(),
                _ => error,
            })?;
        let (asset, format) = match (args.document_id, args.event_id, args.artifact_index) {
            (Some(document), None, None) if !document.is_nil() => {
                self.input_document_source(args.session_id, document, &args.expected_sha256)?
            }
            (None, Some(event), Some(index)) if !event.is_nil() && index < 128 => {
                self.artifact_document_source(args.session_id, event, index, &args.expected_sha256)?
            }
            _ => return Err(invalid()),
        };
        Ok(json!({"sha256":asset.sha256, "bytes":asset.bytes, "media_type":format.media_type()}))
    }

    fn input_document_source(
        &self,
        session: Uuid,
        document: Uuid,
        expected_sha256: &str,
    ) -> Result<(AssetRef, DocumentFormat), RpcError> {
        let input = self
            .db
            .query_row(
                "SELECT d.input_id FROM input_documents d
             JOIN inputs i ON i.id=d.input_id AND i.session_id=d.session_id
             WHERE d.session_id=?1 AND d.document_id=?2 AND i.origin='user'",
                params![session.to_string(), document.to_string()],
                |row| canonical_uuid(row, 0),
            )
            .optional()
            .map_err(storage_error)?
            .ok_or_else(source_unavailable)?;
        let source = document_rows(&self.db, session, Some(input))?
            .remove(&input)
            .and_then(|items| items.into_iter().find(|item| item.document_id == document))
            .filter(|item| item.asset.sha256 == expected_sha256)
            .ok_or_else(source_unavailable)?;
        Ok((source.asset, source.format))
    }

    pub(crate) fn input_documents_page(
        &self,
        args: DocumentsPage,
    ) -> std::result::Result<Value, RpcError> {
        let limit = args.limit.unwrap_or(32);
        if !(1..=32).contains(&limit) || args.session_id.is_nil() {
            return Err(bad_cursor());
        }
        self.get_session(args.session_id)?;
        let session = args.session_id.to_string();
        let cursor = args
            .cursor
            .as_deref()
            .map(|encoded| {
                if encoded.len() > 1024 {
                    return Err(bad_cursor());
                }
                let decoded = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| bad_cursor())?;
                if URL_SAFE_NO_PAD.encode(&decoded) != encoded {
                    return Err(bad_cursor());
                }
                let cursor: Cursor = serde_json::from_slice(&decoded).map_err(|_| bad_cursor())?;
                if cursor.version != 1
                    || cursor.workspace != self.workspace_id
                    || cursor.session != args.session_id
                    || cursor.after.row > cursor.upper.row
                    || cursor.after.row < 1
                    || cursor.after.input.is_nil()
                    || cursor.upper.input.is_nil()
                    || cursor.ordinal > 1
                {
                    return Err(bad_cursor());
                }
                for (anchor, ordinal) in
                    [(cursor.upper, None), (cursor.after, Some(cursor.ordinal))]
                {
                    let valid: bool = self.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM inputs i JOIN input_documents d ON d.input_id=i.id
                      AND d.session_id=i.session_id WHERE i.session_id=?1 AND i.rowid=?2 AND i.id=?3
                      AND (?4 IS NULL OR d.ordinal=?4))",
                    params![session,anchor.row,anchor.input.to_string(),ordinal],|row| row.get(0)
                ).map_err(storage_error)?;
                    if !valid {
                        return Err(bad_cursor());
                    }
                }
                Ok(cursor)
            })
            .transpose()?;
        let upper =
            if let Some(cursor) = &cursor {
                Some(cursor.upper)
            } else {
                self.db.query_row(
                "SELECT i.rowid,i.id FROM inputs i JOIN input_documents d ON d.input_id=i.id
                 AND d.session_id=i.session_id WHERE i.session_id=?1 ORDER BY i.rowid DESC LIMIT 1",
                [&session],|row| Ok(Anchor{row:row.get(0)?,input:canonical_uuid(row,1)?}),
            ).optional().map_err(storage_error)?
            };
        let Some(upper) = upper else {
            return Ok(json!({"items":[],"next_cursor":null}));
        };
        let mut statement = self.db.prepare(
            "SELECT i.rowid,i.id,i.operation_id,i.consumed_by,d.ordinal,d.document_id,d.upload_id,d.format,d.sha256,d.bytes
             FROM input_documents d JOIN inputs i ON i.id=d.input_id AND i.session_id=d.session_id
             WHERE d.session_id=?1 AND i.rowid<=?2
               AND (?3 IS NULL OR i.rowid<?3 OR (i.rowid=?3 AND d.ordinal>?4))
             ORDER BY i.rowid DESC,d.ordinal LIMIT ?5"
        ).map_err(storage_error)?;
        let mut rows = statement
            .query(params![
                session,
                upper.row,
                cursor.as_ref().map(|c| c.after.row),
                cursor.as_ref().map(|c| c.ordinal),
                (limit + 1) as i64
            ])
            .map_err(storage_error)?;
        let mut items = Vec::new();
        let mut next_cursor = None;
        let mut last = None;
        while let Some(row) = rows.next().map_err(storage_error)? {
            if items.len() == limit {
                let (after, ordinal) = last.ok_or_else(bad_cursor)?;
                next_cursor = Some(
                    URL_SAFE_NO_PAD.encode(
                        serde_json::to_vec(&Cursor {
                            version: 1,
                            workspace: self.workspace_id,
                            session: args.session_id,
                            upper,
                            after,
                            ordinal,
                        })
                        .map_err(storage_error)?,
                    ),
                );
                break;
            }
            let input = canonical_uuid(row, 1).map_err(storage_error)?;
            let operation = canonical_uuid(row, 2).map_err(storage_error)?;
            let consumed = optional_uuid_column(row, 3).map_err(storage_error)?;
            let ordinal = row.get(4).map_err(storage_error)?;
            let document = document_row(row, 5).map_err(storage_error)?;
            let group = document_rows(&self.db, args.session_id, Some(input))?;
            if group
                .get(&input)
                .and_then(|items| items.get(usize::from(ordinal)))
                != Some(&document)
            {
                return Err(storage_error("invalid input document page ordinal"));
            }
            items.push(json!({"input_id":input,"operation_id":operation,"consumed_by":consumed,"document":document}));
            last = Some((
                Anchor {
                    row: row.get(0).map_err(storage_error)?,
                    input,
                },
                ordinal,
            ));
        }
        Ok(json!({"items":items,"next_cursor":next_cursor}))
    }
}
