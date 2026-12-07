//! Per-source operator downloads. A recipient never becomes an owner of the bytes.
use super::session_artifacts::{CallEvidence, Tool, event_call};
use super::*;

pub(super) const SCHEMA: &str = include_str!("asset_grants.sql");
use super::attachment_grants::MAX_GRANTS as GRANT_LIMIT;
type Reply<T> = std::result::Result<T, RpcError>;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AssetSourceKind {
    InputImage,
    ToolArtifact,
}
impl AssetSourceKind {
    fn name(self) -> &'static str {
        match self {
            Self::InputImage => "input_image",
            Self::ToolArtifact => "tool_artifact",
        }
    }
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssetSourceKey {
    pub kind: AssetSourceKind,
    pub source_id: Uuid,
    pub ordinal: u8,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssetSource {
    pub source: AssetSourceKey,
    pub reference: AssetRef,
    pub media_type: String,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct AssetGrant {
    pub grant_id: Uuid,
    pub source_session_id: Uuid,
    pub consumer_session_id: Uuid,
    #[serde(flatten)]
    pub asset: AssetSource,
    pub created_at: String,
}

// Only consumed, direct user images and verified primary tool results are shareable.
const ELIGIBLE: &str =
    "(a.kind='tool_artifact' OR EXISTS(SELECT 1 FROM inputs i WHERE i.id=a.source_id
    AND i.session_id=a.session_id AND i.origin='user' AND i.consumed_by IS NOT NULL
    AND json_extract(i.images_json,'$['||a.ordinal||'].asset.sha256')=a.sha256
    AND json_extract(i.images_json,'$['||a.ordinal||'].asset.bytes')=a.bytes
    AND json_extract(i.images_json,'$['||a.ordinal||'].media_type')=a.media_type))";
const SOURCE_COLS: &str = "a.kind,a.source_id,a.ordinal,a.sha256,a.bytes,a.media_type";
const JOIN: &str =
    "FROM session_asset_grants g JOIN session_asset_sources a ON a.session_id=g.source_session_id
    AND a.kind=g.kind AND a.source_id=g.source_id AND a.ordinal=g.ordinal";
