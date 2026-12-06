//! Source-bound text artifacts from settled main-session tools, never arbitrary assets.
use super::session_history::Reader;
use super::*;
use crate::pdf_preview::{
    MAX_SOURCE_BYTES, PreviewArgs, PreviewKind, SourceFormat, source_unavailable,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListSessionArtifacts {
    pub(crate) session_id: Uuid,
    pub(crate) limit: Option<usize>,
    pub(crate) cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadSessionArtifact {
    pub(crate) session_id: Uuid,
    pub(crate) event_id: Uuid,
    pub(crate) artifact_index: usize,
    pub(crate) expected_sha256: String,
    pub(crate) offset: Option<usize>,
    pub(crate) max_bytes: Option<usize>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    version: u32,
    workspace: Uuid,
    session: Uuid,
    cutoff: String,
    head_id: Uuid,
    head_digest: String,
    next_seq: String,
    artifact_index: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    asset: AssetRef,
    media_type: String,
}

fn invalid() -> RpcError {
    RpcError::invalid_params("invalid session artifact reference, cursor or byte range")
}
fn missing() -> RpcError {
    RpcError::new(NOT_FOUND, "session tool text artifact is unavailable")
}
fn seq(value: &str) -> std::result::Result<u64, RpcError> {
    value
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0 && n.to_string() == value)
        .ok_or_else(invalid)
}
fn id(value: &Value) -> Option<Uuid> {
    value
        .as_str()
        .and_then(|v| Uuid::parse_str(v).ok())
        .filter(|v| !v.is_nil())
}
fn fingerprint(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Serialize, Deserialize)]
pub(super) struct Origin {
    run: Uuid,
    step: Uuid,
    hash: String,
    tool: Tool,
    started: bool,
}
#[derive(Copy, Clone, Serialize, Deserialize)]
pub(super) enum Tool {
    File,
    Command,
    Inspect,
    Write,
}
impl Tool {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::File => "file.read",
            Self::Command => "command.execute",
            Self::Inspect => "document.inspect",
            Self::Write => "document.write",
        }
    }
    fn from_name(name: Option<&str>, documents: bool) -> Option<Self> {
        match name {
            Some("file.read") => Some(Self::File),
            Some("command.execute") => Some(Self::Command),
            Some("document.inspect") if documents => Some(Self::Inspect),
            Some("document.write") if documents => Some(Self::Write),
            _ => None,
        }
    }
}
/// The same ordered witness check serves the transcript, incremental indexing and recovery.
#[derive(Default, Serialize, Deserialize)]
pub(super) enum CallEvidence {
    #[default]
    Unseen,
    Pending(Origin),
    Closed,
}
impl CallEvidence {
    pub(super) fn observe(
        &mut self,
        event: &JournalEvent,
        call: Uuid,
        documents: bool,
    ) -> Option<Tool> {
        let p = &event.payload;
        match event.kind.as_str() {
            "tool.intent" => {
                let fresh = matches!(self, Self::Unseen);
                *self = Self::Closed;
                if fresh
                    && let (Some(tool), Some(run), Some(step), Some(hash)) = (
                        Tool::from_name(p["plan"]["name"].as_str(), documents),
                        id(&p["run_id"]),
                        id(&p["step_id"]),
                        p["plan_hash"].as_str(),
                    )
                    && id(&p["plan"]["call_id"]) == Some(call)
                    && p["plan"]["plan_hash"] == hash
                    && fingerprint(hash)
                {
                    *self = Self::Pending(Origin {
                        run,
                        step,
                        hash: hash.into(),
                        tool,
                        started: false,
                    });
                }
            }
            "tool.started" => {
                if let Self::Pending(origin) = self {
                    if origin.started
                        || id(&p["run_id"]) != Some(origin.run)
                        || id(&p["step_id"]) != Some(origin.step)
                        || p["plan_hash"] != origin.hash
                    {
                        *self = Self::Closed;
                    } else {
                        origin.started = true;
                    }
                }
            }
            "tool.result" => {
                if matches!(self, Self::Pending(_))
                    && let Self::Pending(origin) = std::mem::replace(self, Self::Closed)
                    && origin.started
                    && id(&p["primary_result_event_id"]) == Some(event.event_id)
                {
                    return Some(origin.tool);
                }
            }
            _ => {}
        }
        None
    }
}
pub(super) fn event_call(event: &JournalEvent) -> Option<Uuid> {
    matches!(
        event.kind.as_str(),
        "tool.intent" | "tool.started" | "tool.result"
    )
    .then(|| id(&event.payload["call_id"]))
    .flatten()
}
fn result_call(kind: &str, event: Uuid, p: &Value) -> Option<Uuid> {
    (kind == "tool.result" && id(&p["primary_result_event_id"]) == Some(event))
        .then(|| id(&p["call_id"]))
        .flatten()
}
/// Only actual primary main results following matching intent and started
/// records qualify. Member, late, user and model payloads cannot mint references.
pub(super) fn origins(
    history: &[JournalEvent],
    check: &dyn Fn() -> std::result::Result<(), RpcError>,
    documents: bool,
) -> std::result::Result<HashMap<Uuid, &'static str>, RpcError> {
    let mut projection = Origins {
        documents,
        ..Origins::default()
    };
    for event in history {
        check()?;
        projection.visit(event);
    }
    Ok(projection.results)
}

