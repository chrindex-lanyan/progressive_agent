//! Workspace and global knowledge base (KB) domain service.
//!
//! This is a partial M4 KB slice: categories, tags, items, three elements,
//! evidence, relations, revisions, search, item-level review proposals,
//! model reads from the session workspace and shared global KB, and pending
//! model proposals. Merge supports
//! explicit targets, primary groups and independently reviewed model text.
//! KB-local archive and current-scope kb-export-v1 ZIP are wired here; import,
//! redaction and cross-workspace export remain future work.
//! This module owns:
//! - the SQLite schema (schema_sql, executed by the storage migration in
//!   src/storage/open.rs; KbService::new also applies it idempotently so a
//!   freshly opened store can serve KB tests and a Lead wiring mistake fails
//!   closed instead of half-working);
//! - the RPC-facing service (KbService::handle) covering categories, tags,
//!   items, three cognitive elements, evidence, relations, revisions, search,
//!   capacity, CAS and idempotent operations;
//! - process-local global grants (KbGrants). Grants are never persisted and
//!   are cleared when the process exits or a client closes.
//!
//! All business state lives in SQLite behind Storage. The workspace scope is
//! derived from Storage::workspace_id; the global scope is a singleton row.
//! Ordinary KB queries remain current-scope only. Manual merge queries may
//! select another workspace in the same DataDir with its independent read Grant.
//! Client global RPC reads and writes require separate grants. Main models
//! may read shared global knowledge implicitly and need a session write grant
//! to submit global proposals; neither permission authorizes other workspaces.
//!
//! Security invariants:
//! - every SQL statement filters by the resolved scope_id;
//! - error payloads carry only section/scope/field/code (plus revisions or
//!   limits), never body text, file paths, locators or excerpts;
//! - imports only read UTF-8 text files inside the effective workspace and
//!   never fetch URLs or open binary/Office/PDF documents;
//! - item-level review proposals are stored separately from active items;
//!   merge creates by default and only explicitly selected source items may
//!   conservatively update their unique historical target without deleting
//!   target-independent data;
//! - model tools never delete or apply changes; people review proposals individually;
//!   export v1 is read-only, sensitive, temporary and scope-bound, and
//!   FR-KB-13/M4 must not be claimed complete;
//! - the model API derives subject and workspace scope internally, rejects
//!   explicit scope/subject parameters, and returns only bounded projections.

use crate::exports::ExportService;
use crate::storage::Storage;
use crate::wire::{self, RpcError};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use uuid::Uuid;

mod grants;

pub(crate) fn wrapup_message(at: &str) -> Result<Value, RpcError> {
    crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        at,
        at,
        "Knowledge checkpoint before closing this turn. Is there a verified, reusable result worth retaining? If so, search the workspace KB first for duplicates, then use a visible proposal tool only for a meaningful new item or revision. Do not save secrets, transient logs, unverified claims, or material the user asked not to retain. Suggest the shared KB only for general, de-identified knowledge; never bypass its write grant or human review. If nothing useful qualifies, do not write. Finish briefly without repeating the earlier answer. This is not additional authorization.",
    )
}
pub(crate) mod model_collections;
pub(crate) mod model_global;
mod quota;
pub use quota::KbStorageUsage;
pub(crate) mod model_new;
mod model_proposal;
pub(crate) use model_collections::ModelCollectionPatch;
mod model_read;
mod read_summary;
pub use read_summary::{
    KbGraphNode, KbRelationSummary, KbSearchRelations, KbTextSummary, KbThreeElementsSummary,
};
pub(crate) use read_summary::{READ_SUMMARY_BYTES, SEARCH_RELATION_LIMIT};
mod organization;
pub use organization::ORGANIZATION_CAPABILITIES;
pub(crate) use organization::{
    ORGANIZATION_KIND, ORGANIZATION_PLAN_KIND, OrganizationArgs, OrganizationListArgs,
    OrganizationPrepared, OrganizationRecord, OrganizationRef, organization_messages,
    organization_plan_operation, parse_organization_output,
};
mod merge_candidate_apply;
mod merge_candidate_edits;
pub use merge_candidate_apply::MERGE_CANDIDATE_APPLY_CAPABILITY;
pub(crate) use merge_candidate_apply::MergeCandidateApplyArgs;
pub use merge_candidate_edits::MERGE_CANDIDATE_EDITS_CAPABILITY;
pub(crate) use merge_candidate_edits::{MergeCandidateContentEdit, validate_content_edits};
mod merge_candidate_review;
pub use merge_candidate_review::{
    MERGE_CANDIDATE_REVIEW_CAPABILITY, MERGE_CANDIDATE_REVIEW_CONTENT_CAPABILITY,
};
pub(crate) use merge_candidate_review::{
    MergeCandidateReviewArgs, MergeCandidateReviewContentArgs,
};
mod merge_candidates;
pub use merge_candidates::{
    MERGE_CANDIDATE_ACTIVE_CAPABILITY, MERGE_CANDIDATE_CONTENT_CAPABILITY,
    MERGE_CANDIDATE_LIST_CAPABILITY, MERGE_CANDIDATE_PLAN_CAPABILITY,
    MERGE_CANDIDATE_PREVIEW_CAPABILITY,
};
pub(crate) use merge_candidates::{
    MergeCandidateContentArgs, MergeCandidateKind, MergeCandidateListArgs, MergeCandidatePlanArgs,
    MergeCandidatePreviewArgs, MergeCandidateRef, normalize_candidate_refs,
};
mod merge_collection;
pub use merge_collection::MERGE_COLLECTION_CAPABILITY;
pub(crate) use merge_collection::MergeCollectionArgs;
mod merge_groups;
pub(crate) use merge_groups::{MergeItemGroup, normalize_groups as normalize_merge_groups};
mod merge_mapping;
mod merge_source;
pub(crate) use grants::SourceGrantBinding;
pub use grants::{KbGrant, KbGrants};
mod merge_workspace;
pub(crate) use merge_mapping::MergeItemMapping;
use merge_mapping::normalize_explicit_mappings;
pub(crate) use merge_source::MergeSourceOptions;
pub use merge_workspace::{MERGE_SOURCE_ITEMS_CAPABILITY, MERGE_SOURCES_CAPABILITY};
mod relation_graph;
pub use relation_graph::GRAPH_CAPABILITY;
pub(crate) use relation_graph::{GRAPH_TYPES, RelationGraphArgs};
mod revision_detail;
pub use revision_detail::{REVISION_CONTENT_CAPABILITY, REVISION_GET_CAPABILITY};
pub(crate) use revision_detail::{RevisionContentArgs, RevisionFingerprint, RevisionGetArgs};
mod revision_query;
pub use revision_query::REVISION_QUERY_CAPABILITY;
pub(crate) use revision_query::RevisionQueryArgs;
mod relation_query;
pub use relation_query::RELATION_QUERY_CAPABILITY;
pub(crate) use relation_query::{RelationFilterDirection, RelationQueryArgs};

/// The SQLite schema required by the KB. It is applied in the v5 migration;
/// DATABASE_SCHEMA_VERSION is now 9 while the KB minimum remains 6 because v7/v8/v9
/// only add reminder-occurrence, item-proposal and merge control tables. Every
/// statement is idempotent, so KbService::new can safely apply it to an old store.
pub fn schema_sql() -> &'static str {
    r#"
CREATE TABLE IF NOT EXISTS kb_scopes (
    scope_id TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('workspace','global')),
    workspace_id TEXT REFERENCES workspaces(id),
    archived INTEGER NOT NULL DEFAULT 0 CHECK(archived IN (0,1)),
    created_at TEXT NOT NULL,
    CHECK((kind = 'workspace' AND workspace_id IS NOT NULL)
       OR (kind = 'global' AND workspace_id IS NULL))
);
CREATE UNIQUE INDEX IF NOT EXISTS kb_scopes_workspace ON kb_scopes(workspace_id)
    WHERE workspace_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS kb_scopes_global ON kb_scopes(kind)
    WHERE kind = 'global';

CREATE TABLE IF NOT EXISTS kb_categories (
    id TEXT PRIMARY KEY NOT NULL,
    scope_id TEXT NOT NULL REFERENCES kb_scopes(scope_id),
    parent_id TEXT REFERENCES kb_categories(id),
    name TEXT NOT NULL,
    name_key TEXT NOT NULL,
    depth INTEGER NOT NULL CHECK(depth BETWEEN 1 AND 3),
    revision INTEGER NOT NULL CHECK(revision >= 1),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CHECK(parent_id IS NULL OR parent_id <> id)
);
CREATE UNIQUE INDEX IF NOT EXISTS kb_categories_root_name
    ON kb_categories(scope_id, name_key) WHERE parent_id IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS kb_categories_child_name
    ON kb_categories(scope_id, parent_id, name_key) WHERE parent_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS kb_categories_scope
    ON kb_categories(scope_id, depth, name_key, id);

CREATE TABLE IF NOT EXISTS kb_tags (
    id TEXT PRIMARY KEY NOT NULL,
    scope_id TEXT NOT NULL REFERENCES kb_scopes(scope_id),
    name TEXT NOT NULL,
    name_key TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 1),
    created_at TEXT NOT NULL,
    UNIQUE(scope_id, name_key)
);

CREATE TABLE IF NOT EXISTS kb_items (
    id TEXT PRIMARY KEY NOT NULL,
    scope_id TEXT NOT NULL REFERENCES kb_scopes(scope_id),
    category_id TEXT NOT NULL REFERENCES kb_categories(id),
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    process TEXT NOT NULL,
    structure TEXT NOT NULL,
    relation_summary TEXT NOT NULL,
    confidence REAL NOT NULL CHECK(confidence >= 0.0 AND confidence <= 1.0),
    status TEXT NOT NULL CHECK(status IN ('draft','active')),
    revision INTEGER NOT NULL CHECK(revision >= 1),
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CHECK(status = 'draft' OR (length(trim(process)) > 0
        AND length(trim(structure)) > 0 AND length(trim(relation_summary)) > 0))
);
CREATE INDEX IF NOT EXISTS kb_items_scope_status
    ON kb_items(scope_id, status, updated_at DESC, id);
CREATE INDEX IF NOT EXISTS kb_items_category
    ON kb_items(scope_id, category_id, updated_at DESC, id);

CREATE TABLE IF NOT EXISTS kb_item_tags (
    item_id TEXT NOT NULL REFERENCES kb_items(id) ON DELETE CASCADE,
    tag_id TEXT NOT NULL REFERENCES kb_tags(id),
    PRIMARY KEY(item_id, tag_id)
);
CREATE INDEX IF NOT EXISTS kb_item_tags_tag ON kb_item_tags(tag_id, item_id);

CREATE TABLE IF NOT EXISTS kb_item_related_labels (
    item_id TEXT NOT NULL REFERENCES kb_items(id) ON DELETE CASCADE,
    label TEXT NOT NULL,
    label_key TEXT NOT NULL,
    PRIMARY KEY(item_id, label_key)
);

