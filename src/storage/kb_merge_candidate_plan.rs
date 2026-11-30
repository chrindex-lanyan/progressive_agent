//! Materialize explicitly selected candidates without approving or editing them.
//! Candidate plans deliberately cannot enter the active-only apply protocol.
use super::*;
use crate::kb::{MergeCandidatePlanArgs, MergeCandidatePreviewArgs};

pub(super) struct CandidateSource {
    pub source: MergeSourceSnapshot,
    pub review: Value,
    pub conflicts: Vec<Value>,
    pub content_edits: Option<Value>,
    pub original_fields: Value,
}

fn candidate_error(field: &'static str, code: &'static str, message: &'static str) -> RpcError {
    conflict(KbScope::Workspace, field, code, message)
}

pub(super) fn require_active_job(job: &MergeJobRow) -> KbResult<()> {
    let selection: Value = serde_json::from_str(&job.selection_json).map_err(storage_error)?;
    if selection.get("candidate_source").is_some() {
        return Err(candidate_error(
            "job_id",
            "kb_merge_candidate_review_required",
            "candidate target plans require a separate review protocol; active-only apply is unavailable",
        ));
    }
    Ok(())
}

fn virtual_id(proposal: Uuid, kind: &str, index: usize) -> KbResult<Uuid> {
    let seed = canonical_digest(
        &json!({"contract":"kb.merge.candidate.virtual.v1", "proposal":proposal,"kind":kind,"index":index}),
    )?;
    let hash: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(seed.as_bytes()).into();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    Ok(Uuid::from_bytes(bytes))
}

fn evidence_digest(entry: &MergeEvidence) -> KbResult<String> {
    canonical_digest(
        &json!({"kind":entry.kind,"locator":entry.locator,"excerpt":entry.excerpt,"captured_at":entry.captured_at}),
    )
}

fn relation_value(relation: &MergeSourceRelation) -> Value {
    json!({"id":relation.id,"from_item_id":relation.from_item_id,"to_item_id":relation.to_item_id,
        "relation_type":relation.relation_type,"direction":relation.direction,"process_note":relation.process_note,
        "structure_note":relation.structure_note,"confidence":relation.confidence,"evidence_ids":relation.evidence_ids})
}

fn item_fields(item: &MergeSourceItem, relations: &[MergeSourceRelation]) -> Value {
    json!({"title":item.title,"body":item.body,"process":item.process,"structure":item.structure,
        "relation_summary":item.relation_summary,"confidence":item.confidence,"status":"active",
        "category_path":item.category_path,
        "tags":item.tags.iter().map(|tag|json!({"id":tag.id,"name":tag.name})).collect::<Vec<_>>(),
        "related_labels":item.labels,
        "evidence":item.evidence.iter().map(|entry|json!({"id":entry.id,"kind":entry.kind,"locator":entry.locator,
            "excerpt":entry.excerpt,"captured_at":entry.captured_at})).collect::<Vec<_>>(),
        "relations":relations.iter().filter(|r|r.from_item_id==item.id || r.to_item_id==item.id).map(relation_value).collect::<Vec<_>>()})
}

pub(super) fn base_item(
    conn: &Connection,
    scope: &str,
    id: Uuid,
) -> KbResult<Option<MergeSourceItem>> {
    let scalar_bytes: u64 = conn.query_row("SELECT COALESCE(SUM(length(CAST(title AS BLOB))+length(CAST(body AS BLOB))+
        length(CAST(process AS BLOB))+length(CAST(structure AS BLOB))+length(CAST(relation_summary AS BLOB))),0)
        FROM kb_items WHERE scope_id=?1 AND id=?2",params![scope,id.to_string()],|r|r.get(0)).map_err(storage_error)?;
    if scalar_bytes > 1024 * 1024 {
        return Err(merge_candidates::snapshot_limit());
    }
    let Some(row) = get_item_row(conn, scope, id)? else {
        return Ok(None);
    };
    merge_candidates::check_draft_collections(conn, scope, id)?;
    let categories = merge_category_map(conn, scope)?;
    Ok(Some(MergeSourceItem {
        id,
        revision: row.revision as u64,
        category_id: row.category_id,
        category_path: merge_category_path(&categories, row.category_id, &mut HashMap::new())?,
        title: row.title,
        body: row.body,
        process: row.process,
        structure: row.structure,
        relation_summary: row.relation_summary,
        confidence: row.confidence,
        tags: merge_item_tags(conn, id)?,
        labels: merge_item_labels(conn, id)?,
        evidence: merge_evidence_map(conn, scope, &[id])?
            .remove(&id)
            .unwrap_or_default(),
        digest: String::new(),
    }))
}

