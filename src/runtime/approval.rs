//! Runtime approval responsibilities.
use super::*;

pub(super) enum ApprovalRoute {
    Allow,
    Rule {
        category: &'static str,
        reason: &'static str,
    },
    Human(&'static str),
}

pub(super) struct ApprovalOutcome {
    pub allowed: bool,
    pub human: bool,
    pub format_rejected: bool,
}

pub(super) const APPROVAL_DENIED_MESSAGE: &str = "Operator denied this operation. It was not executed. Do not retry the same or an equivalent action; wait for the user's direction or adjust based on user feedback.";

/// Consecutive tool-call format errors tolerated before approvals are routed to
/// the operator. Any validly parsed tool result resets the pre-escalation streak.
pub(super) const FORMAT_FAILURE_ESCALATION_THRESHOLD: u32 = 5;

const MAX_SESSION_GRANTS: usize = 128;
const MAX_TOOL_SOURCE_ID_BYTES: usize = 160;
const MAX_EXTERNAL_INSPECT_DEPTH: usize = 8;
const MAX_EXTERNAL_INSPECT_ITEMS: usize = 64;

/// Runtime-authoritative tool origin metadata attached to plans and audits.
/// Never derived from model tool arguments and distinct from approval decision `source`.
pub(super) fn tool_source_value(kind: &str, id: &str, location: &str) -> Value {
    json!({
        "kind": kind,
        "id": id,
        "location": location,
    })
}

pub(super) fn is_external_tool_name(name: &str) -> bool {
    (name.starts_with("plugin_") && name.contains("__"))
        || (name.starts_with("mcp__") && name.len() > 5)
}

// Explicit operator inspection only. These are exact values, not redacted
// strings. Never use this DTO in a push, session state or a bulk response.
const INSPECTION_BYTES: usize = 48 * 1024;

fn inspect_str(text: &str, allow_lines: bool) -> Option<&str> {
    (text.len() <= INSPECTION_BYTES && !text.chars().any(|c| {
        (c.is_control() && !(allow_lines && matches!(c, '\n' | '\t')))
            || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    })).then_some(text)
}

fn inspect_text(value: &Value, allow_lines: bool) -> Option<&str> {
    inspect_str(value.as_str()?, allow_lines)
}

fn validate_tool_source(value: &Value) -> Option<Value> {
    let obj = value.as_object()?;
    if obj.len() != 3 {
        return None;
    }
    let kind = obj
        .get("kind")?
        .as_str()
        .filter(|kind| matches!(*kind, "workspace" | "internal" | "plugin" | "mcp"))?;
    let id = inspect_text(obj.get("id")?, false)
        .filter(|id| !id.trim().is_empty() && id.len() <= MAX_TOOL_SOURCE_ID_BYTES)?;
    let location = obj
        .get("location")?
        .as_str()
        .filter(|location| matches!(*location, "local" | "remote" | "external"))?;
    Some(tool_source_value(kind, id, location))
}

fn inspect_json_value(value: &Value, remaining: &mut usize, depth: usize) -> Option<Value> {
    if depth > MAX_EXTERNAL_INSPECT_DEPTH {
        return None;
    }
    match value {
        Value::Null => {
            *remaining = remaining.checked_sub(4)?;
            Some(Value::Null)
        }
        Value::Bool(b) => {
            *remaining = remaining.checked_sub(if *b { 4 } else { 5 })?;
            Some(Value::Bool(*b))
        }
        Value::Number(n) => {
            let encoded = n.to_string();
            *remaining = remaining.checked_sub(encoded.len() + 1)?;
            Some(Value::Number(n.clone()))
        }
        Value::String(_) => {
            let text = inspect_text(value, true)?;
            *remaining = remaining.checked_sub(text.len() + 3)?;
            Some(Value::String(text.to_owned()))
        }
        Value::Array(items) => {
            if items.len() > MAX_EXTERNAL_INSPECT_ITEMS {
                return None;
            }
            *remaining = remaining.checked_sub(2)?;
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(inspect_json_value(item, remaining, depth + 1)?);
            }
            Some(Value::Array(out))
        }
        Value::Object(map) => {
            if map.len() > MAX_EXTERNAL_INSPECT_ITEMS {
                return None;
            }
            *remaining = remaining.checked_sub(2)?;
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let key =
                    inspect_str(k, false).filter(|key| !key.is_empty() && key.len() <= 128)?;
                *remaining = remaining.checked_sub(key.len() + 4)?;
                out.insert(key.to_owned(), inspect_json_value(v, remaining, depth + 1)?);
            }
            Some(Value::Object(out))
        }
    }
}

fn session_grant_keys_for_plan(plan: &Value) -> Option<Vec<state::SessionGrantKey>> {
    let tool_name = plan.get("name")?.as_str()?;
    let source = validate_tool_source(plan.get("tool_source")?)?;
    let source_kind = source["kind"].as_str()?;
    let source_id = source["id"].as_str()?;
    let workspace = source_kind == "workspace"
        && ((source["location"] == "local" && source_id == "local")
            || (source["location"] == "remote"
                && source_id.starts_with("ssh:")
                && source_id.len() > 4));
    let key = |name: &str| state::SessionGrantKey {
        source_kind: source_kind.to_owned(),
        source_id: source_id.to_owned(),
        tool_name: name.to_owned(),
    };
    match tool_name {
        // Grant flags come from WorkspacePolicy, never from tool arguments
        // or the operator-facing command description. The runtime is scoped
        // to one immutable workspace; SSH keys include the connection ID.
        "command.execute" | "job.start"
            if workspace
                && plan["permission_mode"] == "workspace-write"
                && plan["risk"] == "manual"
                && plan["workspace_network_grant"] == true
                && plan["command_escalation"]["scope"] == "network" =>
        {
            Some(vec![key("workspace.network")])
        }
        "command.execute" | "job.start"
            if workspace
                && plan["permission_mode"] == "workspace-write"
                && plan["risk"] == "ask"
                && plan["command_escalation"].is_null() =>
        {
            // A sandboxed command can require either or both independent permissions.
            let mut keys = Vec::with_capacity(2);
            if plan["workspace_git_grant"] == true {
                keys.push(key("workspace.nested_git"));
            }
            if plan["workspace_files_grant"] == true {
                keys.push(key("workspace.project_files"));
            }
            (!keys.is_empty()).then_some(keys)
        }
        "plugin_browser__browser" if source_kind == "plugin" && source_id == "browser" => {
            let origin = super::plugin_tools::browser_origin(&plan["arguments"])?;
            if plan["origin_grant"] != origin {
                return None;
            }
            Some(vec![key(&format!("{tool_name}@{origin}"))])
        }
        "web.read" if source_kind == "internal" && source_id == "web_read" => {
            Some(vec![key(tool_name)])
        }
        "web.search" if source_kind == "internal" && source_id.starts_with("web_search:") => {
            Some(vec![key(tool_name)])
        }
        name if name.starts_with("mcp__")
            && name.len() > 5
            && source_kind == "mcp"
            && plan
                .get("mcp")
                .and_then(|meta| meta.get("read_only"))
                .and_then(Value::as_bool)
                == Some(true) =>
        {
            Some(vec![key(name)])
        }
        _ => None,
    }
}

fn session_grant_keys_for_route(
    plan: &Value,
    mode: crate::permission::PermissionMode,
    reason: &str,
) -> Option<Vec<state::SessionGrantKey>> {
    if matches!(plan["name"].as_str(), Some("command.execute" | "job.start")) {
        if !mode.is_workspace_write() {
            return None;
        }
        return session_grant_keys_for_plan(plan);
    }
    if plan["risk"] == "manual"
        || mode == crate::permission::PermissionMode::ReadOnly
        || (plan["permission_mode"] == "workspace-write" && !mode.is_workspace_write())
        || !matches!(
            reason,
            "human_approval_required" | "session_permission_policy" | "mcp_approval_policy"
        )
    {
        return None;
    }
    session_grant_keys_for_plan(plan)
}

fn session_grant_keys_for_request(
    request: &Value,
    mode: crate::permission::PermissionMode,
) -> Option<Vec<state::SessionGrantKey>> {
    if request["force_manual"] == true {
        return None;
    }
    session_grant_keys_for_route(
        &request["plan"],
        mode,
        request["fallback_reason"].as_str().unwrap_or_default(),
    )
}