CREATE TABLE IF NOT EXISTS kb_evidence (
    id TEXT PRIMARY KEY NOT NULL,
    scope_id TEXT NOT NULL REFERENCES kb_scopes(scope_id),
    item_id TEXT NOT NULL REFERENCES kb_items(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK(kind IN ('file','url','session','tool_output','manual')),
    locator TEXT NOT NULL,
    excerpt TEXT NOT NULL,
    captured_at TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS kb_evidence_item
    ON kb_evidence(scope_id, item_id, created_at, id);

CREATE TABLE IF NOT EXISTS kb_relations (
    id TEXT PRIMARY KEY NOT NULL,
    scope_id TEXT NOT NULL REFERENCES kb_scopes(scope_id),
    from_item_id TEXT NOT NULL REFERENCES kb_items(id),
    to_item_id TEXT NOT NULL REFERENCES kb_items(id),
    relation_type TEXT NOT NULL CHECK(relation_type IN
        ('causal','composition','dependency','association','evolution')),
    direction TEXT NOT NULL CHECK(direction IN ('forward','reverse','bidirectional')),
    process_note TEXT NOT NULL,
    structure_note TEXT NOT NULL,
    confidence REAL NOT NULL CHECK(confidence >= 0.0 AND confidence <= 1.0),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    CHECK(from_item_id <> to_item_id)
);
CREATE UNIQUE INDEX IF NOT EXISTS kb_relations_identity
    ON kb_relations(scope_id, from_item_id, to_item_id, relation_type, direction);
CREATE INDEX IF NOT EXISTS kb_relations_from ON kb_relations(scope_id, from_item_id);
CREATE INDEX IF NOT EXISTS kb_relations_to ON kb_relations(scope_id, to_item_id);

CREATE TABLE IF NOT EXISTS kb_relation_evidence (
    relation_id TEXT NOT NULL REFERENCES kb_relations(id),
    evidence_id TEXT NOT NULL REFERENCES kb_evidence(id),
    PRIMARY KEY(relation_id, evidence_id)
);

CREATE TABLE IF NOT EXISTS kb_revisions (
    id TEXT PRIMARY KEY NOT NULL,
    scope_id TEXT NOT NULL REFERENCES kb_scopes(scope_id),
    item_id TEXT NOT NULL REFERENCES kb_items(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL CHECK(seq >= 1),
    change_summary TEXT NOT NULL,
    changed_json TEXT NOT NULL,
    confidence_before REAL NOT NULL CHECK(confidence_before >= 0.0 AND confidence_before <= 1.0),
    confidence_after REAL NOT NULL CHECK(confidence_after >= 0.0 AND confidence_after <= 1.0),
    actor TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(item_id, seq)
);
CREATE INDEX IF NOT EXISTS kb_revisions_item
    ON kb_revisions(scope_id, item_id, seq DESC);

CREATE TABLE IF NOT EXISTS kb_audits (
    id TEXT PRIMARY KEY NOT NULL,
    operation_id TEXT,
    scope_id TEXT NOT NULL,
    item_id TEXT,
    action TEXT NOT NULL,
    actor TEXT NOT NULL,
    result_json TEXT NOT NULL,
    digest TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS kb_audits_scope
    ON kb_audits(scope_id, created_at, id);

CREATE TABLE IF NOT EXISTS kb_ops (
    operation_id TEXT PRIMARY KEY NOT NULL,
    scope_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    digest TEXT NOT NULL,
    result_json TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS kb_change_proposals (
    id TEXT PRIMARY KEY NOT NULL,
    scope_id TEXT NOT NULL REFERENCES kb_scopes(scope_id),
    target_item_id TEXT NOT NULL,
    base_revision INTEGER CHECK(base_revision IS NULL OR base_revision >= 0),
    candidate_json TEXT NOT NULL,
    candidate_digest TEXT NOT NULL,
    reason TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN ('pending_review','approved','rejected')),
    revision INTEGER NOT NULL CHECK(revision >= 1),
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    reviewed_by TEXT,
    reviewed_at TEXT,
    review_note TEXT,
    applied_revision INTEGER CHECK(applied_revision IS NULL OR applied_revision >= 1),
    result_json TEXT,
    error_json TEXT,
    operation_id TEXT UNIQUE
);
CREATE UNIQUE INDEX IF NOT EXISTS kb_change_proposals_one_pending
    ON kb_change_proposals(scope_id, target_item_id) WHERE status='pending_review';
CREATE INDEX IF NOT EXISTS kb_change_proposals_scope_status
    ON kb_change_proposals(scope_id, status, created_at DESC, id);

CREATE VIRTUAL TABLE IF NOT EXISTS kb_fts USING fts5(
    item_id UNINDEXED,
    title,
    body,
    process,
    structure,
    relation_summary,
    tokenize = 'trigram'
);

CREATE TABLE IF NOT EXISTS kb_index_meta (
    k TEXT PRIMARY KEY NOT NULL,
    v TEXT NOT NULL
);
"#
}

/// Additive v9 control-plane tables for workspace -> global merge; create is
/// the default and update is an explicit conservative v1 mode.
/// They contain IDs, digests, keys and status only; source/target bodies, paths
/// and Grants are never persisted here.
pub fn merge_schema_sql() -> &'static str {
    r#"
CREATE TABLE IF NOT EXISTS kb_merge_jobs (
    id TEXT PRIMARY KEY NOT NULL,
    source_scope_id TEXT NOT NULL REFERENCES kb_scopes(scope_id),
    target_scope_id TEXT NOT NULL REFERENCES kb_scopes(scope_id),
    status TEXT NOT NULL CHECK(status IN
        ('planned','applying','completed','partial','cancelled','conflict','failed')),
    plan_digest TEXT NOT NULL CHECK(length(plan_digest)=64),
    source_digest TEXT NOT NULL CHECK(length(source_digest)=64),
    target_digest TEXT NOT NULL CHECK(length(target_digest)=64),
    selection_json TEXT NOT NULL,
    summary_json TEXT NOT NULL,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    confirmed_at TEXT,
    completed_at TEXT,
    cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK(cancel_requested IN (0,1)),
    error_json TEXT,
    revision INTEGER NOT NULL DEFAULT 1 CHECK(revision >= 1)
);
CREATE INDEX IF NOT EXISTS kb_merge_jobs_source
    ON kb_merge_jobs(source_scope_id, created_at DESC, id);

CREATE TABLE IF NOT EXISTS kb_merge_units (
    id TEXT PRIMARY KEY NOT NULL,
    job_id TEXT NOT NULL REFERENCES kb_merge_jobs(id),
    ordinal INTEGER NOT NULL CHECK(ordinal >= 0),
    kind TEXT NOT NULL CHECK(kind IN ('item','relation')),
    action TEXT NOT NULL CHECK(action IN ('create','update')),
    source_ref TEXT NOT NULL,
    source_digest TEXT NOT NULL CHECK(length(source_digest)=64),
    target_id TEXT NOT NULL,
    base_target_revision INTEGER CHECK(base_target_revision IS NULL OR base_target_revision >= 1),
    unit_digest TEXT NOT NULL CHECK(length(unit_digest)=64),
    status TEXT NOT NULL CHECK(status IN ('pending','applied','skipped','failed','conflict')),
    applied_revision INTEGER CHECK(applied_revision IS NULL OR applied_revision >= 1),
    error_code TEXT,
    applied_at TEXT,
    UNIQUE(job_id,kind,source_ref),
    UNIQUE(job_id,ordinal)
);
CREATE INDEX IF NOT EXISTS kb_merge_units_job
    ON kb_merge_units(job_id,status,ordinal);

CREATE TABLE IF NOT EXISTS kb_merge_mappings (
    job_id TEXT NOT NULL REFERENCES kb_merge_jobs(id),
    kind TEXT NOT NULL CHECK(kind IN ('category','tag','evidence','relation')),
    source_ref TEXT NOT NULL,
    source_key TEXT NOT NULL,
    target_id TEXT NOT NULL,
    target_key TEXT NOT NULL,
    digest TEXT NOT NULL CHECK(length(digest)=64),
    status TEXT NOT NULL CHECK(status IN ('pending','applied','skipped','conflict')),
    error_code TEXT,
    applied_at TEXT,
    PRIMARY KEY(job_id,kind,source_ref)
);
CREATE INDEX IF NOT EXISTS kb_merge_mappings_job
    ON kb_merge_mappings(job_id,kind,status);
"#
}

/// Internal KB/index schema version. Bumped when the FTS tokenizer or index
/// population changes; KbService::new then rebuilds the derived index.
pub const KB_INDEX_SCHEMA_VERSION: u32 = 1;
/// Database schema version expected by the Lead migration.
pub const REQUIRED_DATABASE_SCHEMA_VERSION: u32 = 6;
/// Independent, system.info-only capability for the paged direct-relation
/// query. It deliberately stays out of `CAPABILITIES` so the base KB feature
/// groups and `kb.observe.summary.capabilities` remain unchanged.
pub const RELATION_INCIDENTS_CAPABILITY: &str = "kb.relation.incidents";

/// Independent, system.info-only capability for the sanitized, paged audit
/// metadata read. It deliberately stays out of `CAPABILITIES` so the base KB
/// feature groups and `kb.observe.summary.capabilities` remain unchanged.
pub const AUDIT_LIST_CAPABILITY: &str = "kb.audit.list";

/// Independent, system.info-only capability for the narrow supported-action
/// audit detail read. It remains out of `CAPABILITIES` and the base 13.
pub const AUDIT_GET_CAPABILITY: &str = "kb.audit.get";

/// Independent, system.info-only capability for the exact actor filter on the
/// audit list. It does not imply list or detail access.
pub const AUDIT_ACTOR_FILTER_CAPABILITY: &str = "kb.audit.actor_filter";

/// Fixed legacy-digest coverage, in contract order. id, operation_id and
/// created_at are row metadata outside this claim.
pub(crate) const AUDIT_DIGEST_COVERAGE: [&str; 6] =
    ["action", "scope_id", "item_id", "actor", "result", "scope"];
/// System.info-only capability for the workspace KB archive/restore seam.
/// It is deliberately not part of CAPABILITIES, so the base KB group and
/// kb.observe.summary remain unchanged.
pub const SCOPE_ARCHIVE_CAPABILITY: &str = "kb.scope.archive";

/// Capability group names the Lead should advertise when this service is wired.
pub const CAPABILITIES: &[&str] = &[
    "kb.observe",
    "kb.categories",
    "kb.tags",
    "kb.items",
    "kb.evidence",
    "kb.relations",
    "kb.revisions",
    "kb.search",
    "kb.proposals",
    "kb.review",
    "kb.merge",
    "kb.merge.apply",
    "grant.manage",
];

pub const MAX_NAME_BYTES: usize = 256;
pub const MAX_TITLE_BYTES: usize = 1024;
pub const MAX_TEXT_BYTES: usize = 1024 * 1024;
pub const MAX_LOCATOR_BYTES: usize = 2048;
pub const MAX_LABEL_BYTES: usize = 128;
pub const MAX_LABELS: usize = 32;
pub const MAX_TAGS: usize = 32;
pub const MAX_QUERY_CHARS: usize = 512;
pub const MAX_SEARCH_TOKENS: usize = 16;
pub const MAX_PAGE_LIMIT: u64 = 100;
pub const MAX_OFFSET: u64 = 1_000_000;
pub const MAX_TRAVERSAL_DEPTH: u8 = 2;
pub const MAX_TRAVERSAL_NODES: usize = 64;
pub const MAX_TRAVERSAL_EDGES: usize = 200;
pub const MAX_MERGE_JOBS_PER_SOURCE: i64 = 32;
pub const MAX_MERGE_PLAN_ITEMS: usize = 512;
pub const MAX_MERGE_PLAN_UNITS: usize = 1_024;
pub const MAX_MERGE_PLAN_MAPPINGS: usize = 4_096;
pub const DEFAULT_CONFIDENCE: f64 = 0.5;
const GLOBAL_TARGET: &str = "global";

/// Bounds for the workspace-only, model-facing KB Core API. These are stricter
/// than the user-facing RPC limits and are applied here even when the caller is
/// another Core component.
pub(crate) const MODEL_QUERY_MAX_CHARS: usize = 256;
pub(crate) const MODEL_SEARCH_DEFAULT_LIMIT: u64 = 5;
pub(crate) const MODEL_SEARCH_MAX_LIMIT: u64 = 10;
pub(crate) const MODEL_SEARCH_MAX_OFFSET: u64 = 1_000;
pub(crate) const MODEL_SEARCH_TITLE_MAX_BYTES: usize = 256;
pub(crate) const MODEL_SEARCH_SNIPPET_MAX_CHARS: usize = 160;
pub(crate) const MODEL_ITEM_TEXT_MAX_BYTES: usize = 4 * 1024;
pub(crate) const MODEL_ITEM_EVIDENCE_MAX: usize = 4;
pub(crate) const MODEL_ITEM_EVIDENCE_LOCATOR_MAX_BYTES: usize = 512;
pub(crate) const MODEL_ITEM_EVIDENCE_EXCERPT_MAX_BYTES: usize = 1024;
pub(crate) const MODEL_ITEM_RELATIONS_MAX: usize = 8;
pub(crate) const MODEL_ITEM_RELATION_NOTE_MAX_BYTES: usize = 512;
pub(crate) const MODEL_ITEM_TAGS_MAX: usize = 16;
pub(crate) const MODEL_ITEM_LABELS_MAX: usize = 16;
pub(crate) const MODEL_ITEM_JSON_MAX_BYTES: usize = 32 * 1024;
pub(crate) const MODEL_PROPOSAL_TITLE_MAX_BYTES: usize = 512;
pub(crate) const MODEL_PROPOSAL_TEXT_MAX_BYTES: usize = 8 * 1024;

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// Strict, content-free internal error. The caller never sees SQL or paths.
pub(crate) fn internal() -> RpcError {
    RpcError::new(-32603, "internal error")
}

pub(crate) fn invalid(
    scope: KbScope,
    field: &'static str,
    code: &'static str,
    message: &'static str,
) -> RpcError {
    RpcError::invalid_params(message).with_data(json!({
        "section": "kb", "scope": scope.as_str(), "field": field, "code": code,
    }))
}

pub(crate) fn conflict(
    scope: KbScope,
    field: &'static str,
    code: &'static str,
    message: &'static str,
) -> RpcError {
    RpcError::new(wire::CONFLICT, message).with_data(json!({
        "section": "kb", "scope": scope.as_str(), "field": field, "code": code,
    }))
}

pub(crate) fn not_found(
    scope: KbScope,
    field: &'static str,
    code: &'static str,
    message: &'static str,
) -> RpcError {
    RpcError::new(wire::NOT_FOUND, message).with_data(json!({
        "section": "kb", "scope": scope.as_str(), "field": field, "code": code,
    }))
}

pub(crate) fn capacity(
    scope: KbScope,
    field: &'static str,
    code: &'static str,
    message: &'static str,
) -> RpcError {
    RpcError::new(wire::CAPACITY_FULL, message).with_data(json!({
        "section": "kb", "scope": scope.as_str(), "field": field, "code": code,
    }))
}

/// Category/tag names: trimmed, non-blank, bounded and free of control bytes.
pub(crate) fn normalize_name(
    value: &str,
    scope: KbScope,
    field: &'static str,
) -> Result<String, RpcError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(invalid(
            scope,
            field,
            "kb_name_required",
            "name must not be blank",
        ));
    }
    if value.len() > MAX_NAME_BYTES {
        return Err(invalid(
            scope,
            field,
            "kb_name_too_long",
            "name is too long",
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(invalid(
            scope,
            field,
            "kb_name_invalid",
            "name contains control characters",
        ));
    }
    Ok(value.to_owned())
}

/// Stable uniqueness key. Unicode lower-casing keeps Alpha and alpha equal.
pub(crate) fn name_key(value: &str) -> String {
    value.to_lowercase()
}

pub(crate) fn check_text(
    value: &str,
    max_bytes: usize,
    scope: KbScope,
    field: &'static str,
    code: &'static str,
) -> Result<(), RpcError> {
    if value.len() > max_bytes {
        return Err(invalid(
            scope,
            field,
            code,
            "text exceeds the supported size",
        ));
    }
    Ok(())
}

pub(crate) fn check_confidence(value: f64, scope: KbScope) -> Result<(), RpcError> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(invalid(
            scope,
            "confidence",
            "kb_confidence_invalid",
            "confidence must be within 0..=1",
        ));
    }
    Ok(())
}

pub(crate) fn check_active_elements(
    scope: KbScope,
    process: &str,
    structure: &str,
    relation_summary: &str,
) -> Result<(), RpcError> {
    for (field, value) in [
        ("process", process),
        ("structure", structure),
        ("relation_summary", relation_summary),
    ] {
        if value.trim().is_empty() {
            return Err(invalid(
                scope,
                field,
                "kb_three_elements_required",
                "active items require process, structure and relation descriptions",
            ));
        }
    }
    Ok(())
}

pub(crate) fn normalize_labels(labels: &[String], scope: KbScope) -> Result<Vec<String>, RpcError> {
    let mut seen = BTreeSet::new();
    let mut output = Vec::new();
    for label in labels {
        let label = label.trim();
        if label.is_empty() {
            continue;
        }
        if label.len() > MAX_LABEL_BYTES {
            return Err(invalid(
                scope,
                "related_labels",
                "kb_label_too_long",
                "related label is too long",
            ));
        }
        if label.chars().any(char::is_control) {
            return Err(invalid(
                scope,
                "related_labels",
                "kb_label_invalid",
                "related label contains control characters",
            ));
        }
        let key = name_key(label);
        if seen.insert(key) {
            output.push(label.to_owned());
        }
        if output.len() > MAX_LABELS {
            return Err(invalid(
                scope,
                "related_labels",
                "kb_labels_too_many",
                "too many related labels",
            ));
        }
    }
    Ok(output)
}

pub(crate) fn normalize_tag_ids(tags: &[Uuid], scope: KbScope) -> Result<Vec<Uuid>, RpcError> {
    let mut seen = BTreeSet::new();
    let mut output = Vec::new();
    for tag in tags {
        if tag.is_nil() {
            return Err(invalid(
                scope,
                "tags",
                "kb_tag_invalid",
                "tag id must be a non-nil UUID",
            ));
        }
        if seen.insert(*tag) {
            output.push(*tag);
        }
    }
    if output.len() > MAX_TAGS {
        return Err(invalid(scope, "tags", "kb_tags_too_many", "too many tags"));
    }
    Ok(output)
}

pub(crate) fn normalize_candidate(
    mut candidate: KbProposalCandidate,
    scope: KbScope,
    limits: &KbLimits,
) -> Result<KbProposalCandidate, RpcError> {
    if let Some(title) = candidate.title.take() {
        let title = title.trim();
        if title.is_empty() {
            return Err(invalid(
                scope,
                "title",
                "kb_title_required",
                "title must not be blank",
            ));
        }
        check_text(title, MAX_TITLE_BYTES, scope, "title", "kb_title_too_long")?;
        candidate.title = Some(title.to_owned());
    }
    for (field, value) in [
        ("body", candidate.body.as_deref()),
        ("process", candidate.process.as_deref()),
        ("structure", candidate.structure.as_deref()),
        ("relation_summary", candidate.relation_summary.as_deref()),
    ] {
        if let Some(value) = value {
            check_text(value, MAX_TEXT_BYTES, scope, field, "kb_text_too_long")?;
        }
    }
    if let Some(confidence) = candidate.confidence {
        check_confidence(confidence, scope)?;
    }
    if let Some(category_id) = candidate.category_id
        && category_id.is_nil()
    {
        return Err(invalid(
            scope,
            "category_id",
            "kb_category_invalid",
            "category id must be a non-nil UUID",
        ));
    }
    if let Some(tags) = candidate.tags.take() {
        candidate.tags = Some(normalize_tag_ids(&tags, scope)?);
    }
    if let Some(labels) = candidate.related_labels.take() {
        candidate.related_labels = Some(normalize_labels(&labels, scope)?);
    }
    if let Some(evidence_items) = candidate.evidence.as_mut() {
        let mut seen_ids = BTreeSet::new();
        for evidence in evidence_items.iter_mut() {
            if let Some(id) = evidence.id {
                if id.is_nil() {
                    return Err(invalid(
                        scope,
                        "evidence",
                        "kb_evidence_id_invalid",
                        "evidence id must be a non-nil UUID",
                    ));
                }
                if !seen_ids.insert(id) {
                    return Err(invalid(
                        scope,
                        "evidence",
                        "kb_evidence_id_duplicate",
                        "evidence ids must be unique",
                    ));
                }
            }
            evidence.locator = evidence.locator.trim().to_owned();
            if evidence.locator.is_empty() {
                return Err(invalid(
                    scope,
                    "locator",
                    "kb_locator_required",
                    "evidence locator must not be blank",
                ));
            }
            check_text(
                &evidence.locator,
                MAX_LOCATOR_BYTES,
                scope,
                "locator",
                "kb_locator_too_long",
            )?;
            let excerpt = evidence.excerpt.as_deref().unwrap_or("");
            check_text(
                excerpt,
                MAX_TEXT_BYTES,
                scope,
                "excerpt",
                "kb_excerpt_too_long",
            )?;
            if excerpt.len() > usize::try_from(limits.evidence_max_bytes).unwrap_or(usize::MAX) {
                return Err(capacity(
                    scope,
                    "excerpt",
                    "kb_evidence_too_large",
                    "evidence excerpt exceeds the configured limit",
                ));
            }
            if let Some(captured_at) = evidence.captured_at.as_deref()
                && chrono::DateTime::parse_from_rfc3339(captured_at).is_err()
            {
                return Err(invalid(
                    scope,
                    "captured_at",
                    "kb_timestamp_invalid",
                    "captured_at must be RFC 3339",
                ));
            }
        }
    }
    if let Some(relation_items) = candidate.relations.as_mut() {
        let mut seen_ids = BTreeSet::new();
        let mut identities = BTreeSet::new();
        for relation in relation_items.iter_mut() {
            if let Some(id) = relation.id {
                if id.is_nil() {
                    return Err(invalid(
                        scope,
                        "relations",
                        "kb_relation_id_invalid",
                        "relation id must be a non-nil UUID",
                    ));
                }
                if !seen_ids.insert(id) {
                    return Err(invalid(
                        scope,
                        "relations",
                        "kb_relation_id_duplicate",
                        "relation ids must be unique",
                    ));
                }
            }
            if relation.process_note.trim().is_empty() || relation.structure_note.trim().is_empty()
            {
                return Err(invalid(
                    scope,
                    "process_note",
                    "kb_relation_notes_required",
                    "relations require process and structure notes",
                ));
            }
            check_text(
                &relation.process_note,
                MAX_TEXT_BYTES,
                scope,
                "process_note",
                "kb_text_too_long",
            )?;
            check_text(
                &relation.structure_note,
                MAX_TEXT_BYTES,
                scope,
                "structure_note",
                "kb_text_too_long",
            )?;
            check_confidence(relation.confidence, scope)?;
            let mut evidence_ids = BTreeSet::new();
            for evidence_id in &relation.evidence_ids {
                if evidence_id.is_nil() {
                    return Err(invalid(
                        scope,
                        "evidence_ids",
                        "kb_evidence_invalid",
                        "evidence id must be a non-nil UUID",
                    ));
                }
                evidence_ids.insert(*evidence_id);
            }
            relation.evidence_ids = evidence_ids.into_iter().collect();
            let identity = (
                relation.to_item_id,
                relation.relation_type.as_str().to_owned(),
                relation.direction.as_str().to_owned(),
            );
            if !identities.insert(identity) {
                return Err(conflict(
                    scope,
                    "relations",
                    "kb_relation_exists",
                    "the same relation already exists in the candidate",
                ));
            }
        }
        relation_items.sort_by(|left, right| {
            (
                left.to_item_id,
                left.relation_type.as_str(),
                left.direction.as_str(),
            )
                .cmp(&(
                    right.to_item_id,
                    right.relation_type.as_str(),
                    right.direction.as_str(),
                ))
        });
    }
    match (
        candidate.relations.is_some(),
        candidate.relation_endpoint_revisions.as_mut(),
    ) {
        (true, None) => {
            return Err(invalid(
                scope,
                "relation_endpoint_revisions",
                "kb_relation_endpoint_revisions_required",
                "relations require endpoint revisions",
            ));
        }
        (false, Some(_)) => {
            return Err(invalid(
                scope,
                "relation_endpoint_revisions",
                "kb_relation_endpoint_revisions_unexpected",
                "endpoint revisions require relations",
            ));
        }
        (true, Some(entries)) => {
            let mut seen = BTreeSet::new();
            for entry in entries.iter() {
                if entry.item_id.is_nil() {
                    return Err(invalid(
                        scope,
                        "relation_endpoint_revisions",
                        "kb_relation_endpoint_id_invalid",
                        "relation endpoint id must be a non-nil UUID",
                    ));
                }
                if !seen.insert(entry.item_id) {
                    return Err(invalid(
                        scope,
                        "relation_endpoint_revisions",
                        "kb_relation_endpoint_duplicate",
                        "relation endpoint ids must be unique",
                    ));
                }
            }
            entries.sort_by_key(|entry| entry.item_id);
        }
        _ => {}
    }
    Ok(candidate)
}