fn apply_patch_fields(
    tx: &Transaction<'_>,
    scope: &str,
    proposal: &KbChangeProposal,
    mut item: Option<MergeSourceItem>,
    limits: &KbLimits,
) -> KbResult<MergeSourceItem> {
    let candidate = normalize_candidate(proposal.candidate.clone(), KbScope::Workspace, limits)?;
    let existing = item.is_some();
    validate_candidate_evidence_references(
        tx,
        scope,
        existing.then_some(proposal.target_item_id),
        &candidate,
        KbScope::Workspace,
    )?;
    validate_candidate_relation_refs(
        tx,
        scope,
        existing.then_some(proposal.target_item_id),
        &candidate,
        KbScope::Workspace,
        false,
        true,
    )?;
    let category_id = candidate
        .category_id
        .or_else(|| item.as_ref().map(|item| item.category_id))
        .ok_or_else(|| {
            candidate_error(
                "category_id",
                "kb_merge_candidate_incomplete",
                "new source proposals need an explicit category before target planning",
            )
        })?;
    let categories = merge_category_map(tx, scope)?;
    if !categories.contains_key(&category_id) {
        return Err(candidate_error(
            "category_id",
            "kb_merge_candidate_reference_stale",
            "candidate category is missing from the source",
        ));
    }
    let mut result = item.take().unwrap_or_else(|| MergeSourceItem {
        id: proposal.target_item_id,
        revision: proposal.revision,
        category_id,
        category_path: Vec::new(),
        title: String::new(),
        body: String::new(),
        process: String::new(),
        structure: String::new(),
        relation_summary: String::new(),
        confidence: 0.5,
        tags: Vec::new(),
        labels: Vec::new(),
        evidence: Vec::new(),
        digest: String::new(),
    });
    result.revision = proposal.revision;
    result.category_id = category_id;
    result.category_path = merge_category_path(&categories, category_id, &mut HashMap::new())?;
    for (destination, patch) in [
        (&mut result.title, candidate.title),
        (&mut result.body, candidate.body),
        (&mut result.process, candidate.process),
        (&mut result.structure, candidate.structure),
        (&mut result.relation_summary, candidate.relation_summary),
    ] {
        if let Some(value) = patch {
            *destination = value;
        }
    }
    if let Some(confidence) = candidate.confidence {
        result.confidence = confidence;
    }
    if let Some(ids) = candidate.tags {
        let tags = merge_tag_map(tx, scope)?;
        result.tags = ids
            .iter()
            .map(|id| {
                tags.get(id).cloned().ok_or_else(|| {
                    candidate_error(
                        "tags",
                        "kb_merge_candidate_reference_stale",
                        "candidate tag is missing from the source",
                    )
                })
            })
            .collect::<KbResult<_>>()?;
        result
            .tags
            .sort_by(|a, b| a.name_key.cmp(&b.name_key).then(a.id.cmp(&b.id)));
    }
    if let Some(labels) = candidate.related_labels {
        result.labels = labels;
    }
    if let Some(entries) = candidate.evidence {
        let old: HashMap<Uuid, MergeEvidence> = result
            .evidence
            .into_iter()
            .map(|entry| (entry.id, entry))
            .collect();
        result.evidence = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let id = entry
                    .id
                    .map(Ok)
                    .unwrap_or_else(|| virtual_id(proposal.id, "evidence", index))?;
                let captured_at = entry
                    .captured_at
                    .clone()
                    .or_else(|| old.get(&id).map(|old| old.captured_at.clone()))
                    .unwrap_or_else(|| proposal.created_at.clone());
                let mut value = MergeEvidence {
                    id,
                    kind: entry.kind.as_str().to_owned(),
                    locator: entry.locator.clone(),
                    excerpt: entry.excerpt.clone().unwrap_or_default(),
                    captured_at,
                    digest: String::new(),
                };
                value.digest = evidence_digest(&value)?;
                Ok(value)
            })
            .collect::<KbResult<_>>()?;
    }
    Ok(result)
}

pub(super) fn source(
    tx: &Transaction<'_>,
    workspace: Uuid,
    scope: Uuid,
    args: &MergeCandidatePlanArgs,
    limits: &KbLimits,
) -> KbResult<CandidateSource> {
    materialize(tx, workspace, scope, args, limits, true)
}