impl state::Session {
    pub(super) fn has_grants(&self, keys: &[state::SessionGrantKey]) -> bool {
        !keys.is_empty() && keys.iter().all(|key| self.session_grants.contains(key))
    }

    fn can_remember_grants(&self, keys: &[state::SessionGrantKey]) -> bool {
        let missing = keys
            .iter()
            .filter(|key| !self.session_grants.contains(*key))
            .count();
        self.session_grants.len() + missing <= MAX_SESSION_GRANTS
    }

    fn remember_grants(&mut self, keys: Vec<state::SessionGrantKey>) -> bool {
        // Never retain only part of a combined approval at the session limit.
        if !self.can_remember_grants(&keys) {
            return false;
        }
        self.session_grants.extend(keys);
        true
    }
}

pub(super) fn inspection(plan: &Value) -> Option<Value> {
    let args = plan.get("arguments")?.as_object()?;
    let text = |key: &str| inspect_text(args.get(key)?, false).filter(|s| !s.trim().is_empty());
    let wire_name = plan["name"].as_str()?;
    let name = wire_name.strip_prefix("root.").unwrap_or(wire_name);
    let mut display = json!({});
    if let Some(source) = plan.get("tool_source").filter(|value| !value.is_null()) {
        display["tool_source"] = validate_tool_source(source)?;
    }
    if let Some(root) = plan.get("root") {
        let id = Uuid::parse_str(root["root_id"].as_str()?).ok()?;
        let path = inspect_text(&root["root_path"], false)?;
        if !std::path::Path::new(path).is_absolute()
            || args.get("root_id")?.as_str()? != id.to_string()
        {
            return None;
        }
        display["root"] = json!({"id":id,"path":path});
    } else if args.contains_key("root_id") || wire_name.starts_with("root.") {
        return None;
    }
    if name.starts_with("ssh.") && name != "ssh.sources" {
        let ssh = plan.get("ssh")?;
        let field = |key: &str| inspect_text(&ssh[key], false).filter(|s| !s.trim().is_empty());
        let (host, user, connection_id) = (field("host")?, field("user")?, field("connection_id")?);
        let port = ssh["port"]
            .as_u64()
            .filter(|port| (1..=65535).contains(port))?;
        if text("connection_id")? != connection_id {
            return None;
        }
        display["ssh"] = json!({"host":host,"port":port,"user":user,"id":connection_id});
    }
    match name {
        "command.execute" | "job.start" => {
            let scripts = args
                .get("scripts")?
                .as_array()
                .filter(|s| (1..=64).contains(&s.len()))?;
            let cwds = plan["command_cwds"]
                .as_array()
                .filter(|cwds| cwds.len() == scripts.len())?;
            let boundaries = plan["command_execution_boundaries"]
                .as_array()
                .filter(|values| values.len() == scripts.len())?;
            let network_flags = match plan.get("command_network_access") {
                Some(value) if !value.is_null() => {
                    let flags = value
                        .as_array()
                        .filter(|items| items.len() == scripts.len())?;
                    let mut parsed = Vec::with_capacity(flags.len());
                    for flag in flags {
                        parsed.push(flag.as_bool()?);
                    }
                    Some(parsed)
                }
                _ => None,
            };
            let mut remaining = INSPECTION_BYTES;
            let escalation_scope = match plan.get("command_escalation") {
                Some(esc) if !esc.is_null() => {
                    let scope = esc
                        .get("scope")?
                        .as_str()
                        .filter(|s| matches!(*s, "network" | "host" | "host_once"))?;
                    let justification =
                        inspect_text(esc.get("justification")?, false).filter(|s| {
                            !s.trim().is_empty()
                                && s.chars().count()
                                    <= crate::tools::MAX_ESCALATION_JUSTIFICATION_CHARS
                        })?;
                    if args.get("escalate").and_then(Value::as_str) != Some(scope)
                        || args
                            .get("justification")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            != Some(justification)
                    {
                        return None;
                    }
                    remaining = remaining.checked_sub(justification.len() + scope.len())?;
                    display["escalation"] = json!({"scope": scope, "justification": justification});
                    Some(scope)
                }
                _ => {
                    if args.get("escalate").is_some_and(|v| !v.is_null())
                        || args.get("justification").is_some_and(|v| !v.is_null())
                    {
                        return None;
                    }
                    None
                }
            };
            if escalation_scope == Some("host_once") {
                if wire_name != "command.execute"
                    || scripts.len() != 1
                    || plan["risk"] != "manual"
                    || !matches!(
                        plan["permission_mode"].as_str(),
                        Some("workspace-write" | "danger-full-access")
                    )
                    || display["tool_source"]["kind"] != "workspace"
                {
                    return None;
                }
                let uid = u32::try_from(plan["host_once"]["uid"].as_u64()?).ok()?;
                let timeout_ms = plan["host_once"]["timeout_ms"]
                    .as_u64()
                    .filter(|ms| *ms > 0)?;
                display["escalation"]["host_uid"] = json!(uid);
                display["escalation"]["timeout_ms"] = json!(timeout_ms);
            } else if !plan["host_once"].is_null() {
                return None;
            }
            match escalation_scope {
                Some("host" | "network" | "host_once") => {
                    let flags = network_flags.as_ref()?;
                    if !flags.iter().all(|allowed| *allowed) {
                        return None;
                    }
                }
                None => {
                    if network_flags
                        .as_ref()
                        .is_some_and(|flags| flags.iter().any(|allowed| *allowed))
                    {
                        return None;
                    }
                }
                _ => return None,
            }
            let mut commands = Vec::new();
            for (idx, ((script, cwd), boundary)) in
                scripts.iter().zip(cwds).zip(boundaries).enumerate()
            {
                let execution_boundary = boundary.as_str().filter(|b| {
                    matches!(
                        *b,
                        "host_no_os_sandbox"
                            | "bubblewrap_runtime_only"
                            | "bubblewrap_read_only_workspace"
                            | "bubblewrap_read_only_workspace_view"
                            | "bubblewrap_writable_workspace"
                            | "bubblewrap_writable_cwd_only"
                            | "bubblewrap_writable_bash_workspace"
                            | "bubblewrap_workspace_repositories"
                            | "bubblewrap_bash_workspace_repositories"
                            | "bubblewrap_project_files"
                            | "bubblewrap_project_files_and_git"
                            | "bubblewrap_writable_bash_cwd_only"
                            | "bubblewrap_masked_host"
                    )
                })?;
                match escalation_scope {
                    Some("host") if execution_boundary != "bubblewrap_masked_host" => return None,
                    Some("host_once") if execution_boundary != "host_no_os_sandbox" => return None,
                    Some("network")
                        if matches!(
                            execution_boundary,
                            "host_no_os_sandbox" | "bubblewrap_masked_host"
                        ) =>
                    {
                        return None;
                    }
                    None if execution_boundary == "bubblewrap_masked_host" => return None,
                    _ => {}
                }
                let executor =
                    inspect_text(&script["executor"], false).filter(|s| !s.trim().is_empty())?;
                let cwd = inspect_text(cwd, false)
                    .filter(|s| std::path::Path::new(s).is_absolute() || s.starts_with('/'))?;
                let mut argv = Vec::new();
                for arg in script["args"].as_array()?.iter() {
                    let arg = inspect_text(arg, true)?;
                    remaining = remaining.checked_sub(arg.len() + 3)?;
                    argv.push(arg);
                }
                remaining = remaining.checked_sub(executor.len() + cwd.len())?;
                let env_overrides = script
                    .get("env")
                    .is_some_and(|env| env.as_object().is_some_and(|env| !env.is_empty()));
                if escalation_scope == Some("host_once") && env_overrides {
                    return None;
                }
                let mut item = json!({"executor":executor,"argv":argv,"cwd":cwd,"env_overrides":env_overrides,"execution_boundary":execution_boundary});
                if let Some(id) = script.get("id") {
                    item["id"] = json!(inspect_text(id, false)?);
                }
                if idx + 1 < scripts.len() && script["continue_on_error"] == true {
                    item["continue_on_error"] = json!(true);
                }
                if let Some(flags) = &network_flags {
                    item["network_access"] = json!(flags[idx]);
                }
                commands.push(item);
            }
            display["commands"] = commands.into();
        }
        "ssh.exec" => {
            let command =
                inspect_text(args.get("command")?, true).filter(|s| !s.trim().is_empty())?;
            display["commands"] = json!([{"command":command}]);
        }
        "file.read" | "file.write" | "file.edit" | "document.write" | "image.read" | "ssh.read"
        | "ssh.list" | "ssh.write" => {
            display["arguments"]["path"] = json!(text("path")?);
            if args.get("source").is_some_and(|v| !v.is_null()) {
                display["arguments"]["source"] = json!(text("source")?);
            }
        }
        "file.list" | "file.glob" | "file.search" => {
            display["arguments"]["path"] = json!(if args.get("path").is_none_or(Value::is_null) {
                "."
            } else {
                text("path")?
            });
            for key in ["pattern", "query", "glob"] {
                if args.get(key).is_some_and(|v| !v.is_null()) {
                    display["arguments"][key] = json!(text(key)?);
                }
            }
        }
        "document.inspect" => {
            let key = if args.get("document_id").is_some_and(|v| !v.is_null()) {
                "document_id"
            } else {
                "path"
            };
            display["arguments"][key] = json!(text(key)?);
        }
        "web.read" => {
            let url = text("url")?;
            let request =
                crate::web_read::WebReadRequest::parse(&serde_json::to_string(args).ok()?).ok()?;
            // Inspect and allow only the exact URL frozen for execution. The
            // parser rejects userinfo and strips fragments; neither belongs here.
            if request.url() != url {
                return None;
            }
            display["arguments"]["url"] = json!(url);
        }
        "web.extract" => {
            let url = text("url")?;
            let request =
                crate::web_read::WebReadRequest::parse(&json!({"url":url}).to_string()).ok()?;
            if request.url() != url {
                return None;
            }
            display["arguments"] = json!({"url":url,"provider":text("provider_id")?});
        }
        "web.search" => {
            let queries = args
                .get("queries")?
                .as_array()
                .filter(|q| !q.is_empty() && q.len() <= 32)?;
            let mut remaining = INSPECTION_BYTES;
            let queries = queries
                .iter()
                .map(|query| {
                    let query = inspect_text(query, false)?;
                    remaining = remaining.checked_sub(query.len() + 3)?;
                    Some(query)
                })
                .collect::<Option<Vec<_>>>()?;
            display["arguments"] = json!({"queries":queries,"provider":text("provider_id")?});
        }
        "help" | "document.capabilities" => {}
        external if is_external_tool_name(external) => {
            let (kind, source_id) = {
                let source = display.get("tool_source")?.as_object()?;
                (
                    source.get("kind")?.as_str()?.to_owned(),
                    source.get("id")?.as_str()?.to_owned(),
                )
            };
            let expected_kind = if external.starts_with("plugin_") {
                "plugin"
            } else {
                "mcp"
            };
            if kind != expected_kind {
                return None;
            }
            let meta = plan.get(expected_kind).and_then(Value::as_object);
            let tool_name = match meta.and_then(|m| m.get("tool")) {
                Some(raw) => inspect_text(raw, false)
                    .filter(|s| !s.trim().is_empty() && s.len() <= 120)?
                    .to_owned(),
                None => {
                    let rest = if expected_kind == "mcp" {
                        external.rsplit_once("__").map(|(_, rest)| rest)?
                    } else {
                        external.split_once("__").map(|(_, rest)| rest)?
                    };
                    inspect_text(&Value::String(rest.to_owned()), false)
                        .filter(|s| !s.trim().is_empty() && s.len() <= 120)?;
                    rest.to_owned()
                }
            };
            let read_only = meta
                .and_then(|m| m.get("read_only"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut remaining = INSPECTION_BYTES / 2;
            let sanitized_args =
                inspect_json_value(&Value::Object(args.clone()), &mut remaining, 0)?;
            display["external_tool"] = json!({
                "kind": kind,
                "source_id": source_id,
                "tool_name": tool_name,
                "read_only": read_only,
            });
            if kind == "plugin" {
                display["execution_boundary"] = json!("host_plugin_no_os_sandbox");
                if let Some(origin) = plan.get("origin_grant") {
                    session_grant_keys_for_plan(plan)?;
                    display["origin_grant"] = origin.clone();
                }
            }
            display["arguments"] = sanitized_args;
        }
        _ => return None,
    }
    // Check the combined encoded size, not only raw argv or individual fields.
    (serde_json::to_vec(&display).ok()?.len() <= INSPECTION_BYTES).then_some(display)
}

// The queue summary and the exact inspection can arrive in either order.
// Both must identify the requester as recorded when the approval was created.
fn copy_approval_identity(request: &Value, target: &mut Value) {
    target["tool"] = json!(
        request["plan"]["name"]
            .as_str()
            .filter(|name| name.len() <= 120)
    );
    if let Some(id) = request["member_id"].as_str() {
        target["member_id"] = json!(id);
        target["member_name"] = request["member_name"].clone();
    }
}

fn approval_inspection(request: &Value) -> Option<Value> {
    let mut display = inspection(&request["plan"])?;
    if request["member_id"].is_string() {
        copy_approval_identity(request, &mut display);
        if serde_json::to_vec(&display).ok()?.len() > INSPECTION_BYTES {
            return None;
        }
    }
    Some(display)
}

fn with_purpose(mut display: Value, purpose: Option<&str>) -> Option<Value> {
    if let Some(purpose) = purpose.filter(|text| !text.trim().is_empty() && text.len() <= 320) {
        let purpose = json!(purpose);
        if inspect_text(&purpose, false).is_some() {
            display["description"] = purpose;
            if serde_json::to_vec(&display).ok()?.len() > INSPECTION_BYTES {
                display.as_object_mut()?.remove("description");
            }
        }
    }
    Some(display)
}

// Approval labels are decoration: never feed them back into the frozen
// plan, risk evaluation, or command arguments. An unmarked owning snapshot
// retains its historical UI, even in a mixed-generation test/import.
fn response_snapshot_id(response: &JournalEvent) -> Option<Uuid> {
    Uuid::parse_str(response.payload["snapshot_event_id"].as_str()?).ok()
}

fn approval_snapshot_version(
    snapshot: &JournalEvent,
) -> Result<tool_description::Version, RpcError> {
    Ok(tool_description::Version::from_marker(&snapshot.payload)?
        .unwrap_or(tool_description::Version::RequiredV1))
}

fn approval_title_version(
    history: &[JournalEvent],
    response: Option<&JournalEvent>,
) -> Result<tool_description::Version, RpcError> {
    if let Some(id) = response.and_then(response_snapshot_id)
        && let Some(snapshot) = history
            .iter()
            .find(|e| e.kind == "request.snapshot" && e.event_id == id)
    {
        return approval_snapshot_version(snapshot);
    }
    tool_description::Version::from_creation(
        history
            .first()
            .ok_or_else(|| problem("missing session creation"))?,
    )
}

fn human_approval_context(
    store: &mut Storage,
    session: Uuid,
    run: Uuid,
    step: Uuid,
) -> Result<(Value, tool_description::Version), RpcError> {
    let mut projection = ApprovalProjection::new();
    let mut creation = None;
    let mut versions = HashMap::new();
    let mut owner = None;
    let (run, step) = (json!(run), json!(step));
    // Keep only the label version of each snapshot. The last matching response
    // chooses its owner, so an unrelated snapshot cannot change the label.
    store.visit_state_history(session, true, |event, _| {
        projection.observe(event);
        if creation.is_none() {
            creation = Some(tool_description::Version::from_creation(event));
        }
        let p = &event.payload;
        match event.kind.as_str() {
            "request.snapshot" => {
                versions.insert(event.event_id, approval_snapshot_version(event));
            }
            "model.response"
                if p["purpose"] == "main" && p["run_id"] == run && p["step_id"] == step =>
            {
                owner = response_snapshot_id(event);
            }
            _ => {}
        }
    })?;
    let version = owner
        .and_then(|id| versions.remove(&id))
        .or(creation)
        .ok_or_else(|| problem("missing session creation"))??;
    Ok((projection.finish(), version))
}

pub(super) fn approval_purpose(
    slot: &CallSlot,
    version: tool_description::Version,
) -> Option<String> {
    tool_description::split(&slot.raw_arguments)
        .1
        .filter(|purpose| tool_description::display_title_allowed(&slot.name, purpose, version))
}

fn evaluation_inspection(
    store: &Storage,
    session: Uuid,
    id: Uuid,
) -> Result<Option<Value>, RpcError> {
    store.get_session(session)?;
    let history = store.observed_journal(session)?;
    let Some(evaluation) = history
        .iter()
        .find(|e| e.event_id == id)
        .filter(|e| e.kind == "audit.note" && e.payload["action"] == "approval_evaluation")
    else {
        return Err(RpcError::new(
            crate::wire::NOT_FOUND,
            "approval evaluation not found",
        ));
    };
    let p = &evaluation.payload;
    let (Some(run), Some(step), Some(call)) = (
        p["run_id"].as_str(),
        p["step_id"].as_str(),
        p["call_id"].as_str(),
    ) else {
        return Ok(None);
    };
    let mut intents = (0usize, None);
    let mut responses = (0usize, None);
    let mut evaluation_seq = None;
    for (index, event) in history.iter().enumerate() {
        let seq = index + 1;
        if event.event_id == id {
            evaluation_seq = Some(seq);
        }
        let row = &event.payload;
        if row["run_id"] != run || row["step_id"] != step {
            continue;
        }
        if event.kind == "tool.intent" && row["call_id"] == call {
            intents.0 += 1;
            intents.1 = Some((seq, row.clone()));
        }
        if event.kind == "model.response" && row["purpose"] == "main" {
            responses.0 += 1;
            responses.1 = Some((seq, event));
        }
    }
    let (Some(eval_seq), (1, Some((intent_seq, intent)))) = (evaluation_seq, intents) else {
        return Ok(None);
    };
    let plan = &intent["plan"];
    if intent_seq >= eval_seq
        || plan["call_id"] != call
        || p["tool"].as_str().is_some_and(|tool| plan["name"] != tool)
        || p["plan_hash"]
            .as_str()
            .is_some_and(|hash| plan["plan_hash"] != hash)
    {
        return Ok(None);
    }
    let purpose = if let (1, Some((response_seq, event))) = responses {
        if response_seq < intent_seq {
            let version = approval_title_version(&history, Some(event))?;
            let mut slots = durable_slots(store, event)
                .unwrap_or_default()
                .into_iter()
                .filter(|slot| slot.call_id.to_string() == call && plan["name"] == slot.name);
            slots
                .next()
                .filter(|_| slots.next().is_none())
                .and_then(|slot| approval_purpose(&slot, version))
        } else {
            None
        }
    } else {
        None
    };
    Ok(inspection(plan).and_then(|view| with_purpose(view, purpose.as_deref())))
}

// These reasons go directly to the operator; no model evaluation was started.
fn direct_human_fallback(code: &str) -> bool {
    matches!(
        code,
        "core_manual_policy"
            | "core_policy_not_ask"
            | "format_failure_escalation"
            | "cross_workspace_policy"
            | "session_permission_policy"
            | "human_approval_required"
            | "ai_approval_disabled"
            | "plugin_write_policy"
            | "mcp_approval_policy"
    )
}

fn public_fallback(value: &Value) -> Option<&str> {
    value.as_str().filter(|code| {
        direct_human_fallback(code)
            || matches!(
                *code,
                "approval_snapshot_unavailable"
                    | "approval_request_failed_or_admission_refused"
                    | "auto_approval_tool_calls_forbidden"
                    | "invalid_approval_output"
                    | "approval_high_risk"
                    | "approval_uncertain"
                    | "owner_generation_ended"
            )
    })
}

fn public_risks(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| {
            value.as_str().filter(|code| {
                matches!(
                    *code,
                    "command_without_os_sandbox"
                        | "command_escalated_network"
                        | "command_escalated_host"
                        | "command_escalated_host_once"
                        | "command_deletion"
                        | "workspace_mutation"
                        | "read_only_workspace_write_requires_approval"
                        | "danger_full_access_host_execution"
                        | "workspace_sandbox_git_metadata_requires_approval"
                        | "workspace_project_files"
                        | "workspace_project_files_and_git"
                        | "workspace_sandbox_sensitive_workspace_path"
                        | "workspace_sandbox_protected_workspace_overlap"
                        | "workspace_sandbox_scope_unsupported"
                        | "workspace_sandbox_unavailable"
                        | "workspace_sandbox_scan_timeout"
                        | "workspace_sandbox_protected_runtime_overlap"
                        | "workspace_sandbox_protected_path_unavailable"
                        | "os_sandboxed_workspace_command"
                        | "os_sandboxed_runtime_only_command"
                        | "os_sandboxed_read_only_workspace_command"
                        | "workspace_sandbox_command_not_supported"
                        | "os_sandboxed_working_directory_command"
                        | "external_search_query"
                        | "external_extract_url"
                        | "external_web_request"
                        | "workspace_read_only"
                        | "force_manual"
                        | "plugin_read_only"
                        | "plugin_write_requires_approval"
                        | "plugin_without_os_sandbox"
                        | "read_only_plugin_write_requires_approval"
                        | "external_mcp_tool"
                        | "mcp_read_only"
                        | "mcp_write_requires_approval"
                        | "mcp_without_os_sandbox"
                )
            })
        })
        .take(16)
        .collect()
}

fn approval_summary(record: &crate::journal::ApprovalRecord) -> Value {
    let request = &record.request;
    let mut request_summary = json!({
        "risk": request["plan"]["risk"].as_str().filter(|risk| risk.len() <= 16),
        "phase": "human",
        "fallback_reason": public_fallback(&request["fallback_reason"]),
        "risk_reasons": public_risks(&request["risk_reasons"]),
        "deadline_utc": request["deadline_utc"].as_str().filter(|deadline| deadline.len() <= 80),
    });
    copy_approval_identity(request, &mut request_summary);
    if let Some(tool_source) = validate_tool_source(&request["plan"]["tool_source"]) {
        request_summary["tool_source"] = tool_source;
    }
    json!({
        "id": record.id,
        "session_id": record.session_id,
        "call_id": record.call_id,
        "status": record.status,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
        "source": "human",
        "request": request_summary,
    })
}

// Bulk automatic history contains only policy facts; arbitrary rationale and
// exact inputs stay in the journal, not in this state projection.
pub(super) fn approval_evaluations(history: &[JournalEvent]) -> Vec<Value> {
    let mut intents = std::collections::HashMap::new();
    let key = |v: &Value| {
        Some((
            v["run_id"].as_str()?.to_owned(),
            v["step_id"].as_str()?.to_owned(),
            v["call_id"].as_str()?.to_owned(),
        ))
    };
    for (index, event) in history
        .iter()
        .enumerate()
        .filter(|(_, e)| e.kind == "tool.intent")
    {
        if let Some(key) = key(&event.payload) {
            intents
                .entry(key)
                .and_modify(|entry| *entry = None)
                .or_insert(Some((index, &event.payload["plan"])));
        }
    }
    history
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, event)| {
            event.kind == "audit.note" && event.payload["action"] == "approval_evaluation"
        })
        .take(50)
        .map(|(index, event)| {
            let p = &event.payload;
            let identity = key(p)
                .and_then(|id| intents.get(&id).copied().flatten())
                .filter(|(prior, _)| *prior < index)
                .map(|(_, plan)| plan);
            let fallback = p["fallback_reason"].as_str();
            let outcome = match fallback {
                Some(code) if direct_human_fallback(code) => "not_attempted",
                Some(_) => "human_fallback",
                None if p["category"] == "format_error" => "format_rejected",
                None if p["decision"] == "deny" => "denied",
                None if p["decision"] == "allow" => "allowed",
                None => "unknown",
            };
            let mut row = json!({"event_id":event.event_id,"created_at":event.created_at,"call_id":p["call_id"],
            "tool":p["tool"].as_str().or_else(|| identity?["name"].as_str()),
            "risk":p["risk"].as_str().or_else(|| identity?["risk"].as_str()),"outcome":outcome,
            "source":p["source"],"category":p["category"],"fallback_reason":public_fallback(&p["fallback_reason"]),"risk_reasons":public_risks(&p["risk_reasons"])});
            if let Some(tool_source) = validate_tool_source(&p["tool_source"])
                .or_else(|| identity.and_then(|plan| validate_tool_source(&plan["tool_source"])))
            {
                row["tool_source"] = tool_source;
            }
            if let Some(scope) = p["grant_scope"].as_str().filter(|scope| *scope == "session") {
                row["grant_scope"] = json!(scope);
            }
            row
        })
        .collect()
}

