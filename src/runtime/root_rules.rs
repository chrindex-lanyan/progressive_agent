//! Root-local instruction loading, observations and the write-before-show gate.
use super::*;
use crate::history_access::{AUDIT_ACTION, AccessAudit, AccessGrant, SourcePermission};
use crate::root_instructions::{Entry, Frozen};
use crate::tools::PreparedTool;
use crate::workspace_roots::RootSource;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

pub(super) use crate::root_instructions::Observation;

fn observed(
    history: &[JournalEvent],
    workspace: Uuid,
) -> Result<BTreeMap<RootSource, Vec<PathBuf>>, RpcError> {
    let mut result = BTreeMap::<RootSource, Vec<PathBuf>>::new();
    for event in history {
        let Some(value) = event.payload.get("root_instruction_scopes") else {
            continue;
        };
        let observation: Observation = parse(value.clone())?;
        observation.validate(workspace).map_err(problem)?;
        let dirs = result.entry(observation.source).or_default();
        for scope in observation.scopes {
            if let Some(dir) = instructions::scope_dir(&scope.dir)? {
                instructions::observe(dirs, dir);
            }
        }
    }
    Ok(result)
}

fn entry(
    source: RootSource,
    load: crate::instructions::InstructionLoad,
    dirs: &[PathBuf],
) -> Entry {
    let mut metadata = load.snapshot_json();
    metadata["scope_dirs"] = json!(
        dirs.iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
    );
    Entry {
        source,
        instructions: metadata,
        rendered: load.prompt_suffix().to_owned(),
    }
}