#[derive(Default)]
struct Origins {
    documents: bool,
    calls: HashMap<Uuid, CallEvidence>,
    results: HashMap<Uuid, &'static str>,
}
impl Origins {
    fn visit(&mut self, event: &JournalEvent) {
        let Some(call) = event_call(event) else {
            return;
        };
        let evidence = if event.kind == "tool.intent" {
            self.calls.entry(call).or_default()
        } else if let Some(value) = self.calls.get_mut(&call) {
            value
        } else {
            return;
        };
        if let Some(tool) = evidence.observe(event, call, self.documents) {
            self.results.insert(event.event_id, tool.name());
        }
    }
}

/// Operator transcript projection only. The window and its witnesses come
/// from the same verified journal; no separate storage read is needed.
pub(crate) fn transcript_artifact_origins(
    journal: &[JournalEvent],
    window: &[&JournalEvent],
) -> HashMap<Uuid, &'static str> {
    // The first intent is the only one which can allocate an origin.
    // Before the first subsequent result, the earliest duplicate intent
    // or a second start invalidates it. Later records cannot reallocate it.
    type Record<'a> = (u64, &'a JournalEvent);
    #[derive(Default)]
    struct Witnesses<'a> {
        intent: Option<Record<'a>>,
        duplicate: Option<Record<'a>>,
        start: Option<Record<'a>>,
        second_start: Option<Record<'a>>,
        result: Option<Record<'a>>,
    }
    fn keep_first<'a>(slot: &mut Option<Record<'a>>, record: Record<'a>) -> Option<Record<'a>> {
        if slot.is_none_or(|old| record.0 < old.0) {
            slot.replace(record)
        } else {
            Some(record)
        }
    }
    let mut calls = HashMap::<Uuid, Witnesses<'_>>::new();
    let mut targets = HashSet::new();
    for event in window.iter().filter(|event| event.kind == "tool.result") {
        if let Some(call) = id(&event.payload["call_id"]) {
            calls.entry(call).or_default();
            targets.insert(event.event_id);
        }
    }
    if calls.is_empty() {
        return HashMap::new();
    }
    let record = |event: &JournalEvent| event.seq.parse::<u64>().expect("verified sequence");
    for event in journal.iter().filter(|event| event.kind == "tool.intent") {
        if let Some(witness) = id(&event.payload["call_id"]).and_then(|call| calls.get_mut(&call))
            && let Some(later) = keep_first(&mut witness.intent, (record(event), event))
        {
            keep_first(&mut witness.duplicate, later);
        }
    }
    for event in journal
        .iter()
        .filter(|e| matches!(e.kind.as_str(), "tool.started" | "tool.result"))
    {
        let Some(witness) = id(&event.payload["call_id"]).and_then(|call| calls.get_mut(&call))
        else {
            continue;
        };
        let seq = record(event);
        if witness.intent.is_none_or(|intent| seq < intent.0) {
            continue;
        }
        if event.kind == "tool.started" {
            if let Some(later) = keep_first(&mut witness.start, (seq, event)) {
                keep_first(&mut witness.second_start, later);
            }
        } else {
            keep_first(&mut witness.result, (seq, event));
        }
    }
    let mut projection = Origins {
        documents: true,
        ..Origins::default()
    };
    for witness in calls.into_values() {
        if witness
            .result
            .is_none_or(|(_, result)| !targets.contains(&result.event_id))
        {
            continue;
        }
        let mut ordered = [
            witness.intent,
            witness.duplicate,
            witness.start,
            witness.second_start,
            witness.result,
        ];
        ordered.sort_unstable_by_key(|record| record.map_or(u64::MAX, |record| record.0));
        for (_, event) in ordered.into_iter().flatten() {
            projection.visit(event);
        }
    }
    projection.results
}

