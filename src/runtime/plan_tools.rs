//! Leader-only personal plan tools.
//!
//! These tools operate on the session-scoped plan table, not on team tasks.
//! They are injected only into main Agent requests that already have a tool
//! registry; members and tool-less models never see them. The normal tool
//! budget/owner checks happen in tool_loop::call before reaching this module.

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;

use super::RuntimeService;
use super::state::{CallSlot, Step};
use crate::plan::{
    MAX_PLAN_BLOCKED_BYTES, MAX_PLAN_DEPENDENCIES, MAX_PLAN_DETAIL_BYTES, MAX_PLAN_ITEMS,
    MAX_PLAN_TITLE_BYTES,
};
use crate::tools::ToolOutcome;
use crate::wire::RpcError;

const PLAN_TOOL_NAMES: [&str; 2] = ["task.plan.get", "task.plan.set"];
/// Local SQLite work gets a fixed short boundary; it is not tied to a turn clock.
pub(super) const PLAN_TOOL_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(test)]
pub(super) struct PlanTestGate {
    pub(super) session: Uuid,
    pub(super) phase: u8,
    pub(super) entered: tokio::sync::Semaphore,
    pub(super) release: tokio::sync::Semaphore,
}

#[cfg(test)]
static PLAN_TEST_GATES: std::sync::Mutex<Vec<std::sync::Arc<PlanTestGate>>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn install_plan_test_gate(gate: std::sync::Arc<PlanTestGate>) {
    PLAN_TEST_GATES.lock().unwrap().push(gate);
}

#[cfg(test)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn remove_plan_test_gate(gate: &std::sync::Arc<PlanTestGate>) {
    PLAN_TEST_GATES
        .lock()
        .unwrap()
        .retain(|candidate| !std::sync::Arc::ptr_eq(candidate, gate));
}

#[cfg(test)]
async fn wait_plan_test_gate(session: Uuid, phase: u8) {
    let gate = PLAN_TEST_GATES
        .lock()
        .unwrap()
        .iter()
        .find(|gate| gate.session == session && gate.phase == phase)
        .cloned();
    if let Some(gate) = gate {
        gate.entered.add_permits(1);
        let _ = gate.release.acquire().await;
    }
}

/// Extend the leader-visible help schema without changing ToolHost's registry.
pub(super) fn extend_help_schema(registry: &mut [Value]) {
    super::extend_help_names(registry, &PLAN_TOOL_NAMES);
}

/// True when a help request selects a plan schema and therefore needs the
/// runtime help path (ToolHost's global help intentionally does not know it).
pub(super) fn help_selects_plan(args: &Value) -> bool {
    args.get("names")
        .and_then(Value::as_array)
        .is_some_and(|names| names.iter().any(|name| is_plan_name(name.as_str())))
}

// Only enrich descriptions copied into new help results; never modify the
// provider-facing definitions that protected continuations pin byte-for-byte.
fn add_file_help_tips(tools: &mut [Value]) {
    for tool in tools {
        let extra_tip;
        let params = &tool["function"]["parameters"];
        let tip = match tool["function"]["name"].as_str().map(super::core_tool_name) {
            Some("file.read") => {
                " Use workspace-relative paths. Resume truncated pages at offset=next_offset without line parameters. Stop at the original end even if the file continues."
            }
            Some(name @ ("command.execute" | "job.start")) => {
                if crate::prompts::windows_executor(params) {
                    let mut usage =
                        crate::prompts::windows_command_usage(params, super::wire_tool_name(name));
                    if params["properties"]["executor"]["enum"]
                        .as_array()
                        .is_some_and(|names| names.iter().any(|v| v == "pwsh" || v == "powershell"))
                    {
                        usage.push_str(" For garbled PowerShell output, start the -Command script with [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false);");
                    }
                    extra_tip = format!(" {usage}");
                    &extra_tip
                } else if crate::prompts::supports_shell_text(params) {
                    r#" Use command="pwd" or args=["-c","pwd"], never both."#
                } else if params["properties"]["command"].is_object() {
                    r#" For bash/sh use command="pwd" or args=["-c","pwd"]."#
                } else {
                    continue;
                }
            }
            Some("file.edit") => {
                extra_tip = format!(" {}", super::tool_loop::edit_guidance(params));
                &extra_tip
            }
            Some("file.write") => {
                " For updates, copy sha256 from the latest read or successful change to expected_sha256."
            }
            Some("file.list") => " Use this instead of ls to inspect one directory.",
            Some("file.glob") => " Use **/*.rs (not *.rs) to find Rust files recursively.",
            Some(crate::tools::GIT_DIFF_TOOL) => {
                " Set base to HEAD~1 to review the last commit. Use the returned base and head to keep the comparison fixed."
            }
            Some("file.search") => {
                " Omit path for the workspace root. Use path for one file, glob for a directory filter, mode=regex for regular expressions."
            }
            _ => continue,
        };
        let description = &mut tool["function"]["description"];
        if let Some(original) = description.as_str() {
            *description = json!(format!("{original}{tip}"));
        }
    }
}

