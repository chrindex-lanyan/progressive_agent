//! Extractive read summaries. Never a replacement set for proposal writes.
use super::*;

pub(crate) const READ_SUMMARY_BYTES: usize = 128;
pub(crate) const SEARCH_RELATION_LIMIT: usize = 3;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbTextSummary {
    pub text: String,
    pub bytes: u64,
    pub truncated: bool,
}

impl KbTextSummary {
    pub(crate) fn from_bytes(prefix: &[u8], bytes: u64) -> Self {
        let text = match std::str::from_utf8(prefix) {
            Ok(text) => text,
            Err(error) => std::str::from_utf8(&prefix[..error.valid_up_to()]).unwrap_or_default(),
        };
        Self::prefix(text, bytes)
    }

    pub(crate) fn prefix(text: &str, bytes: u64) -> Self {
        let (text, _) = truncate_utf8_bytes(text, READ_SUMMARY_BYTES);
        Self {
            truncated: (text.len() as u64) < bytes,
            text,
            bytes,
        }
    }

    pub(crate) fn shorten(&mut self, limit: usize) {
        self.text = truncate_utf8_bytes(&self.text, limit).0;
        self.truncated = (self.text.len() as u64) < self.bytes;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbThreeElementsSummary {
    pub process: KbTextSummary,
    pub structure: KbTextSummary,
    pub relation_summary: KbTextSummary,
}

impl KbThreeElementsSummary {
    pub(crate) fn from_text(process: &str, structure: &str, relation: &str) -> Self {
        Self {
            process: KbTextSummary::prefix(process, process.len() as u64),
            structure: KbTextSummary::prefix(structure, structure.len() as u64),
            relation_summary: KbTextSummary::prefix(relation, relation.len() as u64),
        }
    }

    pub(crate) fn shorten(&mut self, limit: usize) {
        self.process.shorten(limit);
        self.structure.shorten(limit);
        self.relation_summary.shorten(limit);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbRelationSummary {
    pub id: Uuid,
    pub from_item_id: Uuid,
    pub to_item_id: Uuid,
    pub relation_type: KbRelationType,
    pub direction: KbDirection,
    pub confidence: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbSearchRelations {
    pub active_endpoints_only: bool,
    pub total: u64,
    pub limit: usize,
    pub omitted: u64,
    pub items: Vec<KbRelationSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbGraphNode {
    #[serde(flatten)]
    pub item: KbItemSummary,
    pub three_elements: KbThreeElementsSummary,
}