impl RuntimeService {
    pub async fn approvals(&self, session: Uuid) -> Result<Value, RpcError> {
        let records = self.db(move |s| s.list_approvals(session)).await?;
        Ok(json!({"session_id":session,"approvals":records}))
    }

    pub async fn approval_window(
        &self,
        session: Uuid,
        history: bool,
        before: Option<i64>,
    ) -> Result<Value, RpcError> {
        if history {
            let (approvals, next) = self
                .db(move |s| s.approval_history_page(session, before))
                .await?;
            return Ok(
                json!({"session_id":session,"approvals":approvals,"next_before":next.map(|n| n.to_string())}),
            );
        }
        let id = self
            .lock()
            .sessions
            .get(&session)
            .and_then(|s| s.pending_approval_id());
        let pending = self
            .db(move |store| {
                if let Some(id) = id {
                    store.approval_in_session(session, id)
                } else {
                    store.get_session(session)?;
                    Ok(None)
                }
            })
            .await?
            .filter(|record| record.status == "pending")
            .as_ref()
            .map(approval_summary);
        Ok(json!({"session_id":session,"pending":pending}))
    }

    pub async fn approval_status(&self, session: Uuid, id: Uuid) -> Result<Value, RpcError> {
        let approval = self
            .db(move |s| s.approval_in_session(session, id))
            .await?
            .as_ref()
            .map(approval_summary);
        Ok(json!({"session_id":session,"approval":approval}))
    }

