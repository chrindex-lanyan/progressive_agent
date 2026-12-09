//! Replay-only root source provenance types for legacy journals.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Component, Path};
use uuid::Uuid;

pub(crate) const MAX_ROOTS_PER_CONSUMER: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RootSource {
    pub(crate) root_id: Uuid,
    pub(crate) root_path: String,
}

fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 4096
        && !path.chars().any(char::is_control)
        && !path.contains('\\')
        && Path::new(path).is_absolute()
        && Path::new(path).parent().is_some()
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}

impl RootSource {
    fn new(workspace: Uuid, path: String) -> Self {
        let mut digest = Sha256::new();
        digest.update(b"progressive-agent/workspace-root/v1\0");
        digest.update(workspace.as_bytes());
        digest.update(path.as_bytes());
        let bytes: [u8; 16] = digest.finalize()[..16].try_into().expect("sha256 prefix");
        Self {
            root_id: Uuid::from_bytes(bytes),
            root_path: path,
        }
    }

    pub(crate) fn valid_for(&self, workspace: Uuid) -> bool {
        !workspace.is_nil()
            && !self.root_id.is_nil()
            && valid_path(&self.root_path)
            && Self::new(workspace, self.root_path.clone()) == *self
    }
}
