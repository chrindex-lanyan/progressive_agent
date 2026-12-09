//! Legacy schema and offline verification for `attachment_grants`.
use super::*;

pub(super) const MAX_GRANTS: i64 = 128;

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

impl Storage {
    pub(crate) fn check_input_document_asset_scope(
        &self,
        session: Uuid,
        reference: &AssetRef,
    ) -> std::result::Result<(), RpcError> {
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