    pub async fn inspect_approval(&self, session: Uuid, id: Uuid) -> Result<Value, RpcError> {
        let record = self
            .db(move |s| s.approval_in_session(session, id))
            .await?
            .ok_or_else(|| problem("approval not found in this session"))?;
        let purpose = if tool_description::Version::from_marker(&record.request)?
            == Some(tool_description::Version::OptionalV2)
        {
            record.request["display_description"].as_str()
        } else {
            record.request["display_description"]
                .as_str()
                .or_else(|| record.request["plan"]["arguments"]["description"].as_str())
        };
        let mut display =
            approval_inspection(&record.request).and_then(|view| with_purpose(view, purpose));
        if let (Some(display), Some(reason)) = (
            display.as_mut(),
            record
                .reason
                .as_deref()
                .filter(|reason| reason.len() <= 2048),
        ) {
            let reason = json!(reason);
            if inspect_text(&reason, true).is_some() {
                display["decision_note"] = reason;
                if serde_json::to_vec(display).is_ok_and(|bytes| bytes.len() > INSPECTION_BYTES) {
                    display
                        .as_object_mut()
                        .map(|view| view.remove("decision_note"));
                }
            }
        }
        let can_allow = record.status == "pending" && display.is_some();
        let can_remember_session = can_allow
            && self.lock().sessions.get(&session).is_some_and(|s| {
                !s.force_manual
                    && session_grant_keys_for_request(&record.request, s.permission_mode())
                        .is_some_and(|keys| s.can_remember_grants(&keys))
            });
        Ok(json!({
            "session_id": session,
            "approval_id": id,
            "can_allow": can_allow,
            "can_remember_session": can_remember_session,
            "display": display,
        }))
    }