pub(crate) fn normalize_proposal_reason(reason: &str, scope: KbScope) -> Result<String, RpcError> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(invalid(
            scope,
            "reason",
            "kb_proposal_reason_required",
            "proposal reason is required",
        ));
    }
    check_text(
        reason,
        MAX_PROPOSAL_REASON_BYTES,
        scope,
        "reason",
        "kb_proposal_reason_too_long",
    )?;
    if reason.contains('\0') {
        return Err(invalid(
            scope,
            "reason",
            "kb_proposal_reason_invalid",
            "proposal reason contains NUL",
        ));
    }
    Ok(reason.to_owned())
}

pub(crate) fn proposal_conflict(
    scope: KbScope,
    field: &'static str,
    code: &'static str,
    message: &'static str,
    current_revision: Option<u64>,
) -> RpcError {
    let mut data = json!({
        "section": "kb", "scope": scope.as_str(), "field": field, "code": code,
    });
    if let Some(current_revision) = current_revision {
        data["current_revision"] = json!(current_revision);
    }
    RpcError::new(wire::CONFLICT, message).with_data(data)
}

pub(crate) fn proposal_not_pending(scope: KbScope) -> RpcError {
    proposal_conflict(
        scope,
        "proposal_id",
        "kb_proposal_not_pending",
        "proposal is not pending review",
        None,
    )
}

pub(crate) fn proposal_base_mismatch(scope: KbScope, current_revision: u64) -> RpcError {
    proposal_conflict(
        scope,
        "base_revision",
        "kb_proposal_base_mismatch",
        "proposal base revision is stale",
        Some(current_revision),
    )
}

fn page_args(
    offset: u64,
    limit: u64,
    scope: KbScope,
    field: &'static str,
) -> Result<(usize, usize), RpcError> {
    if limit == 0 || limit > MAX_PAGE_LIMIT {
        return Err(invalid(
            scope,
            field,
            "kb_limit_invalid",
            "limit must be within 1..=100",
        ));
    }
    if offset > MAX_OFFSET {
        return Err(invalid(
            scope,
            field,
            "kb_offset_invalid",
            "offset is too large",
        ));
    }
    Ok((offset as usize, limit as usize))
}

fn audit_actor_invalid() -> RpcError {
    RpcError::invalid_params("actor is invalid").with_data(json!({
        "section": "kb",
        "field": "actor",
        "code": "kb_audit_actor_invalid",
        "message": "actor is invalid",
    }))
}

/// Actor semantics run only after same-scope Read authorization. Absent stays
/// None; explicit null, wrong types, empty and over-limit strings all use the
/// fixed error payload without echoing the supplied value.
fn audit_actor_filter(actor: Option<Option<Value>>) -> Result<Option<String>, RpcError> {
    match actor {
        None => Ok(None),
        Some(Some(Value::String(actor))) => {
            let scalars = actor.chars().count();
            if actor.is_empty() || scalars > 128 || actor.len() > 512 {
                return Err(audit_actor_invalid());
            }
            Ok(Some(actor))
        }
        Some(_) => Err(audit_actor_invalid()),
    }
}

/// Audit action filters are exact identifiers: non-empty, at most 128 UTF-8
/// bytes and limited to ASCII lowercase letters, digits, dot, underscore and
/// hyphen. A rejected value is never echoed back to the caller.
fn audit_action_filter(action: Option<String>, scope: KbScope) -> Result<Option<String>, RpcError> {
    let Some(action) = action else {
        return Ok(None);
    };
    let valid = !action.is_empty()
        && action.len() <= 128
        && action.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        });
    if !valid {
        return Err(invalid(
            scope,
            "action",
            "kb_audit_action_invalid",
            "action is invalid",
        ));
    }
    Ok(Some(action))
}

fn canonical_value(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut entries: Vec<_> = object.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            let mut map = serde_json::Map::new();
            for (key, value) in entries {
                map.insert(key.clone(), canonical_value(value));
            }
            Value::Object(map)
        }
        Value::Array(values) => Value::Array(values.iter().map(canonical_value).collect()),
        other => other.clone(),
    }
}

