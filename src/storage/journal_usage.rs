//! An explicit operator observation of a captured session journal. Scanning
//! never owns Storage or mutates the workspace database.
use super::*;

pub(crate) struct DiskUsage {
    session: Uuid,
    path: PathBuf,
    file: File,
    journal_bytes: u64,
    creation: JournalEvent,
    protected_seq: u64,
    head: Option<(u64, String, String)>,
    committed: CommittedBoundary,
    assets: PathBuf,
    db: Connection,
}

impl Storage {
    pub(crate) fn prepare_disk_usage(&self, id: Uuid) -> std::result::Result<DiskUsage, RpcError> {
        let session = self.get_session(id)?;
        (|| -> Result<_> {
            let creation = self.observed_creation(&session)?;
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
                path,
                protected_seq: self.protected_seq(id, &creation)?,
                creation: creation.event,
                head: self.journal_head(id)?,
                committed: self
                    .boundaries
                    .get(&id)
                    .context("missing committed journal boundary")?
                    .clone(),
                assets: self.asset_directory(),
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
             CREATE TEMP TABLE disk_usage_seen (sha TEXT PRIMARY KEY, size INTEGER NOT NULL) WITHOUT ROWID;",
        )?;
        let mut referenced_assets_complete = true;
        {
            let mut sources = self.db.prepare("SELECT sha256, bytes FROM input_documents WHERE session_id=?1
                        UNION ALL SELECT sha256, bytes FROM session_asset_sources WHERE session_id=?1")?;
            let mut rows = sources.query([&id])?;
            let mut register = self.db.prepare(
                "INSERT INTO temp.disk_usage_seen VALUES(?1,?2)
                          ON CONFLICT(sha) DO UPDATE SET size=MAX(size,excluded.size)",
            )?;
            while let Some(row) = rows.next()? {
                if stop() {
                    referenced_assets_complete = false;
                    break;
                }
                register.execute(params![row.get_ref(0)?.as_str()?, row.get::<_, u64>(1)?])?;
            }
        }
        let (attachment_count, attachment_bytes): (u64, u64) = self.db.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size),0) FROM temp.disk_usage_seen",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let mut seen = self
            .db
            .prepare("INSERT OR IGNORE INTO temp.disk_usage_seen VALUES(?1,?2)")?;
        let mut runtime_bytes = 0u64;
        let mut runtime_count = 0u64;
        let mut account = |v: &Value| -> Result<()> {
            let asset: AssetRef = serde_json::from_value(v.clone())?;
            ensure!(
                Storage::validate_asset_reference(&asset).is_ok(),
                "invalid stored asset reference"
            );
            if seen.execute(params![&asset.sha256, asset.bytes])? == 0 {
                return Ok(());
            }
            let path = self.assets.join(&asset.sha256);
            let named = match fs::symlink_metadata(&path) {
                Ok(file) => file,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(err) => return Err(err.into()),
            };
            // Optional diagnostic bodies may have expired; an existing file must match its reference.
            let size = crate::storage::assets::open_private_asset(&path, &named)?
                .metadata()?
                .len();
            ensure!(
                size == asset.bytes,
                "stored asset length differs from its reference"
            );
            runtime_bytes += size;
            runtime_count += 1;
            Ok(())
        };

        let boundary = JournalBoundary {
            expected: &self.creation,
            protected_seq: self.protected_seq,
            protected_head: self.head,
        };
        let pinned = self.file.metadata()?;
        let mut reader = BufReader::new(self.file.take(self.journal_bytes));
        let (mut line, mut digest) = (Vec::new(), Vec::new());
        let (mut scanned, mut count) = (0u64, 0u64);
        let mut chain = CHAIN_SEED.to_owned();
        while referenced_assets_complete && count < self.committed.count && !stop() {
            line.clear();
            let n = (&mut reader)
                .take((MAX_LINE_BYTES + 1) as u64)
                .read_until(b'\n', &mut line)?;
            ensure!(
                n <= MAX_LINE_BYTES && line.last() == Some(&b'\n'),
                "incomplete or oversized committed journal record"
            );
            let event = checked_journal_record(
                &line,
                scanned,
                self.session,
                count + 1,
                &boundary,
                &mut digest,
            )?;
            direct_assets(&event, &mut account)?;
            chain = chain_step(&chain, &event)?;
            count += 1;
            scanned += n as u64;
        }
        let complete = referenced_assets_complete && count == self.committed.count;
        if complete {
            ensure!(
                scanned == self.journal_bytes && chain == self.committed.chain,
                "journal differs from verified durable boundary; retry storage observation"
            );
        }
        let named = fs::symlink_metadata(&self.path)?;
        check_private_file_metadata(&self.path, &named)?;
        ensure!(
            named.len() >= self.journal_bytes,
            "session journal was truncated during observation"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                pinned.dev() == named.dev() && pinned.ino() == named.ino(),
                "session journal was replaced during observation"
            );
        }
        #[cfg(not(unix))]
        let _ = pinned;
        Ok(json!({
            "session_id":self.session, "journal_bytes":self.journal_bytes,
            "referenced_asset_bytes":attachment_bytes,"referenced_asset_count":attachment_count,
            "runtime_asset_bytes":runtime_bytes,"runtime_asset_count":runtime_count,
            "referenced_assets_complete":referenced_assets_complete, "runtime_assets_complete":complete,"scanned_journal_bytes":scanned,
            "estimated_bytes":self.journal_bytes+attachment_bytes+runtime_bytes
        }))
    }
}

// Only fields written by the harness establish ownership. A digest inside a prompt,
// tool argument or command output does not make the named file a session dependency.
fn direct_assets(event: &JournalEvent, add: &mut impl FnMut(&Value) -> Result<()>) -> Result<()> {
    let p = &event.payload;
    let names: &[&str] = match event.kind.as_str() {
        "request.snapshot" => &[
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
        "reminder.injected" | "tool.result" => &["message_asset"],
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
    if event.kind == "request.snapshot"
        && let Some(v) = p
            .pointer("/context_plan_summary/l2/summary_asset")
            .filter(|asset| !asset.is_null())
    {
        add(v)?;
    }
    if event.kind == "job.finished"
        && let Some(values) = p.pointer("/result/artifacts").and_then(Value::as_array)
    {
        for entry in values {
            if let Some(v) = entry.get("asset") {
                add(v)?;
            }
        }
    }
    Ok(())
}
