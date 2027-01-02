//! Bounded, explicit recall of canonical text omitted from one frozen request.
//! Views and cursors describe evidence; they never confer execution authority.
use crate::journal::{AssetRef, JournalEvent};
use crate::wire::{CONFLICT, RpcError};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

mod refs;
pub(crate) use refs::{event_ref, page_ref};

pub(crate) const NAMES: [&str; 2] = ["context.search", "context.event.get"];
pub(crate) const MAX_RESULT: usize = 32_768;
pub(crate) const MAX_RUN_BYTES: usize = 131_072;
pub(crate) const MAX_CALLS: usize = 12;
pub(crate) const MAX_GET_BYTES: usize = 16_384;
const MAX_CURSOR_BYTES: usize = 2048;
const MAX_EVENTS: usize = 1000;
const MAX_SCAN: usize = 1024 * 1024;

pub(crate) fn argument_limits(name: &str) -> &'static [(&'static str, usize)] {
    match name {
        "context.search" => &[
            ("limit", 8),
            ("snippet_bytes", 2048),
            ("neighbor_events", 1),
        ],
        "context.event.get" => &[("max_bytes", MAX_GET_BYTES)],
        _ => &[],
    }
}

#[cfg(test)]
#[path = "../tests/unit/recall.rs"]
mod tests;

fn fail(code: &str) -> RpcError {
    RpcError::new(CONFLICT, code)
}
fn encode(value: &impl Serialize) -> Result<Vec<u8>, RpcError> {
    serde_json::to_vec(value).map_err(|_| fail("recall_encoding_failed"))
}
fn digest(value: &impl Serialize) -> Result<String, RpcError> {
    Ok(crate::compaction::digest(&encode(value)?))
}
fn seq(text: &str) -> Result<u64, RpcError> {
    text.parse::<u64>()
        .ok()
        .filter(|n| n.to_string() == text)
        .ok_or_else(|| fail("recall_invalid_sequence"))
}
fn parse<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, RpcError> {
    serde_json::from_value(value).map_err(|_| RpcError::invalid_params("invalid recall arguments"))
}
fn four() -> usize {
    4
}
fn snippet_bytes() -> usize {
    256
}
// Old event_get intents omitted this field. Keep their fingerprint and range.
fn read_bytes() -> usize {
    1024
}
fn case_sensitive() -> String {
    "sensitive".into()
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum SearchSource {
    Human,
    Team,
    Job,
    Operator,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Search {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default = "case_sensitive")]
    pub case_mode: String,
    #[serde(default)]
    pub event_kinds: Vec<String>,
    #[serde(default)]
    pub roles: Vec<String>,
    // Existing request and cursor digests omit this field.
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<SearchSource>,
    pub run_id: Option<Uuid>,
    pub step_id: Option<Uuid>,
    pub call_id: Option<Uuid>,
    pub tool_name: Option<String>,
    pub after_seq: Option<String>,
    pub before_seq: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    #[serde(default = "four")]
    pub limit: usize,
    #[serde(default = "snippet_bytes")]
    pub snippet_bytes: usize,
    #[serde(default)]
    pub neighbor_events: usize,
    pub view_ref: Option<String>,
    pub cursor: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Get {
    pub view_ref: String,
    pub event_id: Uuid,
    pub offset: Option<usize>,
    #[serde(default = "read_bytes")]
    pub max_bytes: usize,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Resume {
    seq: String,
    event_id: Uuid,
    recall_text_offset: usize,
    event_complete: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    version: u32,
    view_ref: String,
    filter_digest: String,
    resume: Resume,
}
#[derive(Clone, Debug, Serialize)]
struct View {
    recall_view_version: u32,
    recall_text_version: u32,
    session_id: Uuid,
    run_id: Uuid,
    snapshot_event_id: Uuid,
    source_cutoff: String,
    projection_version: u32,
    compaction_plan_version: Option<u32>,
    compaction_plan_digest: Option<String>,
    request_sha256: String,
    snapshot_sha256: String,
    #[serde(skip)]
    raw: BTreeSet<Uuid>,
    #[serde(skip)]
    checkpoint_through: Option<u64>,
    #[serde(skip)]
    l1: BTreeMap<Uuid, (usize, usize, usize)>,
    #[serde(skip)]
    l2: BTreeSet<Uuid>,
}
impl View {
    fn reference(&self) -> Result<String, RpcError> {
        Ok(format!(
            "recall1:{}:{}",
            self.snapshot_event_id,
            digest(self)?
        ))
    }
    fn representation(&self, source: &Source<'_>) -> &'static str {
        let id = source.event.event_id;
        // Protected groups before a manual interval remain in the frozen view.
        if !self.raw.contains(&id)
            && self
                .checkpoint_through
                .is_some_and(|through| source.seq <= through)
            || self.l2.contains(&id)
        {
            "summary_only"
        } else if self.l1.contains_key(&id) {
            "l1_transformed"
        } else if self.raw.contains(&id) {
            "raw_exact"
        } else {
            "not_present"
        }
    }
    fn range(&self, source: &Source<'_>, text: &str) -> Result<(usize, usize), RpcError> {
        let id = source.event.event_id;
        match self.representation(source) {
            "raw_exact" => Err(fail("event_not_recallable")),
            "l1_transformed" => {
                let (head, tail, original) = self.l1[&id];
                let end = original
                    .checked_sub(tail)
                    .ok_or_else(|| fail("recall_view_invalid"))?;
                if original != text.len()
                    || head >= end
                    || !text.is_char_boundary(head)
                    || !text.is_char_boundary(end)
                {
                    return Err(fail("recall_view_invalid"));
                }
                Ok((head, end))
            }
            _ => Ok((0, text.len())),
        }
    }
}

pub(crate) struct Request<'a> {
    pub session: Uuid,
    pub run: Uuid,
    pub step: Uuid,
    pub name: &'a str,
    pub args: Value,
    /// Remaining budget for the entire serialized tool outcome, including envelope.
    pub max_bytes: usize,
}
pub(crate) struct Previous<'a> {
    pub call: Uuid,
    pub result: Value,
    /// Continuations borrow the initial query, even after a restart.
    pub args: &'a Value,
}

#[derive(Debug, Serialize)]
pub(crate) struct Remaining {
    pub calls: usize,
    pub bytes: usize,
}

/// Count the actual canonical tool-result JSON, not just its inner payload.
pub(crate) fn result_bytes(result: &Value) -> Result<usize, RpcError> {
    Ok(
        encode(&json!({"status":"completed","effect":"read","result":result,"artifacts":[]}))?
            .len(),
    )
}

fn snapshot<'a>(
    history: &'a [JournalEvent],
    request: &Request<'_>,
    reference: Option<&str>,
) -> Result<&'a JournalEvent, RpcError> {
    let target = reference
        .map(|value| {
            let mut parts = value.split(':');
            if parts.next() != Some("recall1") {
                return Err(fail("recall_view_invalid"));
            }
            let id = parts
                .next()
                .and_then(|s| Uuid::parse_str(s).ok())
                .filter(|id| !id.is_nil())
                .ok_or_else(|| fail("recall_view_invalid"))?;
            let hash = parts.next().ok_or_else(|| fail("recall_view_invalid"))?;
            if hash.len() != 64
                || !hash
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                || parts.next().is_some()
            {
                return Err(fail("recall_view_invalid"));
            }
            Ok(id)
        })
        .transpose()?;
    history
        .iter()
        .rev()
        .find(|event| {
            event.session_id == request.session
                && event.kind == "request.snapshot"
                && event.payload["purpose"] == "main"
                && event.payload["run_id"] == json!(request.run)
                && target.map_or_else(
                    || event.payload["step_id"] == json!(request.step),
                    |id| event.event_id == id,
                )
        })
        .ok_or_else(|| fail("recall_view_invalid"))
}

