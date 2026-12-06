//! Runtime approval responsibilities.
use super::*;

pub(super) enum ApprovalRoute {
    Allow,
    Rule {
        category: &'static str,
        reason: &'static str,
    },
    Human(&'static str),
    Ai,
}

pub(super) struct ApprovalOutcome {
    pub allowed: bool,
    pub human: bool,
    pub format_rejected: bool,
}

// Explicit operator inspection only. These are exact values, not redacted
// strings. Never use this DTO in a push, session state or a bulk response.
const INSPECTION_BYTES: usize = 48 * 1024;

fn inspect_text(value: &Value, allow_lines: bool) -> Option<&str> {
    let text = value.as_str()?;
    (text.len() <= INSPECTION_BYTES && !text.chars().any(|c| {
        (c.is_control() && !(allow_lines && matches!(c, '\n' | '\t')))
            || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
    })).then_some(text)
}

fn inspection(plan: &Value) -> Option<Value> {
    let args = plan.get("arguments")?.as_object()?;
    let text = |key: &str| inspect_text(args.get(key)?, false).filter(|s| !s.trim().is_empty());
    let wire_name = plan["name"].as_str()?;
    let name = wire_name.strip_prefix("root.").unwrap_or(wire_name);
    let mut display = json!({});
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
            let mut remaining = INSPECTION_BYTES;
            let mut commands = Vec::new();
            for ((script, cwd), boundary) in scripts.iter().zip(cwds).zip(boundaries) {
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
                            | "bubblewrap_writable_bash_cwd_only"
                    )
                })?;
                let executor =
                    inspect_text(&script["executor"], false).filter(|s| !s.trim().is_empty())?;
                let cwd =
                    inspect_text(cwd, false).filter(|s| std::path::Path::new(s).is_absolute())?;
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
                commands.push(json!({"executor":executor,"argv":argv,"cwd":cwd,"env_overrides":env_overrides,"execution_boundary":execution_boundary}));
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
        crate::history_access::shared_context::OPEN => {
            display["arguments"] = json!(crate::history_access::shared_context::Source::from_plan(
                plan
            )?);
        }
        "help" | "document.capabilities" | "ssh.sources" => {}
        _ => return None,
    }
    // Check the combined encoded size, not only raw argv or individual fields.
    (serde_json::to_vec(&display).ok()?.len() <= INSPECTION_BYTES).then_some(display)
}

fn inspection_with_purpose(plan: &Value, purpose: Option<&str>) -> Option<Value> {
    let mut display = inspection(plan)?;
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
fn approval_title_version(
    history: &[JournalEvent],
    response: Option<&JournalEvent>,
) -> Result<tool_description::Version, RpcError> {
    if let Some(id) = response
        .and_then(|e| e.payload["snapshot_event_id"].as_str())
        .and_then(|id| Uuid::parse_str(id).ok())
        && let Some(snapshot) = history
            .iter()
            .find(|e| e.kind == "request.snapshot" && e.event_id == id)
    {
        return Ok(tool_description::Version::from_marker(&snapshot.payload)?
            .unwrap_or(tool_description::Version::RequiredV1));
    }
    tool_description::Version::from_creation(
        history
            .first()
            .ok_or_else(|| problem("missing session creation"))?,
    )
}

fn approval_purpose(slot: &CallSlot, version: tool_description::Version) -> Option<String> {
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
    Ok(inspection_with_purpose(plan, purpose.as_deref()))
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
            | "ai_approval_disabled"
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
                        | "command_deletion"
                        | "workspace_mutation"
                        | "read_only_workspace_write_requires_approval"
                        | "danger_full_access_host_execution"
                        | "workspace_sandbox_git_metadata_requires_approval"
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
                        | "external_web_request"
                        | "workspace_read_only"
                        | "force_manual"
                )
            })
        })
        .take(16)
        .collect()
}

