use super::*;
use crate::instructions::{InstructionLoad, UserInstructionSource};
use crate::tools::{InstructionScope, ToolOutcome};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, PathBuf};

pub(super) fn scope_dir(value: &str) -> Result<Option<PathBuf>, RpcError> {
    if value == "." {
        return Ok(None);
    }
    let path = PathBuf::from(value);
    if path.as_os_str().is_empty()
        || path.as_os_str().len() > crate::instructions::MAX_INSTRUCTION_SCOPE_PATH_BYTES
        || path.is_absolute()
        || value.chars().any(char::is_control)
        || value.contains('\\')
    {
        return Err(problem("invalid durable instruction scope"));
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(problem("invalid durable instruction scope"));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        Ok(None)
    } else {
        Ok(Some(normalized))
    }
}

pub(super) fn observe(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if let Some(index) = dirs.iter().position(|existing| *existing == dir) {
        dirs.remove(index);
    }
    dirs.push(dir);
    if dirs.len() > crate::instructions::MAX_INSTRUCTION_SCOPE_DIRS {
        dirs.remove(0);
    }
}

pub(super) fn observe_scopes(
    dirs: &mut Vec<PathBuf>,
    event: &JournalEvent,
) -> Result<(), RpcError> {
    let Some(raw) = event.payload.get("instruction_scopes") else {
        return Ok(());
    };
    let values = raw
        .as_array()
        .ok_or_else(|| problem("invalid durable instruction scope"))?;
    for value in values {
        let scope: InstructionScope = serde_json::from_value(value.clone())
            .map_err(|_| problem("invalid durable instruction scope"))?;
        if let Some(dir) = scope_dir(&scope.dir)? {
            observe(dirs, dir);
        }
    }
    Ok(())
}

fn user_source(runtime: &RuntimeService) -> Option<UserInstructionSource> {
    runtime
        .instruction_user_file
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
        .map(|path| UserInstructionSource::new(path, "$HOME/.agents/AGENTS.md"))
}

/// Resolve the project on its execution host, but read user preferences
/// only on the host running Core. Never interpret the SSH registry stub as
/// a checkout. Return resolved scopes alongside the text for exact replay.
async fn load(
    runtime: &RuntimeService,
    dirs: &[PathBuf],
) -> Result<(InstructionLoad, Vec<PathBuf>), RpcError> {
    let user = user_source(runtime);
    if runtime.backend.location().is_local() {
        let root = runtime.tools.workspace_root().to_path_buf();
        let scopes = dirs.iter().cloned().collect();
        let instructions =
            tokio::task::spawn_blocking(move || crate::instructions::load(&root, &scopes, user))
                .await
                .map_err(|_| problem("instruction load worker failed"))?;
        return Ok((instructions, dirs.to_vec()));
    }

    let paths = dirs
        .iter()
        .map(|p| crate::instructions::display_relative(p))
        .collect();
    let (files, resolved) = match runtime.backend.remote_instructions(paths).await {
        Ok(result) => {
            let resolved = result
                .scope_dirs
                .iter()
                .map(|dir| {
                    scope_dir(dir)?.ok_or_else(|| problem("invalid remote instruction directory"))
                })
                .collect::<Result<Vec<_>, _>>()?;
            (result.files, resolved)
        }
        Err(error) => {
            let data = error.data.unwrap_or_default();
            let code =
                runtime
                    .backend
                    .remote_unavailability()
                    .unwrap_or(match data["code"].as_str() {
                        Some("too_many_scope_dirs") => "too_many_scope_dirs",
                        Some("too_many_sources") => "too_many_sources",
                        Some("aggregate_budget_exceeded") => "aggregate_budget_exceeded",
                        Some("file_too_large") => "file_too_large",
                        Some("not_regular_file") => "not_regular_file",
                        Some("not_utf8") => "not_utf8",
                        Some("nul_byte") => "nul_byte",
                        Some("path_escape") => "path_escape",
                        Some("conflict") => "conflict",
                        _ => "unreadable",
                    });
            let diag = crate::instructions::InstructionDiagnostic {
                code,
                source: data["source"].as_str().map(str::to_owned),
            };
            return Ok((
                InstructionLoad::invalid(vec![diag], dirs.len()),
                dirs.to_vec(),
            ));
        }
    };
    let count = resolved.len();
    let instructions =
        tokio::task::spawn_blocking(move || crate::instructions::assemble(user, files, count))
            .await
            .map_err(|_| problem("instruction load worker failed"))?;
    Ok((instructions, resolved))
}

pub(super) fn budget_exceeded(instructions: &InstructionLoad) -> bool {
    !instructions.snapshot().valid
        && instructions
            .snapshot()
            .diagnostics
            .iter()
            .any(|diagnostic| {
                matches!(
                    diagnostic.code,
                    "too_many_scope_dirs" | "too_many_sources" | "aggregate_budget_exceeded"
                )
            })
}