fn normalized_envelope(payload: &Value, message: &Value) -> Option<Value> {
    if message["role"] != "tool" {
        return None;
    }
    let text = message["content"]
        .as_str()
        .filter(|text| text.len() <= 1024 * 1024)?;
    let value: Value = serde_json::from_str(text).ok()?;
    (value["status"] == payload["status"] && value["effect"] == payload["effect"]).then_some(value)
}
fn artifact_envelope(event: &JournalEvent, message: &Value) -> Option<Value> {
    (event.kind == "tool.result")
        .then(|| normalized_envelope(&event.payload, message))
        .flatten()
}
/// Most tool results publish no separate object. Decide from this one result before
/// walking even an in-memory journal to establish that the call was a primary one.
pub(super) fn artifact_result_call(
    kind: &str,
    id: Uuid,
    payload: &Value,
    read: &dyn Fn(&AssetRef) -> std::result::Result<Vec<u8>, RpcError>,
) -> Option<Uuid> {
    let call = result_call(kind, id, payload)?;
    let detached;
    let message = match payload.get("message") {
        Some(inline) => inline,
        None => {
            let reference: AssetRef =
                serde_json::from_value(payload["message_asset"].clone()).ok()?;
            detached = serde_json::from_slice(&read(&reference).ok()?).ok()?;
            &detached
        }
    };
    let envelope = normalized_envelope(payload, message)?;
    envelope["artifacts"]
        .as_array()
        .filter(|items| !items.is_empty() && items.len() <= 128)
        .map(|_| call)
}
pub(crate) fn transcript_artifacts(tool: &str, event: &JournalEvent, message: &Value) -> Value {
    artifact_envelope(event, message).map_or_else(
        || json!({"version":1,"tool":tool,"items":[]}),
        |value| projected_artifacts(tool, &value),
    )
}

fn projected_artifacts(tool: &str, value: &Value) -> Value {
    let empty = json!({"version":1,"tool":tool,"items":[]});
    let Some(entries) = value["artifacts"]
        .as_array()
        .filter(|items| items.len() <= 128)
    else {
        return empty;
    };
    let result = &value["result"];
    if tool == "document.write"
        && (value["status"] != "completed"
            || value["effect"] != "confirmed"
            || result["created"] != true
            || entries.len() != 1)
    {
        return empty;
    }
    let mut items = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let Ok(artifact) = serde_json::from_value::<Artifact>(entry.clone()) else {
            return empty;
        };
        if !fingerprint(&artifact.asset.sha256) || artifact.asset.bytes > MAX_ASSET_BYTES as u64 {
            return empty;
        }
        let extension = match artifact.media_type.as_str() {
            "text/plain; charset=utf-8" => "txt",
            "application/pdf" => "pdf",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
            _ => "bin",
        };
        if tool == "document.write"
            && (!matches!(extension, "docx" | "xlsx" | "pptx" | "pdf")
                || result["format"] != extension
                || result["sha256"] != artifact.asset.sha256
                || result["size"].as_u64() != Some(artifact.asset.bytes))
        {
            return empty;
        }
        // Filenames are Core-generated, never executable extensions supplied
        // by tool output. The source path is display-only and never read again.
        let filename = format!(
            "{}-{}-{}.{}",
            tool.replace('.', "-"),
            &artifact.asset.sha256[..12],
            index + 1,
            extension
        );
        let source = match tool {
            "document.inspect" => result["source"]["path"].as_str(),
            "document.write" => result["path"].as_str(),
            _ => None,
        }
        .filter(|path| path.len() <= 4096);
        items.push(json!({"artifact_index":index,"asset":artifact.asset,"media_type":if extension == "bin" {"application/octet-stream"} else {&artifact.media_type},"filename":filename,"source_path":source}));
    }
    json!({"version":1,"tool":tool,"items":items})
}