    pub async fn inspect_approval_evaluation(
        &self,
        session: Uuid,
        id: Uuid,
    ) -> Result<Value, RpcError> {
        let display = self
            .db(move |s| evaluation_inspection(s, session, id))
            .await?;
        Ok(json!({"session_id":session,"evaluation_id":id,"can_allow":false,"display":display}))
    }

    pub async fn approve(
        self: &Arc<Self>,
        session: Uuid,
        approval_id: Uuid,
        approved: bool,
        reason: String,
    ) -> Result<Value, RpcError> {
        self.approve_with_summary(session, approval_id, approved, reason, false)
            .await
    }

    pub(crate) async fn approve_with_summary(
        self: &Arc<Self>,
        session: Uuid,
        approval_id: Uuid,
        approved: bool,
        reason: String,
        summary: bool,
    ) -> Result<Value, RpcError> {
        self.approve_with_options(session, approval_id, approved, reason, summary, false)
            .await
    }

    pub(crate) async fn approve_with_options(
        self: &Arc<Self>,
        session: Uuid,
        approval_id: Uuid,
        approved: bool,
        reason: String,
        summary: bool,
        remember_session: bool,
    ) -> Result<Value, RpcError> {
        self.decide_approval(
            session,
            approval_id,
            approved,
            reason,
            summary,
            false,
            remember_session,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn decide_approval(
        self: &Arc<Self>,
        session: Uuid,
        approval_id: Uuid,
        approved: bool,
        reason: String,
        summary: bool,
        context_choice: bool,
        remember_session: bool,
    ) -> Result<Value, RpcError> {
        let response_record = |record: &crate::journal::ApprovalRecord| {
            if summary {
                approval_summary(record)
            } else {
                json!(record)
            }
        };
        if reason.len() > 16384 {
            return Err(RpcError::invalid_params("approval reason is too long"));
        }
        if remember_session && !approved {
            return Err(RpcError::invalid_params(
                "remember_session requires approved=true",
            ));
        }
        let existing = self
            .db(move |store| store.approval_in_session(session, approval_id))
            .await?;
        if let Some(record) = existing
            .as_ref()
            .filter(|record| record.status != "pending")
        {
            let expected = if approved { "approved" } else { "denied" };
            if record.status != expected {
                return Err(problem(
                    "approval decision conflicts with the stored terminal result",
                ));
            }
            return Ok(
                json!({"approval":response_record(record),"effective":false,"already_decided":true,"remembered":false}),
            );
        }

        let run = {
            let c = self.lock();
            let s = c
                .sessions
                .get(&session)
                .ok_or_else(|| problem("approval has no live owner"))?;
            s.pending_approvals()
                .find(|w| w.id == approval_id)
                .ok_or_else(|| problem("approval is stale or expired"))?
                .run
        };
        let mode = self.session_permission_mode(session);
        let (record, grant_keys) = self
            .db(move |s| {
                let pending = s
                    .approval_in_session(session, approval_id)?
                    .filter(|record| record.status == "pending")
                    .ok_or_else(|| problem("approval is not pending in this session"))?;
                if approved && context_choice {
                    return Err(problem("cross-session context approvals are unsupported"));
                }
                if approved && approval_inspection(&pending.request).is_none() {
                    return Err(problem(
                        "essential approval details are unavailable; only denial is permitted",
                    ));
                }
                let grant_keys = if remember_session {
                    Some(
                        session_grant_keys_for_request(&pending.request, mode).ok_or_else(
                            || {
                                RpcError::invalid_params(
                                    "this approval is not eligible for session-level remember",
                                )
                            },
                        )?,
                    )
                } else {
                    None
                };
                let record = s.decide_approval(approval_id, approved, &reason)?;
                Ok((record, grant_keys))
            })
            .await?;
        let mut decided_payload =
            json!({"approval_id":approval_id,"run_id":run,"approved":approved,"record":record});
        if let Some(member) = record.request.get("member_id") {
            decided_payload["member_id"] = member.clone();
        }
        if remember_session {
            decided_payload["remember_session"] = json!(true);
        }
        self.append(session, "approval.decided", decided_payload)
            .await?;
        let (effective, remembered) = {
            let mut c = self.lock();
            if let Some(s) = c.sessions.get_mut(&session) {
                // Recheck after the durable write. A stopped or revoked run
                // must neither start the command nor grant session authority.
                let granted = s
                    .pending_approvals()
                    .any(|w| w.id == approval_id && w.run == run);
                if granted {
                    let waiting = s
                        .owner
                        .as_mut()
                        .and_then(|o| o.waiting.as_mut())
                        .into_iter()
                        .chain(s.member_approvals.iter_mut().map(|m| &mut m.waiting))
                        .find(|w| w.id == approval_id)
                        .expect("live waiter under the same session lock");
                    waiting.decision = Some(approved);
                }
                let remembered = granted
                    && approved
                    && s.permission_mode() == mode
                    && !s.force_manual
                    && grant_keys.is_some_and(|keys| s.remember_grants(keys));
                (granted, remembered)
            } else {
                (false, false)
            }
        };
        self.changed.notify_waiters();
        Ok(
            json!({"approval":response_record(&record),"effective":effective,"remembered":remembered}),
        )
    }

    pub(super) async fn record_approval(
        &self,
        scope: (Uuid, Uuid),
        step: &Step,
        plan: &Value,
        fallback: Option<&str>,
        format_failure: bool,
    ) -> Result<(), RpcError> {
        let (session, run) = scope;
        let (formats, manual) = {
            let c = self.lock();
            let state = c
                .sessions
                .get(&session)
                .ok_or_else(|| problem("session ended"))?;
            let formats = state
                .format_failures
                .saturating_add(u32::from(format_failure));
            (
                formats,
                state.force_manual || formats >= FORMAT_FAILURE_ESCALATION_THRESHOLD,
            )
        };
        let mut audit = json!({
            "action":"approval_evaluation", "run_id":run, "step_id":step.id,
            "call_id":plan["call_id"], "tool":plan["name"], "risk":plan["risk"],
            "phase":"human",
            "source":"human",
            "decision":Value::Null,
            "reason":fallback,
            "category":if format_failure { "format_error" } else { "uncertain" },
            "fallback_reason":fallback,"risk_reasons":plan["risk_reasons"],
            "format_failure":format_failure,"format_failures":formats,"force_manual":manual,
            "format_streak_reset":false,
            "selection":step.model.selection,"audit_only":true
        });
        if let Some(tool_source) = validate_tool_source(&plan["tool_source"]) {
            audit["tool_source"] = tool_source;
        }
        self.append(session, "audit.note", audit).await?;
        if format_failure {
            let mut c = self.lock();
            let state = c
                .sessions
                .get_mut(&session)
                .ok_or_else(|| problem("session ended"))?;
            state.format_failures = formats;
            if manual {
                state.force_manual = true;
                state.revoke_member_approvals(&self.changed);
            }
        }
        Ok(())
    }

    // Reaching this branch means the caller already validated that the Ask plan
    // is within standing authority and has no deterministic allow rule.
    pub(super) fn eligible_review(&self, session: Uuid) -> ApprovalRoute {
        if self.session_permission_mode(session)
            != crate::permission::PermissionMode::WorkspaceWrite
        {
            ApprovalRoute::Human("session_permission_policy")
        } else {
            ApprovalRoute::Human("human_approval_required")
        }
    }

    /// Return all required grants so members can recheck them at execution.
    pub(super) fn resolve_session_grant(
        &self,
        session: Uuid,
        plan: &Value,
        route: ApprovalRoute,
    ) -> (ApprovalRoute, Option<Vec<state::SessionGrantKey>>) {
        if let ApprovalRoute::Human(reason) = route
            && let Some(s) = self.lock().sessions.get(&session)
            && !s.force_manual
            && let Some(keys) = session_grant_keys_for_route(plan, s.permission_mode(), reason)
            && s.has_grants(&keys)
        {
            return (
                ApprovalRoute::Rule {
                    category: "session_grant_policy",
                    reason: "session_remembered_approval",
                },
                Some(keys),
            );
        }
        (route, None)
    }

    pub(super) async fn approve_plan(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slot: &CallSlot,
        plan: &Value,
        route: ApprovalRoute,
    ) -> Result<ApprovalOutcome, RpcError> {
        let mut outcome = ApprovalOutcome {
            allowed: true,
            human: false,
            format_rejected: false,
        };
        let (route, grant) = self.resolve_session_grant(session, plan, route);
        match route {
            ApprovalRoute::Allow => {}
            ApprovalRoute::Rule { category, reason } => {
                self.wait_control(session, run, step.id).await?;
                let mut audit = json!({
                    "action":"approval_evaluation", "run_id":run, "step_id":step.id,
                    "call_id":slot.call_id, "plan_hash":plan["plan_hash"],
                    "phase":"automatic_decided", "source":"policy", "decision":"allow",
                    "category":category, "reason":reason, "risk_reasons":plan["risk_reasons"],
                    "audit_only":true
                });
                if let Some(tool_source) = validate_tool_source(&plan["tool_source"]) {
                    audit["tool_source"] = tool_source;
                }
                if grant.is_some() {
                    audit["grant_scope"] = json!("session");
                }
                self.append(session, "audit.note", audit).await?;
            }
            ApprovalRoute::Human(reason) => {
                self.record_approval((session, run), step, plan, Some(reason), false)
                    .await?;
                outcome.human = true;
            }
        }
        if outcome.human {
            outcome.allowed = self
                .human_approval(session, run, step, slot, plan.clone())
                .await?;
        }
        Ok(outcome)
    }

    pub(super) async fn human_approval(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
        slot: &CallSlot,
        plan: Value,
    ) -> Result<bool, RpcError> {
        self.wait_control(session, run, step.id).await?;
        let id = Uuid::new_v4();
        let call_id = slot.call_id;
        let deadline = Instant::now() + Duration::from_secs(step.settings.approval_timeout_seconds);
        let step_id = step.id;
        let (approval_state, version) = self
            .db(move |store| human_approval_context(store, session, run, step_id))
            .await?;
        let purpose = approval_purpose(slot, version);
        let mut request = json!({"run_id":run,"step_id":step.id,"generation":self.generation,"plan":plan,
            "phase":"human","display_description":purpose,
            "fallback_reason":approval_state["fallback_reason"],
            "format_failures":approval_state["format_failures"],"force_manual":approval_state["force_manual"],
            "risk_reasons":plan["risk_reasons"],"last_decision":approval_state["last_decision"],
            "reason":approval_state["reason"],"category":approval_state["category"],
            "deadline_utc":(Utc::now()+chrono::Duration::seconds(step.settings.approval_timeout_seconds as i64)).to_rfc3339()});
        if version == tool_description::Version::OptionalV2 {
            request[tool_description::VERSION_FIELD] = json!(version as u8);
        }
        let record = self
            .db(move |s| s.create_approval(id, session, call_id, request))
            .await?;
        self.append(
            session,
            "approval.requested",
            json!({"approval":record,"approval_id":id,"run_id":run,"call_id":call_id}),
        )
        .await?;
        #[cfg(all(test, target_os = "linux"))]
        super::tests::pause_notify_race(self, super::tests::NotifyRaceSite::ApprovalRegistration)
            .await;
        let cancel = self
            .lock()
            .sessions
            .get_mut(&session)
            .and_then(|s| s.owner.as_mut())
            .filter(|o| o.run == run && !o.cancel.is_cancelled())
            .map(|o| {
                o.paused = true;
                o.waiting = Some(Waiting::new(id, run, deadline));
                o.cancel.clone()
            });
        let Some(cancel) = cancel else {
            // A stop may have raced the durable request, before a waiter existed.
            self.expire_approval(session, id, None).await?;
            return Err(problem("approval owner ended"));
        };
        self.save_run(session, run, "waiting_approval", None)
            .await?;
        if let Ok(state) = self.state_window(session).await {
            self.emit("session.state", state);
        }
        let decision = self
            .wait_approval_decision(session, id, deadline, &cancel)
            .await;
        {
            let mut c = self.lock();
            if let Some(o) = c.sessions.get_mut(&session).and_then(|s| s.owner.as_mut())
                && o.run == run
            {
                o.waiting = None;
                o.paused = false;
            }
        }
        if !decision {
            self.expire_approval(session, id, None).await?;
        }
        self.save_run(session, run, "active", None).await?;
        if decision {
            self.wait_control(session, run, step.id).await?;
        }
        Ok(decision)
    }

    pub(super) async fn wait_approval_decision(
        &self,
        session: Uuid,
        id: Uuid,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> bool {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            // Register before inspecting the waiter so notify_waiters cannot fall
            // between the state check and the first poll of this future.
            changed.as_mut().enable();
            {
                let c = self.lock();
                let Some(waiting) = c
                    .sessions
                    .get(&session)
                    .and_then(|s| s.live_approvals().find(|w| w.id == id))
                else {
                    break false;
                };
                // The same lock protects accepting a decision and observing expiry.
                if let Some(value) = waiting.decision {
                    break value;
                }
                if Instant::now() >= deadline || cancel.is_cancelled() {
                    break false;
                }
            }
            #[cfg(all(test, target_os = "linux"))]
            super::tests::pause_notify_race(self, super::tests::NotifyRaceSite::ApprovalWait).await;
            // The decision may have been accepted before the deadline even if
            // we were scheduled later. Only cancellation overrides that decision.
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break false,
                _ = tokio::time::sleep_until(deadline.into()) => {},
                _ = changed => {},
            }
        }
    }

    pub(super) async fn expire_approval(
        &self,
        session: Uuid,
        id: Uuid,
        member_id: Option<Uuid>,
    ) -> Result<(), RpcError> {
        // Timeout/cancel is a durable denial; only the CAS winner appends
        // `approval.decided` so a concurrent operator denial is never duplicated.
        match self
            .db(move |s| {
                if s.approval_in_session(session, id)?.is_none() {
                    return Ok(false);
                }
                s.decide_approval_with_change(id, false, "approval expired or owner cancelled")
                    .map(|(_, transitioned)| transitioned)
            })
            .await
        {
            Ok(true) => {
                let mut payload =
                    json!({"approval_id":id,"approved":false,"reason":"expired_or_cancelled"});
                if let Some(member) = member_id {
                    payload["member_id"] = json!(member);
                }
                self.append(session, "approval.decided", payload).await?;
            }
            Ok(false) => {}
            Err(error) if error.code == crate::wire::CONFLICT => {
                log::warn!(
                    "approval {id} changed while the waiter timed out; keeping the committed decision"
                );
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "linux", windows)))]
#[path = "../../tests/unit/runtime/approval_context.rs"]
mod approval_context_tests;

#[cfg(test)]
mod escalation_inspection_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_repository_grant_is_workspace_scoped_and_excludes_escalations() {
        let plan = json!({
            "name":"command.execute", "risk":"ask", "permission_mode":"workspace-write",
            "workspace_git_grant":true, "tool_source":tool_source_value("workspace","local","local")
        });
        let key = session_grant_keys_for_plan(&plan).unwrap();
        let mut job = plan.clone();
        job["name"] = json!("job.start");
        assert_eq!(session_grant_keys_for_plan(&job).unwrap(), key);
        job["tool_source"] = tool_source_value("workspace", "ssh:one", "remote");
        let remote = session_grant_keys_for_plan(&job).unwrap();
        assert_ne!(remote, key);
        job["tool_source"] = tool_source_value("workspace", "ssh:two", "remote");
        assert_ne!(session_grant_keys_for_plan(&job).unwrap(), remote);
        for (field, value) in [
            ("workspace_git_grant", Value::Null),
            (
                "tool_source",
                tool_source_value("workspace", "remote", "remote"),
            ),
            ("permission_mode", json!("read-only")),
            ("risk", json!("manual")),
            ("command_escalation", json!({"scope":"network"})),
            ("command_escalation", json!({"scope":"host"})),
        ] {
            let mut changed = plan.clone();
            changed[field] = value;
            assert!(session_grant_keys_for_plan(&changed).is_none());
        }
    }

