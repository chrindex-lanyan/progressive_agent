use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct MergeSourcePolicy {
    version: u8,
    allow_archived_source: bool,
    workspace_id: Uuid,
    scope_id: Uuid,
    workspace_revision: u64,
    workspace_lifecycle: String,
    kb_archived: bool,
}

fn policy_error() -> RpcError {
    conflict(
        KbScope::Workspace,
        "source_policy",
        "kb_merge_source_policy_invalid",
        "saved merge source policy is invalid",
    )
}

fn saved_policy(job: &MergeJobRow) -> KbResult<Option<MergeSourcePolicy>> {
    let selection: Value = serde_json::from_str(&job.selection_json).map_err(storage_error)?;
    let Some(value) = selection.get("source_policy") else {
        return Ok(None);
    };
    let policy: MergeSourcePolicy =
        serde_json::from_value(value.clone()).map_err(|_| policy_error())?;
    if !matches!(policy.version, 1 | 2)
        || (policy.version == 1 && !policy.allow_archived_source)
        || policy.workspace_id.is_nil()
        || policy.scope_id.is_nil()
        || policy.scope_id != job.source_scope_id
        || policy.workspace_revision == 0
        || policy.workspace_revision > i64::MAX as u64
        || !matches!(policy.workspace_lifecycle.as_str(), "active" | "archived")
    {
        return Err(policy_error());
    }
    Ok(Some(policy))
}

pub(super) fn merge_allows_archived_source(job: &MergeJobRow) -> KbResult<bool> {
    Ok(saved_policy(job)?.is_some_and(|policy| policy.allow_archived_source))
}

pub(super) fn merge_bind_source_policy(
    conn: &Connection,
    snapshot: &mut MergeSourceSnapshot,
    allow_archived_source: bool,
    foreign: bool,
) -> KbResult<()> {
    if !allow_archived_source && !foreign {
        return Ok(());
    }
    let (archived, lifecycle, revision): (bool, String, u64) = conn
        .query_row(
            "SELECT k.archived,w.lifecycle,w.revision FROM kb_scopes k
         JOIN workspaces w ON w.id=k.workspace_id
         WHERE k.scope_id=?1 AND k.kind='workspace' AND w.id=?2",
            params![
                snapshot.scope_id.to_string(),
                snapshot.workspace_id.to_string()
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(storage_error)?;
    if !matches!(lifecycle.as_str(), "active" | "archived")
        || revision == 0
        || revision > i64::MAX as u64
    {
        return Err(policy_error());
    }
    let policy = MergeSourcePolicy {
        version: if foreign { 2 } else { 1 },
        allow_archived_source,
        workspace_id: snapshot.workspace_id,
        scope_id: snapshot.scope_id,
        workspace_revision: revision,
        workspace_lifecycle: lifecycle,
        kb_archived: archived,
    };
    snapshot.digest = canonical_digest(
        &json!({"contract":if foreign{"kb.merge.source.policy.v2"}else{"kb.merge.source.policy.v1"},
        "content_digest":snapshot.digest,"source_policy":policy}),
    )?;
    snapshot.selection["source_policy"] = serde_json::to_value(policy).map_err(storage_error)?;
    Ok(())
}

pub(super) fn merge_bind_saved_source_policy(
    conn: &Connection,
    snapshot: &mut MergeSourceSnapshot,
    job: &MergeJobRow,
) -> KbResult<()> {
    if let Some(policy) = saved_policy(job)? {
        if policy.workspace_id != snapshot.workspace_id {
            return Err(policy_error());
        }
        // Read current lifecycle under the same transaction. Reusing the saved
        // state here would hide an archive/restore between preview and apply.
        merge_bind_source_policy(
            conn,
            snapshot,
            policy.allow_archived_source,
            policy.version == 2,
        )?;
        if snapshot.selection["source_policy"]
            != serde_json::to_value(policy).map_err(storage_error)?
        {
            return Err(conflict(
                KbScope::Workspace,
                "source_policy",
                "kb_merge_source_policy_stale",
                "merge source archive state or workspace revision changed; preview and plan again",
            ));
        }
    }
    Ok(())
}
