//! Bounded main-model changes; absent records are always retained by storage.
use super::*;

pub(crate) const MAX_COLLECTION_CHANGES: usize = 16;
pub(crate) const MAX_COLLECTION_ARGUMENT_BYTES: usize = 48 * 1024;

fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EvidencePatch {
    #[serde(default)]
    pub(crate) upsert: Vec<KbProposalEvidence>,
    #[serde(default)]
    pub(crate) remove: Vec<Uuid>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RelationPatch {
    #[serde(default)]
    pub(crate) upsert: Vec<KbProposalRelation>,
    #[serde(default)]
    pub(crate) remove: Vec<Uuid>,
    pub(crate) endpoint_revisions: Vec<KbProposalEndpointRevision>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelCollectionPatch {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) evidence: Option<EvidencePatch>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub(crate) relations: Option<RelationPatch>,
}

fn ids(
    scope: KbScope,
    upsert: impl Iterator<Item = Option<Uuid>>,
    remove: &[Uuid],
) -> Result<(), RpcError> {
    let mut seen = BTreeSet::new();
    for id in upsert.flatten().chain(remove.iter().copied()) {
        if id.is_nil() || !seen.insert(id) {
            return Err(invalid(
                scope,
                "collection_patch",
                "kb_collection_patch_ids_invalid",
                "each existing id must be non-nil and occur in exactly one change",
            ));
        }
    }
    Ok(())
}

pub(super) fn normalize(
    scope: KbScope,
    value: Value,
    limits: &KbLimits,
) -> Result<ModelCollectionPatch, RpcError> {
    // Replacing a row must not silently default omitted content to empty/forward.
    // captured_at is optional: existing evidence keeps its original timestamp.
    for (kind, required) in [
        ("evidence", &["excerpt"][..]),
        (
            "relations",
            &["direction", "confidence", "evidence_ids"][..],
        ),
    ] {
        if let Some(rows) = value
            .get(kind)
            .and_then(|p| p.get("upsert"))
            .and_then(Value::as_array)
        {
            for row in rows {
                if required
                    .iter()
                    .any(|key| row.get(*key).is_none_or(Value::is_null))
                {
                    return Err(invalid(
                        scope,
                        "collection_patch",
                        "kb_collection_patch_row_incomplete",
                        "upsert rows require explicit excerpt or relation direction/confidence/evidence_ids",
                    ));
                }
            }
        }
    }
    let mut patch: ModelCollectionPatch = parse(value)?;
    let count = patch
        .evidence
        .as_ref()
        .map_or(0, |p| p.upsert.len() + p.remove.len())
        + patch
            .relations
            .as_ref()
            .map_or(0, |p| p.upsert.len() + p.remove.len());
    if count == 0 || count > MAX_COLLECTION_CHANGES {
        return Err(invalid(
            scope,
            "collection_patch",
            "kb_collection_patch_count_invalid",
            "collection_patch requires 1 to 16 explicit changes",
        ));
    }
    let mut candidate = KbProposalCandidate::default();
    if let Some(evidence) = &patch.evidence {
        ids(
            scope,
            evidence.upsert.iter().map(|row| row.id),
            &evidence.remove,
        )?;
        for row in &evidence.upsert {
            check_text(&row.locator, 2048, scope, "locator", "kb_locator_too_long")?;
            if let Some(excerpt) = &row.excerpt {
                check_text(
                    excerpt,
                    MODEL_PROPOSAL_TEXT_MAX_BYTES,
                    scope,
                    "excerpt",
                    "kb_excerpt_too_long",
                )?;
            }
        }
        candidate.evidence = Some(evidence.upsert.clone());
    }
    if let Some(relations) = &patch.relations {
        ids(
            scope,
            relations.upsert.iter().map(|row| row.id),
            &relations.remove,
        )?;
        if relations.endpoint_revisions.len() > MAX_COLLECTION_CHANGES * 2 {
            return Err(invalid(
                scope,
                "endpoint_revisions",
                "kb_collection_endpoint_limit",
                "endpoint revisions must describe only the endpoints affected by this patch",
            ));
        }
        for row in &relations.upsert {
            check_text(
                &row.process_note,
                MODEL_PROPOSAL_TEXT_MAX_BYTES,
                scope,
                "process_note",
                "kb_text_too_long",
            )?;
            check_text(
                &row.structure_note,
                MODEL_PROPOSAL_TEXT_MAX_BYTES,
                scope,
                "structure_note",
                "kb_text_too_long",
            )?;
            if row.evidence_ids.len() > MAX_COLLECTION_CHANGES {
                return Err(invalid(
                    scope,
                    "evidence_ids",
                    "kb_collection_evidence_limit",
                    "at most 16 evidence ids per changed relation",
                ));
            }
        }
        candidate.relations = Some(relations.upsert.clone());
        candidate.relation_endpoint_revisions = Some(relations.endpoint_revisions.clone());
    }
    let normalized = normalize_candidate(candidate, scope, limits)?;
    if let Some(evidence) = &mut patch.evidence {
        evidence.upsert = normalized.evidence.unwrap_or_default();
    }
    if let Some(relations) = &mut patch.relations {
        relations.upsert = normalized.relations.unwrap_or_default();
        relations.endpoint_revisions = normalized.relation_endpoint_revisions.unwrap_or_default();
    }
    Ok(patch)
}