fn view(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    history: &[JournalEvent],
    snapshot: &JournalEvent,
    verify_request: bool,
) -> Result<View, RpcError> {
    let p = &snapshot.payload;
    if p.get("root_image_projection").is_some() || p.get("shared_image_projection").is_some() {
        return Err(fail("recall_root_image_context_unsupported"));
    }
    let version = p["projection_version"]
        .as_u64()
        .filter(|v| matches!(v, 2..=4))
        .ok_or_else(|| fail("recall_view_invalid"))? as u32;
    let request: AssetRef = parse(p["request_body_asset"].clone())?;
    let checkpoint = crate::projection::context_checkpoint(read, history, snapshot)?;
    let (ids, plan) = if verify_request {
        let copy = crate::projection::verified_asset(read, &request)?;
        let projected = crate::projection::project_with_checkpoint(
            read,
            snapshot,
            history,
            checkpoint.as_ref(),
            Some(&copy),
        )?;
        if projected.bytes != copy {
            return Err(fail("recall_view_invalid"));
        }
        (projected.ids, projected.plan)
    } else {
        // Replay of a prior receipt needs its omitted ranges, not a recursive
        // reconstruction of every earlier request that contained one.
        let plan = if matches!(version, 3 | 4) {
            Some(crate::projection::read_context_plan(
                read,
                snapshot,
                u64::from(version),
            )?)
        } else if p.get("context_plan_asset").is_some() {
            return Err(fail("recall_view_invalid"));
        } else {
            None
        };
        (parse(p["context_event_ids"].clone())?, plan)
    };
    let mut value = View {
        recall_view_version: 1,
        recall_text_version: 1,
        session_id: snapshot.session_id,
        run_id: parse(p["run_id"].clone())?,
        snapshot_event_id: snapshot.event_id,
        source_cutoff: seq(&snapshot.seq)?
            .checked_sub(1)
            .ok_or_else(|| fail("recall_view_invalid"))?
            .to_string(),
        projection_version: version,
        compaction_plan_version: None,
        compaction_plan_digest: None,
        request_sha256: request.sha256,
        snapshot_sha256: digest(snapshot)?,
        raw: ids.into_iter().collect(),
        checkpoint_through: checkpoint.map(|anchor| seq(&anchor.last_seq)).transpose()?,
        l1: BTreeMap::new(),
        l2: BTreeSet::new(),
    };
    if let Some(plan) = plan {
        value.compaction_plan_version = Some(plan.version);
        value.compaction_plan_digest = Some(parse(p["context_plan_sha256"].clone())?);
        for transform in plan.l1.transforms {
            if transform.kind != crate::compaction::KIND_TOOL_RESULT_REPLACE
                || !value.raw.contains(&transform.target_event_id)
            {
                return Err(fail("recall_view_invalid"));
            }
            value.l1.insert(
                transform.target_event_id,
                (
                    transform.head_bytes as usize,
                    transform.tail_bytes as usize,
                    transform.original_bytes as usize,
                ),
            );
        }
        if let Some(l2) = plan.l2 {
            value
                .l2
                .extend(l2.covered.messages.into_iter().map(|m| m.event_id));
        }
    }
    Ok(value)
}