    #[test]
    fn project_files_and_git_grants_compose_in_either_direction() {
        let mut plan = json!({
            "name":"command.execute", "risk":"ask", "permission_mode":"workspace-write",
            "workspace_files_grant":true, "tool_source":tool_source_value("workspace","local","local")
        });
        let files = session_grant_keys_for_plan(&plan).unwrap();
        plan["name"] = json!("job.start");
        assert!(session_grant_keys_for_plan(&plan).unwrap() == files);
        plan["workspace_git_grant"] = json!(true);
        let both = session_grant_keys_for_plan(&plan).unwrap();
        plan["workspace_files_grant"] = json!(false);
        let git = session_grant_keys_for_plan(&plan).unwrap();
        let mut session = state::Session::default();
        assert!(session.remember_grants(files.clone()));
        assert!(!session.has_grants(&git));
        assert!(!session.has_grants(&both));
        assert!(session.remember_grants(git.clone()));
        assert!(session.has_grants(&both));
        session.session_grants.clear();
        assert!(!session.has_grants(&both));
        assert!(session.remember_grants(both));
        assert!(session.has_grants(&files));
        assert!(session.has_grants(&git));
        assert_eq!(session.session_grants.len(), 2);
    }

    #[test]
    fn combined_grants_are_atomic_at_the_session_limit() {
        let mut session = state::Session::default();
        for i in 0..MAX_SESSION_GRANTS - 1 {
            session.session_grants.insert(state::SessionGrantKey {
                source_kind: "mcp".into(),
                source_id: "fixture".into(),
                tool_name: format!("mcp__fixture__{i}"),
            });
        }
        let plan = json!({
            "name":"job.start", "risk":"ask", "permission_mode":"workspace-write",
            "workspace_files_grant":true, "workspace_git_grant":true,
            "tool_source":tool_source_value("workspace","local","local")
        });
        let both = session_grant_keys_for_plan(&plan).unwrap();
        assert!(!session.remember_grants(both.clone()));
        assert_eq!(session.session_grants.len(), MAX_SESSION_GRANTS - 1);
        session
            .session_grants
            .retain(|key| key.tool_name != "mcp__fixture__0");
        assert!(session.remember_grants(vec![both[0].clone()]));
        assert!(session.remember_grants(both.clone()));
        assert!(session.can_remember_grants(&both));
        assert_eq!(session.session_grants.len(), MAX_SESSION_GRANTS);
    }

