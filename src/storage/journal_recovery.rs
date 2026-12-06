//! Recover journal receipts without retaining a session's event bodies.
use super::*;

/// Only a damaged/missing derived index needs a list of replacement IDs.
/// SQLite's private temporary database bounds the pager and disappears on close.
struct ReplacementIds(Connection);

impl ReplacementIds {
    fn from_checked_prefix(db: &Connection, session: &str, checked: u64) -> Result<Self> {
        let spool = Self(Connection::open("")?);
        spool.0.execute_batch(
            "PRAGMA cache_size=-1024; CREATE TABLE ids(event_id TEXT NOT NULL UNIQUE); BEGIN;",
        )?;
        // These exact positions were compared with their physical records already.
        let mut lookup =
            db.prepare_cached("SELECT event_id FROM event_index WHERE session_id=?1 AND seq=?2")?;
        for seq in 1..=checked {
            let id: String =
                lookup.query_row(params![session, seq.to_string()], |row| row.get(0))?;
            spool.push(&id)?;
        }
        Ok(spool)
    }

    fn push(&self, id: &str) -> Result<()> {
        let inserted = self
            .0
            .prepare_cached("INSERT OR IGNORE INTO ids(event_id) VALUES (?1)")?
            .execute([id])?;
        ensure!(inserted == 1, "duplicate journal event ID");
        Ok(())
    }

    fn repair(
        &self,
        tx: &Transaction<'_>,
        session: &str,
        previous: &HashMap<Uuid, CommittedBoundary>,
        startup: bool,
    ) -> Result<()> {
        tx.execute("DELETE FROM event_index WHERE session_id=?1", [session])?;
        let mut owner =
            tx.prepare_cached("SELECT session_id FROM event_index WHERE event_id=?1")?;
        let mut insert = tx.prepare_cached(
            "INSERT INTO event_index(event_id,session_id,seq) VALUES (?1,?2,?3)
             ON CONFLICT(event_id) DO UPDATE SET session_id=excluded.session_id,seq=excluded.seq",
        )?;
        let mut ids = self
            .0
            .prepare("SELECT rowid,event_id FROM ids ORDER BY rowid")?;
        let mut rows = ids.query([])?;
        while let Some(row) = rows.next()? {
            let seq: u64 = row.get(0)?;
            let id: String = row.get(1)?;
            let stored: Option<String> = owner.query_row([&id], |row| row.get(0)).optional()?;
            if let Some(stored) = stored {
                // On startup each preceding session's index is already identical
                // to its verified journal. Later sessions can still have stale rows.
                ensure!(
                    startup && !previous.contains_key(&Uuid::parse_str(&stored)?),
                    "duplicate event identity across journals"
                );
            }
            insert.execute(params![id, session, seq.to_string()])?;
        }
        Ok(())
    }
}