#[test]
fn file_help_tips_only_enrich_visible_descriptions() {
    let mut tools = [
        json!({"function":{"name":"file.read","description":"Read text.","parameters":{"type":"object"}}}),
        json!({"function":{"name":"file.search","description":"Search text."}}),
        json!({"function":{"name":"command.execute","description":"Run a command."}}),
        json!({"function":{"name":"file_write","description":"Write."}}),
        json!({"function":{"name":"file_edit","description":"Edit."}}),
    ];
    let original = tools.clone();
    add_file_help_tips(&mut tools);
    assert!(
        tools[0]["function"]["description"]
            .as_str()
            .unwrap()
            .contains("offset=next_offset")
    );
    assert!(
        tools[1]["function"]["description"]
            .as_str()
            .unwrap()
            .contains("Omit path")
    );
    assert_eq!(
        tools[0]["function"]["parameters"],
        original[0]["function"]["parameters"]
    );
    assert_eq!(tools[2], original[2]);
    for tool in &tools[3..] {
        assert!(
            tool["function"]["description"]
                .as_str()
                .unwrap()
                .contains("expected_sha256")
        );
    }
}

#[test]
fn mixed_command_arguments_get_schema_aware_feedback() {
    for name in ["command_execute", "job_start"] {
        let mut tools = [
            json!({"function":{"name":name,"description":"Run.","parameters":{
                "properties":{"executor":{"enum":["sh"]},"command":{},"scripts":{"items":{"properties":{"command":{}}}}}
            }}}),
        ];
        let code = "mutually_exclusive_arguments";
        let hint = super::tool_loop::format_hint(name, code, &tools).unwrap();
        assert!(hint.contains("mutually exclusive") && hint.contains("literal argv"));
        add_file_help_tips(&mut tools);
        let help = tools[0]["function"]["description"].as_str().unwrap();
        assert!(help.contains("command=") && help.contains("args=") && help.contains("never both"));
        tools[0]["function"]["parameters"]["properties"] = json!({"executor":{"enum":["pwsh"]}});
        let hint = super::tool_loop::format_hint(name, code, &tools).unwrap();
        assert!(hint.contains("Remove command") && hint.contains("args") && !hint.contains("bash"));
    }
}

#[test]
fn windows_help_and_rejection_show_the_same_command_as_the_prompt() {
    for name in ["command_execute", "job_start"] {
        let params = json!({"properties":{
            "executor":{"enum":["pwsh","python3"],"description":crate::tools::WINDOWS_EXECUTOR_DESCRIPTION},
            "args":{"type":"array"}
        }});
        let mut tools =
            [json!({"function":{"name":name,"description":"Run.","parameters":params}})];
        let hint = super::tool_loop::format_hint(name, "invalid_arguments", &tools).unwrap();
        let usage = crate::prompts::windows_command_usage(&params, name);
        add_file_help_tips(&mut tools);
        let help = tools[0]["function"]["description"].as_str().unwrap();
        assert!(help.contains(&usage) && help.contains("[Console]::OutputEncoding"));
        assert!(hint.ends_with(&usage) && hint.contains(&format!("Example: {name} ")));
        assert!(hint.contains("-NoProfile") && hint.contains("utf8"));
        assert!(!hint.contains("bash"));
    }
}

#[test]
fn file_edit_help_and_feedback_use_the_same_frozen_fields() {
    for fields in [
        json!(["path", "edits"]),
        json!(["path", "edits", "description"]),
        json!(["path", "edits", "expected_sha256"]),
    ] {
        let mut tools = [
            json!({"function":{"name":"file_edit","description":"Edit.","parameters":{"required":fields}}}),
        ];
        let hint =
            super::tool_loop::format_hint("file.edit", "file_version_unavailable", &tools).unwrap();
        add_file_help_tips(&mut tools);
        assert!(
            tools[0]["function"]["description"]
                .as_str()
                .unwrap()
                .ends_with(&hint)
        );
        if fields[2] == "expected_sha256" {
            assert!(!hint.contains("omit"));
        } else {
            let example: Value =
                serde_json::from_str(hint.split_once("Example: ").unwrap().1).unwrap();
            assert!(example.get("expected_sha256").is_none());
            assert_eq!(
                example.get("description").is_some(),
                fields[2] == "description"
            );
        }
    }
}