/// Load the newest useful scopes. Budget pressure evicts the oldest unprotected
/// observation, never a current tool target. Other invalid files remain fatal.
async fn load_with_pruning(
    runtime: &RuntimeService,
    mut scope_dirs: Vec<PathBuf>,
    protected: &BTreeSet<PathBuf>,
) -> Result<(InstructionLoad, Vec<PathBuf>), RpcError> {
    loop {
        let (instructions, resolved) = load(runtime, &scope_dirs).await?;
        if !budget_exceeded(&instructions) {
            return Ok((instructions, resolved));
        }
        let Some(index) = scope_dirs
            .iter()
            .position(|directory| !protected.contains(directory))
        else {
            return Ok((instructions, resolved));
        };
        scope_dirs.remove(index);
    }
}

/// A disconnected workspace still supports chat. This fallback must never
/// participate in write admission, including rechecks after human approval.
pub(super) async fn load_for_prompt(
    runtime: &RuntimeService,
    scope_dirs: Vec<PathBuf>,
) -> Result<(InstructionLoad, Vec<PathBuf>), RpcError> {
    let result = load_with_pruning(runtime, scope_dirs, &BTreeSet::new()).await?;
    if !result.0.snapshot().valid && runtime.backend.remote_unavailability().is_some() {
        let user = user_source(runtime);
        let instructions =
            tokio::task::spawn_blocking(move || crate::instructions::assemble(user, Vec::new(), 0))
                .await
                .map_err(|_| problem("instruction load worker failed"))?;
        return Ok((instructions, Vec::new()));
    }
    Ok(result)
}

pub(super) async fn load_for_step(
    runtime: &RuntimeService,
    session: Uuid,
    scope_dirs: Vec<PathBuf>,
) -> Result<(InstructionLoad, Vec<PathBuf>), RpcError> {
    let (instructions, scope_dirs) = load_for_prompt(runtime, scope_dirs).await?;
    if !instructions.snapshot().valid {
        runtime
            .append(
                session,
                "audit.note",
                json!({
                    "action": "project_instructions_unavailable",
                    "project_instructions": instructions.snapshot_json(),
                }),
            )
            .await?;
        return Err(problem("project instruction files are unavailable"));
    }
    Ok((instructions, scope_dirs))
}

/// Writes and commands may run only when their complete current rule set was
/// already shown to the model in this Step. A denial is ordinary tool evidence,
/// never an intent, approval, execution, or format/layer failure.
/// Only normalized, non-hostile observations enter durable history. Read-only
/// tools may legitimately operate on Linux names that the prompt format cannot
/// represent; those observations are omitted rather than wedging the next Step.
pub(super) fn durable_scopes(scopes: &[InstructionScope]) -> Vec<InstructionScope> {
    scopes
        .iter()
        .filter(|scope| scope_dir(&scope.dir).is_ok())
        .cloned()
        .collect()
}

pub(super) async fn write_rejection(
    runtime: &RuntimeService,
    step: &Step,
    name: &str,
    scopes: &[InstructionScope],
) -> Result<Option<ToolOutcome>, RpcError> {
    if !matches!(
        name,
        "file.write" | "file.edit" | "command.execute" | "job.start" | "document.write"
    ) {
        return Ok(None);
    }
    write_rejection_for_scopes(runtime, step, scopes).await
}

pub(super) async fn write_rejection_for_scopes(
    runtime: &RuntimeService,
    step: &Step,
    target_scopes: &[InstructionScope],
) -> Result<Option<ToolOutcome>, RpcError> {
    write_rejection_for_shown(
        runtime,
        &step.instruction_scope_dirs,
        &step.instructions.snapshot().shown,
        target_scopes,
    )
    .await
}