#[derive(Clone)]
struct Source<'a> {
    seq: u64,
    event: &'a JournalEvent,
    role: &'static str,
    run: Option<Uuid>,
    step: Option<Uuid>,
    call: Option<Uuid>,
    tool: Option<String>,
}
impl Source<'_> {
    fn origin(&self) -> Option<SearchSource> {
        match self.role {
            "assistant" => Some(SearchSource::Assistant),
            "tool" => Some(SearchSource::Tool),
            _ if crate::projection::is_direct_turn(self.event) => Some(SearchSource::Human),
            _ => match self.event.payload["origin"].as_str()? {
                "team_message" | "team_completion" | "team_manual_completion" => {
                    Some(SearchSource::Team)
                }
                "job_completion" => Some(SearchSource::Job),
                "operator_verification" => Some(SearchSource::Operator),
                _ => None,
            },
        }
    }
}
fn identity(value: &Value) -> Option<Uuid> {
    value
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .filter(|id| !id.is_nil())
}
fn sources<'a>(
    history: &'a [JournalEvent],
    view: &View,
    check: &dyn Fn() -> Result<(), RpcError>,
) -> Result<Vec<Source<'a>>, RpcError> {
    let cutoff = seq(&view.source_cutoff)?;
    let steps = history
        .iter()
        .filter(|e| e.kind == "request.snapshot" && seq(&e.seq).is_ok_and(|s| s <= cutoff + 1))
        .filter_map(|e| {
            Some((
                identity(&e.payload["step_id"])?,
                identity(&e.payload["run_id"])?,
            ))
        })
        .collect::<BTreeMap<_, _>>();
    let intents = history
        .iter()
        .filter(|e| e.kind == "tool.intent" && seq(&e.seq).is_ok_and(|s| s <= cutoff))
        .filter_map(|e| Some((identity(&e.payload["call_id"])?, e)))
        .collect::<BTreeMap<_, _>>();
    let mut values = Vec::new();
    for event in history.iter().rev() {
        check()?;
        if event.session_id != view.session_id {
            continue;
        }
        let event_seq = seq(&event.seq)?;
        if event_seq > cutoff {
            continue;
        }
        let (role, intent) = match event.kind.as_str() {
            "user.message" => ("user", None),
            "model.response" if event.payload["purpose"] == "main" => ("assistant", None),
            "tool.result" => {
                let Some(intent) = identity(&event.payload["call_id"])
                    .and_then(|id| intents.get(&id))
                    .copied()
                else {
                    continue;
                };
                let Some(name) = intent.payload["plan"]["name"].as_str() else {
                    continue;
                };
                if NAMES.contains(&name) {
                    continue;
                }
                ("tool", Some(intent))
            }
            _ => continue,
        };
        let fields = intent.map_or(&event.payload, |e| &e.payload);
        let step = identity(&fields["step_id"]);
        values.push(Source {
            seq: event_seq,
            event,
            role,
            run: identity(&fields["run_id"])
                .or_else(|| step.and_then(|id| steps.get(&id).copied())),
            step,
            call: identity(&fields["call_id"]),
            tool: intent
                .and_then(|e| e.payload["plan"]["name"].as_str())
                .map(str::to_owned),
        });
    }
    Ok(values)
}
fn canonical(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    source: &Source<'_>,
) -> Result<String, RpcError> {
    let (mut message, original) = if source.event.kind == "user.message" {
        crate::projection::message_and_original_from_reader(read, source.event)?
    } else {
        (
            crate::projection::model_message_from_reader(read, source.event)?,
            None,
        )
    };
    if message["role"] != source.role {
        return Err(fail("recall_source_invalid"));
    }
    if let Some(original) = original {
        return Ok(original);
    }
    // An unversioned journal can still carry a separate original.
    if source.event.kind == "user.message" {
        if let Some(text) = source
            .event
            .payload
            .get("original_content")
            .and_then(Value::as_str)
        {
            return Ok(text.into());
        }
        if let Some(reference) = source.event.payload.get("original_content_asset") {
            return String::from_utf8(crate::projection::verified_asset(
                read,
                &parse(reference.clone())?,
            )?)
            .map_err(|_| fail("recall_source_invalid"));
        }
    }
    match message.get_mut("content").map(Value::take) {
        Some(Value::String(text)) => Ok(text),
        Some(Value::Null) | None => Ok(String::new()),
        _ => Err(fail("recall_source_invalid")),
    }
}
fn timestamp(value: &str) -> Result<chrono::DateTime<chrono::FixedOffset>, RpcError> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map_err(|_| RpcError::invalid_params("invalid recall timestamp"))
}
fn validate_search(args: &mut Search, all: &[Source<'_>]) -> Result<(), RpcError> {
    args.event_kinds.sort();
    args.event_kinds.dedup();
    args.roles.sort();
    args.roles.dedup();
    let invalid_query = match &args.query {
        Some(query) => query.len() > 256 || query.trim().is_empty(),
        None => args.source.is_none() || args.neighbor_events != 0,
    };
    if invalid_query
        || !matches!(args.case_mode.as_str(), "sensitive" | "ascii_insensitive")
        || !(1..=8).contains(&args.limit)
        || !(64..=2048).contains(&args.snippet_bytes)
        || args.neighbor_events > 1
        || args.event_kinds.iter().any(|v| {
            !matches!(
                v.as_str(),
                "user.message" | "model.response" | "tool.result"
            )
        })
        || args
            .roles
            .iter()
            .any(|v| !matches!(v.as_str(), "user" | "assistant" | "tool"))
        || args.tool_name.as_ref().is_some_and(|s| {
            s.is_empty()
                || s.len() > 128
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_')
        })
        || args
            .cursor
            .as_ref()
            .is_some_and(|s| s.len() > MAX_CURSOR_BYTES)
    {
        return Err(RpcError::invalid_params("invalid recall query or limits"));
    }
    for (id, exists) in [
        (
            args.run_id,
            args.run_id
                .is_some_and(|id| all.iter().any(|s| s.run == Some(id))),
        ),
        (
            args.step_id,
            args.step_id
                .is_some_and(|id| all.iter().any(|s| s.step == Some(id))),
        ),
        (
            args.call_id,
            args.call_id
                .is_some_and(|id| all.iter().any(|s| s.call == Some(id))),
        ),
    ] {
        if id.is_some() && !exists {
            return Err(RpcError::invalid_params("invalid recall source filter"));
        }
    }
    let after = args.after_seq.as_deref().map(seq).transpose()?.unwrap_or(0);
    if args
        .before_seq
        .as_deref()
        .map(seq)
        .transpose()?
        .is_some_and(|before| after >= before)
    {
        return Err(RpcError::invalid_params("reversed recall sequence range"));
    }
    let from = args.from.as_deref().map(timestamp).transpose()?;
    let to = args.to.as_deref().map(timestamp).transpose()?;
    if from.zip(to).is_some_and(|(from, to)| from >= to) {
        return Err(RpcError::invalid_params("reversed recall time range"));
    }
    Ok(())
}
fn allowed(source: &Source<'_>, args: &Search) -> Result<bool, RpcError> {
    let event = source.event;
    let number = source.seq;
    Ok(
        (args.event_kinds.is_empty() || args.event_kinds.contains(&event.kind))
            && (args.roles.is_empty() || args.roles.iter().any(|r| r == source.role))
            && (args.source.is_none() || args.source == source.origin())
            && args.run_id.is_none_or(|id| source.run == Some(id))
            && args.step_id.is_none_or(|id| source.step == Some(id))
            && args.call_id.is_none_or(|id| source.call == Some(id))
            // Filter by the model-visible name without changing the spelling
            // used in a frozen query or cursor digest.
            && args.tool_name.as_deref().is_none_or(|name| {
                source.tool.as_deref() == Some(crate::runtime::core_tool_name(name))
            })
            && args
                .after_seq
                .as_deref()
                .map(seq)
                .transpose()?
                .is_none_or(|after| number > after)
            && args
                .before_seq
                .as_deref()
                .map(seq)
                .transpose()?
                .is_none_or(|before| number <= before)
            && args
                .from
                .as_deref()
                .map(timestamp)
                .transpose()?
                .is_none_or(|from| timestamp(&event.created_at).is_ok_and(|at| at >= from))
            && args
                .to
                .as_deref()
                .map(timestamp)
                .transpose()?
                .is_none_or(|to| timestamp(&event.created_at).is_ok_and(|at| at < to)),
    )
}
fn boundary_before(text: &str, offset: usize) -> usize {
    let mut n = offset.min(text.len());
    while !text.is_char_boundary(n) {
        n -= 1;
    }
    n
}
fn boundary_after(text: &str, offset: usize) -> usize {
    let mut n = offset.min(text.len());
    while !text.is_char_boundary(n) {
        n += 1;
    }
    n
}
fn source_info(
    source: &Source<'_>,
    view: &View,
    text: &str,
    include_origin: bool,
) -> Result<Value, RpcError> {
    let mut info = json!({"event_id":source.event.event_id,"seq":source.event.seq,"created_at":source.event.created_at,"kind":source.event.kind,"role":source.role,
        "run_id":source.run,"step_id":source.step,"call_id":source.call,"tool_name":source.tool,"representation":view.representation(source),
        "source_sha256":digest(source.event)?,"text_sha256":crate::compaction::digest(text.as_bytes())});
    if include_origin {
        info["source"] = json!(source.origin());
    }
    Ok(info)
}
fn response(view: &View, reference: &str, fingerprint: &str, operation: &str) -> Value {
    let mut result = json!(view);
    let object = result.as_object_mut().expect("view is object");
    object.extend(json!({"status":"ok","operation":operation,"historical_evidence":true,"instruction_authority":"none","view_ref":reference,"request_digest":fingerprint}).as_object().unwrap().clone());
    result
}
fn duplicate(previous: &[Previous], fingerprint: &str, reference: &str) -> Option<Value> {
    previous.iter().find(|old|old.result["status"]=="ok"&&old.result["request_digest"]==fingerprint&&old.result["view_ref"]==reference)
        .map(|old|json!({"status":"duplicate","duplicate_of_call_id":old.call,"view_ref":reference,"historical_evidence":true,"instruction_authority":"none"}))
}
fn cursor(reference: &str, filter: &str, resume: Resume) -> Result<String, RpcError> {
    Ok(URL_SAFE_NO_PAD.encode(encode(&Cursor {
        version: 1,
        view_ref: reference.into(),
        filter_digest: filter.into(),
        resume,
    })?))
}
fn page(
    result: &mut Value,
    hits: &[Value],
    resume: Option<&Resume>,
    reference: &str,
    filter: &str,
    reason: &str,
    (events, bytes): (usize, usize),
) -> Result<(), RpcError> {
    result["matches"] = json!(hits);
    result["match_count"] = json!(hits.len());
    result["has_more"] = json!(resume.is_some());
    result["next_cursor"] = json!(
        resume
            .map(|r| cursor(reference, filter, r.clone()))
            .transpose()?
    );
    result["limit_reason"] = json!(reason);
    result["truncated"] = json!(resume.is_some());
    result["scanned_events"] = json!(events);
    result["scanned_bytes"] = json!(bytes);
    Ok(())
}

fn resume_at(source: &Source<'_>, offset: usize, complete: bool) -> Resume {
    Resume {
        seq: source.event.seq.clone(),
        event_id: source.event.event_id,
        recall_text_offset: offset,
        event_complete: complete,
    }
}
fn hit(
    source: &Source<'_>,
    view: &View,
    text: &str,
    range: (usize, usize),
    matched: Option<(usize, usize)>,
    limit: usize,
) -> Result<Value, RpcError> {
    let first = if let Some((start, end)) = matched {
        let padding = limit.saturating_sub(end - start) / 2;
        boundary_after(text, start.saturating_sub(padding).max(range.0))
    } else {
        range.0
    };
    let last = boundary_before(text, first.saturating_add(limit).min(range.1));
    let mut value = source_info(source, view, text, true)?;
    value["match_start"] = json!(matched.map(|(start, _)| start));
    value["match_end"] = json!(matched.map(|(_, end)| end));
    value["snippet_start"] = json!(first);
    value["snippet_end"] = json!(last);
    value["snippet"] = json!(&text[first..last]);
    value["snippet_truncated"] = json!(first > range.0 || last < range.1);
    Ok(value)
}

pub(crate) fn execute(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    history: &[JournalEvent],
    mut request: Request<'_>,
    previous: &[Previous],
    check: &dyn Fn() -> Result<(), RpcError>,
) -> Result<(Value, usize), RpcError> {
    check()?;
    refs::expand(request.name, &mut request.args, previous)?;
    let reference = request.args.get("view_ref").and_then(Value::as_str);
    if reference
        .is_some_and(|reference| !previous.iter().any(|p| p.result["view_ref"] == reference))
    {
        return Err(fail("recall_view_invalid"));
    }
    let snapshot = snapshot(history, &request, reference)?;
    let guarded_read = |r: &AssetRef| {
        check()?;
        let value = read(r)?;
        check()?;
        Ok(value)
    };
    let view = view(&guarded_read, history, snapshot, true)?;
    let resolved = view.reference()?;
    if reference.is_some_and(|r| r != resolved) {
        return Err(fail("recall_view_invalid"));
    }
    let all = sources(history, &view, check)?;
    let max_bytes = request.max_bytes.min(MAX_RESULT);
    let result = match request.name {
        "context.search" => search(
            &guarded_read,
            &all,
            &view,
            &resolved,
            parse(request.args)?,
            previous,
            (max_bytes, check),
        )?,
        "context.event.get" => get(
            &guarded_read,
            &all,
            &view,
            &resolved,
            resolve_get(request.args, &all, &view, &resolved)?,
            previous,
            max_bytes,
        )?,
        _ => return Err(RpcError::invalid_params("unknown recall operation")),
    };
    let size = result_bytes(&result)?;
    if size > max_bytes {
        return Err(fail("recall_budget_exceeded"));
    }
    if let Err(error) = check()
        && (error.message != "recall_deadline" || result["limit_reason"] != "deadline")
    {
        return Err(error);
    }
    Ok((result, size))
}

fn search(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    all: &[Source<'_>],
    view: &View,
    reference: &str,
    mut args: Search,
    previous: &[Previous],
    (max_bytes, check): (usize, &dyn Fn() -> Result<(), RpcError>),
) -> Result<Value, RpcError> {
    validate_search(&mut args, all)?;
    if args.cursor.is_some() && args.view_ref.is_none() {
        return Err(RpcError::invalid_params("cursor requires view_ref"));
    }
    args.view_ref = Some(reference.into());
    let fingerprint = digest(&json!({"tool":"context.search","args":args}))?;
    if let Some(result) = duplicate(previous, &fingerprint, reference) {
        return Ok(result);
    }
    let supplied = args.cursor.take();
    let filter = digest(&args)?;
    let resume = supplied
        .as_ref()
        .map(|text| {
            if !previous
                .iter()
                .any(|p| p.result["next_cursor"] == *text && p.result["view_ref"] == reference)
            {
                return Err(fail("recall_cursor_invalid"));
            }
            let cursor: Cursor = serde_json::from_slice(
                &URL_SAFE_NO_PAD
                    .decode(text)
                    .map_err(|_| fail("recall_cursor_invalid"))?,
            )
            .map_err(|_| fail("recall_cursor_invalid"))?;
            if cursor.version != 1 || cursor.view_ref != reference || cursor.filter_digest != filter
            {
                return Err(fail("recall_cursor_invalid"));
            }
            Ok(cursor.resume)
        })
        .transpose()?;
    let eligible = all
        .iter()
        .filter(|s| view.representation(s) != "raw_exact")
        .map(|s| allowed(s, &args).map(|yes| yes.then_some(s)))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let mut index = 0;
    let mut offset = None;
    if let Some(resume) = resume {
        index = eligible
            .iter()
            .position(|s| s.event.event_id == resume.event_id && s.event.seq == resume.seq)
            .ok_or_else(|| fail("recall_cursor_invalid"))?;
        if resume.event_complete {
            index += 1;
        } else {
            offset = Some(resume.recall_text_offset);
        }
    }
    let mut result = response(view, reference, &fingerprint, "search");
    let mut hits = Vec::new();
    let mut scanned_events = 0;
    let mut scanned_bytes = 0;
    let mut reason = "none";
    let mut next = None;
    let mut neighbor_source = None;
    let target = args.limit.saturating_sub(args.neighbor_events).max(1);
    'events: while index < eligible.len() {
        let source = eligible[index];
        let first = if view.representation(source) == "l1_transformed" {
            view.l1[&source.event.event_id].0
        } else {
            0
        };
        let pending = resume_at(source, offset.unwrap_or(first), false);
        match check() {
            Ok(()) => {}
            Err(e) if e.message == "recall_deadline" => {
                reason = "deadline";
                next = Some(pending);
                break;
            }
            Err(e) => return Err(e),
        }
        if scanned_events >= MAX_EVENTS {
            reason = "scan_event_limit";
            next = Some(pending);
            break;
        }
        if scanned_bytes >= MAX_SCAN {
            reason = "scan_byte_limit";
            next = Some(pending);
            break;
        }
        let text = match canonical(read, source) {
            Ok(text) => text,
            Err(e) if e.message == "recall_deadline" => {
                reason = "deadline";
                next = Some(pending);
                break;
            }
            Err(e) => return Err(e),
        };
        let range = view.range(source, &text)?;
        let mut pos = offset.take().unwrap_or(range.0);
        if pos < range.0 || pos > range.1 || !text.is_char_boundary(pos) {
            return Err(fail("recall_cursor_invalid"));
        }
        scanned_events += 1;
        let available = MAX_SCAN - scanned_bytes;
        let end = boundary_before(&text, pos.saturating_add(available).min(range.1));
        if end == pos && pos < range.1 {
            reason = "scan_byte_limit";
            next = Some(resume_at(source, pos, false));
            break;
        }
        if pos == range.1 {
            index += 1;
            continue;
        }

        let matched = if let Some(query) = &args.query {
            let begin = pos;
            while pos + query.len() <= end {
                if (pos - begin) % 1024 == 0 {
                    match check() {
                        Ok(()) => {}
                        Err(e) if e.message == "recall_deadline" => {
                            scanned_bytes += pos - begin;
                            reason = "deadline";
                            next = Some(resume_at(source, boundary_after(&text, pos), false));
                            break 'events;
                        }
                        Err(e) => return Err(e),
                    }
                }
                let candidate = &text.as_bytes()[pos..pos + query.len()];
                let found = if args.case_mode == "sensitive" {
                    candidate == query.as_bytes()
                } else {
                    candidate.eq_ignore_ascii_case(query.as_bytes())
                };
                if found {
                    break;
                }
                pos += 1;
            }
            let stop = pos + query.len();
            if stop > end {
                scanned_bytes += end - begin;
                if end < range.1 {
                    // Resume at the first untested start, including any partial match.
                    next = Some(resume_at(source, boundary_after(&text, pos), false));
                    reason = "scan_byte_limit";
                    break;
                }
                index += 1;
                continue;
            }
            scanned_bytes += stop - begin;
            Some((pos, stop))
        } else {
            // Browsing examines just the omitted prefix. It does not search
            // for an empty string or consume the uninspected tail.
            let stop = boundary_before(&text, (pos + args.snippet_bytes).min(end));
            scanned_bytes += stop - pos;
            None
        };
        // A single snippet represents the entire event, even if it has an unscanned tail.
        let following = (index + 1 < eligible.len()).then(|| resume_at(source, range.1, true));
        let mut size = args.snippet_bytes;
        loop {
            hits.push(hit(source, view, &text, range, matched, size)?);
            page(
                &mut result,
                &hits,
                following.as_ref(),
                reference,
                &filter,
                "match_limit",
                (scanned_events, scanned_bytes),
            )?;
            if result_bytes(&result)? <= max_bytes {
                break;
            }
            hits.pop();
            if size <= 64 {
                reason = "response_byte_limit";
                next = Some(resume_at(source, pos, false));
                break 'events;
            }
            size = (size / 2).max(64);
        }
        neighbor_source = eligible.get(index + 1).copied();
        if hits.len() >= target {
            next = following;
            reason = if next.is_some() {
                "match_limit"
            } else {
                "none"
            };
            break;
        }
        index += 1;
    }
    // Sources are in reverse journal order. The next eligible event after the
    // last match is always older than all hits already added to this page.
    if args.neighbor_events == 1
        && hits.len() < args.limit
        && scanned_events < MAX_EVENTS
        && scanned_bytes < MAX_SCAN
        && let (Some(source), Some(parent)) = (neighbor_source, hits.last())
    {
        match check() {
            Err(error) if error.message != "recall_deadline" => return Err(error),
            Err(_) => {}
            Ok(()) => match canonical(read, source) {
                Ok(text) => {
                    let range = view.range(source, &text)?;
                    let size = args.snippet_bytes.min(MAX_SCAN - scanned_bytes);
                    if size >= 4 && range.0 < range.1 {
                        let end = boundary_before(&text, (range.0 + size).min(range.1));
                        let mut neighbor = hit(source, view, &text, range, None, size)?;
                        neighbor["neighbor_of_event_id"] = parent["event_id"].clone();
                        scanned_events += 1;
                        scanned_bytes += end - range.0;
                        hits.push(neighbor);
                        page(
                            &mut result,
                            &hits,
                            next.as_ref(),
                            reference,
                            &filter,
                            reason,
                            (scanned_events, scanned_bytes),
                        )?;
                        if result_bytes(&result)? > max_bytes {
                            hits.pop();
                        }
                    }
                }
                Err(e) if e.message == "recall_deadline" => {}
                Err(e) => return Err(e),
            },
        }
    }
    page(
        &mut result,
        &hits,
        next.as_ref(),
        reference,
        &filter,
        reason,
        (scanned_events, scanned_bytes),
    )?;
    Ok(result)
}

/// A marker identifies a gap in the current request, not an arbitrary past
/// call. Normalize to the existing event key so paging, duplicates and replay
/// use the same frozen bytes as a search followed by an event read.
fn resolve_get(
    args: Value,
    all: &[Source<'_>],
    view: &View,
    reference: &str,
) -> Result<Get, RpcError> {
    if args.get("call_id").is_none() {
        return parse(args);
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ByCall {
        call_id: Uuid,
        offset: Option<usize>,
        max_bytes: Option<usize>,
    }
    let args: ByCall = parse(args)?;
    let source = all
        .iter()
        .find(|s| s.call == Some(args.call_id) && view.representation(s) == "l1_transformed")
        .ok_or_else(|| fail("event_not_recallable"))?;
    Ok(Get {
        view_ref: reference.into(),
        event_id: source.event.event_id,
        offset: args.offset,
        max_bytes: args.max_bytes.unwrap_or(MAX_GET_BYTES),
    })
}

fn get(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    all: &[Source<'_>],
    view: &View,
    reference: &str,
    mut args: Get,
    previous: &[Previous],
    max_bytes: usize,
) -> Result<Value, RpcError> {
    if args.event_id.is_nil() || args.max_bytes == 0 || args.max_bytes > MAX_GET_BYTES {
        return Err(RpcError::invalid_params("invalid recall read limit"));
    }
    let source = all
        .iter()
        .find(|s| s.event.event_id == args.event_id)
        .ok_or_else(|| fail("event_not_recallable"))?;
    if view.representation(source) == "raw_exact" {
        return Err(fail("event_not_recallable"));
    }
    let text = canonical(read, source)?;
    let range = view.range(source, &text)?;
    let start = args.offset.unwrap_or(range.0);
    if start < range.0 || start >= range.1 {
        return Err(fail("offset_not_recallable").with_data(json!({"suggested_offset":range.0})));
    }
    if !text.is_char_boundary(start) {
        return Err(fail("offset_inside_character")
            .with_data(json!({"suggested_offset":boundary_before(&text, start)})));
    }
    args.offset = Some(start);
    let fingerprint = digest(&json!({"tool":"context.event.get","args":args}))?;
    if let Some(result) = duplicate(previous, &fingerprint, reference) {
        return Ok(result);
    }
    let mut result = response(view, reference, &fingerprint, "event_get");
    result["source"] = source_info(source, view, &text, true)?;
    let mut size = args.max_bytes;
    loop {
        let end = boundary_before(&text, start.saturating_add(size).min(range.1));
        if end <= start {
            return Err(if size == args.max_bytes {
                RpcError::invalid_params("max_bytes cannot hold the next UTF-8 character")
            } else {
                fail("recall_budget_exceeded")
            });
        }
        result["text"] = json!(&text[start..end]);
        result["start_offset"] = json!(start);
        result["next_offset"] = json!(end);
        result["end_of_event"] = json!(end == range.1);
        result["truncated"] = json!(end < range.1);
        if result_bytes(&result)? <= max_bytes {
            return Ok(result);
        }
        size /= 2;
    }
}

/// Persisted accounting uses the ordinary intent/result chain. No cache or
/// caller-supplied counter can reset a run's quota or manufacture a cursor.
pub(crate) fn previous<'a>(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    history: &'a [JournalEvent],
    session: Uuid,
    run: Uuid,
    before: u64,
) -> Result<(usize, usize, Vec<Previous<'a>>), RpcError> {
    let intents = history
        .iter()
        .filter(|e| {
            e.session_id == session
                && e.kind == "tool.intent"
                && e.payload["run_id"] == json!(run)
                && NAMES.iter().any(|name| e.payload["plan"]["name"] == *name)
                && seq(&e.seq).is_ok_and(|s| s < before)
        })
        .collect::<Vec<_>>();
    let mut bytes = 0usize;
    let mut values = Vec::new();
    for intent in &intents {
        let call =
            identity(&intent.payload["call_id"]).ok_or_else(|| fail("recall_evidence_invalid"))?;
        if let Some(event) = history.iter().find(|e| {
            e.kind == "tool.result"
                && e.payload["call_id"] == json!(call)
                && seq(&e.seq).is_ok_and(|s| s < before)
        }) {
            let message = crate::projection::message_from_reader(read, event)?;
            let text = message["content"]
                .as_str()
                .ok_or_else(|| fail("recall_evidence_invalid"))?;
            bytes = bytes.saturating_add(text.len());
            let mut outcome: Value =
                serde_json::from_str(text).map_err(|_| fail("recall_evidence_invalid"))?;
            if outcome["status"] == "completed" {
                let args = &intent.payload["plan"]["arguments"];
                let args = refs::page(args, &values)?.map_or(args, |page| page.args);
                values.push(Previous {
                    call,
                    result: outcome["result"].take(),
                    args,
                });
            }
        }
    }
    Ok((intents.len(), bytes, values))
}
fn number(value: &Value) -> Result<usize, RpcError> {
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| fail("recall_evidence_invalid"))
}
fn keys(value: &Value, base: &Value, extra: &[&str]) -> Result<(), RpcError> {
    let object = value
        .as_object()
        .ok_or_else(|| fail("recall_evidence_invalid"))?;
    let expected = base
        .as_object()
        .ok_or_else(|| fail("recall_evidence_invalid"))?;
    if object.len() != expected.len() + extra.len()
        || expected.iter().any(|(key, v)| value.get(key) != Some(v))
        || extra.iter().any(|key| !object.contains_key(*key))
    {
        return Err(fail("recall_evidence_invalid"));
    }
    Ok(())
}

/// Replay verifies only the cited byte ranges and frozen metadata. It never
/// executes a query, walks a live filesystem or invokes a provider/tool.
pub(crate) fn validate_frozen(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    event: &JournalEvent,
    history: &[JournalEvent],
) -> Result<(), RpcError> {
    if event.kind != "tool.result" {
        return Ok(());
    }
    let Some(intent) = history.iter().find(|e| {
        e.kind == "tool.intent"
            && e.payload["call_id"] == event.payload["call_id"]
            && seq(&e.seq).is_ok_and(|s| s < seq(&event.seq).unwrap_or(0))
    }) else {
        return Ok(());
    };
    let Some(name) = intent.payload["plan"]["name"]
        .as_str()
        .filter(|name| NAMES.contains(name))
    else {
        return Ok(());
    };
    let message = crate::projection::message_from_reader(read, event)?;
    let text = message["content"]
        .as_str()
        .ok_or_else(|| fail("recall_evidence_invalid"))?;
    let mut outcome: Value =
        serde_json::from_str(text).map_err(|_| fail("recall_evidence_invalid"))?;
    if outcome["status"] != "completed" {
        return Ok(());
    }
    if outcome["effect"] != "read"
        || !outcome["artifacts"]
            .as_array()
            .is_some_and(|v| v.is_empty())
        || text.len() > MAX_RESULT
    {
        return Err(fail("recall_evidence_invalid"));
    }
    // A clamped request records its effective limits beside the evidence.
    // Check those against the admitted call before comparing the frozen body.
    if let Some(effective) = outcome["result"]
        .as_object_mut()
        .and_then(|r| r.remove("effective"))
    {
        let limits = argument_limits(name);
        let args = &intent.payload["plan"]["arguments"];
        if !effective.as_object().is_some_and(|fields| {
            !fields.is_empty()
                && fields.iter().all(|(key, value)| {
                    args.get(key) == Some(value)
                        && limits.iter().any(|(k, max)| key == k && value == *max)
                })
        }) {
            return Err(fail("recall_evidence_invalid"));
        }
    }
    let result = &outcome["result"];
    let reference = result["view_ref"]
        .as_str()
        .ok_or_else(|| fail("recall_evidence_invalid"))?;
    let mut request = Request {
        session: event.session_id,
        run: parse(intent.payload["run_id"].clone())?,
        step: parse(intent.payload["step_id"].clone())?,
        name,
        args: intent.payload["plan"]["arguments"].clone(),
        max_bytes: MAX_RESULT,
    };
    let (calls, bytes, prior) = previous(
        read,
        history,
        request.session,
        request.run,
        seq(&intent.seq)?,
    )?;
    refs::expand(name, &mut request.args, &prior)?;
    let requested_view = request.args.get("view_ref").and_then(Value::as_str);
    let snapshot = snapshot(history, &request, requested_view)?;
    if seq(&snapshot.seq)? >= seq(&intent.seq)? {
        return Err(fail("recall_evidence_invalid"));
    }
    let view = view(read, history, snapshot, false)?;
    if view.reference()? != reference {
        return Err(fail("recall_view_invalid"));
    }
    if requested_view
        .is_some_and(|r| r != reference || !prior.iter().any(|p| p.result["view_ref"] == r))
    {
        return Err(fail("recall_view_invalid"));
    }
    if calls >= MAX_CALLS || bytes.saturating_add(text.len()) > MAX_RUN_BYTES {
        return Err(fail("recall_budget_exceeded"));
    }
    let all = sources(history, &view, &|| Ok(()))?;
    let mut search_args = None;
    let mut get_args = None;
    let fingerprint = if name == "context.search" {
        let mut args: Search = parse(request.args)?;
        validate_search(&mut args, &all)?;
        if let Some(supplied) = &args.cursor {
            if args.view_ref.is_none()
                || !prior.iter().any(|p| {
                    p.result["next_cursor"] == *supplied && p.result["view_ref"] == reference
                })
            {
                return Err(fail("recall_cursor_invalid"));
            }
            let decoded: Cursor = parse(
                serde_json::from_slice(
                    &URL_SAFE_NO_PAD
                        .decode(supplied)
                        .map_err(|_| fail("recall_cursor_invalid"))?,
                )
                .map_err(|_| fail("recall_cursor_invalid"))?,
            )?;
            let mut filters = args.clone();
            filters.view_ref = Some(reference.into());
            filters.cursor = None;
            if decoded.version != 1
                || decoded.view_ref != reference
                || decoded.filter_digest != digest(&filters)?
            {
                return Err(fail("recall_cursor_invalid"));
            }
        }
        args.view_ref = Some(reference.into());
        let fingerprint = digest(&json!({"tool":name,"args":args}))?;
        search_args = Some(args);
        fingerprint
    } else {
        let mut args = resolve_get(request.args, &all, &view, reference)?;
        let source = all
            .iter()
            .find(|s| s.event.event_id == args.event_id)
            .ok_or_else(|| fail("recall_evidence_invalid"))?;
        let text = canonical(read, source)?;
        let range = view.range(source, &text)?;
        args.offset = Some(args.offset.unwrap_or(range.0));
        let fingerprint = digest(&json!({"tool":name,"args":args}))?;
        get_args = Some((args, source, text, range));
        fingerprint
    };
    if result["status"] == "duplicate" {
        if Some(result.clone()) != duplicate(&prior, &fingerprint, reference) {
            return Err(fail("recall_evidence_invalid"));
        }
        return Ok(());
    }
    let base = response(
        &view,
        reference,
        &fingerprint,
        if search_args.is_some() {
            "search"
        } else {
            "event_get"
        },
    );
    if let Some(mut args) = search_args {
        keys(
            result,
            &base,
            &[
                "matches",
                "match_count",
                "has_more",
                "next_cursor",
                "limit_reason",
                "truncated",
                "scanned_events",
                "scanned_bytes",
            ],
        )?;
        let hits = result["matches"]
            .as_array()
            .filter(|rows| rows.len() <= args.limit)
            .ok_or_else(|| fail("recall_evidence_invalid"))?;
        if number(&result["match_count"])? != hits.len()
            || number(&result["scanned_events"])? > MAX_EVENTS
            || number(&result["scanned_bytes"])? > MAX_SCAN
            || !matches!(
                result["limit_reason"].as_str(),
                Some(
                    "none"
                        | "match_limit"
                        | "scan_event_limit"
                        | "scan_byte_limit"
                        | "response_byte_limit"
                        | "deadline"
                )
            )
            || result["has_more"].as_bool().is_none()
            || result["truncated"] != result["has_more"]
        {
            return Err(fail("recall_evidence_invalid"));
        }
        // Earlier receipts have no source labels and can cite several offsets per event.
        let grouped =
            args.source.is_some() || hits.first().is_some_and(|h| h.get("source").is_some());
        let mut neighbors = 0;
        let mut order = None;
        for hit in hits {
            let id: Uuid = parse(hit["event_id"].clone())?;
            let source = all
                .iter()
                .find(|s| s.event.event_id == id)
                .ok_or_else(|| fail("recall_evidence_invalid"))?;
            if !allowed(source, &args)? {
                return Err(fail("recall_evidence_invalid"));
            }
            let text = canonical(read, source)?;
            let range = view.range(source, &text)?;
            let first = number(&hit["snippet_start"])?;
            let end = number(&hit["snippet_end"])?;
            if first < range.0
                || end > range.1
                || first >= end
                || end - first > args.snippet_bytes
                || !text.is_char_boundary(first)
                || !text.is_char_boundary(end)
                || hit["snippet"] != text[first..end]
                || hit["snippet_truncated"] != json!(first > range.0 || end < range.1)
            {
                return Err(fail("recall_evidence_invalid"));
            }
            let mut metadata = source_info(source, &view, &text, grouped)?;
            if let Some(parent) = hit.get("neighbor_of_event_id") {
                neighbors += 1;
                if neighbors > args.neighbor_events
                    || hit["match_start"] != Value::Null
                    || hit["match_end"] != Value::Null
                {
                    return Err(fail("recall_evidence_invalid"));
                }
                let parent: Uuid = parse(parent.clone())?;
                if !hits
                    .iter()
                    .any(|h| h["event_id"] == json!(parent) && h["match_start"].is_number())
                {
                    return Err(fail("recall_evidence_invalid"));
                }
                let qualified = all
                    .iter()
                    .filter(|s| view.representation(s) != "raw_exact")
                    .map(|s| allowed(s, &args).map(|yes| yes.then_some(s)))
                    .collect::<Result<Vec<_>, _>>()?
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>();
                let index = qualified
                    .iter()
                    .position(|s| s.event.event_id == parent)
                    .ok_or_else(|| fail("recall_evidence_invalid"))?;
                if qualified
                    .get(index + 1)
                    .is_none_or(|s| s.event.event_id != id)
                {
                    return Err(fail("recall_evidence_invalid"));
                }
                metadata["neighbor_of_event_id"] = json!(parent);
            } else if let Some(query) = &args.query {
                let start = number(&hit["match_start"])?;
                let stop = number(&hit["match_end"])?;
                if start < first
                    || start >= end
                    || stop > range.1
                    || stop < start
                    || stop - start != query.len()
                    || !text.is_char_boundary(start)
                    || !text.is_char_boundary(stop)
                {
                    return Err(fail("recall_evidence_invalid"));
                }
                let actual = &text[start..stop];
                if !(if args.case_mode == "sensitive" {
                    actual == query
                } else {
                    actual.eq_ignore_ascii_case(query)
                }) {
                    return Err(fail("recall_evidence_invalid"));
                }
            } else if first != range.0
                || !hit["match_start"].is_null()
                || !hit["match_end"].is_null()
            {
                return Err(fail("recall_evidence_invalid"));
            }
            keys(
                hit,
                &metadata,
                &[
                    "match_start",
                    "match_end",
                    "snippet_start",
                    "snippet_end",
                    "snippet",
                    "snippet_truncated",
                ],
            )?;
            let key = (
                std::cmp::Reverse(source.seq),
                id,
                if grouped {
                    0
                } else {
                    hit["match_start"].as_u64().unwrap_or(first as u64)
                },
            );
            if order.as_ref().is_some_and(|old| *old >= key) {
                return Err(fail("recall_evidence_invalid"));
            }
            order = Some(key);
        }
        let cursor = result["next_cursor"].as_str();
        if result["has_more"] != json!(cursor.is_some()) {
            return Err(fail("recall_evidence_invalid"));
        }
        if let Some(text) = cursor {
            if text.len() > MAX_CURSOR_BYTES {
                return Err(fail("recall_cursor_invalid"));
            }
            args.cursor = None;
            let cursor: Cursor = serde_json::from_slice(
                &URL_SAFE_NO_PAD
                    .decode(text)
                    .map_err(|_| fail("recall_cursor_invalid"))?,
            )
            .map_err(|_| fail("recall_cursor_invalid"))?;
            if cursor.version != 1
                || cursor.view_ref != reference
                || cursor.filter_digest != digest(&args)?
            {
                return Err(fail("recall_cursor_invalid"));
            }
            let source = all
                .iter()
                .find(|s| {
                    s.event.event_id == cursor.resume.event_id
                        && s.event.seq == cursor.resume.seq
                        && view.representation(s) != "raw_exact"
                })
                .ok_or_else(|| fail("recall_cursor_invalid"))?;
            if !allowed(source, &args)? {
                return Err(fail("recall_cursor_invalid"));
            }
            let text = canonical(read, source)?;
            let range = view.range(source, &text)?;
            let offset = cursor.resume.recall_text_offset;
            if offset < range.0
                || offset > range.1
                || !text.is_char_boundary(offset)
                || (cursor.resume.event_complete && offset != range.1)
            {
                return Err(fail("recall_cursor_invalid"));
            }
        } else if !result["next_cursor"].is_null() {
            return Err(fail("recall_cursor_invalid"));
        }
    } else {
        keys(
            result,
            &base,
            &[
                "source",
                "text",
                "start_offset",
                "next_offset",
                "end_of_event",
                "truncated",
            ],
        )?;
        let (args, source, text, range) =
            get_args.ok_or_else(|| fail("recall_evidence_invalid"))?;
        let start = number(&result["start_offset"])?;
        let end = number(&result["next_offset"])?;
        let include_origin = result["source"].get("source").is_some();
        if args.max_bytes == 0
            || args.max_bytes > MAX_GET_BYTES
            || Some(start) != args.offset
            || start < range.0
            || end > range.1
            || start >= end
            || end - start > args.max_bytes
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
            || result["text"] != text[start..end]
            || result["end_of_event"] != json!(end == range.1)
            || result["truncated"] != json!(end < range.1)
            || result["source"] != source_info(source, &view, &text, include_origin)?
        {
            return Err(fail("recall_evidence_invalid"));
        }
    }
    Ok(())
}