fn artifacts(
    reader: &Reader<'_>,
    event: &JournalEvent,
) -> std::result::Result<(Vec<Option<Artifact>>, usize), RpcError> {
    let text = reader.text(event)?;
    if text.len() > 1024 * 1024 {
        return Err(RpcError::new(
            CONFLICT,
            "session artifact metadata exceeds scan budget",
        ));
    }
    let value: Value = serde_json::from_str(&text).map_err(|_| missing())?;
    // The normalized envelope belongs to Core; nested result.artifacts is data.
    if value["status"] != event.payload["status"] || value["effect"] != event.payload["effect"] {
        return Err(missing());
    }
    let entries = value["artifacts"].as_array().ok_or_else(missing)?;
    if entries.len() > 128 {
        return Err(RpcError::new(
            CONFLICT,
            "session artifact count exceeds budget",
        ));
    }
    let mut result = Vec::with_capacity(entries.len());
    for entry in entries {
        reader.check()?;
        let artifact: Artifact = serde_json::from_value(entry.clone()).map_err(|_| missing())?;
        if !fingerprint(&artifact.asset.sha256) || artifact.asset.bytes > MAX_ASSET_BYTES as u64 {
            return Err(missing());
        }
        result.push((artifact.media_type == "text/plain; charset=utf-8").then_some(artifact));
    }
    Ok((result, text.len()))
}

fn reference(event: &JournalEvent, index: usize, name: &str, artifact: &Artifact) -> Value {
    json!({"session_id":event.session_id,"event_id":event.event_id,"seq":event.seq,
        "artifact_index":index,"tool":name,"sha256":artifact.asset.sha256,"bytes":artifact.asset.bytes,
        "media_type":artifact.media_type,"historical_evidence":true,"instruction_authority":"none"})
}