fn load_pruned(
    host: &ToolHost,
    mut dirs: Vec<PathBuf>,
    protected: &BTreeSet<PathBuf>,
) -> Result<(crate::instructions::InstructionLoad, Vec<PathBuf>), RpcError> {
    loop {
        let loaded = host
            .root_instructions(&dirs.iter().cloned().collect())
            .map_err(|e| problem(e.code))?;
        if !instructions::budget_exceeded(&loaded) {
            return Ok((loaded, dirs));
        }
        let Some(index) = dirs.iter().position(|d| !protected.contains(d)) else {
            return Ok((loaded, dirs));
        };
        dirs.remove(index);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn record(
    runtime: &RuntimeService,
    session: Uuid,
    run: Uuid,
    step: Uuid,
    call: Uuid,
    method: &str,
    workspace: Uuid,
    sources: BTreeSet<SourcePermission>,
    grants: &[AccessGrant],
    result: &[u8],
) -> Result<(), RpcError> {
    let audit = AccessAudit {
        action: AUDIT_ACTION.into(),
        version: 3,
        workspace_id: workspace,
        consumer_session_id: session,
        source_session_ids: Vec::new(),
        source_permissions: Some(sources.into_iter().collect()),
        cross_read_authorizations: None,
        write_grant_id: None,
        grant_ids: grants.iter().map(|g| g.grant_id).collect(),
        run_id: run,
        step_id: step,
        call_id: call,
        method: method.into(),
        result_bytes: result.len() as u64,
        result_sha256: crate::compaction::digest(result),
    };
    runtime.append(session, "audit.note", json!(audit)).await?;
    Ok(())
}

pub(super) async fn load_for_step(
    runtime: &RuntimeService,
    session: Uuid,
    run: Uuid,
    step: Uuid,
) -> Result<Option<Frozen>, RpcError> {
    let Some(access) = runtime.history_access.get().cloned() else {
        return Ok(None);
    };
    let Ok(roots) = access.roots() else {
        return Ok(None);
    };
    let workspace = runtime
        .ensure_history_dependencies(session)
        .await?
        .ok_or_else(|| problem("workspace roots unavailable"))?;
    let sources = roots.effect_sources(workspace, session)?;
    if sources.is_empty() {
        return Ok(None);
    }
    let observations = observed(&runtime.history(session).await?, workspace)?;
    let mut entries = Vec::new();
    let mut admitted = Vec::new();
    for source in sources {
        let (_, host) = roots.tool_host_for(workspace, session, source.root_id, "instructions")?;
        let dirs = observations.get(&source).cloned().unwrap_or_default();
        let worker_source = source.clone();
        let worker_access = access.clone();
        let (loaded, dirs, grants) = tokio::task::spawn_blocking(move || {
            let grants = worker_access.admit_bound_root_operation(
                workspace,
                session,
                &worker_source,
                "instructions",
                &host,
            )?;
            let (loaded, dirs) = load_pruned(&host, dirs, &BTreeSet::new())?;
            Ok::<_, RpcError>((loaded, dirs, grants))
        })
        .await
        .map_err(|_| problem("root instruction worker failed"))??;
        if !loaded.snapshot().valid {
            return Err(problem("attached-root instructions unavailable"));
        }
        admitted.extend(grants);
        entries.push(entry(source, loaded, &dirs));
    }
    let frozen = Frozen {
        version: 1,
        workspace_id: workspace,
        roots: entries,
    };
    frozen.validate().map_err(problem)?;
    // Provenance precedes every prompt exposure, including context-summary or
    // approval calls that can consume facts derived from this main Step.
    let permissions = frozen
        .roots
        .iter()
        .map(|r| SourcePermission::Root(r.source.clone()))
        .collect();
    record(
        runtime,
        session,
        run,
        step,
        Uuid::new_v4(),
        "root.instructions",
        workspace,
        permissions,
        &admitted,
        frozen.prompt_suffix().as_bytes(),
    )
    .await?;
    Ok(Some(frozen))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn write_rejection(
    runtime: &RuntimeService,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    source: &RootSource,
    host: Arc<ToolHost>,
    prepared: &PreparedTool,
) -> Result<Option<ToolOutcome>, RpcError> {
    let access = runtime
        .history_access
        .get()
        .ok_or_else(|| problem("workspace roots unavailable"))?;
    let workspace = runtime
        .ensure_history_dependencies(session)
        .await?
        .ok_or_else(|| problem("workspace roots unavailable"))?;
    let frozen = step
        .root_instructions
        .as_ref()
        .and_then(|f| f.roots.iter().find(|r| r.source == *source));
    let mut dirs = frozen
        .and_then(|e| e.instructions["scope_dirs"].as_array())
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(PathBuf::from)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let scopes = instructions::durable_scopes(prepared);
    let mut protected = BTreeSet::new();
    for scope in &prepared.instruction_scopes {
        match instructions::scope_dir(&scope.dir) {
            Ok(Some(dir)) => {
                protected.insert(dir);
            }
            Ok(None) => {}
            Err(_) => {
                return Ok(Some(ToolOutcome {
                    status: "denied".into(),
                    effect: "none".into(),
                    artifacts: Vec::new(),
                    result: json!({"code":"root_instructions_unavailable","format_error":false,"retryable":false,"message":"Target directory cannot be represented in the instruction scope."}),
                }));
            }
        }
    }
    for dir in &protected {
        instructions::observe(&mut dirs, dir.clone());
    }
    for dir in &protected {
        if !dirs.contains(dir) {
            dirs.push(dir.clone());
        }
    }
    let worker_source = source.clone();
    let worker_access = access.clone();
    let (candidate, dirs, grants) = tokio::task::spawn_blocking(move || {
        let grants = worker_access.admit_bound_root_operation(
            workspace,
            session,
            &worker_source,
            "instructions",
            &host,
        )?;
        let (loaded, dirs) = load_pruned(&host, dirs, &protected)?;
        Ok::<_, RpcError>((loaded, dirs, grants))
    })
    .await
    .map_err(|_| problem("root instruction worker failed"))??;
    if candidate.snapshot().valid
        && frozen.is_some_and(|f| f.instructions["shown"] == json!(candidate.snapshot().shown))
    {
        return Ok(None);
    }
    let valid = candidate.snapshot().valid;
    let evidence = entry(source.clone(), candidate, &dirs);
    let outcome = ToolOutcome {
        status: "denied".into(),
        effect: "none".into(),
        artifacts: Vec::new(),
        result: json!({
            "code": if valid { "root_instructions_required" } else { "root_instructions_unavailable" },
            "format_error": false, "retryable": valid, "retry_after": if valid { "next_request" } else { "after_instruction_fix" },
            "root_instructions": evidence,
            "root_instruction_scopes": Observation { source: source.clone(), scopes },
            "message": "The complete rules for this selected root must be valid and shown in the next model request before any effect."
        }),
    };
    let bytes = encode(&outcome.result)?;
    if bytes.len() > crate::root_instructions::MAX_RENDERED_BYTES {
        return Err(problem("attached-root instruction evidence too large"));
    }
    record(
        runtime,
        session,
        run,
        step.id,
        slot.call_id,
        "root.instructions",
        workspace,
        [SourcePermission::Root(source.clone())].into(),
        &grants,
        &bytes,
    )
    .await?;
    Ok(Some(outcome))
}
