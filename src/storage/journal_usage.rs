//! An explicit operator observation of a captured session journal. Scanning
//! never owns Storage or mutates the workspace database.
use super::*;

pub(crate) struct DiskUsage {
    session: Uuid,
    file: File,
    journal_bytes: u64,
    assets: PathBuf,
    messages: assets::WorkspaceAssets,
    db: Connection,
}

impl Storage {
    pub(crate) fn prepare_disk_usage(&self, id: Uuid) -> std::result::Result<DiskUsage, RpcError> {
        self.get_session(id)?;
        (|| -> Result<_> {
            let path = self.journal_path(id);
            let file = open_journal_for_read(&path)?;
            let metadata = file.metadata()?;
            check_private_file_metadata(&path, &metadata)?;
            let db = crate::storage::open::open_readonly_database(&self.data_dir)?;
            // Establish the WAL read snapshot before the writer lock is released.
            db.execute_batch("BEGIN")?;
            db.query_row(
                "SELECT 1 FROM sessions WHERE id=?1",
                [id.to_string()],
                |_| Ok(()),
            )?;
            Ok(DiskUsage {
                session: id,
                journal_bytes: metadata.len(),
                file,
                assets: self.asset_directory(),
                messages: self.workspace_assets(),
                db,
            })
        })()
        .map_err(storage_error)
    }
}

impl DiskUsage {
    pub(crate) fn measure(
        self,
        mut stop: impl FnMut() -> bool,
    ) -> std::result::Result<Value, RpcError> {
        self.scan(&mut stop).map_err(storage_error)
    }

    fn scan(self, stop: &mut dyn FnMut() -> bool) -> Result<Value> {
        let id = self.session.to_string();
        // This connection's private temporary database can grow on disk. The
        // workspace remains read-only, including when multiple sessions share a hash.
        self.db.execute_batch(
            "PRAGMA temp_store=FILE; PRAGMA temp.cache_size=-1024;
             CREATE TEMP TABLE disk_usage_seen (sha TEXT PRIMARY KEY, size INTEGER, attachment INTEGER NOT NULL) WITHOUT ROWID;",
        )?;
        let mut inputs_complete = true;
        {
            let mut sources = self.db.prepare(
                "SELECT j.value->>'$.asset.sha256', j.value->>'$.asset.bytes'
                 FROM inputs i, json_each(i.images_json) j
                 WHERE i.session_id=?1 AND i.origin='user'",
            )?;
            let mut rows = sources.query([&id])?;
            let mut register = self.db.prepare(
                "INSERT INTO temp.disk_usage_seen VALUES(?1,?2,1)
                          ON CONFLICT(sha) DO UPDATE SET size=MAX(size,excluded.size)",
            )?;
            while let Some(row) = rows.next()? {
                if stop() {
                    inputs_complete = false;
                    break;
                }
                if let (Ok(sha), Ok(size)) = (row.get::<_, String>(0), row.get::<_, u64>(1)) {
                    register.execute(params![sha, size])?;
                }
            }
        }
        // A later tool result can promote a previously observed runtime asset.
        // Missing files keep a NULL size and do not contribute to either total.
        let mut seen = self.db.prepare(
            "INSERT INTO temp.disk_usage_seen VALUES(?1,NULL,?2)
             ON CONFLICT(sha) DO UPDATE SET attachment=1 WHERE excluded.attachment > attachment",
        )?;
        let mut measure = self
            .db
            .prepare("UPDATE temp.disk_usage_seen SET size=?2 WHERE sha=?1")?;
        let mut account = |v: &Value, attachment: bool| -> Result<()> {
            let asset: AssetRef = serde_json::from_value(v.clone())?;
            ensure!(
                Storage::validate_asset_reference(&asset).is_ok(),
                "invalid stored asset reference"
            );
            if seen.execute(params![&asset.sha256, attachment])? == 0 {
                return Ok(());
            }
            let path = self.assets.join(&asset.sha256);
            let named = match fs::symlink_metadata(&path) {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) => return Err(err.into()),
            };
            crate::storage::assets::check_asset_metadata(&path, &named)?;
            measure.execute(params![&asset.sha256, named.len()])?;
            Ok(())
        };