/// Add runtime-owned definitions to the generic help index after a normal
/// ToolHost help, and usage tips to any included file tool descriptions.
#[allow(clippy::too_many_arguments)]
pub(super) fn augment_generic_help(
    runtime: &RuntimeService,
    outcome: &mut ToolOutcome,
    args: &Value,
    read_only: bool,
    skills_available: bool,
    recall_available: bool,
    web_read_available: bool,
) {
    if outcome.status != "completed" {
        return;
    }
    let Some(tools) = outcome
        .result
        .get_mut("tools")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    add_file_help_tips(tools);
    if read_only {
        let mut allowed = runtime.read_only_tool_names();
        if skills_available {
            allowed.push(super::skills::TOOL_NAME);
        }
        tools.retain(|definition| {
            definition["function"]["name"]
                .as_str()
                .is_some_and(|name| allowed.contains(&name))
        });
        super::restrict_help_names(tools, &allowed);
        return;
    }
    // The help schema returned to the model must describe the same runtime
    // registry, not ToolHost's original enum. Named base-tool results
    // simply have no help definition to extend.
    extend_help_schema(tools);
    super::questions::extend_help_schema(tools);
    if recall_available {
        super::extend_help_names(tools, &crate::recall::NAMES);
    }
    if super::search_tools::available(runtime) {
        super::extend_help_names(tools, super::search_tools::names(runtime));
    }
    if skills_available {
        super::skills::extend_help_schema(tools);
    }
    if web_read_available {
        super::extend_help_names(tools, &[super::web_read_tools::NAME]);
    }
    if args.get("names").is_some() {
        return;
    }
    let mut extra = definitions();
    extra.extend(super::questions::definitions());
    if recall_available {
        extra.extend(super::recall_tools::definitions());
    }
    if web_read_available {
        extra.extend(super::web_read_tools::definitions());
    }
    if super::search_tools::available(runtime) {
        extra.extend(super::search_tools::definitions(runtime));
    }
    if skills_available {
        extra.extend(super::skills::definitions());
    }
    for definition in extra {
        if !tools.iter().any(|existing| existing == &definition) {
            tools.push(definition);
        }
    }
}

pub(super) enum HelpResult {
    Frozen(ToolOutcome),
    Legacy(Value),
}

pub(super) struct FrozenHelp {
    pub(super) outcome: ToolOutcome,
    // Keep the existing ToolHost approval path for the index and built-in
    // named lookups. These are canonical business arguments, not the wire JSON.
    pub(super) host_args: Option<Value>,
}

pub(super) async fn frozen_help(
    runtime: &RuntimeService,
    session: Uuid,
    run: Uuid,
    step: Uuid,
    snapshot: Uuid,
    args: &Value,
) -> Result<Result<FrozenHelp, &'static str>, RpcError> {
    let (tools, names) = runtime
        .db(move |store| {
            let event = store
                .live_event(session, snapshot)?
                .filter(|event| {
                    event.kind == "request.snapshot"
                        && event.payload["purpose"] == "main"
                        && event.payload["run_id"] == json!(run)
                        && event.payload["step_id"] == json!(step)
                })
                .ok_or_else(|| super::problem("missing owning help snapshot"))?;
            let tools = super::tool_description::frozen_tools(store, &event)?;
            let mapping = event.payload["tool_name_mapping"].clone();
            if RuntimeService::tool_name_mapping(&tools) != mapping {
                return Err(super::problem("invalid frozen help tool mapping"));
            }
            Ok((tools, mapping))
        })
        .await?;
    if names["help"] != "help" {
        return Ok(Err("unknown_tool"));
    }
    let base = runtime.backend.definitions();
    Ok(select_frozen_help(tools, &names, args, &base))
}

pub(super) fn select_frozen_help(
    mut tools: Vec<Value>,
    mapping: &Value,
    args: &Value,
    base: &[Value],
) -> Result<FrozenHelp, &'static str> {
    // Match the built-in help argument format: omit names for the index, but
    // do not interpret an explicit null (or malformed names) as the index.
    if args.get("names").is_some_and(Value::is_null) {
        return Err("invalid_arguments");
    }
    let HelpArgs { names } =
        serde_json::from_value(args.clone()).map_err(|_| "invalid_arguments")?;
    let index = names.is_none();
    let host_args = if let Some(names) = names {
        if names.len() > tools.len() {
            return Err("unknown_tool");
        }
        // Host definitions decide routing only; they never supply the schemas
        // or decide whether a tool was visible on the owning request.
        let mut builtin_only = true;
        let mut exact_wire_names = true;
        let mut canonical_names = Vec::with_capacity(names.len());
        let mut selected = Vec::new();
        for name in names {
            let exact = tools.iter().find(|tool| tool["function"]["name"] == name);
            exact_wire_names &= exact.is_some();
            let tool = exact
                // Preserve the canonical-name aliases supported by the
                // runtime-owned named help path (e.g. task.plan.get).
                .or_else(|| {
                    tools.iter().find(|tool| {
                        tool["function"]["name"]
                            .as_str()
                            .is_some_and(|wire| mapping[wire] == name)
                    })
                })
                .ok_or("unknown_tool")?;
            let canonical = &mapping[tool["function"]["name"].as_str().ok_or("unknown_tool")?];
            builtin_only &= base
                .iter()
                .any(|tool| &tool["function"]["name"] == canonical);
            canonical_names.push(canonical);
            if !selected.contains(tool) {
                selected.push(tool.clone());
            }
        }
        tools = selected;
        if builtin_only && !exact_wire_names {
            return Err("unknown_tool");
        }
        builtin_only.then(|| json!({"names": canonical_names}))
    } else {
        // Keep the ToolHost admission/approval path for the index as well. The
        // frozen short result replaces the host's placeholder output afterward.
        Some(args.clone())
    };
    // Already in wire form. In particular, never inject the current generic
    // description field into a legacy snapshot's parameter schemas.
    add_file_help_tips(&mut tools);
    let outcome = if index {
        completed_help_index(&tools)
    } else {
        completed_help(tools)
    };
    Ok(FrozenHelp { outcome, host_args })
}

