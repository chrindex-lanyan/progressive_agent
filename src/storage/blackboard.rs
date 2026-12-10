//! The verified session journal is the sole source for the independent board.
use super::*;
use crate::blackboard::{Blackboard, Entry, UPDATED_EVENT, valid_board_key, valid_board_text};

const MAX_KEYS: usize = 64;
const MAX_BYTES: usize = 64 * 1024;

impl Blackboard {
    fn position(&self, key: &str) -> Result<usize, usize> {
        self.entries.binary_search_by(|e| e.key.as_str().cmp(key))
    }

    fn next_revision(&self, key: &str, text: &str, expected: u64) -> Result<u64, RpcError> {
        if !valid_board_key(key) || !valid_board_text(text) {
            return Err(RpcError::invalid_params("invalid blackboard key or text"));
        }
        let old = self.position(key).ok().map(|i| &self.entries[i]);
        let current = old.map_or(0, |e| e.revision);
        if current != expected {
            return Err(RpcError::new(CONFLICT, "blackboard revision changed")
                .with_data(json!({"key": key, "current_revision": current})));
        }
        let bytes: usize = self
            .entries
            .iter()
            .map(|e| e.key.len() + e.text.len())
            .sum();
        if (old.is_none() && self.entries.len() == MAX_KEYS)
            || bytes - old.map_or(0, |e| e.key.len() + e.text.len()) + key.len() + text.len()
                > MAX_BYTES
        {
            return Err(RpcError::invalid_params("blackboard exceeds session quota"));
        }
        current
            .checked_add(1)
            .ok_or_else(|| storage_error("blackboard revision exhausted"))
    }

    fn project(
        session_id: Uuid,
        enabled: bool,
        history: &[JournalEvent],
    ) -> Result<Self, RpcError> {
        let mut board = Self {
            session_id,
            enabled,
            entries: Vec::new(),
        };
        for event in history.iter().filter(|e| e.kind == UPDATED_EVENT) {
            let entry = Entry::deserialize(&event.payload).map_err(storage_error)?;
            let previous = entry
                .revision
                .checked_sub(1)
                .ok_or_else(|| storage_error("zero blackboard revision"))?;
            board
                .next_revision(&entry.key, &entry.text, previous)
                .map_err(|_| storage_error("invalid blackboard journal transition"))?;
            match board.position(&entry.key) {
                Ok(i) => board.entries[i] = entry,
                Err(i) => board.entries.insert(i, entry),
            }
        }
        Ok(board)
    }
}