        let mut reader = BufReader::new(self.file.take(self.journal_bytes));
        let mut line = Vec::new();
        let mut scanned = 0u64;
        let mut next_seq = 1u64;
        while inputs_complete && scanned < self.journal_bytes && !stop() {
            line.clear();
            let n = (&mut reader)
                .take((MAX_LINE_BYTES + 1) as u64)
                .read_until(b'\n', &mut line)?;
            ensure!(
                n <= MAX_LINE_BYTES && line.last() == Some(&b'\n'),
                "incomplete or oversized journal record at byte {scanned}"
            );
            let event: JournalEvent = serde_json::from_slice(&line)
                .with_context(|| format!("invalid journal record at byte {scanned}"))?;
            ensure!(
                event.session_id == self.session && event.seq.parse::<u64>()? == next_seq,
                "unexpected journal session or sequence at byte {scanned}"
            );
            direct_assets(&event, &mut |asset| account(asset, false))?;
            tool_artifacts(&event, &self.messages, &mut |asset| account(asset, true))?;
            next_seq += 1;
            scanned += n as u64;
        }
        let complete = inputs_complete && scanned == self.journal_bytes;
        let totals = |attachment: bool| -> rusqlite::Result<(u64, u64)> {
            self.db.query_row(
                "SELECT COUNT(size), COALESCE(SUM(size),0) FROM temp.disk_usage_seen WHERE attachment=?1",
                [attachment],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        };
        let (attachment_count, attachment_bytes) = totals(true)?;
        let (runtime_count, runtime_bytes) = totals(false)?;
        Ok(json!({
            "session_id":self.session, "journal_bytes":self.journal_bytes,
            "referenced_asset_bytes":attachment_bytes,"referenced_asset_count":attachment_count,
            "runtime_asset_bytes":runtime_bytes,"runtime_asset_count":runtime_count,
            "referenced_assets_complete":complete, "runtime_assets_complete":complete,"scanned_journal_bytes":scanned,
            "estimated_bytes":self.journal_bytes+attachment_bytes+runtime_bytes
        }))
    }
}

// Only fields written by the harness establish ownership. A digest inside a prompt,
// tool argument or command output does not make the named file a session dependency.
fn direct_assets(event: &JournalEvent, add: &mut impl FnMut(&Value) -> Result<()>) -> Result<()> {
    let p = &event.payload;
    let names: &[&str] = match event.kind.as_str() {
        "session.created" => &["workspace_note_asset"],
        "request.snapshot" | crate::projection::CHECKPOINT_KIND => &[
            "system_asset",
            "tools_asset",
            "tool_registry_asset",
            "prompt_asset",
            "project_instructions_asset",
            "root_instructions_asset",
            "skills_asset",
            "progress_summary_asset",
            "request_body_asset",
            "auxiliary_messages_asset",
            "context_plan_asset",
        ],
        "user.message" => &["message_asset", "original_content_asset"],
        "reminder.injected" => &["message_asset"],
        "tool.result" => &["message_asset", "model_content_asset"],
        "model.response" => &["message_asset", "call_slots_asset"],
        "progress.updated" => &["record_asset"],
        crate::compaction::L2_CANDIDATE_EVENT => &["output_asset"],
        "context.summary" => &["summary_asset"],
        "audit.note" => match p["action"].as_str() {
            Some("kb.organization.request") => &["request_asset"],
            Some("kb.organization.response") => &["response_asset"],
            Some("approval_response") => &["response_audit_asset"],
            _ => &[],
        },
        _ => &[],
    };
    for name in names {
        if let Some(v) = p.get(name).filter(|v| !v.is_null()) {
            add(v)?;
        }
    }
    if matches!(
        event.kind.as_str(),
        "request.snapshot" | crate::projection::CHECKPOINT_KIND
    ) && let Some(v) = p
        .pointer("/context_plan_summary/l2/summary_asset")
        .filter(|asset| !asset.is_null())
    {
        add(v)?;
    }
    Ok(())
}

fn tool_artifacts(
    event: &JournalEvent,
    messages: &assets::WorkspaceAssets,
    add: &mut impl FnMut(&Value) -> Result<()>,
) -> Result<()> {
    let p = &event.payload;
    let envelope;
    let result = match event.kind.as_str() {
        "job.finished" => &p["result"],
        "tool.result" => {
            let loaded;
            let message = if let Some(message) = p.get("message") {
                message
            } else if let Some(reference) = p.get("message_asset").filter(|v| !v.is_null()) {
                let asset: AssetRef = serde_json::from_value(reference.clone())?;
                loaded = serde_json::from_slice(&messages.read(&asset)?)?;
                &loaded
            } else {
                return Ok(());
            };
            // A stored tool preview may exceed the transcript display limit.
            let Some(value) = session_artifacts::artifact_envelope(event, message, MAX_ASSET_BYTES)
            else {
                return Ok(());
            };
            envelope = value;
            &envelope
        }
        _ => return Ok(()),
    };
    if let Some(values) = result["artifacts"].as_array() {
        for entry in values {
            if let Some(v) = entry.get("asset") {
                add(v)?;
            }
        }
    }
    Ok(())
}