#[test]
fn snapshot_help_index_uses_effective_tools_not_the_pinned_help_enum() {
    let root = tempfile::tempdir().unwrap();
    let host =
        crate::tools::ToolHost::new(root.path(), crate::tools::ToolSettings::default()).unwrap();
    let help = host
        .definitions()
        .into_iter()
        .find(|tool| tool["function"]["name"] == "help")
        .unwrap();
    let team = super::team::spawn_definition(8, &[]);
    let enum_path = "/function/parameters/properties/names/items/enum";
    let offered = super::wire_definitions(vec![help.clone(), team]);
    assert!(
        !offered[0]
            .pointer(enum_path)
            .unwrap()
            .as_array()
            .unwrap()
            .contains(&json!("team_spawn"))
    );
    let mapping = RuntimeService::tool_name_mapping(&offered);
    let index =
        select_frozen_help(offered.clone(), &mapping, &json!({}), &host.definitions()).unwrap();
    assert_eq!(index.outcome.result["index"], true);
    let cards = index.outcome.result["tools"].as_array().unwrap();
    assert_eq!(cards.len(), offered.len());
    assert!(cards.iter().all(|card| card.get("function").is_none()));
    assert!(cards.iter().any(|card| card["name"] == "help"));

    let mut allowed = vec![help];
    super::extend_help_names(&mut allowed, &[super::team::SPAWN_TOOL]);
    let allowed = super::wire_definitions(allowed);
    assert!(
        allowed[0]
            .pointer(enum_path)
            .unwrap()
            .as_array()
            .unwrap()
            .contains(&json!("team_spawn"))
    );
    let mapping = RuntimeService::tool_name_mapping(&allowed);
    let index =
        select_frozen_help(allowed.clone(), &mapping, &json!({}), &host.definitions()).unwrap();
    let cards = index.outcome.result["tools"].as_array().unwrap();
    assert_eq!(cards.len(), allowed.len());
    assert!(cards.iter().all(|card| card.get("function").is_none()));
    assert!(matches!(
        select_frozen_help(
            allowed,
            &mapping,
            &json!({"names":["team_spawn"]}),
            &host.definitions()
        ),
        Err("unknown_tool"),
    ));
}

fn completed_help(tools: Vec<Value>) -> ToolOutcome {
    ToolOutcome {
        status: "completed".into(),
        result: json!({"tools": tools}),
        effect: "none".into(),
        artifacts: Vec::new(),
    }
}

fn completed_help_index(tools: &[Value]) -> ToolOutcome {
    ToolOutcome {
        status: "completed".into(),
        result: crate::tools::help_index(tools),
        effect: "none".into(),
        artifacts: Vec::new(),
    }
}

/// Runtime-owned path for named help outside ToolHost's base registry.
pub(super) async fn call_help_tool(
    runtime: &std::sync::Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    args: Value,
    frozen: Option<ToolOutcome>,
) -> Result<(), RpcError> {
    runtime.wait_control(session, run, step.id).await?;
    let plan_hash = plan_hash(&slot.name, &args);
    runtime
        .append(
            session,
            "tool.intent",
            json!({
                "run_id": run,
                "step_id": step.id,
                "call_id": slot.call_id,
                "plan": {
                    "call_id": slot.call_id,
                    "name": slot.name,
                    "arguments": args,
                    "risk": "allow",
                    "risk_reasons": ["leader help schema lookup"],
                    "summary": "list leader-visible tool schemas",
                    "plan_hash": plan_hash,
                },
                "plan_hash": plan_hash,
            }),
        )
        .await?;
    runtime
        .append(
            session,
            "tool.started",
            json!({
                "run_id": run,
                "step_id": step.id,
                "call_id": slot.call_id,
                "generation": runtime.generation,
                "plan_hash": plan_hash,
                "meaning": "leader help executes no external effect",
            }),
        )
        .await?;
    if let Some(outcome) = frozen {
        return runtime.settle(session, slot, outcome, false, false).await;
    }
    let read_only = runtime.session_team_read_only(session);
    let web_read_available =
        !read_only && super::web_read_tools::visible_for_step(runtime, session, run, step).await?;
    let (mut outcome, format_error) = help_outcome(
        runtime,
        args,
        read_only,
        step.skills.available(),
        step.settings.compaction.enabled,
        web_read_available,
    );
    wire_legacy_help(&mut outcome);
    runtime
        .settle(session, slot, outcome, false, format_error)
        .await
}