fn approval_summary(record: &crate::journal::ApprovalRecord) -> Value {
    let request = &record.request;
    let mut summary = json!({"id":record.id,"session_id":record.session_id,"call_id":record.call_id,
        "status":record.status,"created_at":record.created_at,"updated_at":record.updated_at,
        "source":"human","request":{"tool":request["plan"]["name"].as_str().filter(|name| name.len() <= 120),
            "risk":request["plan"]["risk"].as_str().filter(|risk| risk.len() <= 16),"phase":"human",
            "fallback_reason":public_fallback(&request["fallback_reason"]), "risk_reasons":public_risks(&request["risk_reasons"]),
            "deadline_utc":request["deadline_utc"].as_str().filter(|deadline| deadline.len() <= 80)}});
    if let Some(source) = crate::history_access::shared_context::Source::from_plan(&request["plan"])
    {
        summary["request"]["arguments"] = json!(source);
    }
    summary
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
            json!({"event_id":event.event_id,"created_at":event.created_at,"call_id":p["call_id"],
            "tool":p["tool"].as_str().or_else(|| identity?["name"].as_str()),
            "risk":p["risk"].as_str().or_else(|| identity?["risk"].as_str()),"outcome":outcome,
            "source":p["source"],"category":p["category"],"fallback_reason":public_fallback(&p["fallback_reason"]),"risk_reasons":public_risks(&p["risk_reasons"])})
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
            .and_then(|s| s.owner.as_ref())
            .and_then(|owner| owner.waiting.as_ref())
            .map(|waiting| waiting.id);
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
        let mut display = inspection_with_purpose(&record.request["plan"], purpose);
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
        Ok(
            json!({"session_id":session,"approval_id":id,"can_allow":record.status == "pending" && display.is_some(),"display":display}),
        )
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
        self.decide_approval(session, approval_id, approved, reason, summary, false)
            .await
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn approve_context(
        self: &Arc<Self>,
        session: Uuid,
        approval_id: Uuid,
        reason: String,
    ) -> Result<Value, RpcError> {
        self.decide_approval(session, approval_id, true, reason, true, true)
            .await
    }

    async fn decide_approval(
        self: &Arc<Self>,
        session: Uuid,
        approval_id: Uuid,
        approved: bool,
        reason: String,
        summary: bool,
        context_choice: bool,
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
                json!({"approval":response_record(record),"effective":false,"already_decided":true}),
            );
        }

        let run = {
            let c = self.lock();
            let s = c
                .sessions
                .get(&session)
                .ok_or_else(|| problem("approval has no live owner"))?;
            let o = s
                .owner
                .as_ref()
                .ok_or_else(|| problem("approval has no live owner"))?;
            let w = o
                .waiting
                .as_ref()
                .ok_or_else(|| problem("approval is no longer pending"))?;
            if w.id != approval_id
                || w.run != o.run
                || w.deadline <= Instant::now()
                || o.cancel.is_cancelled()
            {
                return Err(problem("approval is stale or expired"));
            }
            o.run
        };
        let record = self
            .db(move |s| {
                let pending = s
                    .approval_in_session(session, approval_id)?
                    .filter(|record| record.status == "pending")
                    .ok_or_else(|| problem("approval is not pending in this session"))?;
                if approved
                    && (pending.request["plan"]["name"]
                        == crate::history_access::shared_context::OPEN)
                        != context_choice
                {
                    return Err(problem(
                        "choose once or ten minutes for the selected source session",
                    ));
                }
                if approved && inspection(&pending.request["plan"]).is_none() {
                    return Err(problem(
                        "essential approval details are unavailable; only denial is permitted",
                    ));
                }
                s.decide_approval(approval_id, approved, &reason)
            })
            .await?;
        self.append(
            session,
            "approval.decided",
            json!({"approval_id":approval_id,"run_id":run,"approved":approved,"record":record}),
        )
        .await?;
        let effective = {
            let mut c = self.lock();
            c.sessions
                .get_mut(&session)
                .and_then(|s| s.owner.as_mut())
                .filter(|o| o.run == run && !o.cancel.is_cancelled())
                .and_then(|o| o.waiting.as_mut())
                .filter(|w| w.id == approval_id && w.deadline > Instant::now())
                .map(|w| {
                    w.decision = Some(approved);
                    true
                })
                .unwrap_or(false)
        };
        self.changed.notify_waiters();
        Ok(json!({"approval":response_record(&record),"effective":effective}))
    }

    pub(super) async fn record_approval(
        &self,
        scope: (Uuid, Uuid),
        step: &Step,
        plan: &Value,
        decision: Option<&ApprovalDecision>,
        fallback: Option<&str>,
        format_failure: bool,
    ) -> Result<(), RpcError> {
        let (session, run) = scope;
        let (formats, manual, reset) = {
            let c = self.lock();
            let state = c
                .sessions
                .get(&session)
                .ok_or_else(|| problem("session ended"))?;
            let reset =
                !state.force_manual && !format_failure && fallback.is_none() && decision.is_some();
            let formats = if reset {
                0
            } else {
                state
                    .format_failures
                    .saturating_add(u32::from(format_failure))
            };
            (formats, state.force_manual || formats >= 3, reset)
        };
        self.append(session, "audit.note", json!({
            "action":"approval_evaluation", "run_id":run, "step_id":step.id,
            "call_id":plan["call_id"], "tool":plan["name"], "risk":plan["risk"],
            "phase":if fallback.is_some() { "human" } else { "automatic_decided" },
            "source":if fallback.is_some_and(direct_human_fallback) { "human" } else { "ai" },
            "decision":decision.map(|d|d.decision.as_str()),
            "reason":decision.map(|d|d.reason.as_str()).or(fallback),
            "category":decision.map(|d|d.category.as_str()).unwrap_or(if format_failure { "format_error" } else { "uncertain" }),
            "fallback_reason":fallback,"risk_reasons":plan["risk_reasons"],
            "format_failure":format_failure,"format_failures":formats,"force_manual":manual,
            "format_streak_reset":reset,
            "selection":step.model.selection,"audit_only":true
        })).await?;
        if format_failure || reset {
            let mut c = self.lock();
            let state = c
                .sessions
                .get_mut(&session)
                .ok_or_else(|| problem("session ended"))?;
            state.format_failures = formats;
            state.force_manual |= manual;
        }
        Ok(())
    }

    // Reaching this branch means the caller already validated that the Ask plan
    // is within standing authority and has no deterministic allow rule.
    pub(super) fn eligible_review(&self, session: Uuid, step: &Step) -> ApprovalRoute {
        if self.session_permission_mode(session)
            != crate::permission::PermissionMode::WorkspaceWrite
        {
            ApprovalRoute::Human("session_permission_policy")
        } else if step.ai_approval {
            ApprovalRoute::Ai
        } else {
            ApprovalRoute::Human("ai_approval_disabled")
        }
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
        match route {
            ApprovalRoute::Allow => {}
            ApprovalRoute::Rule { category, reason } => {
                self.wait_control(session, run, step.id).await?;
                self.append(
                    session,
                    "audit.note",
                    json!({
                        "action":"approval_evaluation", "run_id":run, "step_id":step.id,
                        "call_id":slot.call_id, "plan_hash":plan["plan_hash"],
                        "phase":"automatic_decided", "source":"policy", "decision":"allow",
                        "category":category, "reason":reason, "risk_reasons":plan["risk_reasons"],
                        "audit_only":true
                    }),
                )
                .await?;
            }
            ApprovalRoute::Human(reason) => {
                self.record_approval((session, run), step, plan, None, Some(reason), false)
                    .await?;
                outcome.human = true;
            }
            ApprovalRoute::Ai => match self.automatic_approval(session, run, step, plan).await? {
                Some(decision) => {
                    outcome.allowed = decision.decision == "allow";
                    outcome.format_rejected = decision.category == "format_error";
                }
                None => outcome.human = true,
            },
        }
        if outcome.human {
            outcome.allowed = self
                .human_approval(session, run, step, slot, plan.clone())
                .await?;
        }
        Ok(outcome)
    }

    pub(super) async fn automatic_approval(
        &self,
        session: Uuid,
        run: Uuid,
        step: &Step,
        plan: &Value,
    ) -> Result<Option<ApprovalDecision>, RpcError> {
        self.wait_control(session, run, step.id).await?;
        if plan["risk"] != "ask" {
            self.record_approval(
                (session, run),
                step,
                plan,
                None,
                Some("core_policy_not_ask"),
                false,
            )
            .await?;
            return Ok(None);
        }
        self.append(
            session,
            "audit.note",
            json!({"action":"approval_started", "run_id":run,
            "step_id":step.id,"call_id":plan["call_id"],"risk_reasons":plan["risk_reasons"],
            "selection":step.model.selection,"source":"ai"}),
        )
        .await?;
        let mut judge = step.clone();
        judge.approval_only = true;
        // Use the frozen main route, with no tools, retries or transcript reply.
        let step = &judge;
        let messages = vec![
            json!({"role":"user","content":serde_json::to_string(plan).map_err(|_|problem("plan encoding"))?}),
        ];
        let snapshot = match self
            .snapshot(
                session,
                run,
                step,
                "auto_approval",
                Vec::new(),
                Some(messages),
            )
            .await
        {
            Ok(value) => value,
            Err(error) => {
                if self.is_poisoned() {
                    return Err(error);
                }
                self.record_approval(
                    (session, run),
                    step,
                    plan,
                    None,
                    Some("approval_snapshot_unavailable"),
                    false,
                )
                .await?;
                return Ok(None);
            }
        };
        let completion = match self.auxiliary_model(session, run, step, &snapshot).await {
            Ok(value) => value,
            Err(error) => {
                if self.is_poisoned() {
                    return Err(error);
                }
                self.record_approval(
                    (session, run),
                    step,
                    plan,
                    None,
                    Some("approval_request_failed_or_admission_refused"),
                    false,
                )
                .await?;
                return Ok(None);
            }
        };
        if completion.message.get("tool_calls").is_some_and(|calls| {
            !matches!(calls, Value::Null) && calls.as_array().is_none_or(|calls| !calls.is_empty())
        }) {
            let partial = self.asset(encode(&completion)?).await?;
            self.append(session, "model.failed", json!({
                "purpose":"auto_approval","run_id":run,"step_id":step.id,
                "snapshot_event_id":snapshot.0,"kind":"protocol",
                "code":"auto_approval_tool_calls_forbidden","retryable":false,"partial_audit_asset":partial
            })).await?;
            self.record_approval(
                (session, run),
                step,
                plan,
                None,
                Some("auto_approval_tool_calls_forbidden"),
                true,
            )
            .await?;
            return Ok(None);
        }
        // Provider output is an audit asset, never an assistant history message
        // or executable manifest. Metadata remains uninterpreted evidence.
        let audit = self.asset(encode(&completion)?).await?;
        self.append(
            session,
            "audit.note",
            json!({"action":"approval_response", "run_id":run,
            "step_id":step.id,"snapshot_event_id":snapshot.0,"response_audit_asset":audit}),
        )
        .await?;
        let Some(decision) = strict_decision(&completion.message) else {
            self.record_approval(
                (session, run),
                step,
                plan,
                None,
                Some("invalid_approval_output"),
                true,
            )
            .await?;
            return Ok(None);
        };
        // A risk/uncertainty classification asks for a human decision; it
        // neither grants permission nor turns an eligible Ask into a hard deny.
        let fallback = if matches!(decision.category.as_str(), "high_risk" | "uncertain") {
            Some(if decision.category == "high_risk" {
                "approval_high_risk"
            } else {
                "approval_uncertain"
            })
        } else if decision.decision == "allow" && plan["risk"] != "ask" {
            Some("core_policy_not_ask")
        } else {
            None
        };
        self.record_approval(
            (session, run),
            step,
            plan,
            Some(&decision),
            fallback,
            decision.category == "format_error",
        )
        .await?;
        Ok(if fallback.is_some() {
            None
        } else {
            Some(decision)
        })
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
        let history = self.history(session).await?;
        let approval_state = approval_projection(&history);
        let response = history.iter().rev().find(|event| {
            event.kind == "model.response"
                && event.payload["purpose"] == "main"
                && event.payload["run_id"] == json!(run)
                && event.payload["step_id"] == json!(step.id)
        });
        let version = approval_title_version(&history, response)?;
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
        {
            let mut c = self.lock();
            let o = c
                .sessions
                .get_mut(&session)
                .and_then(|s| s.owner.as_mut())
                .ok_or_else(|| problem("owner ended"))?;
            if o.run != run || o.cancel.is_cancelled() {
                return Err(problem("approval owner ended"));
            }
            o.active_elapsed += o.active_since.elapsed();
            o.paused = true;
            o.waiting = Some(Waiting {
                id,
                run,
                decision: None,
                deadline,
            });
        }
        self.save_run(session, run, "waiting_approval", None)
            .await?;
        if let Ok(state) = self.state_window(session).await {
            self.emit("session.state", state);
        }
        let cancel = self.token(session, run)?;
        let decision = loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            // Register before inspecting the Owner so notify_waiters cannot fall
            // between the state check and the first poll of this future.
            changed.as_mut().enable();
            let decision = {
                let c = self.lock();
                c.sessions
                    .get(&session)
                    .and_then(|s| s.owner.as_ref())
                    .and_then(|o| o.waiting.as_ref())
                    .and_then(|w| w.decision)
            };
            if let Some(value) = decision {
                break value;
            }
            if Instant::now() >= deadline || cancel.is_cancelled() {
                break false;
            }
            #[cfg(test)]
            super::tests::pause_notify_race(self, super::tests::NotifyRaceSite::ApprovalWait).await;
            tokio::select! {biased; _=cancel.cancelled()=>break false,
            _=tokio::time::sleep_until(tokio::time::Instant::from_std(deadline))=>break false,
            _=changed=>{} }
        };
        {
            let mut c = self.lock();
            if let Some(o) = c.sessions.get_mut(&session).and_then(|s| s.owner.as_mut()) {
                o.waiting = None;
                o.paused = false;
                o.active_since = Instant::now();
            }
        }
        // Timeout/cancel is a durable denial; a racing decision may already have
        // won SQL but cannot restore a cancelled/expired in-memory owner.
        let pending = self
            .db(move |s| {
                Ok(s.approval_in_session(session, id)?
                    .is_some_and(|a| a.status == "pending"))
            })
            .await?;
        if pending {
            let _ = self
                .db(move |s| s.decide_approval(id, false, "approval expired or owner cancelled"))
                .await?;
            self.append(
                session,
                "approval.decided",
                json!({"approval_id":id,"approved":false,"reason":"expired_or_cancelled"}),
            )
            .await?;
        }
        self.save_run(session, run, "active", None).await?;
        if decision {
            self.wait_control(session, run, step.id).await?;
        }
        Ok(decision)
    }
}
