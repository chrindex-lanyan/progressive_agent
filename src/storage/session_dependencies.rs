//! Read-only session ownership and incoming-dependency inventory.
//! Findings are preservation constraints, never authorization to release rows.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;

const MAX_ROWS: usize = 1_000_000;
const MAX_BYTES: u64 = 512 * 1024 * 1024;
const MAX_FINDINGS: usize = 10_000;

fn identifier(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "unsupported retention identifier"
    );
    Ok(())
}
pub(super) fn owned(table: &str, alias: &str) -> Option<String> {
    let session = format!("{alias}.session_id=?1");
    Some(match table {
        "sessions" => format!("{alias}.id=?1"),
        "approvals"
        | "automation_runs"
        | "automations"
        | "background_jobs"
        | "business_audits"
        | "event_index"
        | "inputs"
        | "input_documents"
        | "session_asset_sources"
        | "journal_heads"
        | "operations"
        | "plan_items"
        | "runs"
        | "session_controls"
        | "session_metadata"
        | "session_plans"
        | "session_team_modes"
        | "tasknode_reminder_occurrences"
        | "tasknode_wakes"
        | "user_question_answer_operations"
        | "user_questions" => session,
        "teams" => format!("{alias}.root_session_id=?1"),
        "team_members"
        | "team_messages"
        | "team_tasks"
        | "board_entries"
        | "board_history"
        | "board_locks"
        | "team_member_runs"
        | "team_task_dispatches"
        | "team_task_claims"
        | "team_completions"
        | "team_member_steps"
        | "team_member_tool_calls" => {
            format!("{alias}.team_id IN (SELECT id FROM teams WHERE root_session_id=?1)")
        }
        "background_job_output" => {
            format!("{alias}.job_id IN (SELECT id FROM background_jobs WHERE session_id=?1)")
        }
        "verification_aliases" => format!(
            "{alias}.canonical_operation_id IN (SELECT operation_id FROM business_audits WHERE session_id=?1)"
        ),
        "team_member_deliveries" | "team_leader_message_wakes" => format!(
            "{alias}.message_id IN (SELECT id FROM team_messages WHERE team_id IN (SELECT id FROM teams WHERE root_session_id=?1))"
        ),
        "team_task_dependencies" => format!(
            "{alias}.task_id IN (SELECT id FROM team_tasks WHERE team_id IN (SELECT id FROM teams WHERE root_session_id=?1))"
        ),
        _ => return None,
    })
}

pub(super) const MAX_RELEASE_SESSIONS: usize = 16;

struct ReleaseSelection<'a> {
    members: &'a BTreeSet<Uuid>,
    cte: String,
    bindings: Vec<String>,
}
impl<'a> ReleaseSelection<'a> {
    fn new(storage: &Storage, target: Uuid, members: &'a BTreeSet<Uuid>) -> Result<Self> {
        ensure!(
            !members.is_empty()
                && members.len() <= MAX_RELEASE_SESSIONS
                && members.contains(&target)
                && !members.contains(&Uuid::nil()),
            "invalid retention selection"
        );
        for member in members {
            ensure!(
                storage.find_session(*member)?.is_some(),
                "retention selection contains an unknown session"
            );
        }
        let values = (2..=members.len() + 1)
            .map(|n| format!("(?{n})"))
            .collect::<Vec<_>>()
            .join(",");
        let bindings = std::iter::once(target)
            .chain(members.iter().copied())
            .map(|id| id.to_string())
            .collect();
        Ok(Self {
            members,
            cte: format!("WITH retiring_sessions(id) AS (VALUES {values})"),
            bindings,
        })
    }
    fn owned(&self, table: &str, alias: &str) -> Result<Option<String>> {
        owned(table, alias)
            .map(|predicate| {
                let selected = predicate.replace("=?1", " IN (SELECT id FROM retiring_sessions)");
                ensure!(
                    !selected.contains("?1"),
                    "unsupported group ownership predicate"
                );
                Ok(selected)
            })
            .transpose()
    }
}