// Snapshot-less help retains its former presentation and fallback behavior.
pub(super) fn wire_legacy_help(outcome: &mut ToolOutcome) {
    if outcome.result.get("index") == Some(&Value::Bool(true)) {
        if let Some(tools) = outcome
            .result
            .get_mut("tools")
            .and_then(Value::as_array_mut)
        {
            for tool in tools {
                if let Some(name) = tool.get("name").and_then(Value::as_str) {
                    tool["name"] = json!(super::wire_tool_name(name));
                }
            }
        }
        return;
    }
    if let Some(tools) = outcome
        .result
        .get_mut("tools")
        .and_then(Value::as_array_mut)
    {
        *tools = super::wire_definitions(std::mem::take(tools));
    }
}

fn help_outcome(
    runtime: &RuntimeService,
    args: Value,
    read_only: bool,
    skills_available: bool,
    recall_available: bool,
    web_read_available: bool,
) -> (ToolOutcome, bool) {
    let requested = match serde_json::from_value::<HelpArgs>(args) {
        Ok(args) => args.names,
        Err(_) => return (invalid_help(), true),
    };
    let index = requested.is_none();
    let mut all = runtime.backend.definitions();
    all.extend(definitions());
    all.extend(super::questions::definitions());
    if recall_available {
        all.extend(super::recall_tools::definitions());
    }
    if web_read_available {
        all.extend(super::web_read_tools::definitions());
    }
    if super::search_tools::available(runtime) {
        all.extend(super::search_tools::definitions(runtime));
    }
    if skills_available {
        all.extend(super::skills::definitions());
    }
    if read_only {
        let mut allowed = runtime.read_only_tool_names();
        if skills_available {
            allowed.push(super::skills::TOOL_NAME);
        }
        all.retain(|definition| {
            definition["function"]["name"]
                .as_str()
                .is_some_and(|name| allowed.contains(&name))
        });
        super::restrict_help_names(&mut all, &allowed);
    } else {
        extend_help_schema(&mut all);
        super::questions::extend_help_schema(&mut all);
        if recall_available {
            super::extend_help_names(&mut all, &crate::recall::NAMES);
        }
        if web_read_available {
            super::extend_help_names(&mut all, &[super::web_read_tools::NAME]);
        }
        if super::search_tools::available(runtime) {
            super::extend_help_names(&mut all, super::search_tools::names(runtime));
        }
        if skills_available {
            super::skills::extend_help_schema(&mut all);
        }
    }
    let mut selected = match requested {
        None => all,
        Some(names) => {
            if names.len() > all.len() {
                return (invalid_help(), true);
            }
            let mut selected = Vec::new();
            for name in names {
                let Some(canonical) = canonical_help_name(&name) else {
                    return (invalid_help(), true);
                };
                let Some(definition) = all
                    .iter()
                    .find(|definition| definition["function"]["name"] == canonical)
                else {
                    return (invalid_help(), true);
                };
                if !selected.iter().any(|existing| existing == definition) {
                    selected.push(definition.clone());
                }
            }
            selected
        }
    };
    add_file_help_tips(&mut selected);
    if index {
        (completed_help_index(&selected), false)
    } else {
        (completed_help(selected), false)
    }
}

fn canonical_help_name(name: &str) -> Option<String> {
    let canonical = match name {
        "task_plan_get" => "task.plan.get".to_owned(),
        "task_plan_set" => "task.plan.set".to_owned(),
        other => super::core_tool_name(other).to_owned(),
    };
    if canonical == "task.plan.get"
        || canonical == "task.plan.set"
        || super::wire_tool_name(&canonical) != canonical
        || canonical == crate::tools::GIT_DIFF_TOOL
        || canonical == "help"
    {
        Some(canonical)
    } else {
        None
    }
}

fn is_plan_name(name: Option<&str>) -> bool {
    name.is_some_and(|name| {
        matches!(
            name,
            "task.plan.get" | "task.plan.set" | "task_plan_get" | "task_plan_set"
        )
    })
}