/// Shared by the main tool loop and the member loop. `shown` is the exact
/// instruction snapshot the current request already carries; `base_scope_dirs`
/// are the additional observed scopes for that request. A target that changes
/// the shown rule set is denied before intent or execution.
pub(super) async fn write_rejection_for_shown(
    runtime: &RuntimeService,
    base_scope_dirs: &[PathBuf],
    shown: &BTreeMap<String, String>,
    target_scopes: &[InstructionScope],
) -> Result<Option<ToolOutcome>, RpcError> {
    let mut scope_dirs = base_scope_dirs.to_vec();
    let mut protected = BTreeSet::new();
    let mut invalid_target = false;
    for scope in target_scopes {
        match scope_dir(&scope.dir) {
            Ok(Some(directory)) => {
                observe(&mut scope_dirs, directory.clone());
                protected.insert(directory);
            }
            Ok(None) => {}
            Err(_) => {
                invalid_target = true;
                break;
            }
        }
    }
    let (candidate, persist_scopes) = if invalid_target {
        // Unrepresentable paths must never be sent to the helper or persisted.
        (
            InstructionLoad::invalid(
                vec![crate::instructions::InstructionDiagnostic {
                    code: "invalid_scope_path",
                    source: None,
                }],
                target_scopes.len(),
            ),
            false,
        )
    } else {
        // observe() keeps only eight entries; restore every current target before
        // loading so an over-budget command can never silently drop its own rules.
        for directory in &protected {
            if !scope_dirs.contains(directory) {
                scope_dirs.push(directory.clone());
            }
        }
        (
            load_with_pruning(runtime, scope_dirs, &protected).await?.0,
            true,
        )
    };
    if let Some(issue) = candidate.snapshot().diagnostics.first()
        && issue.code.starts_with("remote_")
    {
        return Ok(Some(synthetic(issue.code, "none")));
    }
    let current = shown;
    let required = candidate.snapshot().shown != *current;
    if candidate.snapshot().valid && !required {
        return Ok(None);
    }
    let valid = candidate.snapshot().valid;
    let code = if valid {
        "project_instructions_required"
    } else {
        "project_instructions_unavailable"
    };
    let recorded_scopes = if persist_scopes {
        target_scopes
            .iter()
            .filter(|s| scope_dir(&s.dir).is_ok())
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut evidence = candidate.snapshot_json();
    evidence["scope_dirs"] = serde_json::to_value(&recorded_scopes)
        .map_err(|_| problem("cannot encode instruction scopes"))?;
    evidence["rendered"] = json!(candidate.prompt_suffix());
    Ok(Some(ToolOutcome {
        status: "denied".into(),
        effect: "none".into(),
        result: json!({
            "code": code,
            "format_error": false,
            "retryable": valid,
            "retry_after": if valid { "next_request" } else { "after_instruction_fix" },
            "scope_dirs": recorded_scopes,
            "project_instructions": evidence,
            "message": if valid {
                "Rules for this target are not in the current request; make the next request and follow them."
            } else {
                "Instruction rules for this target are invalid or cannot be represented; fix them before retrying."
            },
        }),
        artifacts: Vec::new(),
    }))
}

pub(super) async fn projection(
    runtime: &RuntimeService,
    history: &[JournalEvent],
) -> Result<Value, RpcError> {
    let Some(event) = history.iter().rev().find(|event| {
        (event.kind == "request.snapshot" && event.payload["purpose"] == "main")
            || (event.kind == "audit.note"
                && event.payload["action"] == "project_instructions_unavailable")
    }) else {
        return Ok(json!({"available": false, "reason": "no_main_request"}));
    };
    if event.kind == "audit.note" {
        let mut view = event.payload["project_instructions"].clone();
        view["available"] = json!(true);
        view["source"] = json!("instruction_load_error");
        view["snapshot_event_id"] = json!(event.event_id);
        view["rendered"] = json!("");
        return Ok(view);
    }
    const FIELDS: [&str; 4] = [
        "project_instructions_version",
        "project_instructions_asset",
        "project_instructions_sha256",
        "project_instructions",
    ];
    if FIELDS.iter().all(|name| event.payload.get(*name).is_none()) {
        return Ok(json!({"available": false, "reason": "not_recorded"}));
    }
    if FIELDS.iter().any(|name| event.payload.get(*name).is_none()) {
        return Err(problem("partial project instruction snapshot"));
    }
    if event.payload["project_instructions_version"] != 1 {
        return Err(problem("unsupported project instruction snapshot"));
    }
    if event.payload["projection_version"].as_u64() < Some(2) {
        return Err(problem(
            "project instructions require projection v2 or newer",
        ));
    }
    let reference: crate::storage::AssetRef =
        parse(event.payload["project_instructions_asset"].clone())?;
    let system_reference: crate::storage::AssetRef = parse(event.payload["system_asset"].clone())?;
    let expected_sha = event.payload["project_instructions_sha256"]
        .as_str()
        .ok_or_else(|| problem("missing project instruction digest"))?
        .to_owned();
    let (bytes, system_bytes) = runtime
        .db(move |store| {
            let bytes = verified_asset(&|reference| store.read_asset(reference), &reference)?;
            let system =
                verified_asset(&|reference| store.read_asset(reference), &system_reference)?;
            Ok((bytes, system))
        })
        .await?;
    if digest(&bytes) != expected_sha {
        return Err(problem("project instruction asset digest mismatch"));
    }
    let rendered = String::from_utf8(bytes)
        .map_err(|_| problem("invalid project instruction asset encoding"))?;
    let system =
        String::from_utf8(system_bytes).map_err(|_| problem("invalid system asset encoding"))?;
    let metadata = &event.payload["project_instructions"];
    if metadata["base_prompt_source"] != event.payload["prompt_source"] {
        return Err(problem("project instruction base prompt mismatch"));
    }
    crate::instructions::validate_frozen_asset(metadata, &rendered).map_err(problem)?;
    let offset = metadata["system_offset"]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| problem("missing project instruction system offset"))?;
    let end = offset
        .checked_add(rendered.len())
        .ok_or_else(|| problem("invalid project instruction system offset"))?;
    if system.get(offset..end) != Some(rendered.as_str()) {
        return Err(problem("project instruction asset system offset mismatch"));
    }
    let mut view = metadata.clone();
    view["available"] = json!(true);
    view["source"] = json!("last_main_request_snapshot");
    view["snapshot_event_id"] = json!(event.event_id);
    view["rendered_sha256"] = json!(expected_sha);
    view["rendered"] = json!(rendered);
    Ok(view)
}