struct Budget {
    rows: usize,
    bytes: u64,
}
impl Budget {
    fn row(&mut self) -> Result<()> {
        self.rows += 1;
        ensure!(self.rows <= MAX_ROWS, "dependency row scan exceeds bound");
        Ok(())
    }
    fn bytes(&mut self, amount: usize) -> Result<()> {
        self.bytes = self
            .bytes
            .checked_add(amount as u64)
            .context("dependency scan overflow")?;
        ensure!(
            self.bytes <= MAX_BYTES,
            "dependency scan exceeds byte bound"
        );
        Ok(())
    }
}
struct IdIndex<'a> {
    values: &'a BTreeSet<Uuid>,
    prefixes: BTreeSet<u32>,
}
impl<'a> IdIndex<'a> {
    fn new(values: &'a BTreeSet<Uuid>) -> Self {
        Self {
            values,
            prefixes: values
                .iter()
                .map(|id| u32::from_be_bytes(id.as_bytes()[..4].try_into().expect("UUID prefix")))
                .collect(),
        }
    }
    fn consider(&self, token: &[u8], output: &mut BTreeSet<Uuid>) {
        let prefix = token[..8]
            .iter()
            .try_fold(0u32, |n, b| (*b as char).to_digit(16).map(|v| (n << 4) | v));
        if prefix.is_some_and(|p| self.prefixes.contains(&p))
            && let Ok(text) = std::str::from_utf8(token)
            && let Ok(id) = Uuid::parse_str(text)
            && self.values.contains(&id)
        {
            output.insert(id);
        }
    }
}
fn raw_mentions(bytes: &[u8], ids: &IdIndex<'_>, output: &mut BTreeSet<Uuid>) {
    for token in bytes.split(|b| !b.is_ascii_hexdigit() && *b != b'-') {
        for candidate in token.windows(36) {
            if [8, 13, 18, 23].into_iter().all(|i| candidate[i] == b'-') {
                ids.consider(candidate, output);
            }
        }
    }
    for token in bytes.split(|b| !b.is_ascii_hexdigit()) {
        for candidate in token.windows(32) {
            ids.consider(candidate, output);
        }
    }
}
fn mentions(
    bytes: &[u8],
    ids: &IdIndex<'_>,
    output: &mut BTreeSet<Uuid>,
    budget: &mut Budget,
    depth: usize,
) -> Result<()> {
    ensure!(depth <= 64, "dependency JSON nesting exceeds bound");
    budget.bytes(bytes.len())?;
    raw_mentions(bytes, ids, output);
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        fn visit(
            value: &Value,
            ids: &IdIndex<'_>,
            out: &mut BTreeSet<Uuid>,
            budget: &mut Budget,
            depth: usize,
        ) -> Result<()> {
            ensure!(depth <= 64, "dependency JSON nesting exceeds bound");
            match value {
                Value::String(text) => mentions(text.as_bytes(), ids, out, budget, depth + 1)?,
                Value::Array(values) => {
                    for v in values {
                        visit(v, ids, out, budget, depth + 1)?;
                    }
                }
                Value::Object(values) => {
                    for (k, v) in values {
                        mentions(k.as_bytes(), ids, out, budget, depth + 1)?;
                        visit(v, ids, out, budget, depth + 1)?;
                    }
                }
                _ => {}
            }
            Ok(())
        }
        visit(&value, ids, output, budget, depth + 1)?;
    }
    Ok(())
}
fn foreign_references(
    db: &Connection,
    tables: &[String],
    selection: &ReleaseSelection<'_>,
) -> Result<Vec<Value>> {
    let mut result = Vec::new();
    let mut edges = 0usize;
    for table in tables {
        let rows: Vec<(i64, usize, String, String, Option<String>)> = db
            .prepare(&format!("PRAGMA foreign_key_list(\"{table}\")"))?
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut groups: BTreeMap<i64, Vec<_>> = BTreeMap::new();
        for row in rows {
            edges += 1;
            ensure!(edges <= 4096, "dependency FK count exceeds bound");
            groups.entry(row.0).or_default().push(row);
        }
        for (key, mut columns) in groups {
            columns.sort_by_key(|c| c.1);
            let parent = &columns[0].2;
            identifier(parent)?;
            let Some(parent_owned) = owned(parent, "p") else {
                continue;
            };
            let pk: BTreeMap<usize, String> = db
                .prepare(&format!("PRAGMA table_info(\"{parent}\")"))?
                .query_map([], |r| Ok((r.get::<_, usize>(5)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .filter(|(n, _)| *n > 0)
                .collect();
            let mut joins = Vec::new();
            for (_, seq, other, from, to) in &columns {
                ensure!(other == parent, "inconsistent dependency foreign key");
                identifier(from)?;
                let to = to
                    .as_ref()
                    .or_else(|| pk.get(&(seq + 1)))
                    .context("missing foreign key target")?;
                identifier(to)?;
                joins.push(format!("p.\"{to}\"=c.\"{from}\""));
            }
            let child_owned = selection
                .owned(table, "c")?
                .unwrap_or_else(|| "0".to_owned());
            let sql = format!(
                "{} SELECT count(*) FROM \"{table}\" c JOIN \"{parent}\" p ON {} WHERE ({parent_owned}) AND NOT coalesce(({child_owned}),0)",
                selection.cte,
                joins.join(" AND ")
            );
            let count: u64 = db.query_row(
                &sql,
                rusqlite::params_from_iter(selection.bindings.iter()),
                |r| r.get(0),
            )?;
            if count > 0 {
                result.push(json!({"table":table,"foreign_key":key,"parent":parent,"rows":count}));
            }
            ensure!(result.len() <= MAX_FINDINGS, "too many dependency findings");
        }
    }
    Ok(result)
}
// A recovered tail may end inside a JSON value. Decode only UUID characters
// from Unicode escapes for conservative mention detection, without treating the
// damaged record as committed evidence or recovering any executable state.
fn recovery_mentions(
    bytes: &[u8],
    ids: &IdIndex<'_>,
    output: &mut BTreeSet<Uuid>,
    budget: &mut Budget,
) -> Result<()> {
    mentions(bytes, ids, output, budget, 0)?;
    if let Some(decoded) = retention::decode_reference_escapes(bytes) {
        budget.bytes(decoded.len())?;
        raw_mentions(&decoded, ids, output);
    }
    ensure!(
        output.len() <= 10_000,
        "recovery result exceeds identifier bound"
    );
    Ok(())
}
struct HistoryReferences {
    incoming: Vec<Value>,
    journal: Vec<Value>,
    recovery: Vec<Value>,
}
fn recovered_references(
    storage: &Storage,
    consumer: &SessionInfo,
    ids: &IdIndex<'_>,
    budget: &mut Budget,
    match_count: &mut usize,
    output: &mut Vec<Value>,
) -> Result<()> {
    let directory = storage
        .data_dir
        .join("sessions")
        .join(consumer.id.to_string());
    retention::directory(&directory)?;
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid recovery evidence filename"))?;
        if name == "events.jsonl" {
            continue;
        }
        let identity = name
            .strip_prefix("events.partial-")
            .and_then(|s| s.strip_suffix(".bin"))
            .context("unknown session evidence prevents dependency inspection")?;
        ensure!(
            identity
                .parse::<Uuid>()
                .is_ok_and(|id| id.to_string() == identity),
            "invalid recovery evidence identity"
        );
        budget.row()?;
        let mut file = retention::open_existing(&entry.path(), false)?;
        let fingerprint = |m: &fs::Metadata| {
            (
                m.dev(),
                m.ino(),
                m.len(),
                m.mode(),
                m.nlink(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )
        };
        let before = file.metadata()?;
        ensure!(
            before.len() <= MAX_LINE_BYTES as u64,
            "recovery evidence exceeds dependency size bound"
        );
        let mut bytes = Vec::new();
        std::io::Read::by_ref(&mut file)
            .take(MAX_LINE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == before.len()
                && fingerprint(&before) == fingerprint(&file.metadata()?)
                && fingerprint(&before) == fingerprint(&fs::symlink_metadata(entry.path())?),
            "recovery evidence changed during dependency inspection"
        );
        let mut found = BTreeSet::new();
        recovery_mentions(&bytes, ids, &mut found, budget)?;
        if !found.is_empty() {
            *match_count += found.len();
            ensure!(
                found.len() <= 10_000 && *match_count <= 100_000,
                "dependency result exceeds identifier bound"
            );
            output.push(json!({"consumer_session_id":consumer.id,"workspace_id":consumer.workspace_id,
                "file":name,"bytes":bytes.len(),"file_sha256":format!("{:x}",Sha256::digest(&bytes)),"identifiers":found}));
            ensure!(
                output.len() <= MAX_FINDINGS,
                "too many recovery dependency findings"
            );
        }
    }
    Ok(())
}
fn history_references(
    storage: &mut Storage,
    session: Uuid,
    ids: &IdIndex<'_>,
    budget: &mut Budget,
    match_count: &mut usize,
    selection: &ReleaseSelection<'_>,
) -> Result<HistoryReferences> {
    let sessions:Vec<SessionInfo>=storage.db.prepare("SELECT id,workspace_id,title,status,created_at,updated_at,interactive FROM sessions WHERE id!=?1 ORDER BY id")?
        .query_map([session.to_string()],session_row)?.collect::<rusqlite::Result<_>>()?;
    ensure!(
        sessions.len() <= 10_000,
        "dependency session count exceeds bound"
    );
    let workspace = storage.workspace_id;
    let saved = std::mem::take(&mut storage.boundaries);
    let result = (|| {
        let mut incoming = Vec::new();
        let mut evidence = Vec::new();
        let mut recovery = Vec::new();
        for consumer in sessions {
            if selection.members.contains(&consumer.id) {
                continue;
            }
            storage.boundaries.clear();
            storage.workspace_id = consumer.workspace_id;
            session_retention::load_boundary(storage, &consumer)?;
            let permissions = storage.history_dependencies_controlled(consumer.id, &|| Ok(()))?;
            let references: Vec<_> = permissions
                .into_iter()
                .filter(|p| p.session_id() == Some(session))
                .collect();
            if !references.is_empty() {
                *match_count += references.len();
                ensure!(
                    *match_count <= 100_000,
                    "dependency result exceeds identifier bound"
                );
                incoming.push(json!({"consumer_session_id":consumer.id,"workspace_id":consumer.workspace_id,"permissions":references}));
            }
            for event in storage.verified_journal(consumer.id)? {
                budget.row()?;
                let bytes = serde_json::to_vec(&event)?;
                let mut found = BTreeSet::new();
                mentions(&bytes, ids, &mut found, budget, 0)?;
                if !found.is_empty() {
                    *match_count += found.len();
                    ensure!(
                        found.len() <= 10_000 && *match_count <= 100_000,
                        "dependency result exceeds identifier bound"
                    );
                    evidence.push(json!({"consumer_session_id":consumer.id,"workspace_id":consumer.workspace_id,
                        "event_id":event.event_id,"seq":event.seq,"kind":event.kind,
                        "event_sha256":format!("{:x}",Sha256::digest(&bytes)),"identifiers":found}));
                    ensure!(
                        evidence.len() + incoming.len() <= MAX_FINDINGS,
                        "too many history dependency findings"
                    );
                }
            }
            recovered_references(storage, &consumer, ids, budget, match_count, &mut recovery)?;
            ensure!(
                evidence.len() + incoming.len() + recovery.len() <= MAX_FINDINGS,
                "too many history dependency findings"
            );
        }
        evidence.sort_by_key(|v| v.to_string());
        recovery.sort_by_key(|v| v.to_string());
        Ok(HistoryReferences {
            incoming,
            journal: evidence,
            recovery,
        })
    })();
    storage.boundaries = saved;
    storage.workspace_id = workspace;
    result
}

type SchemaObject = super::kb::quota::SchemaObject;

pub(super) fn expected_grant_schema(version: u32) -> Result<&'static BTreeSet<SchemaObject>> {
    type Cached = std::sync::OnceLock<std::result::Result<BTreeSet<SchemaObject>, String>>;
    static HISTORY: Cached = Cached::new();
    static WITH_ATTACHMENTS: Cached = Cached::new();
    static WITH_ASSETS: Cached = Cached::new();
    let expected = if version >= 37 {
        &WITH_ASSETS
    } else if version >= 32 {
        &WITH_ATTACHMENTS
    } else {
        &HISTORY
    };
    expected.get_or_init(|| {
            let build = || -> Result<_> {
                let db = Connection::open_in_memory()?;
                // SQLite canonicalizes the migration DDL as it does in the real
                // database. Only the trigger hosts are needed in this scratch DB.
                db.execute_batch(
                    "CREATE TABLE session_metadata(session_id TEXT, lifecycle TEXT);
                CREATE TABLE workspaces(id TEXT, lifecycle TEXT);
                CREATE TABLE session_retirements(session_id TEXT);
                CREATE TABLE input_documents(sha256 TEXT, session_id TEXT);",
                )?;
                db.execute_batch(super::history_access::SESSION_HISTORY_GRANTS_SCHEMA)?;
                if version>=32 {
                    db.execute_batch(super::attachment_grants::SCHEMA)?;
                }
                if version>=37 { db.execute_batch(super::asset_grants::SCHEMA)?; }
                let mut stmt = db.prepare(
                    "SELECT type,name,tbl_name,sql FROM main.sqlite_schema
                WHERE type='trigger' OR (type='table' AND name IN ('session_history_grants','attachment_grants','session_asset_grants','session_asset_sources'))",
                )?;
                Ok(stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                    .collect::<rusqlite::Result<_>>()?)
            };
            build().map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|error| {
            anyhow::anyhow!("could not build canonical session history grant schema: {error}")
        })
}

fn known_unowned(table: &str) -> bool {
    matches!(
        table,
        "session_retirements"
            | "retired_operation_ids"
            | "workspaces"
            | "workspace_bindings"
            | "workspace_actions"
            | "kb_scopes"
            | "kb_categories"
            | "kb_tags"
            | "kb_items"
            | "kb_item_tags"
            | "kb_item_related_labels"
            | "kb_evidence"
            | "kb_relations"
            | "kb_relation_evidence"
            | "kb_revisions"
            | "kb_audits"
            | "kb_ops"
            | "kb_change_proposals"
            | "kb_index_meta"
            | "kb_merge_jobs"
            | "kb_merge_units"
            | "kb_merge_mappings"
            | "kb_fts"
            | "kb_fts_data"
            | "kb_fts_idx"
            | "kb_fts_content"
            | "kb_fts_docsize"
            | "kb_fts_config"
    )
}
fn record_covers(table: &str) -> bool {
    matches!(
        table,
        "sessions"
            | "operations"
            | "event_index"
            | "journal_heads"
            | "inputs"
            | "input_documents"
            | "session_asset_sources"
            | "session_controls"
            | "runs"
            | "approvals"
            | "session_metadata"
            | "business_audits"
    )
}
pub(super) fn inspect(storage: &mut Storage, session: Uuid) -> Result<Value> {
    inspect_selected(storage, session, &[session].into())
}
pub(super) fn inspect_selected(
    storage: &mut Storage,
    session: Uuid,
    members: &BTreeSet<Uuid>,
) -> Result<Value> {
    let selection = ReleaseSelection::new(storage, session, members)?;
    let tables:Vec<String>=storage.db.prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name LIMIT 129")?
        .query_map([],|r|r.get(0))?.collect::<rusqlite::Result<_>>()?;
    ensure!(tables.len() <= 128, "dependency table count exceeds bound");
    for table in &tables {
        identifier(table)?;
    }
    let journal = storage.verified_journal(session)?;
    let mut ids: BTreeSet<Uuid> = [session].into();
    ids.extend(journal.iter().map(|event| event.event_id));
    for event in &journal {
        for field in ["run_id", "step_id", "call_id"] {
            if let Some(text) = event.payload[field].as_str()
                && let Ok(id) = Uuid::parse_str(text)
                && !id.is_nil()
            {
                ids.insert(id);
            }
        }
    }
    let mut counts = BTreeMap::new();
    let mut budget = Budget { rows: 0, bytes: 0 };
    for table in &tables {
        let Some(predicate) = owned(table, "r") else {
            continue;
        };
        let mut query = storage
            .db
            .prepare(&format!("SELECT * FROM \"{table}\" r WHERE {predicate}"))?;
        let names: Vec<_> = query.column_names().iter().map(|s| s.to_string()).collect();
        ensure!(names.len() <= 128, "dependency column count exceeds bound");
        let mut rows = query.query([session.to_string()])?;
        let mut count = 0usize;
        while let Some(row) = rows.next()? {
            budget.row()?;
            count += 1;
            for (i, name) in names.iter().enumerate() {
                let cell = row.get_ref(i)?;
                if let rusqlite::types::ValueRef::Text(bytes)
                | rusqlite::types::ValueRef::Blob(bytes) = cell
                {
                    budget.bytes(bytes.len())?;
                    if (name == "id" || name.ends_with("_id"))
                        && !matches!(name.as_str(), "workspace_id" | "scope_id")
                        && let Ok(text) = std::str::from_utf8(bytes)
                        && let Ok(id) = Uuid::parse_str(text)
                        && !id.is_nil()
                    {
                        ids.insert(id);
                    }
                }
            }
        }
        counts.insert(table.clone(), count);
    }
    ensure!(
        ids.len() <= 1_000_000,
        "dependency identifier count exceeds bound"
    );
    let lookup = IdIndex::new(&ids);
    let mut findings = Vec::new();
    let mut match_count = 0usize;
    for table in &tables {
        let predicate = selection
            .owned(table, "r")?
            .unwrap_or_else(|| "0".to_owned());
        // Bind the same complete selection even when this table has no owned rows.
        let mut query = storage.db.prepare(&format!(
            "{} SELECT * FROM \"{table}\" r WHERE ?1 IS NOT NULL AND NOT coalesce(({predicate}),0)",
            selection.cte
        ))?;
        let names: Vec<_> = query.column_names().iter().map(|s| s.to_string()).collect();
        ensure!(names.len() <= 128, "dependency column count exceeds bound");
        let mut rows = query.query(rusqlite::params_from_iter(selection.bindings.iter()))?;
        while let Some(row) = rows.next()? {
            budget.row()?;
            let mut digest = Sha256::new();
            let mut row_matches = Vec::new();
            for (index, name) in names.iter().enumerate() {
                use rusqlite::types::ValueRef;
                use std::borrow::Cow;
                let (tag, value): (u8, Cow<'_, [u8]>) = match row.get_ref(index)? {
                    ValueRef::Null => (0, Cow::Borrowed(&[])),
                    ValueRef::Integer(n) => (1, Cow::Owned(n.to_le_bytes().to_vec())),
                    ValueRef::Real(n) => (2, Cow::Owned(n.to_bits().to_le_bytes().to_vec())),
                    ValueRef::Text(bytes) => (3, Cow::Borrowed(bytes)),
                    ValueRef::Blob(bytes) => (4, Cow::Borrowed(bytes)),
                };
                digest.update([tag]);
                digest.update((value.len() as u64).to_le_bytes());
                digest.update(value.as_ref());
                if tag < 3 {
                    budget.bytes(value.len())?;
                    continue;
                }
                let mut matches = BTreeSet::new();
                mentions(value.as_ref(), &lookup, &mut matches, &mut budget, 0)?;
                if !matches.is_empty() {
                    match_count += matches.len();
                    ensure!(
                        matches.len() <= 10_000 && match_count <= 100_000,
                        "dependency result exceeds identifier bound"
                    );
                    row_matches.push((name.clone(), matches));
                }
            }
            let digest = format!("{:x}", digest.finalize());
            for (column, matches) in row_matches {
                findings.push(json!({"table":table,"column":column,"row_sha256":digest,"identifiers":matches}));
                ensure!(
                    findings.len() <= MAX_FINDINGS,
                    "too many dependency findings"
                );
            }
        }
    }
    // SELECT order is not an identity; sort reports so an unchanged source is stable.
    findings.sort_by_key(|v| v.to_string());
    let foreign = foreign_references(&storage.db, &tables, &selection)?;
    let history = history_references(
        storage,
        session,
        &lookup,
        &mut budget,
        &mut match_count,
        &selection,
    )?;
    ensure!(
        findings.len()
            + foreign.len()
            + history.incoming.len()
            + history.journal.len()
            + history.recovery.len()
            <= MAX_FINDINGS,
        "dependency report exceeds finding bound"
    );
    let empty = BTreeSet::new();
    let expected_quota = if storage.schema_version() >= 28 {
        super::kb::quota::expected_schema_objects()?
    } else {
        &empty
    };
    let expected_history = if storage.schema_version() >= 31 {
        expected_grant_schema(storage.schema_version())?
    } else {
        &empty
    };
    let main_objects: BTreeSet<SchemaObject> = storage
        .db
        .prepare(
            "SELECT type,name,tbl_name,CASE WHEN length(CAST(sql AS BLOB)) <= 65536 THEN sql END
         FROM main.sqlite_schema WHERE (type='table' AND name NOT LIKE 'sqlite_%') OR type='trigger'
         ORDER BY type,name LIMIT 257",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let known_managed_tables: BTreeSet<_> = main_objects
        .iter()
        .filter(|obj| {
            obj.0 == "table" && (expected_quota.contains(*obj) || expected_history.contains(*obj))
        })
        .map(|obj| obj.1.as_str())
        .collect();
    let missing_history_objects = expected_history.difference(&main_objects);
    // Authorization rows are not session-owned archive data. A surviving row
    // remains an external FK/mention, even if this table's schema is known.
    let unknown_tables: BTreeSet<_> = tables
        .iter()
        .filter(|t| {
            owned(t, "r").is_none()
                && !known_unowned(t)
                && !known_managed_tables.contains(t.as_str())
        })
        .chain(
            missing_history_objects
                .clone()
                .filter(|obj| obj.0 == "table")
                .map(|obj| &obj.1),
        )
        .collect();
    let temp_triggers: Vec<String> = storage
        .db
        .prepare(
            "SELECT name FROM temp.sqlite_schema WHERE type='trigger' ORDER BY name LIMIT 129",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let triggers: Vec<_> = main_objects
        .iter()
        .filter(|obj| obj.0 == "trigger")
        .collect();
    ensure!(
        triggers.len() + temp_triggers.len() <= 128,
        "dependency trigger count exceeds bound"
    );
    let triggers: BTreeSet<_> = triggers
        .into_iter()
        .filter(|obj| !expected_quota.contains(*obj) && !expected_history.contains(*obj))
        .map(|obj| obj.1.clone())
        .chain(
            missing_history_objects
                .filter(|obj| obj.0 == "trigger")
                .map(|obj| obj.1.clone()),
        )
        .chain(temp_triggers)
        .collect();
    let record_missing_tables: BTreeMap<_, _> = counts
        .iter()
        .filter(|(t, count)| **count > 0 && !record_covers(t))
        .map(|(t, n)| (t.clone(), *n))
        .collect();
    let mut recovery = Vec::new();
    for entry in fs::read_dir(storage.data_dir.join("sessions").join(session.to_string()))? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid recovery evidence filename"))?;
        if name.starts_with("events.partial-") {
            let file = retention::open_existing(&entry.path(), false)?;
            recovery.push(json!({"file":name,"bytes":file.metadata()?.len()}));
            ensure!(recovery.len() <= 10_000, "too many recovery evidence files");
        }
    }
    recovery.sort_by_key(|v| v.to_string());
    Ok(
        json!({"version":1,"session_id":session,"release_selection":members,"owned_rows":counts,
        "external_foreign_keys":foreign,"external_database_mentions":findings,
        "incoming_history":history.incoming,"external_journal_mentions":history.journal,"external_recovery_mentions":history.recovery,"identifier_count":ids.len(),
        "record_missing_tables":record_missing_tables,"recovery_evidence":recovery,
        "unknown_tables":unknown_tables,"triggers":triggers,
        "policy":"conservative_review_before_release","release_authority":false}),
    )
}

#[cfg(test)]
#[path = "../../tests/unit/storage/session_dependencies.rs"]
mod tests;
