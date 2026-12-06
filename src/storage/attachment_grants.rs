//! Human-only document grants, separate from history and model permissions.
use super::*;
use crate::document_uploads::DocumentFormat;

pub(super) const MAX_GRANTS: i64 = 128;
type GrantResult<T> = std::result::Result<T, RpcError>;

pub(crate) const SCHEMA: &str = "
CREATE INDEX input_documents_sha256 ON input_documents(sha256,session_id);
CREATE TABLE attachment_grants (
    grant_id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    source_session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    consumer_session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    document_id TEXT NOT NULL,
    input_id TEXT NOT NULL,
    consumed_by TEXT NOT NULL,
    format TEXT NOT NULL CHECK(format IN ('docx','xlsx','pptx','pdf')),
    sha256 TEXT NOT NULL CHECK(length(sha256)=64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
    bytes INTEGER NOT NULL CHECK(bytes BETWEEN 1 AND 8388608),
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    CHECK(source_session_id<>consumer_session_id),
    UNIQUE(workspace_id,source_session_id,consumer_session_id,document_id),
    FOREIGN KEY(source_session_id,document_id) REFERENCES input_documents(session_id,document_id) ON DELETE CASCADE
);
CREATE INDEX attachment_grants_source ON attachment_grants(source_session_id);
CREATE INDEX attachment_grants_consumer ON attachment_grants(consumer_session_id);
CREATE TRIGGER attachment_grants_session_inactive AFTER UPDATE OF lifecycle ON session_metadata
    WHEN NEW.lifecycle<>'active' BEGIN
    DELETE FROM attachment_grants WHERE source_session_id=NEW.session_id OR consumer_session_id=NEW.session_id;
END;
CREATE TRIGGER attachment_grants_session_retirement AFTER INSERT ON session_retirements BEGIN
    DELETE FROM attachment_grants WHERE source_session_id=NEW.session_id OR consumer_session_id=NEW.session_id;
END;
CREATE TRIGGER attachment_grants_workspace_inactive AFTER UPDATE OF lifecycle ON workspaces
    WHEN NEW.lifecycle<>'active' BEGIN
    DELETE FROM attachment_grants WHERE workspace_id=NEW.id;
END;";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AttachmentGrant {
    pub grant_id: Uuid,
    pub source_session_id: Uuid,
    pub consumer_session_id: Uuid,
    pub document_id: Uuid,
    pub format: DocumentFormat,
    pub reference: AssetRef,
    pub created_at: String,
}

#[derive(PartialEq, Eq)]
struct GrantRow {
    grant: AttachmentGrant,
    input: Uuid,
    consumed_by: Uuid,
}

pub(crate) struct DocumentGrantRead {
    row: GrantRow,
    evidence: super::input_documents::ConsumedDocumentEvidence,
}

impl DocumentGrantRead {
    pub(crate) fn grant(&self) -> &AttachmentGrant {
        &self.row.grant
    }

    pub(crate) fn verify_source(
        &self,
        read: &dyn Fn(&AssetRef) -> GrantResult<Vec<u8>>,
    ) -> GrantResult<()> {
        self.evidence.verify(read)
    }
}

const SELECT: &str = "SELECT grant_id,source_session_id,consumer_session_id,document_id,format,sha256,bytes,created_at,input_id,consumed_by FROM attachment_grants";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<GrantRow> {
    let format =
        DocumentFormat::parse(&r.get::<_, String>(4)?).ok_or(rusqlite::Error::InvalidQuery)?;
    Ok(GrantRow {
        grant: AttachmentGrant {
            grant_id: uuid_column(r, 0)?,
            source_session_id: uuid_column(r, 1)?,
            consumer_session_id: uuid_column(r, 2)?,
            document_id: uuid_column(r, 3)?,
            format,
            reference: AssetRef {
                sha256: r.get(5)?,
                bytes: r.get(6)?,
            },
            created_at: r.get(7)?,
        },
        input: uuid_column(r, 8)?,
        consumed_by: uuid_column(r, 9)?,
    })
}

fn unavailable() -> RpcError {
    RpcError::new(NOT_FOUND, "attachment grant unavailable")
}

