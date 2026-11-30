//! Explicit saved revision details; fingerprints bind bytes, never authority.
use super::*;

pub const REVISION_GET_CAPABILITY: &str = "kb.revision.get";
pub const REVISION_CONTENT_CAPABILITY: &str = "kb.revision.content";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RevisionGetArgs {
    #[serde(default)]
    pub(crate) scope: KbScope,
    pub(crate) item_id: Uuid,
    pub(crate) revision_id: Uuid,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct RevisionFingerprint {
    pub(crate) sha256: String,
    pub(crate) bytes: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RevisionContentArgs {
    #[serde(default)]
    pub(crate) scope: KbScope,
    pub(crate) item_id: Uuid,
    pub(crate) revision_id: Uuid,
    pub(crate) fingerprint: RevisionFingerprint,
    #[serde(default)]
    pub(crate) offset: u64,
    #[serde(default = "default_revision_content_limit")]
    pub(crate) limit: u64,
}

fn default_revision_content_limit() -> u64 {
    16 * 1024
}