impl Storage {
    pub fn blackboard_mode(&self, session: Uuid) -> Result<bool, RpcError> {
        self.check_blackboard_visible(session)?;
        self.db
            .query_row(
                "SELECT enabled FROM session_blackboard_modes WHERE session_id=?1",
                [session.to_string()],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map(|value| value.is_some_and(|v| v != 0))
            .map_err(storage_error)
    }

    pub fn set_blackboard_mode(
        &mut self,
        session: Uuid,
        enabled: bool,
    ) -> Result<(bool, bool), RpcError> {
        self.require_active(session)?;
        let previous = self.blackboard_mode(session)?;
        if previous == enabled {
            return Ok((previous, enabled));
        }
        let result = (|| {
            self.db
                .execute(
                    "INSERT INTO session_blackboard_modes(session_id,enabled) VALUES (?1,?2)
                     ON CONFLICT(session_id) DO UPDATE SET enabled=excluded.enabled",
                    params![session.to_string(), i64::from(enabled)],
                )
                .map_err(storage_error)?;
            Ok((previous, enabled))
        })();
        self.business_result(result)
    }

    pub(crate) fn observe_blackboard(&mut self, session: Uuid) -> Result<Blackboard, RpcError> {
        self.check_blackboard_visible(session)?;
        let enabled = self.blackboard_mode(session)?;
        self.with_live_observation(session, |_, history| {
            Blackboard::project(session, enabled, history)
        })
    }

    fn check_blackboard_visible(&self, session: Uuid) -> Result<(), RpcError> {
        if self.session_metadata(session)?.lifecycle == SessionLifecycle::Deleted {
            return Err(RpcError::new(NOT_FOUND, "session not found"));
        }
        Ok(())
    }

    pub(crate) fn blackboard(&self, session: Uuid) -> Result<Blackboard, RpcError> {
        self.check_blackboard_visible(session)?;
        let enabled = self.blackboard_mode(session)?;
        Blackboard::project(
            session,
            enabled,
            &self.verified_journal(session).map_err(storage_error)?,
        )
    }

    pub(crate) fn put_blackboard_entry(
        &mut self,
        session: Uuid,
        operation: Uuid,
        key: &str,
        text: &str,
        expected_revision: u64,
    ) -> Result<JournalEvent, RpcError> {
        self.require_active(session)?;
        let history = self.verified_journal(session).map_err(storage_error)?;
        let enabled = self.blackboard_mode(session)?;
        if !enabled {
            return Err(RpcError::new(CONFLICT, "session blackboard is disabled"));
        }
        let board = Blackboard::project(session, enabled, &history)?;
        if let Some(event) = history.iter().find(|e| e.event_id == operation) {
            if event.kind == UPDATED_EVENT
                && event.payload["key"].as_str() == Some(key)
                && event.payload["text"].as_str() == Some(text)
                && event.payload["revision"].as_u64() == expected_revision.checked_add(1)
            {
                return Ok(event.clone());
            }
            return Err(RpcError::new(
                CONFLICT,
                "blackboard operation_id already used",
            ));
        }
        self.check_new_operation(operation)?;
        let revision = board.next_revision(key, text, expected_revision)?;
        match self.append(EventDraft {
            event_id: operation,
            session_id: session,
            kind: UPDATED_EVENT.into(),
            created_at: now_timestamp(),
            payload: json!({"key":key,"text":text,"revision":revision}),
        }) {
            AppendOutcome::Committed(event) => Ok(event),
            AppendOutcome::RejectedBeforeWrite(error) => Err(error),
            AppendOutcome::Indeterminate { event_id, error } => {
                Err(error.with_data(json!({"event_id": event_id, "certainty":"unknown"})))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_board_preserves_legacy_rows_and_replays_after_reopen() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        let mut store = Storage::open(&data, &workspace).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "synthetic board")
            .unwrap()
            .id;
        let op = Uuid::new_v4();
        assert!(
            store
                .put_blackboard_entry(session, op, "z", "blocked", 0)
                .is_err()
        );
        store.set_blackboard_mode(session, true).unwrap();
        let first = store
            .put_blackboard_entry(session, op, "z", "first", 0)
            .unwrap();
        assert!(store.team(session).unwrap().is_none());
        let lock = store.acquire_board_lock(session, "a", None, None).unwrap();
        store
            .put_board_entry(session, "a", 0, Some("legacy"), None, lock.lock_token, None)
            .unwrap();
        let legacy_team = json!(store.team(session).unwrap());
        let legacy = json!(store.board(session).unwrap());
        let history = json!(store.board_history(session, "a").unwrap());
        assert_eq!(store.blackboard(session).unwrap().entries.len(), 1);
        store
            .put_blackboard_entry(session, Uuid::new_v4(), "a", "independent", 0)
            .unwrap();
        store
            .put_blackboard_entry(session, Uuid::new_v4(), "z", "second", 1)
            .unwrap();
        let count = store.event_count(session).unwrap();
        assert_eq!(
            store
                .put_blackboard_entry(session, op, "z", "first", 0)
                .unwrap()
                .seq,
            first.seq
        );
        assert!(
            store
                .put_blackboard_entry(session, op, "z", "different", 0)
                .is_err()
        );
        let stale = store
            .put_blackboard_entry(session, Uuid::new_v4(), "z", "stale", 0)
            .unwrap_err();
        assert_eq!(stale.data.unwrap()["current_revision"], 2);
        assert_eq!(store.event_count(session).unwrap(), count);
        drop(store);
        let mut store = Storage::open(&data, &workspace).unwrap();
        assert_eq!(
            json!(store.observe_blackboard(session).unwrap().entries),
            json!([{"key":"a","text":"independent","revision":1},{"key":"z","text":"second","revision":2}])
        );
        assert_eq!(json!(store.team(session).unwrap()), legacy_team);
        assert_eq!(json!(store.board(session).unwrap()), legacy);
        assert_eq!(json!(store.board_history(session, "a").unwrap()), history);
        assert_eq!(
            json!(
                store
                    .release_board_lock(session, "a", lock.lock_token)
                    .unwrap()
            ),
            json!(lock)
        );
        assert!(matches!(
            store.append(EventDraft {
                event_id: Uuid::new_v4(),
                session_id: session,
                kind: UPDATED_EVENT.into(),
                created_at: now_timestamp(),
                payload: json!({"key":"a","text":"bad revision","revision":3})
            }),
            AppendOutcome::Committed(_)
        ));
        assert_eq!(store.blackboard(session).unwrap_err().code, STORAGE_ERROR);
        assert_eq!(
            store.observe_blackboard(session).unwrap_err().code,
            STORAGE_ERROR
        );
    }

    #[test]
    fn quotas_apply_to_current_utf8_bytes_and_unique_keys() {
        let mut board = Blackboard {
            session_id: Uuid::new_v4(),
            enabled: true,
            entries: Vec::new(),
        };
        let full = "é".repeat(MAX_BYTES / 2 - 1);
        assert!(board.next_revision("ab", &full, 0).is_ok());
        assert!(board.next_revision("abc", &full, 0).is_err());
        board.entries = (0..MAX_KEYS)
            .map(|i| Entry {
                key: format!("{i:02}"),
                text: "x".into(),
                revision: 1,
            })
            .collect();
        assert!(board.next_revision("another", "x", 0).is_err());
        assert!(board.next_revision("00", "replacement", 1).is_ok());
    }
}
