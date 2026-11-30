//! Bounded topology reads with filters applied before traversal.
use super::*;
pub const GRAPH_CAPABILITY: &str = "kb.relation.graph";

pub(crate) const GRAPH_TYPES: [KbRelationType; 5] = [
    KbRelationType::Causal,
    KbRelationType::Composition,
    KbRelationType::Dependency,
    KbRelationType::Association,
    KbRelationType::Evolution,
];
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RelationGraphArgs {
    #[serde(default)]
    pub(crate) scope: KbScope,
    pub(crate) item_id: Uuid,
    #[serde(default = "default_traversal_depth")]
    pub(crate) depth: u8,
    #[serde(default = "default_graph_types")]
    pub(crate) relation_types: Vec<KbRelationType>,
}
fn default_graph_types() -> Vec<KbRelationType> {
    GRAPH_TYPES.to_vec()
}
impl RelationGraphArgs {
    pub(crate) fn validate(&self) -> Result<(), RpcError> {
        if self.item_id.is_nil()
            || !(1..=2).contains(&self.depth)
            || self.relation_types.len() > 5
            || self
                .relation_types
                .iter()
                .enumerate()
                .any(|(i, kind)| self.relation_types[..i].contains(kind))
        {
            return Err(invalid(
                self.scope,
                "graph",
                "kb_graph_args_invalid",
                "graph requires a non-nil item, depth 1..2 and unique relation types",
            ));
        }
        Ok(())
    }
}
