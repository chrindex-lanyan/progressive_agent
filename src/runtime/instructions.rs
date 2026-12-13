use super::*;
use crate::instructions::{InstructionLoad, UserInstructionSource};
use crate::tools::{InstructionScope, PreparedTool, ToolOutcome};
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

pub(super) async fn load(
    runtime: &RuntimeService,
    scope_dirs: BTreeSet<PathBuf>,
) -> Result<InstructionLoad, RpcError> {
    let workspace = runtime.tools.workspace_root().to_path_buf();
    let user = user_source(runtime);
    tokio::task::spawn_blocking(move || crate::instructions::load(&workspace, &scope_dirs, user))
        .await
        .map_err(|_| problem("instruction load worker failed"))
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
        let instructions = load(runtime, scope_dirs.iter().cloned().collect()).await?;
        if !budget_exceeded(&instructions) {
            return Ok((instructions, scope_dirs));
        }
        let Some(index) = scope_dirs
            .iter()
            .position(|directory| !protected.contains(directory))
        else {
            return Ok((instructions, scope_dirs));
        };
        scope_dirs.remove(index);
    }
}

pub(super) async fn load_for_step(
    runtime: &RuntimeService,
    session: Uuid,
    scope_dirs: Vec<PathBuf>,
) -> Result<(InstructionLoad, Vec<PathBuf>), RpcError> {
    let (instructions, scope_dirs) =
        load_with_pruning(runtime, scope_dirs, &BTreeSet::new()).await?;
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
pub(super) fn durable_scopes(prepared: &PreparedTool) -> Vec<InstructionScope> {
    prepared
        .instruction_scopes
        .iter()
        .filter(|scope| scope_dir(&scope.dir).is_ok())
        .cloned()
        .collect()
}

pub(super) async fn write_rejection(
    runtime: &RuntimeService,
    step: &Step,
    prepared: &PreparedTool,
) -> Result<Option<ToolOutcome>, RpcError> {
    if !matches!(
        prepared.name.as_str(),
        "file.write" | "file.edit" | "command.execute" | "job.start" | "document.write"
    ) {
        return Ok(None);
    }
    write_rejection_for_scopes(runtime, step, &prepared.instruction_scopes).await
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
        // The loader returns a static invalid_scope_path diagnostic. Do not
        // persist the unrepresentable target into the next request's history.
        let scopes = target_scopes
            .iter()
            .map(|scope| PathBuf::from(&scope.dir))
            .collect();
        (load(runtime, scopes).await?, false)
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
