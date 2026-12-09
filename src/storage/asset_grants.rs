//! Per-source operator downloads. A recipient never becomes an owner of the bytes.
use super::session_artifacts::{CallEvidence, Tool, event_call};
use super::*;

pub(super) const SCHEMA: &str = include_str!("asset_grants.sql");
type Reply<T> = std::result::Result<T, RpcError>;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AssetSourceKind {
    InputImage,
    ToolArtifact,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssetSourceKey {
    pub kind: AssetSourceKind,
    pub source_id: Uuid,
    pub ordinal: u8,
}
/// The tool envelope and safe media classification here are the operator transcript's own projection.
pub(super) fn record_tool(
    tx: &Transaction<'_>,
    event: &JournalEvent,
    tool: Tool,
    read: &dyn Fn(&AssetRef) -> Reply<Vec<u8>>,
) -> Result<()> {
    let Ok(message) = crate::projection::message_from_reader(read, event) else {
        return Ok(());
    };
    let projected = super::session_artifacts::transcript_artifacts(tool.name(), event, &message);
    let Some(items) = projected["items"].as_array() else {
        return Ok(());
    };
    if items.is_empty() {
        return Ok(());
    }
    let mut insert=tx.prepare_cached("INSERT INTO session_asset_sources(session_id,kind,source_id,ordinal,sha256,bytes,media_type,call_id)
        VALUES(?1,'tool_artifact',?2,?3,?4,?5,?6,?7) ON CONFLICT(session_id,kind,source_id,ordinal) DO NOTHING")?;
    for item in items {
        let asset: AssetRef = serde_json::from_value(item["asset"].clone())?;
        insert.execute(params![
            event.session_id.to_string(),
            event.event_id.to_string(),
            item["artifact_index"].as_u64(),
            asset.sha256,
            asset.bytes,
            item["media_type"].as_str(),
            event.payload["call_id"].as_str()
        ])?;
    }
    Ok(())
}
/// A previously unindexed journal (migration or an unacknowledged append after a crash)
/// is walked once. Only compact per-call witnesses go into SQLite's private scratch file.
pub(super) struct Recovery(Connection);
impl Recovery {
    pub(super) fn new() -> Result<Self> {
        let db = Connection::open("")?;
        db.execute_batch("PRAGMA cache_size=-512; CREATE TABLE calls(id TEXT PRIMARY KEY, evidence BLOB NOT NULL); BEGIN;")?;
        Ok(Self(db))
    }
    pub(super) fn observe(
        &self,
        tx: &Transaction<'_>,
        event: &JournalEvent,
        read: &dyn Fn(&AssetRef) -> Reply<Vec<u8>>,
    ) -> Result<()> {
        let Some(call) = event_call(event) else {
            return Ok(());
        };
        let id = call.to_string();
        let raw = self
            .0
            .prepare_cached("SELECT evidence FROM calls WHERE id=?1")?
            .query_row([&id], |r| r.get::<_, Vec<u8>>(0))
            .optional()?;
        let mut witness: CallEvidence = raw
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()?
            .unwrap_or_default();
        if matches!(witness, CallEvidence::Closed) {
            return Ok(());
        }
        if let Some(tool) = witness.observe(event, call, true) {
            record_tool(tx, event, tool, read)?;
        }
        if !matches!(witness, CallEvidence::Unseen) {
            self.0.prepare_cached("INSERT INTO calls(id,evidence) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET evidence=excluded.evidence")?.execute(params![id,serde_json::to_vec(&witness)?])?;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub(super) fn verify_offline(db: &Connection) -> Result<()> {
    let expected = super::session_dependencies::expected_grant_schema(37)?;
    for (kind, name, table, sql) in expected
        .iter()
        .filter(|o| o.1.starts_with("session_asset_"))
    {
        let found: Option<String> = db
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE type=?1 AND name=?2 AND tbl_name=?3",
                params![kind, name, table],
                |r| r.get(0),
            )
            .optional()?;
        ensure!(&found == sql, "asset sharing schema differs: {name}");
    }
    let invalid: bool = db.query_row(include_str!("asset_grant_check.sql"), [], |r| r.get(0))?;
    ensure!(!invalid, "invalid asset origin or grant binding");
    Ok(())
}
