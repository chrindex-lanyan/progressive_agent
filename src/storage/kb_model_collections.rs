//! Expand explicit model changes inside the proposal's IMMEDIATE transaction.
use super::*;
use crate::kb::{
    KbProposalEndpointRevision, KbProposalEvidence, KbProposalRelation, ModelCollectionPatch,
};

const MAX_ROWS: i64 = 256;
const MAX_LINKS: i64 = 512;
const MAX_CANDIDATE_BYTES: usize = 32 * 1024;

fn bound(
    tx: &Transaction<'_>,
    scope_id: &str,
    target: Uuid,
    scope: KbScope,
    evidence: bool,
) -> KbResult<()> {
    let sql = if evidence {
        "SELECT COUNT(*),COALESCE(SUM(length(CAST(locator AS BLOB))+length(CAST(excerpt AS BLOB))),0) FROM kb_evidence WHERE scope_id=?1 AND item_id=?2"
    } else {
        "SELECT COUNT(*),COALESCE(SUM(length(CAST(process_note AS BLOB))+length(CAST(structure_note AS BLOB))),0) FROM kb_relations WHERE scope_id=?1 AND from_item_id=?2"
    };
    let (rows, bytes): (i64, i64) = tx
        .query_row(sql, params![scope_id, target.to_string()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(storage_error)?;
    let links: i64 = if evidence {
        0
    } else {
        tx.query_row("SELECT COUNT(*) FROM kb_relation_evidence e JOIN kb_relations r ON r.id=e.relation_id WHERE r.scope_id=?1 AND r.from_item_id=?2",
            params![scope_id,target.to_string()],|row|row.get(0)).map_err(storage_error)?
    };
    if rows > MAX_ROWS || bytes > MAX_CANDIDATE_BYTES as i64 || links > MAX_LINKS {
        return Err(invalid(
            scope,
            "collection_patch",
            "kb_collection_candidate_too_large",
            "the complete retained collection exceeds model proposal limits; use user organization instead",
        ));
    }
    Ok(())
}

fn unknown(scope: KbScope) -> RpcError {
    invalid(
        scope,
        "collection_patch",
        "kb_collection_patch_id_unknown",
        "an update or removal id does not belong to the target collection",
    )
}

pub(super) fn materialize(
    tx: &Transaction<'_>,
    scope_id: &str,
    target: Uuid,
    scope: KbScope,
    mut candidate: KbProposalCandidate,
    patch: &ModelCollectionPatch,
    limits: &KbLimits,
) -> KbResult<KbProposalCandidate> {
    let removed_evidence: BTreeSet<Uuid> = patch
        .evidence
        .as_ref()
        .map(|p| p.remove.iter().copied().collect())
        .unwrap_or_default();
    if let Some(change) = &patch.evidence {
        bound(tx, scope_id, target, scope, true)?;
        let current = evidence_for_item(tx, scope_id, target)?;
        let mut rows: BTreeMap<Uuid, KbProposalEvidence> = current
            .into_iter()
            .map(|row| {
                (
                    row.id,
                    KbProposalEvidence {
                        id: Some(row.id),
                        kind: row.kind,
                        locator: row.locator,
                        excerpt: Some(row.excerpt),
                        captured_at: Some(row.captured_at),
                    },
                )
            })
            .collect();
        for id in &change.remove {
            if rows.remove(id).is_none() {
                return Err(unknown(scope));
            }
        }
        let mut added = Vec::new();
        for row in &change.upsert {
            if let Some(id) = row.id {
                if !rows.contains_key(&id) {
                    return Err(unknown(scope));
                }
                rows.insert(id, row.clone());
            } else {
                added.push(row.clone());
            }
        }
        candidate.evidence = Some(rows.into_values().chain(added).collect());
    }
    if let Some(change) = &patch.relations {
        bound(tx, scope_id, target, scope, false)?;
        let current = outgoing_relations(tx, scope_id, target)?;
        let original_endpoints: BTreeSet<Uuid> = current.iter().map(|row| row.to_item_id).collect();
        let mut rows: BTreeMap<Uuid, KbProposalRelation> = current
            .into_iter()
            .map(|row| {
                (
                    row.id,
                    KbProposalRelation {
                        id: Some(row.id),
                        to_item_id: row.to_item_id,
                        relation_type: row.relation_type,
                        direction: row.direction,
                        process_note: row.process_note,
                        structure_note: row.structure_note,
                        confidence: row.confidence,
                        evidence_ids: row.evidence_ids,
                    },
                )
            })
            .collect();
        let mut affected = BTreeSet::new();
        for id in &change.remove {
            let prior = rows.remove(id).ok_or_else(|| unknown(scope))?;
            affected.insert(prior.to_item_id);
        }
        // Evidence removal also removes links from unchanged outgoing rows.
        // Explicit new/updated rows may not refer to evidence being removed.
        for row in rows.values_mut() {
            row.evidence_ids.retain(|id| !removed_evidence.contains(id));
        }
        let mut added = Vec::new();
        for row in &change.upsert {
            if row.to_item_id == target {
                return Err(invalid(
                    scope,
                    "to_item_id",
                    "kb_relation_self",
                    "a relation cannot target the same item",
                ));
            }
            if row
                .evidence_ids
                .iter()
                .any(|id| removed_evidence.contains(id))
            {
                return Err(invalid(
                    scope,
                    "evidence_ids",
                    "kb_collection_removed_evidence",
                    "changed relations cannot reference evidence removed in the same patch",
                ));
            }
            affected.insert(row.to_item_id);
            if let Some(id) = row.id {
                let prior = rows.get(&id).ok_or_else(|| unknown(scope))?;
                affected.insert(prior.to_item_id);
                rows.insert(id, row.clone());
            } else {
                added.push(row.clone());
            }
        }
        let provided: BTreeMap<Uuid, u64> = change
            .endpoint_revisions
            .iter()
            .map(|entry| (entry.item_id, entry.revision))
            .collect();
        if provided.len() != change.endpoint_revisions.len()
            || provided.keys().copied().collect::<BTreeSet<_>>() != affected
        {
            return Err(invalid(
                scope,
                "endpoint_revisions",
                "kb_collection_endpoint_set_mismatch",
                "endpoint revisions must exactly cover every old and new endpoint affected by explicit relation changes",
            ));
        }
        for (id, revision) in &provided {
            let row = require_item(tx, scope_id, *id, scope)?;
            if row.status != "active" {
                return Err(not_found(
                    scope,
                    "endpoint_revisions",
                    "kb_item_not_found",
                    "active endpoint not found",
                ));
            }
            let actual = u64::try_from(row.revision).unwrap_or_default();
            if actual != *revision {
                return Err(relation_endpoint_conflict(scope, Some(actual)));
            }
        }
        let desired: Vec<KbProposalRelation> = rows.into_values().chain(added).collect();
        let mut required = original_endpoints;
        required.extend(desired.iter().map(|row| row.to_item_id));
        let mut endpoints = Vec::new();
        for id in required {
            let revision = match provided.get(&id) {
                Some(revision) => *revision,
                None => u64::try_from(require_item(tx, scope_id, id, scope)?.revision)
                    .unwrap_or_default(),
            };
            endpoints.push(KbProposalEndpointRevision {
                item_id: id,
                revision,
            });
        }
        candidate.relations = Some(desired);
        candidate.relation_endpoint_revisions = Some(endpoints);
    }
    let candidate = normalize_candidate(candidate, scope, limits)?;
    if serde_json::to_vec(&candidate).map_err(storage_error)?.len() > MAX_CANDIDATE_BYTES {
        return Err(invalid(
            scope,
            "collection_patch",
            "kb_collection_candidate_too_large",
            "the complete materialized candidate exceeds 32 KiB; use user organization instead",
        ));
    }
    Ok(candidate)
}