impl Storage {
    pub(in crate::storage) fn finish_operation_journal(
        &self,
        operation: &Operation,
        tx: &Transaction<'_>,
        previous: &HashMap<Uuid, CommittedBoundary>,
        startup: bool,
    ) -> Result<CommittedBoundary> {
        let session = self
            .find_session(operation.session_id)?
            .context("operation has no session")?;
        validate_operation(operation, &session)?;
        let id = session.id.to_string();
        let path = self.journal_path(session.id);
        let directory = path.parent().context("journal has no parent")?;
        private_dir(directory)?;
        let head = self.journal_head(session.id)?;
        let acknowledged = head.as_ref().map(|h| h.0);
        let prepared = operation.state == "prepared";
        let ready = self
            .db
            .query_row(
                "SELECT asset_sources_ready FROM journal_heads WHERE session_id=?1",
                [&id],
                |r| r.get::<_, bool>(0),
            )
            .optional()?
            .unwrap_or(false);
        let migrating = (!ready && head.is_some())
            .then(super::asset_grants::Recovery::new)
            .transpose()?;
        let read = |reference: &AssetRef| {
            self.read_asset_in_workspace_controlled(reference, session.workspace_id, &|| Ok(()))
                .map_err(storage_error)
        };
        let mut boundary = boundary_for(&[])?;
        let mut title = operation.event.payload["session"]["title"]
            .as_str()
            .context("missing session title")?
            .to_owned();
        let mut automatic = automatic_title_enabled(&operation.event);
        let mut protected_title = None;
        let mut replacements = None;
        let file = {
            let mut indexed = self.db.prepare_cached(INDEXED_EVENT)?;
            let mut observe = |_: u64, _: u64, event: JournalEvent| -> Result<()> {
                if let Some(recovery) = &migrating {
                    recovery.observe(tx, &event, &read)?;
                }
                let event_id = event.event_id.to_string();
                if replacements.is_none()
                    && !indexed.query_row(params![id, event.seq, event_id], |row| {
                        row.get::<_, bool>(0)
                    })?
                {
                    replacements = Some(ReplacementIds::from_checked_prefix(
                        &self.db,
                        &id,
                        boundary.count,
                    )?);
                }
                if let Some(rows) = &replacements {
                    rows.push(&event_id)?;
                }
                boundary.push(&event)?;
                if event.kind == TITLE_EVENT {
                    title = historical_title_update(&event.payload, &title, automatic)?.to_owned();
                    automatic = false;
                }
                if acknowledged == Some(boundary.count) {
                    protected_title = Some(title.clone());
                }
                Ok(())
            };
            let (count, _) = visit_journal(
                &path,
                session.id,
                true,
                JournalBoundary {
                    checked_frames: None,
                    expected: &operation.event,
                    protected_seq: self.protected_seq(session.id, operation)?,
                    protected_head: head.clone(),
                },
                &|| Ok(()),
                &mut observe,
            )?;
            if count == 0 {
                ensure!(
                    prepared && head.is_none(),
                    "completed operation is missing its durable event"
                );
                let mut line = serde_json::to_vec(&operation.event)?;
                line.push(b'\n');
                ensure!(
                    line.len() <= MAX_LINE_BYTES,
                    "event exceeds journal line limit"
                );
                let mut file = private_file(&path)?;
                file.seek(SeekFrom::End(0))?;
                file.write_all(&line)?;
                observe(0, line.len() as u64, operation.event.clone())?;
                Some(file)
            } else if prepared || acknowledged != Some(count) {
                Some(private_file(&path)?)
            } else {
                None
            }
        };
        if head.is_some() {
            ensure!(
                protected_title.is_some()
                    && self
                        .find_session(session.id)?
                        .is_some_and(|current| Some(&current.title) == protected_title.as_ref()),
                "session title projection differs from journal receipt"
            );
        }
        if let Some(file) = file {
            file.sync_all()?;
            sync_dir(directory)?;
            sync_dir(&self.data_dir.join("sessions"))?;
            sync_dir(&self.data_dir)?;
        }
        if replacements.is_none() {
            let indexed: u64 = self.db.query_row(
                "SELECT count(*) FROM event_index WHERE session_id=?1",
                [&id],
                |row| row.get(0),
            )?;
            if indexed != boundary.count {
                replacements = Some(ReplacementIds::from_checked_prefix(
                    &self.db,
                    &id,
                    boundary.count,
                )?);
            }
        }
        if prepared || replacements.is_some() || head != boundary.head {
            if let Some(rows) = replacements {
                rows.repair(tx, &id, previous, startup)?;
            }
            if prepared {
                ensure!(tx.execute(
                    "UPDATE operations SET state='completed' WHERE operation_id=?1 AND state='prepared'",
                    [operation.id.to_string()])? == 1, "prepared operation disappeared");
            }
            let (seq, event_id, digest) = boundary
                .head
                .as_ref()
                .context("cannot index empty history")?;
            write_journal_projection(tx, &id, *seq, event_id, digest, Some(&title))?;
        }
        if ready && acknowledged.is_some_and(|count| count < boundary.count) {
            let recovery = super::asset_grants::Recovery::new()?;
            visit_journal(
                &path,
                session.id,
                false,
                JournalBoundary {
                    checked_frames: None,
                    expected: &operation.event,
                    protected_seq: self.protected_seq(session.id, operation)?,
                    protected_head: boundary.head.clone(),
                },
                &|| Ok(()),
                &mut |_, _, event| recovery.observe(tx, &event, &read),
            )?;
        }
        if !ready {
            tx.execute(
                "UPDATE journal_heads SET asset_sources_ready=1 WHERE session_id=?1",
                [&id],
            )?;
        }
        Ok(boundary)
    }
}