fn invalid_help() -> ToolOutcome {
    ToolOutcome {
        status: "failed".into(),
        result: json!({"code":"invalid_help_arguments","format_error":true}),
        effect: "none".into(),
        artifacts: Vec::new(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelpArgs {
    #[serde(default)]
    names: Option<Vec<String>>,
}

pub(super) fn definitions() -> Vec<Value> {
    vec![
        json!({
            "type":"function",
            "function":{
                "name":"task.plan.get",
                "description":"Read the full personal session plan and its revision. Use before replacing an existing plan you cannot see.",
                "parameters":{
                    "type":"object",
                    "additionalProperties":false,
                    "properties":{},
                    "required":[]
                }
            }
        }),
        json!({
            "type":"function",
            "function":{
                "name":"task.plan.set",
                "description":"Replace the personal plan, not team tasks. Keep existing ids. Omitted items are deleted. If unsure what exists, call task_plan_get first. Blocked items need blocked_reason.",
                "parameters":{
                    "type":"object",
                    "additionalProperties":false,
                    "required":["items"],
                    "properties":{
                        "expected_revision":{"type":"integer","minimum":0,"description":"Omit to use the last visible plan revision. Without one, only creation is allowed."},
                        "items":{
                            "type":"array",
                            "maxItems":MAX_PLAN_ITEMS,
                            "items":{
                                "type":"object",
                                "additionalProperties":false,
                                "required":["title"],
                                "properties":{
                                    "id":{"type":"string","format":"uuid"},
                                    "title":{"type":"string","minLength":1,"maxLength":MAX_PLAN_TITLE_BYTES},
                                    "detail":{"type":"string","maxLength":MAX_PLAN_DETAIL_BYTES,"default":""},
                                    "status":{"type":"string","enum":["pending","in_progress","done","blocked"],"default":"pending"},
                                    "depends_on":{"type":"array","maxItems":MAX_PLAN_DEPENDENCIES,"uniqueItems":true,"items":{"type":"string","format":"uuid"}},
                                    "revision":{"type":"integer","minimum":0,"description":"Item revision only. Omit when writing."},
                                    "blocked_reason":{"type":"string","maxLength":MAX_PLAN_BLOCKED_BYTES,"description":"Required nonempty when status is blocked; ignored/cleared otherwise."},
                                    "waiting_for":{"type":"string","maxLength":MAX_PLAN_BLOCKED_BYTES,"description":"Optional dependency when blocked."},
                                    "waiting_on":{"type":"string","maxLength":MAX_PLAN_BLOCKED_BYTES,"deprecated":true,"description":"Deprecated input alias for waiting_for; output is always waiting_for."},
                                    "unblock_condition":{"type":"string","maxLength":MAX_PLAN_BLOCKED_BYTES,"description":"Optional condition to resume."}
                                }
                            }
                        }
                    }
                }
            }
        }),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanGetArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanSetArgs {
    #[serde(default)]
    expected_revision: u64,
    items: Vec<crate::plan::PlanItemInput>,
}

pub(super) async fn call_plan_tool(
    runtime: &std::sync::Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    mut args: Value,
) -> Result<(), crate::wire::RpcError> {
    runtime.wait_control(session, run, step.id).await?;
    if slot.name == "task.plan.set"
        && let Some(revision) = step.versions.plan_revision
        && let Some(fields) = args.as_object_mut()
    {
        fields
            .entry("expected_revision")
            .or_insert_with(|| json!(revision));
    }
    let (risk, summary) = match slot.name.as_str() {
        "task.plan.get" => ("allow", "leader personal plan read"),
        "task.plan.set" => ("allow", "leader personal plan replacement"),
        _ => return Err(crate::wire::RpcError::invalid_params("unknown plan tool")),
    };
    let plan_hash = plan_hash(&slot.name, &args);
    let plan = json!({
        "call_id": slot.call_id,
        "name": slot.name,
        "arguments": args,
        "risk": risk,
        "risk_reasons": ["leader plan tool; no approval or external execution"],
        "summary": summary,
        "plan_hash": plan_hash,
    });
    runtime
        .append(
            session,
            "tool.intent",
            json!({
                "run_id": run,
                "step_id": step.id,
                "call_id": slot.call_id,
                "plan": plan,
                "plan_hash": plan_hash,
            }),
        )
        .await?;
    runtime
        .append(
            session,
            "tool.started",
            json!({
                "run_id": run,
                "step_id": step.id,
                "call_id": slot.call_id,
                "generation": runtime.generation,
                "plan_hash": plan_hash,
                "meaning": "plan tool executes only the session plan table",
            }),
        )
        .await?;

    let old_plan = if slot.name == "task.plan.set" {
        runtime.db(move |store| store.plan(session)).await.ok()
    } else {
        None
    };
    let (mut outcome, format_error) =
        execute(runtime, session, run, step, slot, &plan_hash, args).await;
    // The pre-write audit snapshot is useful only if it matches the rejected write's revision.
    if outcome.result["code"] == "plan_revision_conflict"
        && let Some(plan) = old_plan.as_ref()
        && outcome.result["current_revision"] == plan.revision
    {
        let remaining = plan
            .items
            .iter()
            .filter(|item| item.status != "done")
            .count();
        outcome.result["remaining_items"] = json!(remaining);
        if remaining == 0 {
            outcome.result["hint"] = json!(format!(
                "Plan unchanged. No unfinished items. To start a new plan, use expected_revision={}.",
                plan.revision
            ));
        }
    }
    let layer_failure = outcome.status == "failed";
    let audited_plan = if slot.name == "task.plan.set" && outcome.status == "completed" {
        serde_json::from_value::<crate::plan::Plan>(outcome.result.clone()).ok()
    } else {
        None
    };
    let settled = runtime
        .settle(session, slot, outcome, layer_failure, format_error)
        .await;
    if settled.is_ok()
        && let Some(plan) = audited_plan
    {
        audit_tasknode(runtime, session, old_plan.as_ref(), &plan).await;
    }
    settled
}

/// Best-effort audit after the plan SQL transaction and tool.result settlement.
/// Journal failure never rolls back or retries the plan write; SQL is the fact.
async fn audit_tasknode(
    runtime: &std::sync::Arc<RuntimeService>,
    session: Uuid,
    old: Option<&crate::plan::Plan>,
    plan: &crate::plan::Plan,
) {
    let mut counts = std::collections::BTreeMap::new();
    counts.insert("total", plan.items.len() as u64);
    for status in ["pending", "in_progress", "done", "blocked"] {
        counts.insert(
            status,
            plan.items
                .iter()
                .filter(|item| item.status == status)
                .count() as u64,
        );
    }
    for item in &plan.items {
        let _ = runtime
            .append(
                session,
                "tasknode.updated",
                json!({
                    "revision":plan.revision,
                    "node_id":item.id,
                    "status":item.status,
                    "order_index":item.order_index,
                    "counts":counts.clone(),
                }),
            )
            .await;
    }
    if let Some(old) = old {
        for item in &old.items {
            if plan.items.iter().any(|current| current.id == item.id) {
                continue;
            }
            let _ = runtime
                .append(
                    session,
                    "tasknode.updated",
                    json!({
                        "revision":plan.revision,
                        "node_id":item.id,
                        "status":"deleted",
                        "order_index":item.order_index,
                        "counts":counts,
                    }),
                )
                .await;
        }
    }
}

async fn execute(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    plan_hash: &str,
    args: Value,
) -> (ToolOutcome, bool) {
    match slot.name.as_str() {
        "task.plan.get" => {
            if serde_json::from_value::<PlanGetArgs>(args).is_err() {
                return (invalid_arguments(), true);
            }
            let query = runtime.db(move |store| store.plan(session));
            match guarded_data(
                runtime,
                session,
                run,
                step.id,
                slot.call_id,
                DataGuard {
                    plan_hash,
                    write: false,
                    timeout: PLAN_TOOL_TIMEOUT,
                },
                query,
            )
            .await
            {
                Err(outcome) => (outcome, false),
                Ok(Ok(plan)) => (success("read", plan), false),
                Ok(Err(error)) => (failure(error, false), false),
            }
        }
        "task.plan.set" => {
            let parsed: PlanSetArgs = match serde_json::from_value(args) {
                Ok(parsed) => parsed,
                Err(_) => return (invalid_arguments(), true),
            };
            if parsed.items.len() > MAX_PLAN_ITEMS {
                return (invalid_items(), true);
            }
            let expected = parsed.expected_revision;
            let items = parsed.items;
            let query = runtime.db(move |store| store.set_plan(session, Some(expected), &items));
            match guarded_data(
                runtime,
                session,
                run,
                step.id,
                slot.call_id,
                DataGuard {
                    plan_hash,
                    write: true,
                    timeout: PLAN_TOOL_TIMEOUT,
                },
                query,
            )
            .await
            {
                Err(outcome) => (outcome, false),
                Ok(Ok(plan)) => (success("write", plan), false),
                Ok(Err(error)) => {
                    let format_error = error.code == -32602;
                    (failure(error, true), format_error)
                }
            }
        }
        _ => (invalid_arguments(), true),
    }
}

/// Plan tools share the normal turn deadline and cancellation admission, but a
/// local SQLite write is not externally interruptible. Before dispatch we can
/// safely refuse; after dispatch we await the actual transaction result and
/// report that rather than pretending the write was cancelled.
pub(super) struct DataGuard<'a> {
    pub(super) plan_hash: &'a str,
    pub(super) write: bool,
    /// Caller-owned resource boundary. `team.wait` uses its requested wait
    /// window plus a margin; local plan writes use the short default.
    pub(super) timeout: Duration,
}

pub(super) async fn guarded_data<F, T>(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step_id: Uuid,
    call_id: Uuid,
    guard: DataGuard<'_>,
    future: F,
) -> Result<Result<T, crate::wire::RpcError>, ToolOutcome>
where
    F: Future<Output = Result<T, crate::wire::RpcError>>,
{
    if let Err(error) = runtime.wait_control(session, run, step_id).await {
        return Err(failure(error, false));
    }
    #[cfg(test)]
    wait_plan_test_gate(session, 1).await;
    let cancel = match runtime.token(session, run) {
        Ok(token) => token,
        Err(error) => return Err(failure(error, false)),
    };
    let timeout = guard.timeout;
    let not_after = Instant::now() + timeout;
    if cancel.is_cancelled() {
        return Err(interrupted("cancelled"));
    }
    if Instant::now() >= not_after {
        return Err(interrupted("timeout"));
    }

    // Reuse the normal one-shot admission boundary. The permit is consumed
    // synchronously before SQLite is dispatched.
    {
        let mut c = runtime.lock();
        if let Some(owner) = c
            .sessions
            .get_mut(&session)
            .and_then(|s| s.owner.as_mut())
            .filter(|o| o.run == run && o.step == Some(step_id))
        {
            owner.permits.insert(call_id, guard.plan_hash.to_owned());
        }
    }
    let start = runtime.tool_start(
        session,
        run,
        step_id,
        call_id,
        guard.plan_hash.to_owned(),
        false,
    );
    if start().is_err() {
        return Err(interrupted("admission_revoked"));
    }

    // Admission may have consumed time. Sample again so a deadline that passed
    // while waiting cannot be extended by the start gate.
    let not_after = Instant::now() + timeout;
    if cancel.is_cancelled() {
        return Err(interrupted("cancelled"));
    }
    if Instant::now() >= not_after {
        return Err(interrupted("timeout"));
    }

    #[cfg(test)]
    wait_plan_test_gate(session, 2).await;
    let execute = future;
    tokio::pin!(execute);
    let deadline = tokio::time::sleep_until(tokio::time::Instant::from_std(not_after));
    tokio::pin!(deadline);
    let result = tokio::select! {
        result = &mut execute => result,
        _ = cancel.cancelled() => {
            if guard.write {
                // SQLite may already have committed. Await the real result so
                // cancellation cannot turn a known write into a false none.
                execute.await
            } else {
                return Err(interrupted("cancelled"));
            }
        }
        _ = &mut deadline => {
            // Do not abandon a dispatched write; await the short transaction's
            // actual result. A local tool timeout is not a session budget block.
            if guard.write {
                execute.await
            } else {
                return Err(interrupted("timeout"));
            }
        }
    };
    Ok(result)
}

fn interrupted(code: &str) -> ToolOutcome {
    ToolOutcome {
        status: "interrupted".into(),
        result: json!({"code":code,"not_executed":true}),
        effect: "none".into(),
        artifacts: Vec::new(),
    }
}

fn success(effect: &str, plan: crate::plan::Plan) -> ToolOutcome {
    ToolOutcome {
        status: "completed".into(),
        result: serde_json::to_value(plan)
            .unwrap_or_else(|_| json!({"code":"plan_encoding_failed"})),
        effect: effect.into(),
        artifacts: Vec::new(),
    }
}

fn invalid_arguments() -> ToolOutcome {
    ToolOutcome {
        status: "failed".into(),
        result: json!({"code":"invalid_plan_arguments","format_error":true}),
        effect: "none".into(),
        artifacts: Vec::new(),
    }
}

fn invalid_items() -> ToolOutcome {
    ToolOutcome {
        status: "failed".into(),
        result: json!({"code":"invalid_plan_items","format_error":true}),
        effect: "none".into(),
        artifacts: Vec::new(),
    }
}

pub(super) fn failure(error: crate::wire::RpcError, write: bool) -> ToolOutcome {
    if write && error.code == crate::wire::STORAGE_ERROR {
        // The transaction may have committed before the error became visible.
        // Keep the existing unknown-effect semantics rather than claiming no
        // write; settle() will flag the session for review.
        return ToolOutcome {
            status: "unknown".into(),
            result: json!({"code":"plan_storage_uncertain"}),
            effect: "unknown".into(),
            artifacts: Vec::new(),
        };
    }
    let code = if error.code == crate::wire::CONFLICT
        && error
            .data
            .as_ref()
            .and_then(|data| data.get("current_revision"))
            .is_some()
    {
        "plan_revision_conflict"
    } else if error.code == -32602 {
        "invalid_plan_items"
    } else if error.code == crate::wire::CONFLICT {
        "plan_conflict"
    } else {
        "plan_storage_error"
    };
    let mut result = json!({"code": code});
    if code == "plan_revision_conflict"
        && let Some(current) = error
            .data
            .as_ref()
            .and_then(|data| data.get("current_revision"))
    {
        result["current_revision"] = current.clone();
        result["hint"] = json!(
            "Plan unchanged. Call task_plan_get, merge your changes, then resubmit all items without expected_revision."
        );
    }
    ToolOutcome {
        status: "failed".into(),
        result,
        effect: "none".into(),
        artifacts: Vec::new(),
    }
}

pub(super) fn plan_hash(name: &str, args: &Value) -> String {
    let bytes = serde_json::to_vec(&json!({"name": name, "arguments": args})).unwrap_or_default();
    format!("{:x}", Sha256::digest(bytes))
}