    #[test]
    fn combined_grants_are_workspace_scoped_and_exclude_escalations() {
        use crate::permission::PermissionMode;
        let plan = json!({
            "name":"job.start", "risk":"ask", "permission_mode":"workspace-write",
            "workspace_files_grant":true, "workspace_git_grant":true,
            "tool_source":tool_source_value("workspace","local","local")
        });
        let mut request = json!({"plan":plan,"fallback_reason":"session_permission_policy"});
        let keys = |mode| session_grant_keys_for_request(&request, mode);
        assert!(keys(PermissionMode::WorkspaceWrite).is_some());
        assert!(keys(PermissionMode::ReadOnly).is_none());
        assert!(keys(PermissionMode::DangerFullAccess).is_none());
        request["force_manual"] = json!(true);
        assert!(session_grant_keys_for_request(&request, PermissionMode::WorkspaceWrite).is_none());
        for (field, value) in [
            (
                "tool_source",
                tool_source_value("workspace", "remote", "remote"),
            ),
            ("permission_mode", json!("read-only")),
            ("risk", json!("manual")),
            ("command_escalation", json!({"scope":"network"})),
            ("command_escalation", json!({"scope":"host"})),
        ] {
            let mut changed = plan.clone();
            changed[field] = value;
            assert!(session_grant_keys_for_plan(&changed).is_none());
        }
    }

    #[test]
    fn browser_grant_is_bound_to_the_exact_http_origin() {
        let plan = |url: &str, origin: &str| {
            json!({
                "name":"plugin_browser__browser","arguments":{"url":url,"action":"navigate"},
                "tool_source":tool_source_value("plugin","browser","external"),
                "plugin":{"id":"browser","tool":"browser","read_only":false},"origin_grant":origin,
            })
        };
        let a = plan("https://example.org:443/page", "https://example.org");
        assert_eq!(
            inspection(&a).unwrap()["origin_grant"],
            "https://example.org"
        );
        let key = session_grant_keys_for_plan(&a).unwrap();
        let b = plan("https://example.org/other", "https://example.org");
        assert!(session_grant_keys_for_plan(&b).unwrap() == key);
        let c = plan("https://example.org:444/", "https://example.org:444");
        assert!(session_grant_keys_for_plan(&c).unwrap() != key);
        for url in [
            "https://example.org:445/",
            "https://example.org.evil/",
            "http://example.org/",
            "https://u:p@example.org/",
            "file:///tmp/x",
            "javascript:void(0)",
        ] {
            assert!(session_grant_keys_for_plan(&plan(url, "https://example.org")).is_none());
        }
    }