pub(super) fn saved_source(
    tx: &Transaction<'_>,
    workspace: Uuid,
    job: &MergeJobRow,
    limits: &KbLimits,
) -> KbResult<(CandidateSource, Option<MergeUpdateOptions>)> {
    let (args, update) = saved_args(workspace, job)?;
    let selection: Value = serde_json::from_str(&job.selection_json).map_err(storage_error)?;
    // Inventory counts are not selected content. An unrelated draft appearing
    // must not invalidate a saved plan; the complete selected digest still must.
    let mut result = materialize(tx, workspace, job.source_scope_id, &args, limits, false)?;
    merge_apply_update_selection(&mut result.source, update.as_ref(), KbScope::Workspace)?;
    if result.source.digest != job.source_digest || result.source.selection != selection {
        return Err(candidate_error(
            "source_digest",
            "kb_merge_candidate_review_stale",
            "saved candidate sources changed; create a new target plan",
        ));
    }
    Ok((result, update))
}

pub(super) fn saved_args(
    workspace: Uuid,
    job: &MergeJobRow,
) -> KbResult<(MergeCandidatePlanArgs, Option<MergeUpdateOptions>)> {
    let selection: Value = serde_json::from_str(&job.selection_json).map_err(storage_error)?;
    let saved = selection.get("candidate_source").ok_or_else(internal)?;
    let summary: Value = serde_json::from_str(&job.summary_json).map_err(storage_error)?;
    let update: Option<MergeUpdateOptions> = selection
        .get("update")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(storage_error)?;
    let args = MergeCandidatePlanArgs {
        source_workspace_id: Some(workspace),
        allow_archived_source: selection["source_policy"]["allow_archived_source"]
            .as_bool()
            .ok_or_else(internal)?,
        expected_source_scope_id: job.source_scope_id,
        expected_source_policy: selection["source_policy"].clone(),
        expected_preview_digest: saved["preview_digest"]
            .as_str()
            .ok_or_else(internal)?
            .to_owned(),
        candidates: serde_json::from_value(saved["candidates"].clone()).map_err(storage_error)?,
        item_mappings: update
            .as_ref()
            .and_then(|value| value.item_mappings.clone()),
        item_groups: update.as_ref().and_then(|value| value.item_groups.clone()),
        content_edits: summary
            .get("candidate_content_edits")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(storage_error)?,
        operation_id: None,
    };
    args.validate()?;
    Ok((args, update))
}