impl Storage {
    pub(crate) fn read_preview_source(
        &self,
        args: &PreviewArgs,
        kind: PreviewKind,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<(SourceFormat, Vec<u8>), RpcError> {
        let reader = Reader::new(self, check);
        reader.check()?;
        let metadata = self.session_metadata(args.session_id).map_err(|error| {
            if error.code == NOT_FOUND {
                source_unavailable()
            } else {
                error
            }
        })?;
        if metadata.lifecycle != SessionLifecycle::Active {
            return Err(source_unavailable());
        }
        let history = reader.history(args.session_id)?;
        let proven = origins(&history, &|| reader.check(), true)?;
        let tool = proven
            .get(&args.event_id)
            .copied()
            .filter(|tool| matches!(*tool, "document.inspect" | "document.write"))
            .ok_or_else(source_unavailable)?;
        let event = history
            .iter()
            .find(|event| event.event_id == args.event_id)
            .ok_or_else(source_unavailable)?;
        let message =
            crate::projection::message_from_reader(&|reference| reader.asset(reference), event)?;
        let envelope = artifact_envelope(event, &message).ok_or_else(source_unavailable)?;
        let projected = projected_artifacts(tool, &envelope);
        let item = &projected["items"][args.artifact_index];
        if item["artifact_index"].as_u64() != Some(args.artifact_index as u64)
            || envelope["status"] != "completed"
        {
            return Err(source_unavailable());
        }
        let asset: AssetRef =
            serde_json::from_value(item["asset"].clone()).map_err(|_| source_unavailable())?;
        let result = &envelope["result"];
        let media_type = item["media_type"].as_str().ok_or_else(source_unavailable)?;
        let format = SourceFormat::from_metadata(
            kind,
            result["format"].as_str().ok_or_else(source_unavailable)?,
            media_type,
        )
        .ok_or_else(source_unavailable)?;
        if asset.sha256 != args.expected_sha256
            || asset.bytes == 0
            || asset.bytes > MAX_SOURCE_BYTES as u64
        {
            return Err(source_unavailable());
        }
        if tool == "document.inspect" {
            let source = &result["source"];
            if envelope["effect"] != "none"
                || source["media_type"] != media_type
                || source["sha256"] != asset.sha256
                || source["bytes"].as_u64() != Some(asset.bytes)
                || projected["items"]
                    .as_array()
                    .is_none_or(|items| items.len() != 1)
            {
                return Err(source_unavailable());
            }
        }
        Ok((format, reader.asset(&asset)?))
    }

    pub(crate) fn session_artifact_list(
        &self,
        args: ListSessionArtifacts,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Value, RpcError> {
        let reader = Reader::new(self, check);
        self.session_artifact_list_with_reader(args, &reader)
    }

    pub(super) fn session_artifact_list_in_workspace(
        &self,
        args: ListSessionArtifacts,
        workspace: Uuid,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Value, RpcError> {
        let reader = Reader::for_source(self, workspace, args.session_id, check);
        self.session_artifact_list_with_reader(args, &reader)
    }

    fn session_artifact_list_with_reader(
        &self,
        args: ListSessionArtifacts,
        reader: &Reader<'_>,
    ) -> std::result::Result<Value, RpcError> {
        let limit = args.limit.unwrap_or(5);
        if !(1..=5).contains(&limit) {
            return Err(invalid());
        }
        let history = reader.history(args.session_id)?;
        let head = history.last().ok_or_else(missing)?;
        let mut cursor = if let Some(encoded) = args.cursor {
            if encoded.len() > 4096 {
                return Err(invalid());
            }
            let cursor: Cursor =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?)
                    .map_err(|_| invalid())?;
            if cursor.version != 1
                || cursor.workspace != reader.workspace_id()
                || cursor.session != args.session_id
            {
                return Err(invalid());
            }
            cursor
        } else {
            Cursor {
                version: 1,
                workspace: reader.workspace_id(),
                session: args.session_id,
                cutoff: head.seq.clone(),
                head_id: head.event_id,
                head_digest: event_digest(head).map_err(storage_error)?,
                next_seq: "1".into(),
                artifact_index: 0,
            }
        };
        let (cutoff, start) = (seq(&cursor.cutoff)?, seq(&cursor.next_seq)?);
        let frozen = history
            .iter()
            .find(|e| e.seq == cursor.cutoff)
            .ok_or_else(invalid)?;
        if start > cutoff
            || frozen.event_id != cursor.head_id
            || event_digest(frozen).map_err(storage_error)? != cursor.head_digest
        {
            return Err(invalid());
        }
        let origins = origins(&history, &|| reader.check(), false)?;
        let initial = (start, cursor.artifact_index);
        let (mut rows, mut scanned, mut bytes, mut reason) = (Vec::new(), 0, 0, None);
        'events: for event in &history {
            let n = seq(&event.seq)?;
            if n < start || n > cutoff {
                continue;
            }
            reader.check()?;
            if scanned >= 1000 {
                reason = Some("scan_events");
                break;
            }
            scanned += 1;
            if let Some(name) = origins.get(&event.event_id) {
                let (entries, size) = artifacts(reader, event)?;
                if bytes + size > 1024 * 1024 {
                    reason = Some("scan_bytes");
                    break;
                }
                bytes += size;
                if cursor.artifact_index > entries.len() {
                    return Err(invalid());
                }
                for (index, artifact) in entries.iter().enumerate().skip(cursor.artifact_index) {
                    reader.check()?;
                    cursor.artifact_index = index + 1;
                    if let Some(artifact) = artifact {
                        rows.push(reference(event, index, name, artifact));
                    }
                    if rows.len() == limit {
                        if cursor.artifact_index == entries.len() {
                            cursor.next_seq = n.checked_add(1).ok_or_else(invalid)?.to_string();
                            cursor.artifact_index = 0;
                        }
                        reason = Some("limit");
                        break 'events;
                    }
                }
            } else if cursor.artifact_index != 0 {
                return Err(invalid());
            }
            cursor.next_seq = n.checked_add(1).ok_or_else(invalid)?.to_string();
            cursor.artifact_index = 0;
        }
        let more = seq(&cursor.next_seq)? <= cutoff;
        if more && (seq(&cursor.next_seq)?, cursor.artifact_index) == initial && rows.is_empty() {
            return Err(RpcError::new(
                CONFLICT,
                "session artifact scan made no progress",
            ));
        }
        let next = if more {
            Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).map_err(storage_error)?))
        } else {
            None
        };
        reader.check()?;
        Ok(
            json!({"session_id":args.session_id,"source_cutoff":cursor.cutoff,"artifacts":rows,"has_more":more,
            "next_cursor":next,"limit_reason":if more {reason} else {None},"scanned_events":scanned,"scanned_bytes":bytes,
            "historical_evidence":true,"instruction_authority":"none"}),
        )
    }

    pub(crate) fn session_artifact_get(
        &self,
        args: ReadSessionArtifact,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Value, RpcError> {
        let reader = Reader::new(self, check);
        self.session_artifact_get_with_reader(args, &reader)
    }

    pub(super) fn session_artifact_get_in_workspace(
        &self,
        args: ReadSessionArtifact,
        workspace: Uuid,
        check: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Value, RpcError> {
        let reader = Reader::for_source(self, workspace, args.session_id, check);
        self.session_artifact_get_with_reader(args, &reader)
    }

    fn session_artifact_get_with_reader(
        &self,
        args: ReadSessionArtifact,
        reader: &Reader<'_>,
    ) -> std::result::Result<Value, RpcError> {
        let max = args.max_bytes.unwrap_or(2048);
        if !fingerprint(&args.expected_sha256)
            || !(1..=4096).contains(&max)
            || args.artifact_index >= 128
        {
            return Err(invalid());
        }
        let history = reader.history(args.session_id)?;
        let origins = origins(&history, &|| reader.check(), false)?;
        let name = origins.get(&args.event_id).ok_or_else(missing)?;
        let event = history
            .iter()
            .find(|e| e.event_id == args.event_id)
            .ok_or_else(missing)?;
        let (entries, _) = artifacts(reader, event)?;
        let artifact = entries
            .get(args.artifact_index)
            .and_then(Option::as_ref)
            .ok_or_else(missing)?;
        if artifact.asset.sha256 != args.expected_sha256 {
            return Err(RpcError::new(
                CONFLICT,
                "session artifact fingerprint differs",
            ));
        }
        let bytes = reader.asset(&artifact.asset)?;
        let text = std::str::from_utf8(&bytes).map_err(|_| missing())?;
        let start = args.offset.unwrap_or(0);
        if start > text.len() || !text.is_char_boundary(start) {
            return Err(invalid());
        }
        let mut end = start.saturating_add(max).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if start == end && start < text.len() {
            return Err(invalid());
        }
        let mut value = reference(event, args.artifact_index, name, artifact);
        value["text"] = json!(&text[start..end]);
        value["offset"] = json!(start);
        value["end"] = json!(end);
        value["has_more"] = json!(end < text.len());
        value["next_offset"] = if end < text.len() {
            json!(end)
        } else {
            Value::Null
        };
        reader.check()?;
        Ok(value)
    }
}