    #[test]
    fn session_network_grants_are_explicit_and_target_specific() {
        use crate::permission::PermissionMode;
        let mut plan = json!({
            "name":"command.execute","permission_mode":"workspace-write","risk":"manual",
            "tool_source":tool_source_value("workspace","local","local"),
            "workspace_network_grant":true,
            "arguments":{"scripts":[{"executor":"bash","args":["-c","true"]}],
                "escalate":"network","justification":"Fetch dependencies"},
            "command_escalation":{"scope":"network","justification":"Fetch dependencies"},
            "command_network_access":[true],"command_cwds":["/repo"],
            "command_execution_boundaries":["bubblewrap_writable_bash_workspace"]
        });
        let grant = |p: &Value| {
            session_grant_keys_for_route(p, PermissionMode::WorkspaceWrite, "core_manual_policy")
        };
        let local = grant(&plan).unwrap();
        plan["name"] = json!("job.start");
        assert_eq!(grant(&plan).unwrap(), local);
        plan["command_execution_boundaries"] = json!(["bubblewrap_writable_workspace"]);
        plan["tool_source"] = tool_source_value("workspace", "ssh:one", "remote");
        let remote = grant(&plan).unwrap();
        assert_ne!(remote, local);
        plan["name"] = json!("command.execute");
        assert_eq!(grant(&plan).unwrap(), remote);
        plan["tool_source"] = tool_source_value("workspace", "ssh:two", "remote");
        assert_ne!(grant(&plan).unwrap(), remote);
        for mode in [PermissionMode::ReadOnly, PermissionMode::DangerFullAccess] {
            assert!(session_grant_keys_for_route(&plan, mode, "core_manual_policy").is_none());
        }
        assert!(
            session_grant_keys_for_request(
                &json!({"force_manual":true,
            "fallback_reason":"core_manual_policy","plan":plan}),
                PermissionMode::WorkspaceWrite
            )
            .is_none()
        );
        for (field, value) in [
            ("workspace_network_grant", Value::Null),
            ("command_escalation", Value::Null),
            ("command_escalation", json!({"scope":"host"})),
            ("permission_mode", json!("read-only")),
            (
                "tool_source",
                tool_source_value("workspace", "local", "remote"),
            ),
            (
                "tool_source",
                tool_source_value("workspace", "ssh:one", "local"),
            ),
        ] {
            let mut changed = plan.clone();
            changed[field] = value;
            assert!(grant(&changed).is_none(), "{field}");
        }
        plan["workspace_network_grant"] = Value::Null;
        plan["arguments"]["workspace_network_grant"] = json!(true);
        assert!(grant(&plan).is_none());
    }

    #[test]
    fn host_once_inspection_requires_the_exact_foreground_scope() {
        let plan = json!({
            "name":"command.execute","risk":"manual","permission_mode":"danger-full-access",
            "tool_source":tool_source_value("workspace","ssh:dev","remote"),
            "arguments":{"scripts":[{"executor":"sh","args":["-c","pwd"]}],
                "escalate":"host_once","justification":"Check host path"},
            "host_once":{"uid":1000,"timeout_ms":9000},
            "command_execution_boundaries":["host_no_os_sandbox"],
            "command_network_access":[true],"command_cwds":["/repo"],
            "command_escalation":{"scope":"host_once","justification":"Check host path"}
        });
        assert_eq!(inspection(&plan).unwrap()["escalation"]["host_uid"], 1000);
        assert!(session_grant_keys_for_plan(&plan).is_none());
        for (path, changed) in [
            ("/name", json!("job.start")),
            ("/host_once/uid", Value::Null),
            ("/host_once/timeout_ms", json!(0)),
            ("/permission_mode", json!("read-only")),
            ("/risk", json!("ask")),
            (
                "/command_execution_boundaries/0",
                json!("bubblewrap_masked_host"),
            ),
            ("/command_network_access/0", json!(false)),
            ("/arguments/escalate", json!("host")),
            ("/arguments/justification", json!("Other")),
        ] {
            let mut invalid = plan.clone();
            *invalid.pointer_mut(path).unwrap() = changed;
            assert!(inspection(&invalid).is_none(), "{path}");
        }
    }

    #[test]
    fn inspection_shows_continuation_only_when_a_script_follows() {
        let plan = json!({
            "name":"command.execute",
            "arguments":{"scripts":[
                {"executor":"sh","args":["-c","false"],"continue_on_error":true},
                {"executor":"sh","args":["-c","true"],"continue_on_error":true}
            ]},
            "command_cwds":["/repo","/repo"],
            "command_execution_boundaries":["bubblewrap_writable_workspace","bubblewrap_writable_workspace"]
        });
        let display = inspection(&plan).unwrap();
        assert_eq!(display["commands"][0]["continue_on_error"], true);
        assert!(display["commands"][1].get("continue_on_error").is_none());
    }

    #[test]
    fn inspection_validates_masked_host_and_escalation_binding_and_rejects_tampering() {
        let valid_plan = json!({
            "name": "command.execute",
            "arguments": {
                "description": "Fetch crates",
                "scripts": [{"id":"fetch", "continue_on_error":true, "executor": "/usr/bin/bash", "args": ["-c", "cargo fetch"]}],
                "escalate": "host",
                "justification": "download external crates"
            },
            "command_cwds": ["/home/dev/repo"],
            "command_execution_boundaries": ["bubblewrap_masked_host"],
            "command_network_access": [true],
            "command_escalation": {
                "scope": "host",
                "justification": "download external crates"
            }
        });
        let display = inspection(&valid_plan).expect("valid masked_host inspection");
        assert_eq!(display["commands"][0]["id"], "fetch");
        assert!(display["commands"][0].get("continue_on_error").is_none());
        assert_eq!(display["escalation"]["scope"], "host");
        assert_eq!(
            display["escalation"]["justification"],
            "download external crates"
        );
        assert_eq!(
            display["commands"][0]["execution_boundary"],
            "bubblewrap_masked_host"
        );
        assert_eq!(display["commands"][0]["network_access"], true);

        // Tampered scope between plan.command_escalation and arguments fails closed.
        let mut tampered_scope = valid_plan.clone();
        tampered_scope["arguments"]["escalate"] = json!("network");
        assert!(inspection(&tampered_scope).is_none());

        // Missing command_escalation while arguments carries escalate fails closed.
        let mut missing_plan_esc = valid_plan.clone();
        missing_plan_esc
            .as_object_mut()
            .unwrap()
            .remove("command_escalation");
        assert!(inspection(&missing_plan_esc).is_none());

        // Bidi spoofing in justification fails closed.
        let mut bidi_esc = valid_plan.clone();
        bidi_esc["command_escalation"]["justification"] = json!("safe\u{202e}evil");
        bidi_esc["arguments"]["justification"] = json!("safe\u{202e}evil");
        assert!(inspection(&bidi_esc).is_none());

        // Cross-field contradiction: host escalation paired with non-masked-host boundary fails closed.
        let mut wrong_boundary = valid_plan.clone();
        wrong_boundary["command_execution_boundaries"] = json!(["host_no_os_sandbox"]);
        assert!(inspection(&wrong_boundary).is_none());

        // Cross-field contradiction: network escalation paired with masked_host or network=false fails closed.
        let mut net_wrong_boundary = valid_plan.clone();
        net_wrong_boundary["arguments"]["escalate"] = json!("network");
        net_wrong_boundary["command_escalation"]["scope"] = json!("network");
        assert!(inspection(&net_wrong_boundary).is_none());

        let mut net_false_flag = net_wrong_boundary.clone();
        net_false_flag["command_execution_boundaries"] = json!(["bubblewrap_writable_workspace"]);
        net_false_flag["command_network_access"] = json!([false]);
        assert!(inspection(&net_false_flag).is_none());

        // Non-escalated plan carrying masked_host or network=true fails closed.
        let mut unescalated_bad = valid_plan.clone();
        unescalated_bad
            .as_object_mut()
            .unwrap()
            .remove("command_escalation");
        unescalated_bad["arguments"]
            .as_object_mut()
            .unwrap()
            .remove("escalate");
        unescalated_bad["arguments"]
            .as_object_mut()
            .unwrap()
            .remove("justification");
        assert!(inspection(&unescalated_bad).is_none());

        // public_risks exposes both escalation risk reasons.
        let raw_risks = json!([
            "command_escalated_network",
            "command_escalated_host",
            "unknown_internal_tag"
        ]);
        let risks = public_risks(&raw_risks);
        assert_eq!(
            risks,
            vec!["command_escalated_network", "command_escalated_host"]
        );
    }
}