fn absent() -> RpcError {
    RpcError::new(NOT_FOUND, "shared asset unavailable")
}
fn source_row(r: &Row<'_>, i: usize) -> rusqlite::Result<AssetSource> {
    let kind = match r.get::<_, String>(i)?.as_str() {
        "input_image" => AssetSourceKind::InputImage,
        "tool_artifact" => AssetSourceKind::ToolArtifact,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(AssetSource {
        source: AssetSourceKey {
            kind,
            source_id: uuid_column(r, i + 1)?,
            ordinal: r.get(i + 2)?,
        },
        reference: AssetRef {
            sha256: r.get(i + 3)?,
            bytes: r.get(i + 4)?,
        },
        media_type: r.get(i + 5)?,
    })
}
fn grant_row(r: &Row<'_>) -> rusqlite::Result<AssetGrant> {
    Ok(AssetGrant {
        grant_id: uuid_column(r, 0)?,
        source_session_id: uuid_column(r, 1)?,
        consumer_session_id: uuid_column(r, 2)?,
        created_at: r.get(3)?,
        asset: source_row(r, 4)?,
    })
}
fn select_grants() -> String {
    format!(
        "SELECT g.grant_id,g.source_session_id,g.consumer_session_id,g.created_at,{SOURCE_COLS} {JOIN} WHERE g.workspace_id=?1 AND g.sha256=a.sha256 AND g.bytes=a.bytes AND g.evidence_id=CASE WHEN a.kind='tool_artifact' THEN a.source_id ELSE (SELECT consumed_by FROM inputs WHERE id=a.source_id AND session_id=a.session_id) END AND {ELIGIBLE}"
    )
}

impl Storage {
    pub(crate) fn asset_grant_sources(&self, session: Uuid, before: Option<u64>) -> Reply<Value> {
        self.require_active(session)?;
        let bound = before
            .map(i64::try_from)
            .transpose()
            .map_err(|_| RpcError::invalid_params("invalid source cursor"))?
            .unwrap_or(i64::MAX);
        let mut stmt=self.db.prepare(&format!("SELECT a.rowid,{SOURCE_COLS} FROM session_asset_sources a WHERE a.session_id=?1 AND a.rowid<?2 AND {ELIGIBLE} ORDER BY a.rowid DESC LIMIT 17")).map_err(storage_error)?;
        let mut rows = stmt
            .query_map(params![session.to_string(), bound], |r| {
                Ok((r.get::<_, u64>(0)?, source_row(r, 1)?))
            })
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        let next = (rows.len() == 17).then(|| rows[15].0.to_string());
        rows.truncate(16);
        Ok(json!({"items":rows.into_iter().map(|(_,s)|s).collect::<Vec<_>>(),"next_cursor":next}))
    }
    pub(crate) fn registered_asset_source(
        &self,
        source: Uuid,
        key: &AssetSourceKey,
        expected: &str,
    ) -> Reply<AssetSource> {
        self.require_active(source)?;
        self.db.query_row(&format!("SELECT {SOURCE_COLS} FROM session_asset_sources a WHERE a.session_id=?1 AND a.kind=?2 AND a.source_id=?3 AND a.ordinal=?4 AND a.sha256=?5 AND {ELIGIBLE}"),
            params![source.to_string(),key.kind.name(),key.source_id.to_string(),key.ordinal,expected],|r|source_row(r,0)).optional().map_err(storage_error)?.ok_or_else(absent)
    }
    pub(crate) fn verified_asset_source(
        &self,
        source: Uuid,
        key: &AssetSourceKey,
        expected: &str,
        check: &dyn Fn() -> Reply<()>,
    ) -> Reply<(AssetSource, Uuid)> {
        check()?;
        let s = source.to_string();
        let asset = self.registered_asset_source(source, key, expected)?;
        let evidence = if key.kind == AssetSourceKind::InputImage {
            let (operation,snapshot,images):(Uuid,Uuid,String)=self.db.query_row("SELECT operation_id,consumed_by,images_json FROM inputs WHERE session_id=?1 AND id=?2 AND origin='user'",params![s,key.source_id.to_string()],|r|Ok((uuid_column(r,0)?,uuid_column(r,1)?,r.get(2)?))).map_err(storage_error)?;
            let images: Value = serde_json::from_str(&images).map_err(storage_error)?;
            let mut input_seq = None;
            let mut snapshot_seq = None;
            self.visit_observed_journal(source, |event| {
                check()?;
                if event.event_id == key.source_id
                    && event.kind == "user.message"
                    && event.payload["input_id"] == json!(key.source_id)
                    && event.payload["operation_id"] == json!(operation)
                    && event.payload["origin"] == "user"
                    && event.payload["images"] == images
                {
                    input_seq = event.seq.parse::<u64>().ok();
                }
                if event.event_id == snapshot
                    && event.kind == "request.snapshot"
                    && event.payload["purpose"] == "main"
                    && event.payload["input_ids"].as_array().is_some_and(|ids| {
                        ids.iter().filter(|id| **id == json!(key.source_id)).count() == 1
                    })
                {
                    snapshot_seq = event.seq.parse::<u64>().ok();
                }
                Ok(())
            })?;
            if input_seq
                .zip(snapshot_seq)
                .is_none_or(|(input, request)| input >= request)
            {
                return Err(absent());
            }
            snapshot
        } else {
            // The indexed call narrows memory to these witnesses. The physical result must still
            // name the exact item the operator selected when creating a new authorization.
            let call=self.db.query_row("SELECT call_id FROM session_asset_sources WHERE session_id=?1 AND kind='tool_artifact' AND source_id=?2 AND ordinal=?3",params![s,key.source_id.to_string(),key.ordinal],|r|uuid_column(r,0)).map_err(storage_error)?;
            let mut evidence = CallEvidence::default();
            let mut verified = false;
            self.visit_observed_journal(source, |event| {
                check()?;
                if event_call(event) == Some(call)
                    && let Some(tool) = evidence.observe(event, call, true)
                    && event.event_id == key.source_id
                {
                    let message = crate::projection::message_from_reader(
                        &|reference| self.read_asset(reference),
                        event,
                    )?;
                    let projected = super::session_artifacts::transcript_artifacts(
                        tool.name(),
                        event,
                        &message,
                    );
                    verified = projected["items"].as_array().is_some_and(|items| {
                        items.iter().any(|i| {
                            i["artifact_index"] == key.ordinal
                                && i["asset"] == json!(asset.reference)
                                && i["media_type"] == asset.media_type
                        })
                    });
                }
                Ok(())
            })?;
            if !verified {
                return Err(absent());
            }
            key.source_id
        };
        check()?;
        Ok((asset, evidence))
    }

    pub(crate) fn create_asset_grant(
        &self,
        source: Uuid,
        consumer: Uuid,
        key: AssetSourceKey,
        expected: &str,
        client: Uuid,
        check: &dyn Fn() -> Reply<()>,
    ) -> Reply<AssetGrant> {
        check()?;
        if source == consumer {
            return Err(RpcError::invalid_params(
                "asset grant requires distinct sessions",
            ));
        }
        self.require_active(consumer)?;
        let (s, c, w) = (
            source.to_string(),
            consumer.to_string(),
            self.workspace_id.to_string(),
        );
        let (asset, evidence) = self.verified_asset_source(source, &key, expected, check)?;
        let grant_id = Uuid::new_v4();
        let created_at = now_timestamp();
        let existing=self.db.query_row("SELECT grant_id FROM session_asset_grants WHERE source_session_id=?1 AND consumer_session_id=?2 AND kind=?3 AND source_id=?4 AND ordinal=?5",params![s,c,key.kind.name(),key.source_id.to_string(),key.ordinal],|r|uuid_column(r,0)).optional().map_err(storage_error)?;
        if let Some(id) = existing {
            return self.asset_grant(consumer, id);
        }
        check()?;
        let inserted=self.db.execute("INSERT INTO session_asset_grants(grant_id,workspace_id,source_session_id,consumer_session_id,kind,source_id,ordinal,created_by,created_at,sha256,bytes,evidence_id)
            SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?11,?12,?13 WHERE (SELECT count(*) FROM session_asset_grants WHERE workspace_id=?2)+(SELECT count(*) FROM attachment_grants WHERE workspace_id=?2)<?10",params![grant_id.to_string(),w,s,c,key.kind.name(),key.source_id.to_string(),key.ordinal,client.to_string(),created_at,GRANT_LIMIT,asset.reference.sha256,asset.reference.bytes,evidence.to_string()]).map_err(storage_error)?;
        if inserted != 1 {
            return Err(RpcError::new(
                CONFLICT,
                "workspace asset grant limit reached",
            ));
        }
        Ok(AssetGrant {
            grant_id,
            source_session_id: source,
            consumer_session_id: consumer,
            asset,
            created_at,
        })
    }
    pub(crate) fn asset_grant(&self, consumer: Uuid, id: Uuid) -> Reply<AssetGrant> {
        self.require_active(consumer)?;
        let grant = self
            .db
            .query_row(
                &format!(
                    "{} AND g.consumer_session_id=?2 AND g.grant_id=?3",
                    select_grants()
                ),
                params![
                    self.workspace_id.to_string(),
                    consumer.to_string(),
                    id.to_string()
                ],
                grant_row,
            )
            .optional()
            .map_err(storage_error)?
            .ok_or_else(absent)?;
        self.require_active(grant.source_session_id)?;
        Ok(grant)
    }
    pub(crate) fn asset_grants(&self, session: Uuid) -> Reply<Vec<AssetGrant>> {
        self.require_active(session)?;
        let mut stmt=self.db.prepare(&format!("{} AND (g.source_session_id=?2 OR g.consumer_session_id=?2) ORDER BY g.created_at,g.grant_id LIMIT ?3",select_grants())).map_err(storage_error)?;
        let grants = stmt
            .query_map(
                params![
                    self.workspace_id.to_string(),
                    session.to_string(),
                    GRANT_LIMIT + 1
                ],
                grant_row,
            )
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        if grants.len() > GRANT_LIMIT as usize {
            return Err(storage_error("workspace asset grant limit exceeded"));
        }
        Ok(grants)
    }
    pub(crate) fn revoke_asset_grant(&self, session: Uuid, id: Uuid) -> Reply<bool> {
        self.require_active(session)?;
        self.db.execute("DELETE FROM session_asset_grants WHERE workspace_id=?1 AND grant_id=?2 AND (source_session_id=?3 OR consumer_session_id=?3)",params![self.workspace_id.to_string(),id.to_string(),session.to_string()]).map(|n| n==1).map_err(storage_error)
    }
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

/// The existing metadata revision makes ordinary pages a pair of indexed reads. A change to
/// model settings alone leaves the grant valid. An archive followed by a restore never does.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AssetParticipant {
    pub workspace_revision: u64,
    pub session_revision: u64,
    pub last_transition: Option<Uuid>,
}
#[cfg(target_os = "linux")]
impl Storage {
    pub(crate) fn asset_participant(
        &self,
        session: Uuid,
        prior: Option<&AssetParticipant>,
    ) -> Reply<AssetParticipant> {
        self.require_active(session)?;
        let (workspace_revision,session_revision):(u64,u64)=self.db.query_row("SELECT w.revision,m.revision FROM workspaces w JOIN sessions s ON s.workspace_id=w.id JOIN session_metadata m ON m.session_id=s.id WHERE s.id=?1 AND w.id=?2 AND w.lifecycle='active' AND m.lifecycle='active'",params![session.to_string(),self.workspace_id.to_string()],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(storage_error)?.ok_or_else(absent)?;
        if let Some(prior) = prior {
            if prior.workspace_revision != workspace_revision {
                return Err(absent());
            }
            if prior.session_revision == session_revision {
                return Ok(prior.clone());
            }
        }
        let last_transition = if session_revision == 0 {
            None
        } else {
            self.db.query_row("SELECT operation_id FROM business_audits WHERE session_id=?1 AND kind='session_action' AND json_valid(result_json) AND json_extract(result_json,'$.action.type') IN ('archive','restore','delete') ORDER BY rowid DESC LIMIT 1",[session.to_string()],|r|uuid_column(r,0)).optional().map_err(storage_error)?
        };
        if prior.is_some_and(|p| p.last_transition != last_transition) {
            return Err(absent());
        }
        Ok(AssetParticipant {
            workspace_revision,
            session_revision,
            last_transition,
        })
    }
}