impl Storage {
    pub(crate) fn create_document_grant(
        &self,
        source: Uuid,
        consumer: Uuid,
        document: Uuid,
        creator: Uuid,
        check: &dyn Fn() -> GrantResult<()>,
    ) -> GrantResult<AttachmentGrant> {
        check()?;
        if source == consumer || creator.is_nil() {
            return Err(RpcError::invalid_params(
                "attachment grant requires distinct sessions and a creator",
            ));
        }
        self.require_active(consumer)?;
        let bound = self.bind_consumed_input_document(source, document, check)?;
        let workspace_id = self.workspace_id.to_string();
        if let Some(existing) = self.db.query_row(
            &format!("{SELECT} WHERE workspace_id=?1 AND source_session_id=?2 AND consumer_session_id=?3 AND document_id=?4"),
            params![workspace_id, source.to_string(), consumer.to_string(), document.to_string()], row,
        ).optional().map_err(storage_error)? {
            if existing.input != bound.input_id || existing.consumed_by != bound.consumed_by
                || existing.grant.format != bound.document.format || existing.grant.reference != bound.document.asset {
                return Err(unavailable());
            }
            check()?;
            return Ok(existing.grant);
        }
        let grant = AttachmentGrant {
            grant_id: Uuid::new_v4(),
            source_session_id: source,
            consumer_session_id: consumer,
            document_id: document,
            format: bound.document.format,
            reference: bound.document.asset,
            created_at: now_timestamp(),
        };
        check()?;
        // The core serializes normal access with the storage lock. The predicate
        // also makes the cap atomic at the SQLite writer boundary.
        let changed = self.db.execute("INSERT INTO attachment_grants
            (grant_id,workspace_id,source_session_id,consumer_session_id,document_id,input_id,consumed_by,format,sha256,bytes,created_by,created_at)
            SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12
            WHERE (SELECT COUNT(*) FROM attachment_grants WHERE workspace_id=?2)+(SELECT COUNT(*) FROM session_asset_grants WHERE workspace_id=?2)< ?13",
            params![grant.grant_id.to_string(),workspace_id,source.to_string(),consumer.to_string(),document.to_string(),
                bound.input_id.to_string(),bound.consumed_by.to_string(),grant.format.as_str(),grant.reference.sha256,
                grant.reference.bytes,creator.to_string(),grant.created_at,MAX_GRANTS]).map_err(storage_error)?;
        if changed != 1 {
            return Err(RpcError::new(
                CONFLICT,
                "workspace attachment grant limit reached",
            ));
        }
        Ok(grant)
    }

    fn active_document_grant(&self, consumer: Uuid, grant_id: Uuid) -> GrantResult<GrantRow> {
        self.require_active(consumer)?;
        let row = self
            .db
            .query_row(
                &format!(
                    "{SELECT} WHERE workspace_id=?1 AND consumer_session_id=?2 AND grant_id=?3"
                ),
                params![
                    self.workspace_id.to_string(),
                    consumer.to_string(),
                    grant_id.to_string()
                ],
                row,
            )
            .optional()
            .map_err(storage_error)?
            .ok_or_else(unavailable)?;
        Ok(row)
    }

    pub(crate) fn prepare_document_grant_read(
        &self,
        consumer: Uuid,
        grant_id: Uuid,
        check: &dyn Fn() -> GrantResult<()>,
    ) -> GrantResult<DocumentGrantRead> {
        check()?;
        let row = self.active_document_grant(consumer, grant_id)?;
        let grant = &row.grant;
        let (bound, evidence) =
            self.consumed_document_evidence(grant.source_session_id, grant.document_id, check)?;
        if row.input != bound.input_id
            || row.consumed_by != bound.consumed_by
            || grant.format != bound.document.format
            || grant.reference != bound.document.asset
        {
            return Err(unavailable());
        }
        Ok(DocumentGrantRead { row, evidence })
    }

    /// Recheck the exact binding at delivery after unlocked file I/O. Revocation
    /// and lifecycle triggers can remove the row but cannot revive this identity.
    pub(crate) fn recheck_document_grant_read(
        &self,
        prepared: &DocumentGrantRead,
    ) -> GrantResult<()> {
        let grant = prepared.grant();
        if self.active_document_grant(grant.consumer_session_id, grant.grant_id)? != prepared.row {
            return Err(unavailable());
        }
        self.require_active(grant.source_session_id)
    }

    pub(crate) fn revoke_document_grant(
        &self,
        participant: Uuid,
        grant_id: Uuid,
    ) -> GrantResult<bool> {
        self.require_active(participant)?;
        self.db
            .execute(
                "DELETE FROM attachment_grants WHERE workspace_id=?1 AND grant_id=?2
                AND (source_session_id=?3 OR consumer_session_id=?3)",
                params![
                    self.workspace_id.to_string(),
                    grant_id.to_string(),
                    participant.to_string()
                ],
            )
            .map(|n| n == 1)
            .map_err(storage_error)
    }