pub(crate) fn canonical_digest(value: &Value) -> Result<String, RpcError> {
    let bytes = serde_json::to_vec(&canonical_value(value)).map_err(|_| internal())?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn parse<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|_| {
        RpcError::invalid_params("invalid kb request parameters")
            .with_data(json!({"section": "kb", "code": "kb_invalid_params"}))
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KbScope {
    #[default]
    Workspace,
    Global,
}

impl KbScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::Global => "global",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KbGrantScope {
    Read,
    Write,
}

impl KbGrantScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KbItemStatus {
    #[default]
    Draft,
    Active,
}

impl KbItemStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Active => "active",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KbEvidenceKind {
    File,
    Url,
    Session,
    ToolOutput,
    Manual,
}

impl KbEvidenceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Url => "url",
            Self::Session => "session",
            Self::ToolOutput => "tool_output",
            Self::Manual => "manual",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KbRelationType {
    Causal,
    Composition,
    Dependency,
    Association,
    Evolution,
}

impl KbRelationType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Causal => "causal",
            Self::Composition => "composition",
            Self::Dependency => "dependency",
            Self::Association => "association",
            Self::Evolution => "evolution",
        }
    }

    /// Relation types that must stay acyclic. Association/evolution may close
    /// loops because they are descriptive, not ordering relations.
    pub fn is_acyclic(self) -> bool {
        matches!(self, Self::Causal | Self::Composition | Self::Dependency)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KbDirection {
    #[default]
    Forward,
    Reverse,
    Bidirectional,
}

impl KbDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Forward => "forward",
            Self::Reverse => "reverse",
            Self::Bidirectional => "bidirectional",
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct KbLimits {
    pub max_total_bytes: u64,
    pub max_item_bytes: u64,
    pub evidence_max_bytes: u64,
    pub revision_retention: usize,
}

impl Default for KbLimits {
    fn default() -> Self {
        Self {
            // This legacy content-only limit remains configurable, but its
            // default must not preempt either scope's storage quota.
            max_total_bytes: 500 * 1024 * 1024,
            max_item_bytes: 1024 * 1024,
            evidence_max_bytes: 64 * 1024,
            revision_retention: 50,
        }
    }
}

impl KbLimits {
    pub fn validate(&self) -> Result<(), RpcError> {
        if self.max_total_bytes == 0 || self.max_total_bytes > (1_u64 << 40) {
            return Err(invalid(
                KbScope::Workspace,
                "max_total_bytes",
                "kb_limits_invalid",
                "max_total_bytes is out of range",
            ));
        }
        if self.max_item_bytes == 0 || self.max_item_bytes > self.max_total_bytes {
            return Err(invalid(
                KbScope::Workspace,
                "max_item_bytes",
                "kb_limits_invalid",
                "max_item_bytes is out of range",
            ));
        }
        if self.evidence_max_bytes == 0 || self.evidence_max_bytes > self.max_item_bytes {
            return Err(invalid(
                KbScope::Workspace,
                "evidence_max_bytes",
                "kb_limits_invalid",
                "evidence_max_bytes is out of range",
            ));
        }
        if self.revision_retention == 0 || self.revision_retention > 1000 {
            return Err(invalid(
                KbScope::Workspace,
                "revision_retention",
                "kb_limits_invalid",
                "revision_retention is out of range",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbCategory {
    pub id: Uuid,
    pub parent_id: Option<Uuid>,
    pub name: String,
    pub depth: u8,
    pub revision: u64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbTag {
    pub id: Uuid,
    pub name: String,
    pub revision: u64,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbEvidence {
    pub id: Uuid,
    pub item_id: Uuid,
    pub kind: KbEvidenceKind,
    pub locator: String,
    pub excerpt: String,
    pub captured_at: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbRelation {
    pub id: Uuid,
    pub from_item_id: Uuid,
    pub to_item_id: Uuid,
    pub relation_type: KbRelationType,
    pub direction: KbDirection,
    pub process_note: String,
    pub structure_note: String,
    pub confidence: f64,
    pub evidence_ids: Vec<Uuid>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbRevision {
    pub id: Uuid,
    pub item_id: Uuid,
    pub seq: u64,
    pub change_summary: String,
    pub changed: Value,
    pub confidence_before: f64,
    pub confidence_after: f64,
    pub actor: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbItemSummary {
    pub id: Uuid,
    #[serde(default)]
    pub archived: bool,
    pub category_id: Uuid,
    pub title: String,
    pub status: KbItemStatus,
    pub confidence: f64,
    pub revision: u64,
    pub tags: Vec<String>,
    pub related_labels: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbItemDetail {
    #[serde(flatten)]
    pub summary: KbItemSummary,
    pub body: String,
    pub process: String,
    pub structure: String,
    pub relation_summary: String,
    pub evidence: Vec<KbEvidence>,
    pub relations: Vec<KbRelation>,
    pub revisions: Vec<KbRevision>,
    pub size_bytes: u64,
}

/// Raw, storage-bounded material for the model item projection. The storage
/// layer caps the vectors at the requested maximum plus one and reports exact
/// totals, so the service can build a 32 KiB projection without ever loading
/// revisions or unbounded evidence/relation sets.
#[derive(Clone, Debug)]
pub(crate) struct KbModelItem {
    pub id: Uuid,
    pub category_id: Uuid,
    pub title: String,
    pub body: String,
    pub process: String,
    pub structure: String,
    pub relation_summary: String,
    pub confidence: f64,
    pub revision: u64,
    pub created_at: String,
    pub updated_at: String,
    pub evidence: Vec<KbEvidence>,
    pub evidence_total: u64,
    pub relations: Vec<KbRelation>,
    pub relations_total: u64,
    pub relation_evidence_totals: std::collections::BTreeMap<Uuid, u64>,
    pub tags: Vec<String>,
    pub tags_total: u64,
    pub labels: Vec<String>,
    pub labels_total: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbCounts {
    pub categories: u64,
    pub tags: u64,
    pub items: u64,
    pub active_items: u64,
    pub draft_items: u64,
    pub evidence: u64,
    pub relations: u64,
    pub revisions: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbUsage {
    pub used_bytes: u64,
    pub limit_bytes: u64,
    pub percent: f64,
    pub warning: bool,
    pub full: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbSummary {
    pub counts: KbCounts,
    pub usage: KbUsage,
    #[serde(default)]
    pub archived: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbSearchHit {
    pub id: Uuid,
    #[serde(default)]
    pub archived: bool,
    pub revision: u64,
    pub three_elements: KbThreeElementsSummary,
    pub relations: KbSearchRelations,
    pub title: String,
    pub snippet: String,
    pub score: f64,
    pub category_id: Uuid,
    pub tags: Vec<String>,
    pub confidence: f64,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbSearchPage {
    pub total: u64,
    pub hits: Vec<KbSearchHit>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbRelationGraph {
    pub nodes: Vec<KbGraphNode>,
    pub edges: Vec<KbRelation>,
}

/// Sanitized audit metadata. The storage query selects only these six public
/// columns; result payloads and digests are never part of this projection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbAudit {
    pub id: Uuid,
    pub operation_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub action: String,
    pub actor: String,
    pub created_at: String,
}

/// One narrowly validated audit row. `result` is reconstructed only from
/// the supported action whitelist; `digest` is the legacy stored digest whose
/// coverage is the fixed six-field contract array.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KbAuditDetail {
    pub audit: KbAudit,
    pub result: Value,
    pub digest: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KbProposalStatus {
    PendingReview,
    Approved,
    Rejected,
}

impl KbProposalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PendingReview => "pending_review",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct KbProposalEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    pub kind: KbEvidenceKind,
    pub locator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct KbProposalRelation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    pub to_item_id: Uuid,
    pub relation_type: KbRelationType,
    #[serde(default)]
    pub direction: KbDirection,
    pub process_note: String,
    pub structure_note: String,
    #[serde(default = "default_confidence")]
    pub confidence: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_ids: Vec<Uuid>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct KbProposalEndpointRevision {
    pub item_id: Uuid,
    pub revision: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct KbProposalCandidate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structure: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<KbItemStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<Uuid>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related_labels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Vec<KbProposalEvidence>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relations: Option<Vec<KbProposalRelation>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation_endpoint_revisions: Option<Vec<KbProposalEndpointRevision>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct KbChangeProposal {
    pub scope: KbScope,
    #[serde(default)]
    pub archived: bool,
    pub id: Uuid,
    pub target_item_id: Uuid,
    pub base_revision: Option<u64>,
    pub candidate: KbProposalCandidate,
    pub candidate_digest: String,
    pub reason: String,
    pub status: KbProposalStatus,
    pub revision: u64,
    pub created_by: String,
    pub created_at: String,
    pub reviewed_by: Option<String>,
    pub reviewed_at: Option<String>,
    pub review_note: Option<String>,
    pub applied_revision: Option<u64>,
    pub result: Option<Value>,
    pub error: Option<Value>,
    pub operation_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProposalCreateArgs {
    #[serde(default)]
    scope: KbScope,
    #[serde(default)]
    target_item_id: Option<Uuid>,
    #[serde(default)]
    base_revision: Option<u64>,
    candidate: KbProposalCandidate,
    reason: String,
    #[serde(default, skip_serializing)]
    operation_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProposalListArgs {
    #[serde(default)]
    include_archived: bool,
    #[serde(default)]
    archived_only: bool,
    #[serde(default)]
    tag_ids: Vec<Uuid>,
    #[serde(default)]
    scope: KbScope,
    #[serde(default)]
    status: Option<KbProposalStatus>,
    #[serde(default = "default_offset")]
    offset: u64,
    #[serde(default = "default_limit")]
    limit: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProposalGetArgs {
    #[serde(default)]
    include_archived: bool,
    #[serde(default)]
    scope: KbScope,
    proposal_id: Uuid,
}

/// Archive is a human client operation; the runtime model tools do not expose it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveArgs {
    #[serde(default)]
    scope: KbScope,
    id: Uuid,
    expected_revision: u64,
}

/// None means both states; the default selects live rows only.
fn archive_filter(include_archived: bool, archived_only: bool) -> Option<bool> {
    if archived_only {
        Some(true)
    } else if include_archived {
        None
    } else {
        Some(false)
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProposalApproveArgs {
    #[serde(default)]
    scope: KbScope,
    proposal_id: Uuid,
    expected_revision: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProposalRejectArgs {
    #[serde(default)]
    scope: KbScope,
    proposal_id: Uuid,
    reason: String,
    expected_revision: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct MergeUpdateRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_item_ids: Option<Vec<Uuid>>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct MergeUpdateOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) source_item_ids: Option<Vec<Uuid>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) item_mappings: Option<Vec<MergeItemMapping>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) item_groups: Option<Vec<MergeItemGroup>>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MergePreviewArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_workspace_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "merge_source::default_source_policy")]
    allow_archived_source: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    item_mappings: Option<Vec<MergeItemMapping>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    item_groups: Option<Vec<MergeItemGroup>>,
    #[serde(default)]
    source_scope: KbScope,
    #[serde(default)]
    include: MergeInclude,
    #[serde(default)]
    item_ids: Option<Vec<Uuid>>,
    #[serde(default)]
    update: Option<MergeUpdateRequest>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MergeInclude {
    #[serde(default)]
    drafts: bool,
    #[serde(default)]
    proposals: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MergePlanArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_workspace_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "merge_source::default_source_policy")]
    allow_archived_source: bool,
    #[serde(default)]
    source_scope: KbScope,
    #[serde(default = "default_global_scope")]
    target_scope: KbScope,
    #[serde(default)]
    include: MergeInclude,
    #[serde(default)]
    item_ids: Option<Vec<Uuid>>,
    #[serde(default)]
    expected_source_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    item_mappings: Option<Vec<MergeItemMapping>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    item_groups: Option<Vec<MergeItemGroup>>,
    #[serde(default)]
    update: Option<MergeUpdateRequest>,
    #[serde(default, skip_serializing)]
    operation_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MergeApplyArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_workspace_id: Option<Uuid>,
    job_id: Uuid,
    plan_digest: String,
    #[serde(default)]
    confirm: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MergeListArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_workspace_id: Option<Uuid>,
    #[serde(default)]
    source_scope: KbScope,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MergeGetArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_workspace_id: Option<Uuid>,
    #[serde(default)]
    source_scope: KbScope,
    job_id: Uuid,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MergeCancelArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_workspace_id: Option<Uuid>,
    #[serde(default)]
    source_scope: KbScope,
    job_id: Uuid,
    expected_revision: u64,
}

fn default_global_scope() -> KbScope {
    KbScope::Global
}

fn grant_error_code(error: &RpcError) -> Option<&str> {
    let code = error
        .data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)?;
    matches!(
        code,
        "kb_grant_denied" | "kb_grant_required" | "kb_source_grant_denied"
    )
    .then_some(code)
}

pub(crate) fn merge_check_digest(value: &str, field: &'static str) -> Result<(), RpcError> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid(
            KbScope::Workspace,
            field,
            "kb_merge_digest_invalid",
            "merge digest must be 64 hexadecimal characters",
        ));
    }
    Ok(())
}

fn normalize_merge_update(
    update: Option<MergeUpdateRequest>,
    item_mappings: Option<Vec<MergeItemMapping>>,
    item_groups: Option<Vec<MergeItemGroup>>,
    scope: KbScope,
) -> Result<Option<MergeUpdateOptions>, RpcError> {
    if let Some(groups) = item_groups {
        if update.is_some() || item_mappings.is_some() {
            return Err(invalid(
                scope,
                "item_groups",
                "kb_merge_group_invalid",
                "item_groups, item_mappings and conservative update are mutually exclusive",
            ));
        }
        return Ok(Some(MergeUpdateOptions {
            source_item_ids: None,
            item_mappings: None,
            item_groups: Some(normalize_merge_groups(groups, scope)?),
        }));
    }
    if let Some(mappings) = item_mappings {
        if update.is_some() {
            return Err(invalid(
                scope,
                "item_mappings",
                "kb_merge_mapping_invalid",
                "item_mappings and conservative update are mutually exclusive",
            ));
        }
        return Ok(Some(MergeUpdateOptions {
            source_item_ids: None,
            item_mappings: Some(normalize_explicit_mappings(mappings, scope)?),
            item_groups: None,
        }));
    }
    let Some(mut update) = update else {
        return Ok(None);
    };
    if let Some(mut ids) = update.source_item_ids.take() {
        if ids.iter().any(|id| id.is_nil()) {
            return Err(invalid(
                scope,
                "update",
                "kb_merge_update_item_invalid",
                "update.source_item_ids must contain valid UUIDs",
            ));
        }
        ids = normalize_merge_item_ids(ids, scope)?;
        if ids.is_empty() {
            return Err(invalid(
                scope,
                "update",
                "kb_merge_update_empty",
                "update source_item_ids must not be empty",
            ));
        }
        update.source_item_ids = Some(ids);
    }
    Ok(Some(MergeUpdateOptions {
        source_item_ids: update.source_item_ids,
        item_mappings: None,
        item_groups: None,
    }))
}

pub(crate) fn normalize_merge_item_ids(
    mut ids: Vec<Uuid>,
    scope: KbScope,
) -> Result<Vec<Uuid>, RpcError> {
    ids.sort();
    ids.dedup();
    if ids.len() > MAX_MERGE_PLAN_ITEMS {
        return Err(invalid(
            scope,
            "item_ids",
            "kb_merge_quota",
            "merge selection exceeds the item limit",
        ));
    }
    Ok(ids)
}

pub const MAX_PROPOSAL_REASON_BYTES: usize = 4096;

#[derive(Clone, Debug)]
pub(crate) struct NewEvidence {
    pub kind: KbEvidenceKind,
    pub locator: String,
    pub excerpt: String,
    pub captured_at: String,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ScopeArgs {
    #[serde(default)]
    scope: KbScope,
}

/// Strict archive/restore request. Scope is required (there is no implicit
/// default) and workspace-only; confirm must be the literal boolean true.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ScopeArchiveArgs {
    scope: KbScope,
    confirm: bool,
    #[serde(default)]
    operation_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CategoryCreateArgs {
    #[serde(default)]
    scope: KbScope,
    #[serde(default)]
    parent_id: Option<Uuid>,
    name: String,
    #[serde(default, skip_serializing)]
    operation_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CategoryRenameArgs {
    #[serde(default)]
    scope: KbScope,
    id: Uuid,
    name: String,
    expected_revision: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CategoryMoveArgs {
    #[serde(default)]
    scope: KbScope,
    id: Uuid,
    #[serde(default)]
    parent_id: Option<Uuid>,
    expected_revision: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TagCreateArgs {
    #[serde(default)]
    scope: KbScope,
    name: String,
    #[serde(default, skip_serializing)]
    operation_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TagRenameArgs {
    #[serde(default)]
    scope: KbScope,
    id: Uuid,
    name: String,
    expected_revision: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TagDeleteArgs {
    #[serde(default)]
    scope: KbScope,
    id: Uuid,
    expected_revision: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ItemListArgs {
    #[serde(default)]
    include_archived: bool,
    #[serde(default)]
    archived_only: bool,
    #[serde(default)]
    scope: KbScope,
    #[serde(default)]
    category_id: Option<Uuid>,
    #[serde(default)]
    tag_ids: Vec<Uuid>,
    #[serde(default)]
    status: Option<KbItemStatus>,
    #[serde(default = "default_offset")]
    offset: u64,
    #[serde(default = "default_limit")]
    limit: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ItemGetArgs {
    #[serde(default)]
    include_archived: bool,
    #[serde(default)]
    scope: KbScope,
    id: Uuid,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ItemCreateArgs {
    #[serde(default)]
    pub(crate) scope: KbScope,
    pub(crate) category_id: Uuid,
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) process: String,
    #[serde(default)]
    pub(crate) structure: String,
    #[serde(default)]
    pub(crate) relation_summary: String,
    #[serde(default = "default_confidence")]
    pub(crate) confidence: f64,
    #[serde(default)]
    pub(crate) status: KbItemStatus,
    #[serde(default)]
    pub(crate) tags: Vec<Uuid>,
    #[serde(default)]
    pub(crate) related_labels: Vec<String>,
    #[serde(default, skip_serializing)]
    pub(crate) operation_id: Option<Uuid>,
}

impl ItemCreateArgs {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        scope: KbScope,
        category_id: Uuid,
        title: String,
        body: String,
        process: String,
        structure: String,
        relation_summary: String,
        confidence: f64,
        status: KbItemStatus,
        tags: Vec<Uuid>,
        related_labels: Vec<String>,
    ) -> Self {
        Self {
            scope,
            category_id,
            title,
            body,
            process,
            structure,
            relation_summary,
            confidence,
            status,
            tags,
            related_labels,
            operation_id: None,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ItemUpdateArgs {
    #[serde(default)]
    pub(crate) scope: KbScope,
    pub(crate) id: Uuid,
    pub(crate) expected_revision: u64,
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) body: Option<String>,
    #[serde(default)]
    pub(crate) process: Option<String>,
    #[serde(default)]
    pub(crate) structure: Option<String>,
    #[serde(default)]
    pub(crate) relation_summary: Option<String>,
    #[serde(default)]
    pub(crate) confidence: Option<f64>,
    #[serde(default)]
    pub(crate) status: Option<KbItemStatus>,
    #[serde(default)]
    pub(crate) category_id: Option<Uuid>,
    #[serde(default)]
    pub(crate) tags: Option<Vec<Uuid>>,
    #[serde(default)]
    pub(crate) related_labels: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ItemDeleteArgs {
    #[serde(default)]
    scope: KbScope,
    id: Uuid,
    expected_revision: u64,
    confirm: bool,
    #[serde(default, skip_serializing)]
    operation_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ItemImportArgs {
    #[serde(default)]
    scope: KbScope,
    category_id: Uuid,
    path: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    status: KbItemStatus,
    #[serde(default, skip_serializing)]
    operation_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EvidenceAddArgs {
    #[serde(default)]
    scope: KbScope,
    item_id: Uuid,
    kind: KbEvidenceKind,
    locator: String,
    #[serde(default)]
    excerpt: String,
    #[serde(default)]
    captured_at: Option<String>,
    #[serde(default)]
    confidence: Option<f64>,
    #[serde(default, skip_serializing)]
    operation_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EvidenceRemoveArgs {
    #[serde(default)]
    scope: KbScope,
    evidence_id: Uuid,
    #[serde(default)]
    expected_revision: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RelationCreateArgs {
    #[serde(default)]
    pub(crate) scope: KbScope,
    pub(crate) from_item_id: Uuid,
    pub(crate) to_item_id: Uuid,
    pub(crate) relation_type: KbRelationType,
    #[serde(default)]
    pub(crate) direction: KbDirection,
    pub(crate) process_note: String,
    pub(crate) structure_note: String,
    #[serde(default = "default_confidence")]
    pub(crate) confidence: f64,
    #[serde(default)]
    pub(crate) evidence_ids: Vec<Uuid>,
    #[serde(default, skip_serializing)]
    pub(crate) operation_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RelationListArgs {
    #[serde(default)]
    scope: KbScope,
    item_id: Uuid,
    #[serde(default = "default_traversal_depth")]
    depth: u8,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RelationIncidentsArgs {
    #[serde(default)]
    scope: KbScope,
    item_id: Uuid,
    #[serde(default = "default_offset")]
    offset: u64,
    #[serde(default = "default_incident_limit")]
    limit: u64,
}

fn deserialize_actor_presence<'de, D>(deserializer: D) -> Result<Option<Option<Value>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<Value>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AuditListArgs {
    #[serde(default)]
    scope: KbScope,
    #[serde(default)]
    item_id: Option<Uuid>,
    #[serde(default)]
    action: Option<String>,
    /// None = absent (old request); Some(None) = explicit null;
    /// Some(Some(value)) = any provided JSON value retained for post-Grant
    /// validation. The outer DTO never semantically rejects actor.
    #[serde(default, deserialize_with = "deserialize_actor_presence")]
    actor: Option<Option<Value>>,
    #[serde(default = "default_offset")]
    offset: u64,
    #[serde(default = "default_limit")]
    limit: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AuditGetArgs {
    #[serde(default)]
    scope: KbScope,
    id: Uuid,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RelationDeleteArgs {
    #[serde(default)]
    scope: KbScope,
    relation_id: Uuid,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RevisionListArgs {
    #[serde(default)]
    scope: KbScope,
    item_id: Uuid,
    #[serde(default = "default_offset")]
    offset: u64,
    #[serde(default = "default_limit")]
    limit: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    #[serde(default)]
    include_archived: bool,
    #[serde(default)]
    archived_only: bool,
    #[serde(default)]
    scope: KbScope,
    #[serde(default)]
    query: String,
    #[serde(default)]
    category_id: Option<Uuid>,
    #[serde(default)]
    tag_ids: Vec<Uuid>,
    #[serde(default = "default_offset")]
    offset: u64,
    #[serde(default = "default_limit")]
    limit: u64,
}

/// Model-facing parameters never carry a scope or subject. An explicit scope
/// (or any caller-supplied subject) is detected before deserialization and
/// rejected with kb_scope_denied; every other unknown field is strict.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelSearchArgs {
    #[serde(default)]
    query: String,
    #[serde(default)]
    category_id: Option<Uuid>,
    #[serde(default)]
    tag_ids: Vec<Uuid>,
    #[serde(default = "default_model_limit")]
    limit: u64,
    #[serde(default)]
    offset: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelItemGetArgs {
    #[serde(default)]
    id: Option<Uuid>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelProposalCandidate {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    process: Option<String>,
    #[serde(default)]
    structure: Option<String>,
    #[serde(default)]
    relation_summary: Option<String>,
    #[serde(default)]
    confidence: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelProposalCreateArgs {
    reason: String,
    target_item_id: Uuid,
    base_revision: u64,
    candidate: ModelProposalCandidate,
}

fn default_model_limit() -> u64 {
    MODEL_SEARCH_DEFAULT_LIMIT
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GrantGrantArgs {
    scopes: Vec<KbGrantScope>,
    #[serde(default)]
    target: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GrantRevokeArgs {
    grant_id: Uuid,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantListArgs {}

fn default_offset() -> u64 {
    0
}

fn default_limit() -> u64 {
    20
}

fn default_incident_limit() -> u64 {
    50
}

fn default_confidence() -> f64 {
    DEFAULT_CONFIDENCE
}

fn default_traversal_depth() -> u8 {
    1
}

/// The wired KB service. Lead installs it in Core and forwards kb.* and
/// grant.* methods here with the authenticated client subject.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KbExportOptionsArgs {
    scope: KbScope,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KbExportArgs {
    scope: KbScope,
    confirm: bool,
    #[serde(default)]
    operation_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KbExportOperationArgs {
    scope: KbScope,
    export_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KbExportReferenceArgs {
    sha256: String,
    bytes: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KbExportAssetArgs {
    scope: KbScope,
    export_id: Uuid,
    reference: KbExportReferenceArgs,
    #[serde(default)]
    offset: u64,
    #[serde(default)]
    limit: Option<usize>,
}

pub struct KbService {
    storage: Arc<Mutex<Storage>>,
    workspace_dir: PathBuf,
    limits: KbLimits,
    protected_roots: Vec<PathBuf>,
    grants: Arc<KbGrants>,
    host_global: Option<Box<KbService>>,
    #[cfg(target_os = "linux")]
    mixed: OnceLock<Box<KbService>>,
    exports: OnceLock<Arc<ExportService>>,
}

impl KbService {
    /// Builds the service, applies the (idempotent) schema, ensures both scope
    /// rows and refreshes the derived FTS index when its version changed.
    pub fn new(
        storage: Arc<Mutex<Storage>>,
        workspace_dir: impl Into<PathBuf>,
        limits: KbLimits,
        protected_roots: Vec<PathBuf>,
    ) -> Result<Self, RpcError> {
        Self::with_host_global(storage, workspace_dir.into(), limits, protected_roots, None)
    }

    pub(crate) fn with_host_global(
        storage: Arc<Mutex<Storage>>,
        workspace_dir: PathBuf,
        limits: KbLimits,
        protected_roots: Vec<PathBuf>,
        host_store: Option<Storage>,
    ) -> Result<Self, RpcError> {
        limits.validate()?;
        let workspace_dir = std::fs::canonicalize(workspace_dir).map_err(|_| {
            RpcError::invalid_params("workspace directory is unavailable")
                .with_data(json!({"section": "kb", "field": "workspace_dir", "code": "kb_workspace_unavailable"}))
        })?;
        let mut canonical_protected_roots = Vec::with_capacity(protected_roots.len());
        for root in protected_roots {
            let root = std::fs::canonicalize(root).map_err(|_| {
                RpcError::invalid_params("KB protected import root is unavailable").with_data(
                    json!({"section":"kb","field":"protected_roots","code":"kb_protected_root_unavailable"}),
                )
            })?;
            if !canonical_protected_roots.contains(&root) {
                canonical_protected_roots.push(root);
            }
        }
        {
            let mut store = storage.lock().map_err(|_| internal())?;
            store.kb_ensure_schema()?;
            let workspace = store.kb_ensure_scope(KbScope::Workspace)?;
            if let Some(host) = &host_store {
                store.host_global_scope_id = Some(host.kb_scope_id(KbScope::Global)?);
                #[cfg(target_os = "linux")]
                store.include_host_merge_accounting(host).map_err(|error| {
                    log::error!("cannot bind knowledge base quota accounting: {error}");
                    internal()
                })?;
                store.kb_prune_open_ledgers([workspace])?;
            } else {
                let global = store.kb_ensure_scope(KbScope::Global)?;
                store.kb_prune_open_ledgers([workspace, global])?;
                store.kb_refresh_index(KbScope::Global)?;
            }
            store.kb_refresh_index(KbScope::Workspace)?;
        }
        let mut service = Self {
            storage,
            workspace_dir,
            limits,
            protected_roots: canonical_protected_roots,
            grants: Arc::default(),
            host_global: None,
            #[cfg(target_os = "linux")]
            mixed: OnceLock::new(),
            exports: OnceLock::new(),
        };
        if let Some(host) = host_store {
            service.host_global = Some(Box::new(
                service.context(Arc::new(Mutex::new(host)), service.grants.clone()),
            ));
        }
        Ok(service)
    }

    fn context(&self, storage: Arc<Mutex<Storage>>, grants: Arc<KbGrants>) -> Self {
        Self {
            storage,
            workspace_dir: self.workspace_dir.clone(),
            limits: self.limits,
            protected_roots: self.protected_roots.clone(),
            grants,
            host_global: None,
            #[cfg(target_os = "linux")]
            mixed: OnceLock::new(),
            exports: OnceLock::new(),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn host_client(&self) -> Self {
        self.context(self.storage.clone(), Arc::default())
    }

    #[cfg(target_os = "linux")]
    fn merge_context<T>(
        &self,
        local: &Storage,
        host: &KbService,
        action: impl FnOnce(&KbService) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        // All callers hold this worker's workspace storage mutex, including while
        // opening the first view and while a reviewed plan is being applied.
        if self.mixed.get().is_none() {
            let view = host.store()?.merge_workspace_view(local).map_err(|error| {
                log::error!("cannot bind workbench KB merge source: {error}");
                internal()
            })?;
            let service = self.context(Arc::new(Mutex::new(view)), self.grants.clone());
            self.mixed.set(Box::new(service)).map_err(|_| internal())?;
        }
        action(self.mixed.get().ok_or_else(internal)?)
    }

    pub(crate) fn with_merge_service<T>(
        &self,
        action: impl FnOnce(&KbService) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        #[cfg(target_os = "linux")]
        if let Some(host) = &self.host_global {
            return self.merge_context(&*self.store()?, host, action);
        }
        action(self)
    }

    pub(crate) fn with_merge_storage<T>(
        &self,
        local: &mut Storage,
        action: impl FnOnce(&mut Storage) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        #[cfg(target_os = "linux")]
        if let Some(host) = &self.host_global {
            return self.merge_context(local, host, |view| action(&mut *view.store()?));
        }
        action(local)
    }

    fn with_global_store<T>(
        &self,
        local: &mut Storage,
        action: impl FnOnce(&mut Storage) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        match &self.host_global {
            Some(host) => action(&mut *host.store()?),
            None => action(local),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn handle_host(
        &self,
        method: &str,
        params: Value,
        client: &str,
    ) -> Result<Value, RpcError> {
        if matches!(method, "grant.grant" | "grant.list" | "grant.revoke") {
            return self.handle(method, params, client);
        }
        if params.get("scope").and_then(Value::as_str) != Some("global") {
            return Err(RpcError::invalid_params(
                "workbench knowledge base requires global scope",
            ));
        }
        let global_content = matches!(method, "kb.observe.summary" | "kb.search")
            || [
                "kb.category.",
                "kb.tag.",
                "kb.item.",
                "kb.audit.",
                "kb.proposal.",
                "kb.evidence.",
                "kb.relation.",
                "kb.revision.",
            ]
            .iter()
            .any(|prefix| method.starts_with(prefix));
        if !global_content || method == "kb.item.import" {
            return Err(RpcError::new(-32601, "method requires a workspace"));
        }
        self.handle(method, params, client)
    }

    pub fn limits(&self) -> KbLimits {
        self.limits
    }

    pub fn grants(&self) -> &KbGrants {
        &self.grants
    }

    /// Installs the process-wide temporary export service. Core may configure
    /// KB and exports in either order and converges through this one-shot slot.
    pub fn install_exports(&self, exports: Arc<ExportService>) -> Result<(), RpcError> {
        if let Some(host) = &self.host_global {
            exports.set_global_kb(host.storage.clone())?;
            host.install_exports(exports.clone())?;
        }
        self.exports
            .set(exports)
            .map_err(|_| RpcError::new(wire::CONFLICT, "kb export is already configured"))?;
        Ok(())
    }

    pub fn has_exports(&self) -> bool {
        self.exports.get().is_some()
    }

    fn exports(&self) -> Result<&Arc<ExportService>, RpcError> {
        self.exports
            .get()
            .ok_or_else(|| RpcError::new(wire::NOT_READY, "kb export service is unavailable"))
    }

    pub fn workspace_dir(&self) -> &Path {
        &self.workspace_dir
    }

    /// Default model tools remain confined to this workspace.
    pub(crate) fn model_search(&self, session: Uuid, params: Value) -> Result<Value, RpcError> {
        let _subject = model_subject(session);
        model_read::search(&*self.store()?, KbScope::Workspace, params)
    }

    pub(crate) fn model_item_get(&self, session: Uuid, params: Value) -> Result<Value, RpcError> {
        let _subject = model_subject(session);
        model_read::item(&*self.store()?, KbScope::Workspace, params)
    }

    /// The workspace entry point retains its original operation semantics.
    pub(crate) fn model_proposal_create(
        &self,
        session: Uuid,
        operation_id: Uuid,
        params: Value,
    ) -> Result<Value, RpcError> {
        let prepared = model_proposal::existing(KbScope::Workspace, session, operation_id, params)?;
        let mut store = self.store()?;
        store.require_workspace_active()?;
        model_proposal::save(
            &mut store,
            KbScope::Workspace,
            session,
            &self.limits,
            prepared,
        )
    }

    /// Main-only extension; the member entry above retains its scalar parser.
    pub(crate) fn model_main_proposal_create(
        &self,
        session: Uuid,
        operation_id: Uuid,
        params: Value,
    ) -> Result<Value, RpcError> {
        let prepared = model_proposal::existing_main(
            KbScope::Workspace,
            session,
            operation_id,
            params,
            &self.limits,
        )?;
        let mut store = self.store()?;
        store.require_workspace_active()?;
        model_proposal::save(
            &mut store,
            KbScope::Workspace,
            session,
            &self.limits,
            prepared,
        )
    }

    fn store(&self) -> Result<std::sync::MutexGuard<'_, Storage>, RpcError> {
        self.storage.lock().map_err(|_| internal())
    }

    fn authorize(
        &self,
        subject: &str,
        scope: KbScope,
        access: KbGrantScope,
    ) -> Result<(), RpcError> {
        if scope == KbScope::Workspace {
            if access == KbGrantScope::Write {
                self.store()?.require_workspace_active()?;
            }
            return Ok(());
        }
        let subject = subject.trim();
        if subject.is_empty() || !self.grants.allows(subject, access) {
            let code = if subject.is_empty() {
                "kb_grant_required"
            } else {
                "kb_grant_denied"
            };
            return Err(RpcError::new(
                wire::CONFLICT,
                "global knowledge base access requires a grant",
            )
            .with_data(json!({"section": "kb", "scope": "global", "code": code})));
        }
        Ok(())
    }

    fn with_write_authorization<T>(
        &self,
        subject: &str,
        scope: KbScope,
        work: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        if scope == KbScope::Workspace {
            self.store()?.require_workspace_active()?;
            return work();
        }
        self.grants
            .with_authorization(subject, KbGrantScope::Write, work)
    }

    /// The single entry point Lead calls from Core's business() dispatcher.
    /// subject is the authenticated client identity (for example the opaque
    /// client_ref); it is the grant subject and the audit actor.
    fn apply_merge_job(
        &self,
        subject: &str,
        args: &MergeApplyArgs,
        after_start: Option<&dyn Fn()>,
    ) -> Result<Value, RpcError> {
        if !args.confirm {
            return Err(invalid(
                KbScope::Workspace,
                "confirm",
                "kb_merge_confirm_required",
                "merge apply requires confirm=true",
            ));
        }
        merge_check_digest(&args.plan_digest, "plan_digest")?;
        let source = MergeSourceOptions {
            scope: KbScope::Workspace,
            source_workspace_id: args.source_workspace_id,
            allow_archived_source: false,
        };
        let mut response = self.with_merge_authorization(
            subject,
            args.source_workspace_id,
            Some(KbGrantScope::Write),
            || {
                self.store()?.kb_merge_apply_start(
                    source,
                    args.job_id,
                    &args.plan_digest,
                    &actor(subject),
                    &self.limits,
                )
            },
        )?;
        if let Some(hook) = after_start {
            hook();
        }
        loop {
            if response["job"]["status"].as_str() != Some("applying") {
                break;
            }
            match self.with_merge_authorization(
                subject,
                args.source_workspace_id,
                Some(KbGrantScope::Write),
                || {
                    self.store()?.kb_merge_apply_step(
                        source,
                        args.job_id,
                        &actor(subject),
                        &self.limits,
                    )
                },
            ) {
                Ok(next) => response = next,
                Err(error) => {
                    let Some(code) = grant_error_code(&error) else {
                        return Err(error);
                    };
                    if args.source_workspace_id.is_some() {
                        self.store()?.kb_merge_interrupt(
                            source,
                            args.job_id,
                            &actor(subject),
                            code,
                        )?;
                        return Err(RpcError::new(wire::CONFLICT,"merge stopped after authorization changed")
                            .with_data(json!({"section":"kb","scope":"workspace","code":code,
                                "phase":"step","job_id":args.job_id,"source_workspace_id":args.source_workspace_id})));
                    }
                    response = self.store()?.kb_merge_mark_partial(
                        KbScope::Workspace,
                        args.job_id,
                        &actor(subject),
                        code,
                    )?;
                    break;
                }
            }
        }
        Ok(response)
    }

    #[cfg(test)]
    pub(crate) fn kb_test_merge_apply_with_after_start_hook(
        &self,
        subject: &str,
        params: Value,
        hook: &dyn Fn(),
    ) -> Result<Value, RpcError> {
        let args: MergeApplyArgs = parse(params)?;
        self.apply_merge_job(subject, &args, Some(hook))
    }

    fn kb_export_options(&self, subject: &str, params: Value) -> Result<Value, RpcError> {
        let args: KbExportOptionsArgs = parse(params)?;
        self.authorize(subject, args.scope, KbGrantScope::Read)?;
        self.exports()?.kb_options(args.scope)
    }

    fn kb_export(&self, subject: &str, params: Value) -> Result<Value, RpcError> {
        let args: KbExportArgs = parse(params)?;
        self.authorize(subject, args.scope, KbGrantScope::Read)?;
        if !args.confirm {
            return Err(RpcError::invalid_params(
                "kb.export requires confirm:true to acknowledge sensitive raw content",
            )
            .with_data(
                json!({"section":"kb","field":"confirm","code":"kb_export_confirm_required"}),
            ));
        }
        if args.operation_id.is_some_and(|id| id.is_nil()) {
            return Err(invalid(
                args.scope,
                "operation_id",
                "kb_export_operation_invalid",
                "operation_id must be a non-nil UUID",
            ));
        }
        let operation = args.operation_id.unwrap_or_else(Uuid::new_v4);
        self.exports()?.export_kb(operation, args.scope, subject)
    }

    /// Workspace-only archive/restore. Global is rejected before any Grant
    /// lookup or storage access. The storage layer owns the IMMEDIATE
    /// transaction, operation replay, busy admission, audit and state write.
    fn scope_archive(
        &self,
        method: &'static str,
        params: Value,
        subject: &str,
        archived: bool,
    ) -> Result<Value, RpcError> {
        let args: ScopeArchiveArgs = parse(params)?;
        if args.scope != KbScope::Workspace {
            return Err(conflict(
                KbScope::Global,
                "scope",
                "kb_scope_denied",
                "archive is limited to workspace scope",
            ));
        }
        if !args.confirm {
            return Err(invalid(
                KbScope::Workspace,
                "confirm",
                "kb_confirm_required",
                "confirm=true is required",
            ));
        }
        self.authorize(subject, args.scope, KbGrantScope::Write)?;
        let operation = operation(method, &args.operation_id, &args)?;
        let actor = actor(subject);
        let mut store = self.store()?;
        if archived {
            store.kb_archive_scope(KbScope::Workspace, &actor, operation.as_ref())
        } else {
            store.kb_restore_scope(KbScope::Workspace, &actor, operation.as_ref())
        }
    }

    fn kb_export_status(&self, subject: &str, params: Value) -> Result<Value, RpcError> {
        let args: KbExportOperationArgs = parse(params)?;
        self.authorize(subject, args.scope, KbGrantScope::Read)?;
        if args.export_id.is_nil() {
            return Err(invalid(
                args.scope,
                "export_id",
                "kb_export_id_invalid",
                "export_id must be a non-nil UUID",
            ));
        }
        self.exports()?
            .kb_status(args.scope, subject, args.export_id)
    }

    fn kb_export_cancel(&self, subject: &str, params: Value) -> Result<Value, RpcError> {
        let args: KbExportOperationArgs = parse(params)?;
        self.authorize(subject, args.scope, KbGrantScope::Read)?;
        if args.export_id.is_nil() {
            return Err(invalid(
                args.scope,
                "export_id",
                "kb_export_id_invalid",
                "export_id must be a non-nil UUID",
            ));
        }
        self.exports()?
            .kb_cancel(args.scope, subject, args.export_id)
    }

    fn kb_export_asset(&self, subject: &str, params: Value) -> Result<Value, RpcError> {
        let args: KbExportAssetArgs = parse(params)?;
        self.authorize(subject, args.scope, KbGrantScope::Read)?;
        if args.export_id.is_nil() {
            return Err(invalid(
                args.scope,
                "export_id",
                "kb_export_id_invalid",
                "export_id must be a non-nil UUID",
            ));
        }
        let limit = args.limit.unwrap_or(65_536);
        if !(1..=65_536).contains(&limit) {
            return Err(invalid(
                args.scope,
                "limit",
                "kb_export_limit_invalid",
                "limit must be within 1..=65536",
            ));
        }
        let reference = crate::journal::AssetRef {
            sha256: args.reference.sha256,
            bytes: args.reference.bytes,
        };
        Storage::validate_asset_reference(&reference)?;
        self.exports()?.kb_read(
            args.scope,
            subject,
            args.export_id,
            reference,
            args.offset,
            limit,
        )
    }

    fn handle_shared_merge(
        &self,
        method: &str,
        params: Value,
        subject: &str,
    ) -> Result<Value, RpcError> {
        if !matches!(method, "kb.merge.get" | "kb.merge.list") {
            return self.with_merge_service(|view| view.handle_contents(method, params, subject));
        }
        let current =
            self.with_merge_service(|view| view.handle_contents(method, params.clone(), subject));
        if method == "kb.merge.get" {
            if current
                .as_ref()
                .err()
                .and_then(|error| error.data.as_ref())
                .and_then(|data| data["code"].as_str())
                != Some("kb_merge_not_found")
            {
                return current;
            }
            let mut old = self.handle_contents(method, params, subject)?;
            old["job"]["legacy_target_read_only"] = json!(true);
            return Ok(old);
        }
        let mut current = current?;
        let mut old = self.handle_contents(method, params, subject)?;
        let archived = old["jobs"].as_array_mut().ok_or_else(internal)?;
        if !archived.is_empty() {
            let jobs = current["jobs"].as_array_mut().ok_or_else(internal)?;
            for mut job in archived.drain(..) {
                job["legacy_target_read_only"] = json!(true);
                jobs.push(job);
            }
            jobs.sort_by(|a, b| {
                b["created_at"]
                    .as_str()
                    .cmp(&a["created_at"].as_str())
                    .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
            });
            current["total"] = json!(jobs.len());
        }
        Ok(current)
    }

    pub fn handle(&self, method: &str, params: Value, subject: &str) -> Result<Value, RpcError> {
        if self.host_global.is_some() && method.starts_with("kb.merge.") {
            return self.handle_shared_merge(method, params, subject);
        }
        if let Some(host) = &self.host_global
            && params.get("scope").and_then(Value::as_str) == Some("global")
            && method.starts_with("kb.")
        {
            return host.handle(method, params, subject);
        }
        self.handle_contents(method, params, subject)
    }

    fn handle_contents(
        &self,
        method: &str,
        params: Value,
        subject: &str,
    ) -> Result<Value, RpcError> {
        match method {
            "kb.scope.archive" => self.scope_archive("kb.scope.archive", params, subject, true),
            "kb.scope.restore" => self.scope_archive("kb.scope.restore", params, subject, false),
            "kb.export.options" => self.kb_export_options(subject, params),
            "kb.export" => self.kb_export(subject, params),
            "kb.export.status" => self.kb_export_status(subject, params),
            "kb.export.cancel" => self.kb_export_cancel(subject, params),
            "kb.export.asset" => self.kb_export_asset(subject, params),
            "kb.observe.summary" => {
                let args: ScopeArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Read)?;
                let store = self.store()?;
                let summary = store.kb_summary(args.scope, &self.limits)?;
                let storage = store.kb_storage_usage(args.scope)?;
                Ok(json!({
                    "scope": args.scope.as_str(),
                    "schema_version": REQUIRED_DATABASE_SCHEMA_VERSION,
                    "limits": self.limits,
                    "usage": summary.usage,
                    "storage": storage,
                    "counts": summary.counts,
                    "archived": summary.archived,
                    "warnings": warnings_for(&summary.usage),
                    "capabilities": CAPABILITIES,
                    "proposal_candidate_fields": ["evidence", "relations"],
                    "record_archive_v1": true,
                    "merge_update_modes": ["conservative_v1", "explicit_v1", "primary_groups_v1"],
                    "merge_source_modes": ["current_v1", "archived_v1", "cross_workspace_v1"],
                }))
            }
            "kb.category.list" => {
                let args: ScopeArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Read)?;
                let categories = self.store()?.kb_list_categories(args.scope)?;
                Ok(json!({"scope": args.scope.as_str(), "categories": categories}))
            }
            "kb.category.create" => {
                let args: CategoryCreateArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Write)?;
                let name = normalize_name(&args.name, args.scope, "name")?;
                let operation = operation("kb.category.create", &args.operation_id, &args)?;
                self.store()?.kb_create_category(
                    args.scope,
                    args.parent_id,
                    &name,
                    &actor(subject),
                    &self.limits,
                    operation.as_ref(),
                )
            }
            "kb.category.rename" => {
                let args: CategoryRenameArgs = parse(params)?;
                let name = normalize_name(&args.name, args.scope, "name")?;
                self.authorize(subject, args.scope, KbGrantScope::Write)?;
                self.store()?.kb_rename_category(
                    args.scope,
                    args.id,
                    &name,
                    args.expected_revision,
                    &actor(subject),
                    &self.limits,
                )
            }
            "kb.category.move" => {
                let args: CategoryMoveArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Write)?;
                self.store()?.kb_move_category(
                    args.scope,
                    args.id,
                    args.parent_id,
                    args.expected_revision,
                    &actor(subject),
                )
            }
            "kb.tag.list" => {
                let args: ScopeArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Read)?;
                let tags = self.store()?.kb_list_tags(args.scope)?;
                Ok(json!({"scope": args.scope.as_str(), "tags": tags}))
            }
            "kb.tag.create" => {
                let args: TagCreateArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Write)?;
                let name = normalize_name(&args.name, args.scope, "name")?;
                let operation = operation("kb.tag.create", &args.operation_id, &args)?;
                self.store()?.kb_create_tag(
                    args.scope,
                    &name,
                    &actor(subject),
                    &self.limits,
                    operation.as_ref(),
                )
            }
            "kb.tag.rename" => {
                let args: TagRenameArgs = parse(params)?;
                let name = normalize_name(&args.name, args.scope, "name")?;
                self.authorize(subject, args.scope, KbGrantScope::Write)?;
                self.store()?.kb_rename_tag(
                    args.scope,
                    args.id,
                    &name,
                    args.expected_revision,
                    &actor(subject),
                    &self.limits,
                )
            }
            "kb.tag.delete" => {
                let args: TagDeleteArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Write)?;
                self.store()?.kb_delete_tag(
                    args.scope,
                    args.id,
                    args.expected_revision,
                    &actor(subject),
                )
            }
            "kb.item.list" => {
                let args: ItemListArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Read)?;
                let (offset, limit) = page_args(args.offset, args.limit, args.scope, "pagination")?;
                let tags = normalize_tag_ids(&args.tag_ids, args.scope)?;
                let (items, total) = self.store()?.kb_list_items(
                    args.scope,
                    args.category_id,
                    &tags,
                    args.status,
                    archive_filter(args.include_archived, args.archived_only),
                    offset,
                    limit,
                )?;
                Ok(json!({
                    "scope": args.scope.as_str(), "total": total,
                    "offset": offset, "limit": limit, "items": items,
                }))
            }
            "kb.item.get" => {
                let args: ItemGetArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Read)?;
                let item = self
                    .store()?
                    .kb_get_item(args.scope, args.id, args.include_archived)?;
                Ok(json!({"scope": args.scope.as_str(), "item": item}))
            }
            "kb.item.archive" | "kb.proposal.archive" => {
                let args: ArchiveArgs = parse(params)?;
                self.with_write_authorization(subject, args.scope, || {
                    self.store()?.kb_archive_record(
                        args.scope,
                        args.id,
                        args.expected_revision,
                        method == "kb.proposal.archive",
                        &actor(subject),
                        self.limits.revision_retention,
                    )
                })
            }
            "kb.item.create" => {
                let args: ItemCreateArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Write)?;
                check_item_create(&args)?;
                let operation = operation("kb.item.create", &args.operation_id, &args)?;
                self.store()?.kb_create_item(
                    args.scope,
                    &args,
                    &actor(subject),
                    &self.limits,
                    operation.as_ref(),
                )
            }
            "kb.item.update" => {
                let args: ItemUpdateArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Write)?;
                if let Some(title) = &args.title {
                    let title = title.trim();
                    if title.is_empty() {
                        return Err(invalid(
                            args.scope,
                            "title",
                            "kb_title_required",
                            "title must not be blank",
                        ));
                    }
                    check_text(
                        title,
                        MAX_TITLE_BYTES,
                        args.scope,
                        "title",
                        "kb_title_too_long",
                    )?;
                }
                for (field, value) in [
                    ("body", &args.body),
                    ("process", &args.process),
                    ("structure", &args.structure),
                    ("relation_summary", &args.relation_summary),
                ] {
                    if let Some(value) = value {
                        check_text(value, MAX_TEXT_BYTES, args.scope, field, "kb_text_too_long")?;
                    }
                }
                if let Some(confidence) = args.confidence {
                    check_confidence(confidence, args.scope)?;
                }
                let tags = args
                    .tags
                    .as_deref()
                    .map(|tags| normalize_tag_ids(tags, args.scope))
                    .transpose()?;
                let labels = args
                    .related_labels
                    .as_deref()
                    .map(|labels| normalize_labels(labels, args.scope))
                    .transpose()?;
                self.store()?.kb_update_item(
                    args.scope,
                    &args,
                    tags.as_deref(),
                    labels.as_deref(),
                    &actor(subject),
                    &self.limits,
                )
            }
            "kb.item.delete" => {
                let args: ItemDeleteArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Write)?;
                if !args.confirm {
                    return Err(invalid(
                        args.scope,
                        "confirm",
                        "kb_delete_confirmation_required",
                        "item deletion requires confirm=true",
                    ));
                }
                let operation = operation("kb.item.delete", &args.operation_id, &args)?;
                self.store()?.kb_delete_item(
                    args.scope,
                    args.id,
                    args.expected_revision,
                    &actor(subject),
                    &self.limits,
                    operation.as_ref(),
                )
            }
            "kb.item.import" => {
                let args: ItemImportArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Write)?;
                if args.status != KbItemStatus::Draft {
                    return Err(invalid(
                        args.scope,
                        "status",
                        "kb_import_requires_draft",
                        "imports create drafts; submit three elements later",
                    ));
                }
                let (locator, body, excerpt_text, title) = self.load_import(&args)?;
                let operation = operation("kb.item.import", &args.operation_id, &args)?;
                self.store()?.kb_import_item(
                    args.scope,
                    args.category_id,
                    &title,
                    &body,
                    &locator,
                    &excerpt_text,
                    &now(),
                    &actor(subject),
                    &self.limits,
                    operation.as_ref(),
                )
            }
            "kb.evidence.add" => {
                let args: EvidenceAddArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Write)?;
                let locator = args.locator.trim();
                if locator.is_empty() {
                    return Err(invalid(
                        args.scope,
                        "locator",
                        "kb_locator_required",
                        "evidence locator must not be blank",
                    ));
                }
                check_text(
                    locator,
                    MAX_LOCATOR_BYTES,
                    args.scope,
                    "locator",
                    "kb_locator_too_long",
                )?;
                check_text(
                    &args.excerpt,
                    MAX_TEXT_BYTES,
                    args.scope,
                    "excerpt",
                    "kb_excerpt_too_long",
                )?;
                if let Some(confidence) = args.confidence {
                    check_confidence(confidence, args.scope)?;
                }
                let captured_at = match args.captured_at.as_deref() {
                    Some(value) => {
                        if chrono::DateTime::parse_from_rfc3339(value).is_err() {
                            return Err(invalid(
                                args.scope,
                                "captured_at",
                                "kb_timestamp_invalid",
                                "captured_at must be RFC 3339",
                            ));
                        }
                        value.to_owned()
                    }
                    None => now(),
                };
                let operation = operation("kb.evidence.add", &args.operation_id, &args)?;
                self.store()?.kb_add_evidence(
                    args.scope,
                    args.item_id,
                    NewEvidence {
                        kind: args.kind,
                        locator: locator.to_owned(),
                        excerpt: args.excerpt.clone(),
                        captured_at,
                    },
                    args.confidence,
                    &actor(subject),
                    &self.limits,
                    operation.as_ref(),
                )
            }
            "kb.evidence.remove" => {
                let args: EvidenceRemoveArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Write)?;
                self.store()?.kb_remove_evidence(
                    args.scope,
                    args.evidence_id,
                    args.expected_revision,
                    &actor(subject),
                    &self.limits,
                )
            }
            "kb.audit.list" => {
                let args: AuditListArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Read)?;
                // Actor semantics are deliberately after same-scope Read
                // authorization but before any storage access.
                let actor = audit_actor_filter(args.actor)?;
                let (offset, limit) = page_args(args.offset, args.limit, args.scope, "pagination")?;
                let action = audit_action_filter(args.action, args.scope)?;
                let (audits, total) = self.store()?.kb_list_audits(
                    args.scope,
                    args.item_id,
                    action.as_deref(),
                    actor.as_deref(),
                    offset,
                    limit,
                )?;
                Ok(json!({
                    "scope": args.scope.as_str(), "total": total,
                    "offset": offset, "limit": limit, "audits": audits,
                }))
            }
            "kb.audit.get" => {
                let args: AuditGetArgs = parse(params)?;
                if args.id.is_nil() {
                    return Err(invalid(
                        args.scope,
                        "id",
                        "kb_audit_id_invalid",
                        "audit id must be a non-nil UUID",
                    ));
                }
                self.authorize(subject, args.scope, KbGrantScope::Read)?;
                let detail = self.store()?.kb_get_audit(args.scope, args.id)?;
                Ok(json!({
                    "scope": args.scope.as_str(),
                    "audit": detail.audit,
                    "result": detail.result,
                    "digest": detail.digest,
                    "integrity": "verified",
                    "digest_coverage": AUDIT_DIGEST_COVERAGE,
                }))
            }
            "kb.relation.query" => {
                let args: RelationQueryArgs = parse(params)?;
                if args.scope == KbScope::Global {
                    // Keep the established Grant -> Store lock order. A page
                    // and revocation have one authority ordering, including
                    // time spent waiting for Store; snapshots grant nothing.
                    self.grants
                        .with_authorization(subject, KbGrantScope::Read, || {
                            self.store()?.kb_relation_query(args)
                        })
                } else {
                    self.store()?.kb_relation_query(args)
                }
            }
            "kb.relation.incidents" => {
                let args: RelationIncidentsArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Read)?;
                let (offset, limit) = page_args(args.offset, args.limit, args.scope, "pagination")?;
                let (relations, total) =
                    self.store()?
                        .kb_relation_incidents(args.scope, args.item_id, offset, limit)?;
                Ok(json!({
                    "scope": args.scope.as_str(), "item_id": args.item_id,
                    "total": total, "offset": offset, "limit": limit,
                    "relations": relations,
                }))
            }
            "kb.relation.graph" => {
                let args: RelationGraphArgs = parse(params)?;
                if args.scope == KbScope::Global {
                    self.grants
                        .with_authorization(subject, KbGrantScope::Read, || {
                            self.store()?.kb_filtered_relation_graph(args)
                        })
                } else {
                    self.store()?.kb_filtered_relation_graph(args)
                }
            }
            "kb.relation.list" => {
                let args: RelationListArgs = parse(params)?;
                let depth = args.depth.min(MAX_TRAVERSAL_DEPTH);
                let graph = if args.scope == KbScope::Global {
                    self.grants
                        .with_authorization(subject, KbGrantScope::Read, || {
                            self.store()?
                                .kb_relation_graph(args.scope, args.item_id, depth)
                        })?
                } else {
                    self.store()?
                        .kb_relation_graph(args.scope, args.item_id, depth)?
                };
                Ok(json!({
                    "scope": args.scope.as_str(), "item_id": args.item_id,
                    "depth": depth, "nodes": graph.nodes, "edges": graph.edges,
                }))
            }
            "kb.relation.create" => {
                let args: RelationCreateArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Write)?;
                if args.process_note.trim().is_empty() || args.structure_note.trim().is_empty() {
                    return Err(invalid(
                        args.scope,
                        "process_note",
                        "kb_relation_notes_required",
                        "relations require process and structure notes",
                    ));
                }
                check_text(
                    &args.process_note,
                    MAX_TEXT_BYTES,
                    args.scope,
                    "process_note",
                    "kb_text_too_long",
                )?;
                check_text(
                    &args.structure_note,
                    MAX_TEXT_BYTES,
                    args.scope,
                    "structure_note",
                    "kb_text_too_long",
                )?;
                check_confidence(args.confidence, args.scope)?;
                let operation = operation("kb.relation.create", &args.operation_id, &args)?;
                self.store()?.kb_create_relation(
                    args.scope,
                    &args,
                    &actor(subject),
                    &self.limits,
                    operation.as_ref(),
                )
            }
            "kb.relation.delete" => {
                let args: RelationDeleteArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Write)?;
                self.store()?.kb_delete_relation(
                    args.scope,
                    args.relation_id,
                    &actor(subject),
                    &self.limits,
                )
            }
            "kb.revision.get" => {
                let args: RevisionGetArgs = parse(params)?;
                if args.scope == KbScope::Global {
                    self.grants
                        .with_authorization(subject, KbGrantScope::Read, || {
                            self.store()?.kb_revision_get(args)
                        })
                } else {
                    self.store()?.kb_revision_get(args)
                }
            }
            "kb.revision.content" => {
                let args: RevisionContentArgs = parse(params)?;
                if args.scope == KbScope::Global {
                    self.grants
                        .with_authorization(subject, KbGrantScope::Read, || {
                            self.store()?.kb_revision_content(args)
                        })
                } else {
                    self.store()?.kb_revision_content(args)
                }
            }
            "kb.revision.query" => {
                let args: RevisionQueryArgs = parse(params)?;
                if args.scope == KbScope::Global {
                    self.grants
                        .with_authorization(subject, KbGrantScope::Read, || {
                            self.store()?
                                .kb_revision_query(args, self.limits.revision_retention)
                        })
                } else {
                    self.store()?
                        .kb_revision_query(args, self.limits.revision_retention)
                }
            }
            "kb.revision.list" => {
                let args: RevisionListArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Read)?;
                let (offset, limit) = page_args(args.offset, args.limit, args.scope, "pagination")?;
                let (revisions, total) =
                    self.store()?
                        .kb_list_revisions(args.scope, args.item_id, offset, limit)?;
                Ok(json!({
                    "scope": args.scope.as_str(), "item_id": args.item_id,
                    "total": total, "offset": offset, "limit": limit, "revisions": revisions,
                }))
            }
            "kb.search" => {
                let args: SearchArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Read)?;
                let (offset, limit) = page_args(args.offset, args.limit, args.scope, "pagination")?;
                let query = args.query.trim();
                if query.chars().count() > MAX_QUERY_CHARS {
                    return Err(invalid(
                        args.scope,
                        "query",
                        "kb_query_too_long",
                        "query is too long",
                    ));
                }
                if query.split_whitespace().count() > MAX_SEARCH_TOKENS {
                    return Err(invalid(
                        args.scope,
                        "query",
                        "kb_query_too_many_tokens",
                        "query has too many tokens",
                    ));
                }
                let tags = normalize_tag_ids(&args.tag_ids, args.scope)?;
                let page = self.store()?.kb_search(
                    args.scope,
                    query,
                    args.category_id,
                    &tags,
                    archive_filter(args.include_archived, args.archived_only),
                    offset,
                    limit,
                )?;
                Ok(json!({
                    "scope": args.scope.as_str(), "total": page.total,
                    "offset": offset, "limit": limit, "hits": page.hits,
                }))
            }

            "kb.proposal.create" => {
                let args: ProposalCreateArgs = parse(params)?;
                let operation = operation("kb.proposal.create", &args.operation_id, &args)?;
                let candidate = normalize_candidate(args.candidate, args.scope, &self.limits)?;
                let reason = normalize_proposal_reason(&args.reason, args.scope)?;
                let candidate_value = serde_json::to_value(&candidate).map_err(|_| internal())?;
                let candidate_digest = canonical_digest(&candidate_value)?;
                let scope = args.scope;
                let target_item_id = args.target_item_id;
                let base_revision = args.base_revision;
                self.with_write_authorization(subject, scope, || {
                    self.store()?.kb_create_proposal(
                        scope,
                        target_item_id,
                        base_revision,
                        &candidate_value,
                        &candidate_digest,
                        &reason,
                        &actor(subject),
                        &self.limits,
                        operation.as_ref(),
                    )
                })
            }
            "kb.proposal.list" => {
                let args: ProposalListArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Read)?;
                let (offset, limit) = page_args(args.offset, args.limit, args.scope, "pagination")?;
                let tags = normalize_tag_ids(&args.tag_ids, args.scope)?;
                let (proposals, total) = self.store()?.kb_list_proposals(
                    args.scope,
                    args.status,
                    &tags,
                    archive_filter(args.include_archived, args.archived_only),
                    offset,
                    limit,
                )?;
                Ok(json!({
                    "scope": args.scope.as_str(), "total": total,
                    "offset": offset, "limit": limit, "proposals": proposals,
                }))
            }
            "kb.proposal.get" => {
                let args: ProposalGetArgs = parse(params)?;
                self.authorize(subject, args.scope, KbGrantScope::Read)?;
                let proposal = self.store()?.kb_get_proposal(
                    args.scope,
                    args.proposal_id,
                    args.include_archived,
                )?;
                Ok(json!({"scope": args.scope.as_str(), "proposal": proposal}))
            }
            "kb.proposal.approve" => {
                let args: ProposalApproveArgs = parse(params)?;
                self.with_write_authorization(subject, args.scope, || {
                    self.store()?.kb_approve_proposal(
                        args.scope,
                        args.proposal_id,
                        args.expected_revision,
                        &actor(subject),
                        &self.limits,
                    )
                })
            }
            "kb.proposal.reject" => {
                let args: ProposalRejectArgs = parse(params)?;
                let reason = normalize_proposal_reason(&args.reason, args.scope)?;
                self.with_write_authorization(subject, args.scope, || {
                    self.store()?.kb_reject_proposal(
                        args.scope,
                        args.proposal_id,
                        args.expected_revision,
                        &reason,
                        &actor(subject),
                        &self.limits,
                    )
                })
            }
            "kb.merge.candidate.review" => {
                let args: MergeCandidateReviewArgs = parse(params)?;
                args.validate()?;
                self.with_merge_authorization(
                    subject,
                    args.source_workspace_id,
                    Some(KbGrantScope::Read),
                    || self.store()?.kb_merge_candidate_review(&args, &self.limits),
                )
            }
            "kb.merge.candidate.review.content" => {
                let args: MergeCandidateReviewContentArgs = parse(params)?;
                args.validate()?;
                self.with_merge_authorization(
                    subject,
                    args.review.source_workspace_id,
                    Some(KbGrantScope::Read),
                    || {
                        self.store()?
                            .kb_merge_candidate_review_content(&args, &self.limits)
                    },
                )
            }
            "kb.merge.candidate.apply" => {
                let mut args: MergeCandidateApplyArgs = parse(params)?;
                args.validate()?;
                args.target_reviews.sort_by_key(|row| row.target_item_id);
                let operation =
                    operation("kb.merge.candidate.apply", &Some(args.operation_id), &args)?;
                self.with_merge_authorizations(
                    subject,
                    args.source_workspace_id,
                    &[KbGrantScope::Read, KbGrantScope::Write],
                    || {
                        self.store()?.kb_merge_candidate_apply(
                            &args,
                            &actor(subject),
                            &self.limits,
                            operation.as_ref(),
                        )
                    },
                )
            }
            "kb.merge.candidate.plan" => {
                let mut args: MergeCandidatePlanArgs = parse(params)?;
                args.validate()?;
                args.candidates = normalize_candidate_refs(args.candidates)?;
                if let Some(edits) = &mut args.content_edits {
                    edits.sort_by_key(|edit| edit.source_item_id);
                }
                let update = normalize_merge_update(
                    None,
                    args.item_mappings.take(),
                    args.item_groups.take(),
                    KbScope::Workspace,
                )?;
                args.item_mappings = update
                    .as_ref()
                    .and_then(|value| value.item_mappings.clone());
                args.item_groups = update.as_ref().and_then(|value| value.item_groups.clone());
                let operation = operation("kb.merge.candidate.plan", &args.operation_id, &args)?;
                self.with_merge_authorization(
                    subject,
                    args.source_workspace_id,
                    Some(KbGrantScope::Read),
                    || {
                        self.store()?.kb_merge_candidate_plan(
                            &args,
                            update.clone(),
                            &actor(subject),
                            &self.limits,
                            operation.as_ref(),
                        )
                    },
                )
            }
            "kb.merge.candidate.list" => {
                let args: MergeCandidateListArgs = parse(params)?;
                self.with_merge_authorization(subject, args.source_workspace_id, None, || {
                    self.store()?.kb_merge_candidate_list(&args)
                })
            }
            "kb.merge.candidate.content" => {
                let args: MergeCandidateContentArgs = parse(params)?;
                args.validate()?;
                self.with_merge_authorization(subject, args.source_workspace_id, None, || {
                    self.store()?.kb_merge_candidate_content(&args)
                })
            }
            "kb.merge.candidate.preview" => {
                let mut args: MergeCandidatePreviewArgs = parse(params)?;
                args.candidates = normalize_candidate_refs(args.candidates)?;
                self.with_merge_authorization(subject, args.source_workspace_id, None, || {
                    self.store()?.kb_merge_candidate_preview(&args)
                })
            }
            "kb.merge.sources" => {
                let args: merge_workspace::SourceCatalogArgs = parse(params)?;
                self.store()?.kb_merge_sources(args.after, args.limit)
            }
            "kb.merge.source.items" => {
                let args: merge_workspace::SourceItemsArgs = parse(params)?;
                self.with_merge_authorization(subject, Some(args.source_workspace_id), None, || {
                    self.store()?.kb_merge_source_items(
                        args.source_workspace_id,
                        args.offset,
                        args.limit,
                    )
                })
            }
            "kb.merge.preview" => {
                let args: MergePreviewArgs = parse(params)?;
                if args.source_scope != KbScope::Workspace {
                    return Err(invalid(
                        KbScope::Workspace,
                        "source_scope",
                        "kb_merge_scope_unsupported",
                        "merge source must be a workspace",
                    ));
                }
                if args.include.drafts || args.include.proposals {
                    return Err(invalid(
                        KbScope::Workspace,
                        "include",
                        "kb_merge_scope_unsupported",
                        "merge copy is active-only and excludes proposals",
                    ));
                }
                let update = normalize_merge_update(
                    args.update,
                    args.item_mappings,
                    args.item_groups,
                    KbScope::Workspace,
                )?;
                let item_ids = match args.item_ids {
                    Some(ids) => {
                        let ids = normalize_merge_item_ids(ids, KbScope::Workspace)?;
                        if ids.is_empty() {
                            return Err(invalid(
                                KbScope::Workspace,
                                "item_ids",
                                "kb_merge_selection_empty",
                                "merge selection must not be empty",
                            ));
                        }
                        Some(ids)
                    }
                    None => None,
                };
                let preview = || {
                    self.store()?.kb_merge_preview(
                        MergeSourceOptions {
                            scope: KbScope::Workspace,
                            allow_archived_source: args.allow_archived_source,
                            source_workspace_id: args.source_workspace_id,
                        },
                        item_ids.as_deref(),
                        update.as_ref(),
                        &self.limits,
                    )
                };
                self.with_merge_authorization(
                    subject,
                    args.source_workspace_id,
                    update.as_ref().map(|_| KbGrantScope::Read),
                    preview,
                )
            }
            "kb.merge.plan" => {
                let mut args: MergePlanArgs = parse(params)?;
                if args.source_scope != KbScope::Workspace || args.target_scope != KbScope::Global {
                    return Err(invalid(
                        KbScope::Workspace,
                        "scope",
                        "kb_merge_scope_unsupported",
                        "merge is limited to a workspace source and global target",
                    ));
                }
                if args.include.drafts || args.include.proposals {
                    return Err(invalid(
                        KbScope::Workspace,
                        "include",
                        "kb_merge_scope_unsupported",
                        "merge copy is active-only and excludes proposals",
                    ));
                }
                let update = normalize_merge_update(
                    args.update.take(),
                    args.item_mappings.take(),
                    args.item_groups.take(),
                    KbScope::Workspace,
                )?;
                args.item_groups = update
                    .as_ref()
                    .and_then(|update| update.item_groups.clone());
                args.item_mappings = update
                    .as_ref()
                    .and_then(|update| update.item_mappings.clone());
                args.update =
                    update
                        .as_ref()
                        .filter(|update| !update.is_explicit())
                        .map(|update| MergeUpdateRequest {
                            source_item_ids: update.source_item_ids.clone(),
                        });
                if let Some(expected) = args.expected_source_digest.as_deref() {
                    merge_check_digest(expected, "expected_source_digest")?;
                }
                let item_ids = match args.item_ids.take() {
                    Some(ids) => {
                        let ids = normalize_merge_item_ids(ids, KbScope::Workspace)?;
                        if ids.is_empty() {
                            return Err(invalid(
                                KbScope::Workspace,
                                "item_ids",
                                "kb_merge_selection_empty",
                                "merge selection must not be empty",
                            ));
                        }
                        args.item_ids = Some(ids.clone());
                        Some(ids)
                    }
                    None => None,
                };
                let operation = operation("kb.merge.plan", &args.operation_id, &args)?;
                let target_scope = args.target_scope;
                let source_scope = MergeSourceOptions {
                    scope: args.source_scope,
                    allow_archived_source: args.allow_archived_source,
                    source_workspace_id: args.source_workspace_id,
                };
                let expected = args.expected_source_digest.take();
                self.with_merge_authorization(
                    subject,
                    args.source_workspace_id,
                    Some(KbGrantScope::Read),
                    || {
                        self.store()?.kb_merge_plan(
                            source_scope,
                            target_scope,
                            item_ids,
                            expected,
                            update.clone(),
                            &actor(subject),
                            &self.limits,
                            operation.as_ref(),
                        )
                    },
                )
            }
            "kb.merge.apply" => {
                let args: MergeApplyArgs = parse(params)?;
                self.apply_merge_job(subject, &args, None)
            }
            "kb.merge.list" => {
                let args: MergeListArgs = parse(params)?;
                if args.source_scope != KbScope::Workspace {
                    return Err(invalid(
                        KbScope::Workspace,
                        "source_scope",
                        "kb_merge_scope_unsupported",
                        "merge jobs are scoped to the selected workspace",
                    ));
                }
                self.with_merge_authorization(
                    subject,
                    args.source_workspace_id,
                    Some(KbGrantScope::Read),
                    || {
                        self.store()?.kb_merge_list(MergeSourceOptions {
                            scope: args.source_scope,
                            source_workspace_id: args.source_workspace_id,
                            allow_archived_source: false,
                        })
                    },
                )
            }
            "kb.merge.collection.query" => {
                let args: MergeCollectionArgs = parse(params)?;
                args.validate()?;
                self.with_merge_authorization(
                    subject,
                    args.source_workspace_id,
                    Some(KbGrantScope::Read),
                    || self.store()?.kb_merge_collection_query(&args),
                )
            }
            "kb.merge.get" => {
                let args: MergeGetArgs = parse(params)?;
                if args.source_scope != KbScope::Workspace {
                    return Err(invalid(
                        KbScope::Workspace,
                        "source_scope",
                        "kb_merge_scope_unsupported",
                        "merge jobs are scoped to the selected workspace",
                    ));
                }
                self.with_merge_authorization(
                    subject,
                    args.source_workspace_id,
                    Some(KbGrantScope::Read),
                    || {
                        self.store()?.kb_merge_get(
                            MergeSourceOptions {
                                scope: args.source_scope,
                                source_workspace_id: args.source_workspace_id,
                                allow_archived_source: false,
                            },
                            args.job_id,
                        )
                    },
                )
            }
            "kb.merge.cancel" => {
                let args: MergeCancelArgs = parse(params)?;
                if args.source_scope != KbScope::Workspace {
                    return Err(invalid(
                        KbScope::Workspace,
                        "source_scope",
                        "kb_merge_scope_unsupported",
                        "merge jobs are scoped to the selected workspace",
                    ));
                }
                self.with_merge_authorization(
                    subject,
                    args.source_workspace_id,
                    Some(KbGrantScope::Write),
                    || {
                        self.store()?.kb_merge_cancel(
                            MergeSourceOptions {
                                scope: args.source_scope,
                                source_workspace_id: args.source_workspace_id,
                                allow_archived_source: false,
                            },
                            args.job_id,
                            args.expected_revision,
                            &actor(subject),
                        )
                    },
                )
            }
            "grant.list" => {
                if !params.is_object() {
                    return Err(
                        RpcError::invalid_params("grant.list requires an empty object")
                            .with_data(json!({"section":"kb","code":"kb_invalid_params"})),
                    );
                }
                let _: GrantListArgs = parse(params)?;
                self.grants.snapshot(subject)
            }
            "grant.grant" => {
                let args: GrantGrantArgs = parse(params)?;
                let subject = subject.trim();
                if subject.is_empty() {
                    return Err(invalid(
                        KbScope::Global,
                        "subject",
                        "kb_grant_subject_required",
                        "grant subject is required",
                    ));
                }
                if let Some(target) = args.target.as_deref()
                    && target != GLOBAL_TARGET
                {
                    return Err(invalid(
                        KbScope::Global,
                        "target",
                        "kb_grant_target_invalid",
                        "only the global scope can be granted",
                    ));
                }
                if args.scopes.is_empty() {
                    return Err(invalid(
                        KbScope::Global,
                        "scopes",
                        "kb_grant_scopes_required",
                        "at least one grant scope is required",
                    ));
                }
                let scopes: BTreeSet<_> = args.scopes.iter().copied().collect();
                let mut grants = Vec::new();
                for scope in scopes {
                    grants.push(self.grants.grant(subject, scope, subject)?);
                }
                Ok(json!({"grants": grants}))
            }
            "grant.revoke" => {
                let args: GrantRevokeArgs = parse(params)?;
                if let Some(grant) = self.grants.revoke_source(subject, args.grant_id)? {
                    return Ok(json!({"revoked":true,"grant":grant}));
                }
                let grant = self.grants.revoke(subject, args.grant_id)?;
                Ok(json!({"revoked": true, "grant": grant}))
            }
            _ => Err(RpcError::new(-32601, "unknown kb method")),
        }
    }

    fn load_import(
        &self,
        args: &ItemImportArgs,
    ) -> Result<(String, String, String, String), RpcError> {
        let scope = args.scope;
        let raw = args.path.trim();
        if raw.is_empty() {
            return Err(invalid(
                scope,
                "path",
                "kb_import_path_required",
                "import path is required",
            ));
        }
        let candidate = Path::new(raw);
        if candidate.is_absolute() || raw.contains('\\') || raw.contains('\0') {
            return Err(invalid(
                scope,
                "path",
                "kb_import_path_invalid",
                "import path must be a relative workspace path",
            ));
        }
        if candidate
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(invalid(
                scope,
                "path",
                "kb_import_path_invalid",
                "import path must be a relative workspace path",
            ));
        }
        let joined = self.workspace_dir.join(candidate);
        let metadata = std::fs::symlink_metadata(&joined).map_err(|_| {
            not_found(
                scope,
                "path",
                "kb_import_path_not_found",
                "import file was not found",
            )
        })?;
        if metadata.file_type().is_symlink() {
            return Err(invalid(
                scope,
                "path",
                "kb_import_symlink",
                "symbolic links cannot be imported",
            ));
        }
        if !metadata.is_file() {
            return Err(invalid(
                scope,
                "path",
                "kb_import_not_file",
                "import path must name a regular file",
            ));
        }
        let canonical = std::fs::canonicalize(&joined).map_err(|_| {
            not_found(
                scope,
                "path",
                "kb_import_path_not_found",
                "import file was not found",
            )
        })?;
        if !canonical.starts_with(&self.workspace_dir) {
            return Err(invalid(
                scope,
                "path",
                "kb_import_path_escape",
                "import path escapes the workspace",
            ));
        }
        if self
            .protected_roots
            .iter()
            .any(|root| canonical == *root || canonical.starts_with(root))
        {
            return Err(invalid(
                scope,
                "path",
                "kb_import_protected",
                "application data and configuration cannot be imported",
            ));
        }
        let extension = candidate
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !TEXT_EXTENSIONS.contains(&extension.as_str()) {
            return Err(invalid(
                scope,
                "path",
                "kb_import_unsupported_type",
                "only UTF-8 text files can be imported",
            ));
        }
        if metadata.len() > self.limits.max_item_bytes {
            return Err(capacity(
                scope,
                "path",
                "kb_item_too_large",
                "import exceeds the item size limit",
            ));
        }
        let file = std::fs::File::open(&canonical).map_err(|_| {
            not_found(
                scope,
                "path",
                "kb_import_path_not_found",
                "import file was not found",
            )
        })?;
        let opened_metadata = file.metadata().map_err(|_| {
            not_found(
                scope,
                "path",
                "kb_import_path_not_found",
                "import file was not found",
            )
        })?;
        if !opened_metadata.is_file() {
            return Err(invalid(
                scope,
                "path",
                "kb_import_not_file",
                "import path must name a regular file",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if opened_metadata.dev() != metadata.dev() || opened_metadata.ino() != metadata.ino() {
                return Err(invalid(
                    scope,
                    "path",
                    "kb_import_identity_changed",
                    "import file changed while it was being opened",
                ));
            }
        }
        let mut bytes = Vec::new();
        file.take(self.limits.max_item_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|_| {
                not_found(
                    scope,
                    "path",
                    "kb_import_path_not_found",
                    "import file was not found",
                )
            })?;
        if bytes.len() as u64 > self.limits.max_item_bytes {
            return Err(capacity(
                scope,
                "path",
                "kb_item_too_large",
                "import exceeds the item size limit",
            ));
        }
        let body = String::from_utf8(bytes).map_err(|_| {
            invalid(
                scope,
                "path",
                "kb_import_not_utf8",
                "import file must be valid UTF-8",
            )
        })?;
        let locator = candidate
            .components()
            .filter_map(|component| match component {
                Component::Normal(value) => Some(value.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/");
        check_text(
            &locator,
            MAX_LOCATOR_BYTES,
            scope,
            "path",
            "kb_locator_too_long",
        )?;
        let excerpt_text = excerpt(
            &body,
            usize::try_from(self.limits.evidence_max_bytes).unwrap_or(usize::MAX),
        );
        let title = match args.title.as_deref() {
            Some(value) => {
                let value = value.trim();
                if value.is_empty() {
                    return Err(invalid(
                        scope,
                        "title",
                        "kb_title_required",
                        "title must not be blank",
                    ));
                }
                check_text(value, MAX_TITLE_BYTES, scope, "title", "kb_title_too_long")?;
                value.to_owned()
            }
            None => {
                let stem = candidate
                    .file_stem()
                    .and_then(|value| value.to_str())
                    .unwrap_or("Imported item");
                let stem = stem.trim();
                if stem.is_empty() {
                    "Imported item".to_owned()
                } else if stem.len() > MAX_TITLE_BYTES {
                    excerpt(stem, MAX_TITLE_BYTES)
                } else {
                    stem.to_owned()
                }
            }
        };
        Ok((locator, body, excerpt_text, title))
    }
}

const TEXT_EXTENSIONS: &[&str] = &[
    "txt", "md", "markdown", "rst", "json", "jsonl", "csv", "tsv", "log", "toml", "yaml", "yml",
    "ini", "cfg", "conf", "rs", "py", "js", "mjs", "cjs", "ts", "css", "html", "htm", "sql", "sh",
];

fn excerpt(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

fn model_subject(session: Uuid) -> String {
    format!("model:session:{session}")
}

fn model_scope_denied() -> RpcError {
    RpcError::new(
        wire::CONFLICT,
        "model knowledge base access is workspace-only",
    )
    .with_data(json!({
        "section": "kb", "scope": "workspace", "field": "scope", "code": "kb_scope_denied",
    }))
}

/// The model API derives both the scope and the subject from the authenticated
/// Runtime call. Any caller-supplied scope/subject is refused before parsing so
/// a global or another workspace can never be addressed through this path.
fn reject_model_overrides(params: &Value) -> Result<(), RpcError> {
    if let Value::Object(object) = params
        && (object.contains_key("scope") || object.contains_key("subject"))
    {
        return Err(model_scope_denied());
    }
    Ok(())
}

fn add_omitted(omitted: &mut serde_json::Map<String, Value>, key: &str, count: u64) {
    if count == 0 {
        return;
    }
    let existing = omitted.get(key).and_then(Value::as_u64).unwrap_or_default();
    omitted.insert(key.to_owned(), json!(existing.saturating_add(count)));
}

fn truncate_utf8_bytes(value: &str, max_bytes: usize) -> (String, usize) {
    if value.len() <= max_bytes {
        return (value.to_owned(), 0);
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    (value[..end].to_owned(), value.len() - end)
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn bounded_model_text(
    value: &str,
    max_bytes: usize,
    key: &'static str,
    omitted: &mut serde_json::Map<String, Value>,
) -> String {
    let (text, omitted_bytes) = truncate_utf8_bytes(value, max_bytes);
    add_omitted(omitted, key, omitted_bytes as u64);
    text
}

fn model_item_value(
    item: &KbModelItem,
    text_cap: usize,
    evidence_cap: usize,
    relation_cap: usize,
    tag_cap: usize,
    label_cap: usize,
) -> (Value, bool, Value) {
    let mut omitted = serde_json::Map::new();
    let body = bounded_model_text(&item.body, text_cap, "body_bytes", &mut omitted);
    let process = bounded_model_text(&item.process, text_cap, "process_bytes", &mut omitted);
    let structure = bounded_model_text(&item.structure, text_cap, "structure_bytes", &mut omitted);
    let relation_summary = bounded_model_text(
        &item.relation_summary,
        text_cap,
        "relation_summary_bytes",
        &mut omitted,
    );

    let mut evidence = Vec::new();
    for row in item.evidence.iter().take(evidence_cap) {
        let locator = bounded_model_text(
            &row.locator,
            MODEL_ITEM_EVIDENCE_LOCATOR_MAX_BYTES,
            "locator_bytes",
            &mut omitted,
        );
        let excerpt = bounded_model_text(
            &row.excerpt,
            MODEL_ITEM_EVIDENCE_EXCERPT_MAX_BYTES,
            "excerpt_bytes",
            &mut omitted,
        );
        evidence.push(json!({
            "id": row.id,
            "kind": row.kind.as_str(),
            "locator": locator,
            "excerpt": excerpt,
            "captured_at": row.captured_at,
        }));
    }
    add_omitted(
        &mut omitted,
        "evidence",
        item.evidence_total.saturating_sub(evidence.len() as u64),
    );

    let mut relations = Vec::new();
    for row in item.relations.iter().take(relation_cap) {
        let links_omitted = item
            .relation_evidence_totals
            .get(&row.id)
            .copied()
            .unwrap_or_default()
            .saturating_sub(row.evidence_ids.len() as u64);
        add_omitted(&mut omitted, "relation_evidence_ids", links_omitted);
        let process_note = bounded_model_text(
            &row.process_note,
            MODEL_ITEM_RELATION_NOTE_MAX_BYTES,
            "relation_note_bytes",
            &mut omitted,
        );
        let structure_note = bounded_model_text(
            &row.structure_note,
            MODEL_ITEM_RELATION_NOTE_MAX_BYTES,
            "relation_note_bytes",
            &mut omitted,
        );
        relations.push(json!({
            "id": row.id,
            "from_item_id": row.from_item_id,
            "to_item_id": row.to_item_id,
            "relation_type": row.relation_type.as_str(),
            "direction": row.direction.as_str(),
            "process_note": process_note,
            "structure_note": structure_note,
            "confidence": row.confidence,
            "evidence_ids": row.evidence_ids,
            "evidence_ids_omitted": links_omitted,
        }));
    }
    add_omitted(
        &mut omitted,
        "relations",
        item.relations_total.saturating_sub(relations.len() as u64),
    );

    let tags = item.tags.iter().take(tag_cap).cloned().collect::<Vec<_>>();
    add_omitted(
        &mut omitted,
        "tags",
        item.tags_total.saturating_sub(tags.len() as u64),
    );
    let labels = item
        .labels
        .iter()
        .take(label_cap)
        .cloned()
        .collect::<Vec<_>>();
    add_omitted(
        &mut omitted,
        "labels",
        item.labels_total.saturating_sub(labels.len() as u64),
    );

    let truncated = !omitted.is_empty();
    let value = json!({
        "id": item.id,
        "category_id": item.category_id,
        "title": item.title,
        "confidence": item.confidence,
        "revision": item.revision,
        "created_at": item.created_at,
        "updated_at": item.updated_at,
        "body": body,
        "process": process,
        "structure": structure,
        "relation_summary": relation_summary,
        "evidence": evidence,
        "relations": relations,
        "tags": tags,
        "labels": labels,
    });
    (value, truncated, Value::Object(omitted))
}

/// Builds the model item response and deterministically shrinks optional
/// sections until the serialized response fits the hard 32 KiB ceiling.
fn model_item_projection(item: KbModelItem) -> Result<Value, RpcError> {
    let mut text_cap = MODEL_ITEM_TEXT_MAX_BYTES;
    let mut evidence_cap = MODEL_ITEM_EVIDENCE_MAX;
    let mut relation_cap = MODEL_ITEM_RELATIONS_MAX;
    let mut tag_cap = MODEL_ITEM_TAGS_MAX;
    let mut label_cap = MODEL_ITEM_LABELS_MAX;
    loop {
        let (value, truncated, omitted) = model_item_value(
            &item,
            text_cap,
            evidence_cap,
            relation_cap,
            tag_cap,
            label_cap,
        );
        let response = json!({
            "item": value,
            "truncated": truncated,
            "omitted": omitted,
        });
        let size = serde_json::to_vec(&response).map_err(|_| internal())?.len();
        if size <= MODEL_ITEM_JSON_MAX_BYTES {
            return Ok(response);
        }
        if label_cap > 0 {
            label_cap -= 1;
        } else if tag_cap > 0 {
            tag_cap -= 1;
        } else if relation_cap > 0 {
            relation_cap -= 1;
        } else if evidence_cap > 0 {
            evidence_cap -= 1;
        } else if text_cap > 0 {
            text_cap /= 2;
        } else {
            return Err(internal());
        }
    }
}

fn model_proposal_candidate(
    scope: KbScope,
    candidate: ModelProposalCandidate,
) -> Result<KbProposalCandidate, RpcError> {
    let mut output = KbProposalCandidate::default();
    if let Some(title) = candidate.title {
        let title = title.trim();
        if title.is_empty() {
            return Err(invalid(
                scope,
                "title",
                "kb_title_required",
                "title must not be blank",
            ));
        }
        check_text(
            title,
            MODEL_PROPOSAL_TITLE_MAX_BYTES,
            scope,
            "title",
            "kb_title_too_long",
        )?;
        output.title = Some(title.to_owned());
    }
    if let Some(body) = candidate.body {
        check_text(
            &body,
            MODEL_PROPOSAL_TEXT_MAX_BYTES,
            scope,
            "body",
            "kb_text_too_long",
        )?;
        output.body = Some(body);
    }
    if let Some(process) = candidate.process {
        check_text(
            &process,
            MODEL_PROPOSAL_TEXT_MAX_BYTES,
            scope,
            "process",
            "kb_text_too_long",
        )?;
        output.process = Some(process);
    }
    if let Some(structure) = candidate.structure {
        check_text(
            &structure,
            MODEL_PROPOSAL_TEXT_MAX_BYTES,
            scope,
            "structure",
            "kb_text_too_long",
        )?;
        output.structure = Some(structure);
    }
    if let Some(relation_summary) = candidate.relation_summary {
        check_text(
            &relation_summary,
            MODEL_PROPOSAL_TEXT_MAX_BYTES,
            scope,
            "relation_summary",
            "kb_text_too_long",
        )?;
        output.relation_summary = Some(relation_summary);
    }
    if let Some(confidence) = candidate.confidence {
        check_confidence(confidence, scope)?;
    }
    output.confidence = candidate.confidence;
    if output.title.is_none()
        && output.body.is_none()
        && output.process.is_none()
        && output.structure.is_none()
        && output.relation_summary.is_none()
        && output.confidence.is_none()
    {
        return Err(invalid(
            scope,
            "candidate",
            "kb_proposal_candidate_empty",
            "proposal candidate must contain at least one field",
        ));
    }
    Ok(output)
}

fn model_proposal_operation(
    operation_id: Uuid,
    target_item_id: Uuid,
    base_revision: u64,
    candidate: &KbProposalCandidate,
    reason: &str,
) -> Result<KbOperation, RpcError> {
    if operation_id.is_nil() {
        return Err(
            RpcError::invalid_params("operation_id must be a non-nil UUID").with_data(
                json!({"section": "kb", "field": "operation_id", "code": "kb_operation_invalid"}),
            ),
        );
    }
    let semantics = json!({
        "method": "kb.proposal.create",
        "args": {
            "target_item_id": target_item_id,
            "base_revision": base_revision,
            "candidate": candidate,
            "reason": reason,
        },
    });
    Ok(KbOperation {
        id: operation_id,
        kind: "kb.proposal.create",
        digest: canonical_digest(&semantics)?,
    })
}

fn warnings_for(usage: &KbUsage) -> Vec<&'static str> {
    if usage.full {
        vec!["capacity_full"]
    } else if usage.warning {
        vec!["capacity_warning_90"]
    } else {
        Vec::new()
    }
}

fn actor(subject: &str) -> String {
    let subject = subject.trim();
    if subject.is_empty() {
        "operator".to_owned()
    } else {
        subject.chars().take(128).collect()
    }
}

/// Everything the storage layer needs to make a create/import/delete retry
/// return the original response instead of writing twice.
pub(crate) struct KbOperation {
    pub id: Uuid,
    pub kind: &'static str,
    pub digest: String,
}

fn operation<T: Serialize>(
    method: &'static str,
    operation_id: &Option<Uuid>,
    args: &T,
) -> Result<Option<KbOperation>, RpcError> {
    match operation_id {
        Some(id) if id.is_nil() => Err(RpcError::invalid_params(
            "operation_id must be a non-nil UUID",
        )
        .with_data(
            json!({"section": "kb", "field": "operation_id", "code": "kb_operation_invalid"}),
        )),
        Some(id) => {
            let args = serde_json::to_value(args).map_err(|_| internal())?;
            let mut semantics = serde_json::Map::new();
            semantics.insert("method".to_owned(), Value::String(method.to_owned()));
            semantics.insert("args".to_owned(), args);
            Ok(Some(KbOperation {
                id: *id,
                kind: method,
                digest: canonical_digest(&Value::Object(semantics))?,
            }))
        }
        None => Ok(None),
    }
}

fn check_item_create(args: &ItemCreateArgs) -> Result<(), RpcError> {
    let title = args.title.trim();
    if title.is_empty() {
        return Err(invalid(
            args.scope,
            "title",
            "kb_title_required",
            "title must not be blank",
        ));
    }
    check_text(
        title,
        MAX_TITLE_BYTES,
        args.scope,
        "title",
        "kb_title_too_long",
    )?;
    check_text(
        &args.body,
        MAX_TEXT_BYTES,
        args.scope,
        "body",
        "kb_text_too_long",
    )?;
    for (field, value) in [
        ("process", &args.process),
        ("structure", &args.structure),
        ("relation_summary", &args.relation_summary),
    ] {
        check_text(value, MAX_TEXT_BYTES, args.scope, field, "kb_text_too_long")?;
    }
    check_confidence(args.confidence, args.scope)?;
    if args.status == KbItemStatus::Active {
        check_active_elements(
            args.scope,
            &args.process,
            &args.structure,
            &args.relation_summary,
        )?;
    }
    normalize_tag_ids(&args.tags, args.scope)?;
    normalize_labels(&args.related_labels, args.scope)?;
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/kb.rs"]
mod tests;