fn materialize(
    tx: &Transaction<'_>,
    workspace: Uuid,
    scope: Uuid,
    args: &MergeCandidatePlanArgs,
    limits: &KbLimits,
    check_preview: bool,
) -> KbResult<CandidateSource> {
    if args.expected_source_scope_id != scope {
        return Err(candidate_error(
            "expected_source_scope_id",
            "kb_merge_candidate_source_mismatch",
            "selected source identity changed",
        ));
    }
    let preview = merge_candidates::preview(
        tx,
        workspace,
        scope,
        &MergeCandidatePreviewArgs {
            source_workspace_id: args.source_workspace_id,
            allow_archived_source: args.allow_archived_source,
            expected_source_scope_id: scope,
            candidates: args.candidates.clone(),
        },
    )?;
    if preview["source_policy"] != args.expected_source_policy {
        return Err(candidate_error(
            "expected_source_policy",
            "kb_merge_candidate_policy_stale",
            "source policy changed; read a new candidate preview",
        ));
    }
    if check_preview && preview["preview_digest"].as_str() != Some(&args.expected_preview_digest) {
        return Err(candidate_error(
            "expected_preview_digest",
            "kb_merge_candidate_preview_stale",
            "candidate preview changed; inspect the selected sources again",
        ));
    }
    let scope_key = scope.to_string();
    let mut items = BTreeMap::new();
    let mut relations = BTreeMap::new();
    let mut replacements = Vec::new();
    let mut origins = Vec::new();
    let mut materialized_bytes = 0usize;
    for entry in crate::kb::normalize_candidate_refs(args.candidates.clone())? {
        let (mut item, proposal) = if entry.kind.item_status().is_some() {
            (
                base_item(tx, &scope_key, entry.id)?.ok_or_else(internal)?,
                None,
            )
        } else {
            let proposal = get_proposal_row(tx, &scope_key, entry.id, KbScope::Workspace)?;
            let base = base_item(tx, &scope_key, proposal.target_item_id)?;
            if base.as_ref().map(|item| item.revision) != proposal.base_revision {
                return Err(candidate_error(
                    "base_revision",
                    "kb_proposal_base_mismatch",
                    "proposal base changed; resolve the source proposal before planning",
                ));
            }
            (
                apply_patch_fields(tx, &scope_key, &proposal, base, limits)?,
                Some(proposal),
            )
        };
        if items.contains_key(&item.id) {
            return Err(candidate_error(
                "candidates",
                "kb_merge_candidate_identity_conflict",
                "select one representation for each source item; an item and its proposal cannot both be merged",
            ));
        }
        let mut incident = Vec::new();
        for relation in merge_candidates::complete_relations(tx, &scope_key, item.id)? {
            let mut evidence_ids = relation.evidence_ids;
            evidence_ids.sort();
            let mut value = MergeSourceRelation {
                id: relation.id,
                from_item_id: relation.from_item_id,
                to_item_id: relation.to_item_id,
                relation_type: relation.relation_type.as_str().to_owned(),
                direction: relation.direction.as_str().to_owned(),
                process_note: relation.process_note,
                structure_note: relation.structure_note,
                confidence: relation.confidence,
                evidence_ids,
                digest: String::new(),
            };
            value.digest = merge_relation_digest(&value)?;
            incident.push(value.clone());
            relations.insert(value.id, value);
        }
        materialized_bytes = materialized_bytes.saturating_add(
            serde_json::to_vec(&item_fields(&item, &incident))
                .map_err(storage_error)?
                .len(),
        );
        if materialized_bytes > 1024 * 1024 {
            return Err(merge_candidates::snapshot_limit());
        }
        if let Some(proposal) = &proposal
            && let Some(patch) = &proposal.candidate.relations
        {
            replacements.push((item.id, proposal.id, patch.clone()));
        }
        item.digest = merge_source_item_digest(&item)?;
        let row = preview["candidates"]
            .as_array()
            .ok_or_else(internal)?
            .iter()
            .find(|row| row["id"] == json!(entry.id) && row["kind"] == json!(entry.kind))
            .ok_or_else(internal)?;
        origins.push(json!({"source_ref":item.id,"candidate":entry,"source_digest":row["source_digest"],"base":row["base"]}));
        items.insert(item.id, item);
    }
    // Apply each proposal's outgoing replacement after collecting every base.
    // This prevents another selected endpoint from restoring a removed edge.
    for (from, proposal, patch) in replacements {
        relations.retain(|_, relation| relation.from_item_id != from);
        for (index, relation) in patch.iter().enumerate() {
            let id = relation
                .id
                .map(Ok)
                .unwrap_or_else(|| virtual_id(proposal, "relation", index))?;
            if relations.contains_key(&id) {
                return Err(internal());
            }
            let mut evidence_ids = relation.evidence_ids.clone();
            evidence_ids.sort();
            evidence_ids.dedup();
            let mut value = MergeSourceRelation {
                id,
                from_item_id: from,
                to_item_id: relation.to_item_id,
                relation_type: relation.relation_type.as_str().to_owned(),
                direction: relation.direction.as_str().to_owned(),
                process_note: relation.process_note.clone(),
                structure_note: relation.structure_note.clone(),
                confidence: relation.confidence,
                evidence_ids,
                digest: String::new(),
            };
            value.digest = merge_relation_digest(&value)?;
            relations.insert(id, value);
        }
    }
    let all_relations: Vec<_> = relations.into_values().collect();
    // Preserve the original materialized source projection. Organized text is
    // a distinct pending target patch, never a rewritten source fact.
    let fields: Vec<_> = items
        .values()
        .map(|item| json!({"source_ref":item.id,"fields":item_fields(item,&all_relations)}))
        .collect();
    let edits = merge_candidate_edits::apply(&mut items, args)?;
    let mut conflicts = Vec::new();
    let mut evidence_owners = HashMap::new();
    for item in items.values() {
        for evidence in &item.evidence {
            if evidence_owners.insert(evidence.id, item.id).is_some() {
                return Err(candidate_error(
                    "evidence",
                    "kb_merge_candidate_identity_conflict",
                    "materialized evidence identities collide",
                ));
            }
        }
        let secondary = args.item_groups.as_ref().is_some_and(|groups| {
            groups.iter().any(|group| {
                group.source_item_ids.contains(&item.id) && group.primary_source_item_id != item.id
            })
        });
        if !secondary {
            for (field, text) in [
                ("title", &item.title),
                ("process", &item.process),
                ("structure", &item.structure),
                ("relation_summary", &item.relation_summary),
            ] {
                if text.trim().is_empty() {
                    conflicts.push(json!({"kind":"item","source_ref":item.id,"field":field,"code":"kb_merge_candidate_incomplete"}));
                }
            }
        }
    }
    let mut selected_relations = Vec::new();
    for relation in &all_relations {
        if !items.contains_key(&relation.from_item_id) || !items.contains_key(&relation.to_item_id)
        {
            conflicts.push(json!({"kind":"relation","source_ref":relation.id,"from_item_id":relation.from_item_id,
                "to_item_id":relation.to_item_id,"code":"kb_merge_candidate_relation_unmapped"}));
            continue;
        }
        if relation.evidence_ids.iter().any(|id| {
            !evidence_owners.get(id).is_some_and(|owner| {
                *owner == relation.from_item_id || *owner == relation.to_item_id
            })
        }) {
            conflicts.push(json!({"kind":"relation","source_ref":relation.id,"code":"kb_merge_candidate_relation_evidence_missing"}));
            continue;
        }
        selected_relations.push(relation.clone());
    }
    let mut payload = json!({"contract":"kb.merge.candidate.source.v1","workspace_id":workspace,"scope_id":scope,
        "policy":preview["source_policy"],"origins":origins,"materialized":fields});
    if let Some((record, _)) = &edits {
        payload["content_edits"] = record.clone();
    }
    if serde_json::to_vec(&payload).map_err(storage_error)?.len() > 1024 * 1024 {
        return Err(merge_candidates::snapshot_limit());
    }
    let digest = canonical_digest(&payload)?;
    let projections = fields.iter().map(|row|Ok(json!({"source_ref":row["source_ref"],"fields":merge_candidates::field_summaries(&row["fields"])?}))).collect::<KbResult<Vec<_>>>()?;
    let category_map = merge_category_map(tx, &scope_key)?;
    let mut category_ids = BTreeSet::new();
    let mut tags = BTreeMap::new();
    for item in items.values() {
        let mut current = Some(item.category_id);
        let mut depth = 0;
        while let Some(id) = current {
            category_ids.insert(id);
            depth += 1;
            if depth > 8 {
                return Err(internal());
            }
            current = category_map.get(&id).ok_or_else(internal)?.parent_id;
        }
        for tag in &item.tags {
            tags.insert(tag.id, tag.clone());
        }
    }
    let mut categories = category_ids
        .into_iter()
        .map(|id| {
            Ok((
                id,
                merge_category_path(&category_map, id, &mut HashMap::new())?,
            ))
        })
        .collect::<KbResult<Vec<_>>>()?;
    categories.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
    let mut tags: Vec<_> = tags.into_values().collect();
    tags.sort_by(|a, b| a.name_key.cmp(&b.name_key).then(a.id.cmp(&b.id)));
    let items: Vec<_> = items.into_values().collect();
    let counts = json!({"items":items.len(),"categories":categories.len(),"tags":tags.len(),
        "evidence":items.iter().map(|item|item.evidence.len()).sum::<usize>(),"relations":selected_relations.len()});
    let mut selection = json!({"active_only":false,"item_ids":items.iter().map(|item|item.id).collect::<Vec<_>>(),
        "source_policy":preview["source_policy"],"candidate_source":{"version":1,"preview_digest":args.expected_preview_digest,
            "candidates":preview["selection"],"origins":origins}});
    if let Some((_, metadata)) = &edits {
        selection["candidate_source"]["content_edits"] = metadata.clone();
    }
    Ok(CandidateSource {
        source: MergeSourceSnapshot {
            scope_id: scope,
            workspace_id: workspace,
            items,
            categories,
            tags,
            relations: selected_relations,
            digest,
            counts,
            excluded: preview["excluded"].clone(),
            selection,
            busy: merge_source_busy(tx, workspace)?,
        },
        review: json!({"version":1,"status":"pending_review","requires_review":true,"active_apply_allowed":false,
            "preview_digest":args.expected_preview_digest,"origins":origins,"projections":projections}),
        conflicts,
        content_edits: edits.map(|(record, _)| record),
        original_fields: json!(fields),
    })
}
