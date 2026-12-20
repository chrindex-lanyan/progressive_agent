//! Session blackboard mode (SQLite) and backing file (`<data_dir>/sessions/<id>/blackboard/blackboard.md`).
use super::*;
use crate::blackboard::{Blackboard, FILE_NAME, MAX_BOARD_TEXT_BYTES, valid_blackboard_content};
use std::io::Write;
use std::path::PathBuf;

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

    pub(crate) fn blackboard_dir(&self, session: Uuid) -> PathBuf {
        self.data_dir
            .join("sessions")
            .join(session.to_string())
            .join("blackboard")
    }

    pub(crate) fn prepare_blackboard_dir(&self, session: Uuid) -> Result<PathBuf, RpcError> {
        self.check_blackboard_visible(session)?;
        let dir = self.blackboard_dir(session);
        std::fs::create_dir_all(&dir).map_err(storage_error)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .map_err(storage_error)?;
        }
        Ok(dir)
    }

    pub(crate) fn read_blackboard_file(&self, session: Uuid) -> Result<String, RpcError> {
        self.check_blackboard_visible(session)?;
        let path = self.blackboard_dir(session).join(FILE_NAME);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
            Err(error) => return Err(storage_error(error)),
        };
        if bytes.len() > MAX_BOARD_TEXT_BYTES {
            return Err(storage_error(
                "session blackboard file exceeds 64 KiB limit",
            ));
        }
        String::from_utf8(bytes)
            .map_err(|_| storage_error("session blackboard file is not valid UTF-8"))
    }

    pub(crate) fn write_blackboard_file(
        &mut self,
        session: Uuid,
        content: &str,
    ) -> Result<Blackboard, RpcError> {
        self.require_active(session)?;
        if !valid_blackboard_content(content) {
            return Err(RpcError::invalid_params(
                "blackboard content exceeds 64 KiB or contains NUL bytes",
            ));
        }
        let dir = self.prepare_blackboard_dir(session)?;
        let target = dir.join(FILE_NAME);
        let tmp = dir.join(format!(".blackboard-tmp-{}", Uuid::new_v4()));
        let write_result = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(content.as_bytes())?;
            file.sync_all()?;
            drop(file);
            crate::platform::replace_file(&tmp, &target)?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(storage_error(error));
        }
        let enabled = self.blackboard_mode(session)?;
        Ok(Blackboard::from_content(
            session,
            enabled,
            content.to_owned(),
        ))
    }

    pub(crate) fn observe_blackboard(&mut self, session: Uuid) -> Result<Blackboard, RpcError> {
        self.blackboard(session)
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
        let content = self.read_blackboard_file(session)?;
        Ok(Blackboard::from_content(session, enabled, content))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blackboard_mode_and_file_roundtrip_and_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Storage::open(&dir.path().join("data"), dir.path()).unwrap();
        let session = store.create_session(Uuid::new_v4(), "board").unwrap().id;
        let initial = store.blackboard(session).unwrap();
        assert!(!initial.enabled);
        assert_eq!(initial.path, crate::blackboard::VIRTUAL_PATH);
        assert!(initial.content.is_empty());
        assert_eq!(initial.sha256, crate::blackboard::EMPTY_SHA256);
        assert_eq!(initial.lines, 0);

        assert_eq!(
            store.set_blackboard_mode(session, true).unwrap(),
            (false, true)
        );
        let saved = store
            .write_blackboard_file(session, "# Goal\nKeep it minimal.\n")
            .unwrap();
        assert!(saved.enabled);
        assert_eq!(saved.lines, 2);
        assert_eq!(saved.bytes, "# Goal\nKeep it minimal.\n".len());
        assert_eq!(
            store.observe_blackboard(session).unwrap().content,
            saved.content
        );

        // Clearing to empty is valid.
        let cleared = store.write_blackboard_file(session, "").unwrap();
        assert_eq!(cleared.bytes, 0);
        assert_eq!(cleared.sha256, crate::blackboard::EMPTY_SHA256);

        // Oversized content is rejected.
        let too_big = "a".repeat(MAX_BOARD_TEXT_BYTES + 1);
        assert_eq!(
            store
                .write_blackboard_file(session, &too_big)
                .unwrap_err()
                .code,
            -32602
        );
    }
}
