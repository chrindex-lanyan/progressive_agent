//! One PA-owned note per workspace, including remote workspaces.
use super::*;
use crate::tools::{NoteFile, ToolHost};

pub(crate) const VIRTUAL_PATH: &str = "@workspace.md";
pub(crate) const FILE_NAME: &str = "workspace.md";
pub(crate) const MAX_BYTES: usize = 4096;

pub(crate) fn is_virtual_path(path: &str) -> bool {
    path.trim() == VIRTUAL_PATH
}

impl Storage {
    fn workspace_note_dir(&self) -> PathBuf {
        self.data_dir
            .join("notes")
            .join(self.workspace_id.to_string())
    }

    pub(crate) fn prepare_workspace_note_dir(&self) -> Result<PathBuf, RpcError> {
        let dir = self.workspace_note_dir();
        private_dir(&dir).map_err(storage_error)?;
        private_file(&dir.join(FILE_NAME)).map_err(storage_error)?;
        Ok(dir)
    }

    pub(crate) fn read_workspace_note(&self) -> Result<String, RpcError> {
        let path = self.workspace_note_dir().join(FILE_NAME);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => check_private_file_metadata(&path, &metadata).map_err(storage_error)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
            Err(error) => return Err(storage_error(error)),
        }
        let mut content = String::new();
        File::open(path)
            .and_then(|file| file.take(MAX_BYTES as u64 + 1).read_to_string(&mut content))
            .map_err(storage_error)?;
        if content.len() > MAX_BYTES || content.contains('\0') {
            return Err(storage_error("invalid workspace note"));
        }
        Ok(content)
    }
}

pub(crate) fn view(content: &str) -> Value {
    json!({
        "content": content,
        "bytes": content.len(),
        "sha256": crate::blackboard::sha256_hex(content.as_bytes()),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Update {
    content: String,
    expected_sha256: String,
}

impl Update {
    // Use the same target lock, conditional write and atomic replacement as file tools.
    pub(crate) async fn save(self, dir: PathBuf) -> Result<Value, RpcError> {
        let host = ToolHost::note_host(&dir, NoteFile::Workspace).map_err(storage_error)?;
        let args = json!({
            "path": FILE_NAME,
            "content": self.content,
            "expected_sha256": self.expected_sha256,
        });
        let write = host
            .prepare(Uuid::new_v4(), "file.write", args)
            .map_err(|e| {
                if e.format_error {
                    RpcError::invalid_params(e.code)
                } else {
                    storage_error(e)
                }
            })?;
        let result = host
            .execute(
                write,
                tokio_util::sync::CancellationToken::new(),
                Box::new(|| Ok(())),
            )
            .await;
        if result.status == "completed" {
            Ok(view(&self.content))
        } else if result.result["code"] == "conflict" {
            Err(RpcError::new(CONFLICT, "workspace note has changed")
                .with_data(json!({"reason":"workspace_note_conflict"})))
        } else {
            Err(storage_error("workspace note write failed"))
        }
    }
}