    pub(crate) fn list_document_grants(&self, session: Uuid) -> GrantResult<Vec<AttachmentGrant>> {
        self.require_active(session)?;
        let mut stmt = self.db.prepare(&format!("{SELECT} WHERE workspace_id=?1
            AND (source_session_id=?2 OR consumer_session_id=?2) ORDER BY created_at,grant_id LIMIT ?3"))
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(
                params![
                    self.workspace_id.to_string(),
                    session.to_string(),
                    MAX_GRANTS + 1
                ],
                row,
            )
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        if rows.len() > MAX_GRANTS as usize {
            return Err(storage_error("workspace attachment grant limit exceeded"));
        }
        rows.into_iter()
            .map(|r| {
                self.require_active(r.grant.source_session_id)?;
                self.require_active(r.grant.consumer_session_id)?;
                Ok(r.grant)
            })
            .collect()
    }

    /// The legacy hash reader is not a grant channel. Hashes known as input
    /// documents are scoped to direct-user owners across this storage DB.
    pub(crate) fn check_input_document_asset_scope(
        &self,
        session: Uuid,
        reference: &AssetRef,
    ) -> GrantResult<()> {
        let (registered, owned): (bool, bool) = self.db.query_row("SELECT
            (EXISTS(SELECT 1 FROM input_documents WHERE sha256=?1) OR EXISTS(SELECT 1 FROM session_asset_sources WHERE sha256=?1)),
            EXISTS(SELECT 1 FROM input_documents d JOIN inputs i ON i.id=d.input_id AND i.session_id=d.session_id
                WHERE d.sha256=?1 AND d.session_id=?2 AND d.bytes=?3 AND i.origin='user') OR EXISTS(SELECT 1 FROM session_asset_sources WHERE sha256=?1 AND session_id=?2 AND bytes=?3)",
            params![reference.sha256,session.to_string(),reference.bytes], |r| Ok((r.get(0)?,r.get(1)?)),
        ).map_err(storage_error)?;
        if registered {
            self.get_session(session)?;
        }
        if registered && !owned {
            return Err(RpcError::new(NOT_FOUND, "asset unavailable"));
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub(super) fn verify_offline(db: &Connection) -> Result<()> {
    let expected = super::session_dependencies::expected_grant_schema(32)?;
    for (kind, name, table, sql) in expected
        .iter()
        .filter(|o| o.1.starts_with("attachment_grants"))
    {
        let found: Option<String> = db
            .query_row(
                "SELECT sql FROM main.sqlite_schema WHERE type=?1 AND name=?2 AND tbl_name=?3",
                params![kind, name, table],
                |r| r.get(0),
            )
            .optional()?;
        ensure!(&found == sql, "attachment grant schema differs: {name}");
    }
    let extra_trigger: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger' AND lower(tbl_name)='attachment_grants')",
        [],
        |r| r.get(0),
    )?;
    ensure!(!extra_trigger, "unexpected attachment grant trigger");
    let bad: bool = db.query_row(INVALID_GRANT_ROWS, [], |r| r.get(0))?;
    ensure!(!bad, "invalid persisted attachment grant binding");
    let over_cap: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM attachment_grants GROUP BY workspace_id HAVING COUNT(*)>?1)",
        [MAX_GRANTS],
        |r| r.get(0),
    )?;
    ensure!(!over_cap, "workspace attachment grant limit exceeded");
    let mut stmt = db.prepare("SELECT grant_id,created_by,created_at FROM attachment_grants")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        for col in [0, 1] {
            let raw: String = row.get(col)?;
            let id = Uuid::parse_str(&raw)?;
            ensure!(
                !id.is_nil() && id.to_string() == raw,
                "invalid attachment grant identity"
            );
        }
        let raw: String = row.get(2)?;
        let at = chrono::DateTime::parse_from_rfc3339(&raw)?.with_timezone(&Utc);
        ensure!(
            at.to_rfc3339_opts(SecondsFormat::Micros, true) == raw,
            "invalid attachment grant creation time"
        );
    }
    Ok(())
}

// Existing document verification separately checks the bound input/journal/asset.
// IS / NOT EXISTS deliberately reject absent/NULL operands.
#[cfg(target_os = "linux")]
const INVALID_GRANT_ROWS: &str = "SELECT EXISTS(SELECT 1 FROM attachment_grants g
    WHERE g.source_session_id=g.consumer_session_id OR NOT EXISTS (
        SELECT 1 FROM workspaces w
        JOIN sessions s ON s.id=g.source_session_id AND s.workspace_id=w.id
        JOIN sessions c ON c.id=g.consumer_session_id AND c.workspace_id=w.id
        JOIN session_metadata sm ON sm.session_id=s.id AND sm.lifecycle='active'
        JOIN session_metadata cm ON cm.session_id=c.id AND cm.lifecycle='active'
        JOIN input_documents d ON d.session_id=s.id AND d.document_id=g.document_id
        JOIN inputs i ON i.session_id=s.id AND i.id=d.input_id
        WHERE w.id=g.workspace_id AND w.lifecycle='active' AND i.origin='user'
            AND i.consumed_by IS NOT NULL AND i.consumed_by=g.consumed_by AND d.input_id=g.input_id
            AND d.format=g.format AND d.sha256=g.sha256 AND d.bytes=g.bytes
    ) OR EXISTS (SELECT 1 FROM session_retirements r
        WHERE r.session_id IN (g.source_session_id,g.consumer_session_id)))";
