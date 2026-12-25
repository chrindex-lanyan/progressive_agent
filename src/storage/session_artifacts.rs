//! Source-bound text artifacts from settled main-session tools, never arbitrary assets.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    asset: AssetRef,
    media_type: String,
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
#[derive(Clone, Serialize, Deserialize)]
pub(super) enum Tool {
    File,
    Command,
    Inspect,
    Write,
    Mcp(String),
    Plugin(String),
}
impl Tool {
    pub(super) fn name(&self) -> &str {
        match self {
            Self::File => "file.read",
            Self::Command => "command.execute",
            Self::Inspect => "document.inspect",
            Self::Write => "document.write",
            Self::Mcp(name) | Self::Plugin(name) => name.as_str(),
        }
    }
    fn from_name(name: Option<&str>, documents: bool) -> Option<Self> {
        match name {
            Some("file.read") => Some(Self::File),
            Some("command.execute") => Some(Self::Command),
            Some("document.inspect") if documents => Some(Self::Inspect),
            Some("document.write") if documents => Some(Self::Write),
            Some(other)
                if other.starts_with("mcp__")
                    && other.len() > 5
                    && other.len() <= 256
                    && !other.chars().any(char::is_control) =>
            {
                Some(Self::Mcp(other.to_owned()))
            }
            Some(other)
                if other.starts_with("plugin_")
                    && other.contains("__")
                    && other.len() <= 256
                    && !other.chars().any(char::is_control) =>
            {
                Some(Self::Plugin(other.to_owned()))
            }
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
#[derive(Default)]
struct Origins {
    documents: bool,
    calls: HashMap<Uuid, CallEvidence>,
    results: HashMap<Uuid, String>,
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
            self.results.insert(event.event_id, tool.name().to_owned());
        }
    }
}

/// Operator transcript projection only. The window and its witnesses come
/// from the same verified journal; no separate storage read is needed.
pub(crate) fn transcript_artifact_origins(
    journal: &[JournalEvent],
    window: &[&JournalEvent],
) -> HashMap<Uuid, String> {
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

pub(super) fn artifact_envelope(
    event: &JournalEvent,
    message: &Value,
    max_content_bytes: usize,
) -> Option<Value> {
    if event.kind != "tool.result" || message["role"] != "tool" {
        return None;
    }
    let text = message["content"]
        .as_str()
        .filter(|text| text.len() <= max_content_bytes)?;
    let value: Value = serde_json::from_str(text).ok()?;
    let payload = &event.payload;
    (value["status"] == payload["status"] && value["effect"] == payload["effect"]).then_some(value)
}
pub(crate) fn transcript_artifacts(tool: &str, event: &JournalEvent, message: &Value) -> Value {
    artifact_envelope(event, message, 1024 * 1024).map_or_else(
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
            "image/png" => "png",
            "image/jpeg" => "jpg",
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
        let safe_prefix: String = tool
            .chars()
            .take(64)
            .map(|c| {
                let lower = c.to_ascii_lowercase();
                if lower.is_ascii_alphanumeric() || matches!(lower, '-' | '_') {
                    lower
                } else {
                    '-'
                }
            })
            .collect();
        let safe_prefix = safe_prefix.trim_matches(|c| c == '-' || c == '_');
        let safe_prefix = if safe_prefix.is_empty() {
            "tool"
        } else {
            safe_prefix
        };
        let filename = format!(
            "{}-{}-{}.{}",
            safe_prefix,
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

impl Storage {}

#[cfg(test)]
mod mcp_artifact_origin_tests {
    use super::*;

    #[test]
    fn mcp_tool_image_result_emits_verified_artifact_display() {
        let run_id = Uuid::new_v4();
        let step_id = Uuid::new_v4();
        let call_id = Uuid::new_v4();
        let result_event_id = Uuid::new_v4();
        let plan_hash = "a".repeat(64);
        let asset_sha = "b".repeat(64);
        let intent = JournalEvent {
            schema_version: 1,
            seq: "1".into(),
            event_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            created_at: "2026-01-01T00:00:00Z".into(),
            kind: "tool.intent".into(),
            payload: json!({
                "run_id": run_id,
                "step_id": step_id,
                "call_id": call_id,
                "plan_hash": plan_hash,
                "plan": {
                    "call_id": call_id,
                    "name": "mcp__playwright__browser_take_screenshot",
                    "plan_hash": plan_hash,
                }
            }),
            checksum: None,
        };
        let started = JournalEvent {
            schema_version: 1,
            seq: "2".into(),
            event_id: Uuid::new_v4(),
            session_id: intent.session_id,
            created_at: "2026-01-01T00:00:01Z".into(),
            kind: "tool.started".into(),
            payload: json!({
                "run_id": run_id,
                "step_id": step_id,
                "call_id": call_id,
                "plan_hash": plan_hash,
            }),
            checksum: None,
        };
        let envelope = json!({
            "status": "completed",
            "effect": "none",
            "result": {"text": "ok"},
            "artifacts": [{
                "asset": {"sha256": asset_sha, "bytes": 1234},
                "media_type": "image/png"
            }]
        });
        let message = json!({
            "role": "tool",
            "tool_call_id": "call_1",
            "content": envelope.to_string(),
        });
        let result = JournalEvent {
            schema_version: 1,
            seq: "3".into(),
            event_id: result_event_id,
            session_id: intent.session_id,
            created_at: "2026-01-01T00:00:02Z".into(),
            kind: "tool.result".into(),
            payload: json!({
                "call_id": call_id,
                "status": "completed",
                "effect": "none",
                "primary_result_event_id": result_event_id,
                "message": message,
            }),
            checksum: None,
        };
        let mut journal = vec![intent, started, result];
        let window = vec![&journal[2]];
        let origins = transcript_artifact_origins(&journal, &window);
        let tool_name = origins
            .get(&result_event_id)
            .expect("MCP tool result must receive artifact origin");
        assert_eq!(tool_name, "mcp__playwright__browser_take_screenshot");
        let display = transcript_artifacts(tool_name, &journal[2], &message);
        assert_eq!(display["version"], 1);
        assert_eq!(display["tool"], "mcp__playwright__browser_take_screenshot");
        assert_eq!(display["items"][0]["media_type"], "image/png");
        assert_eq!(
            display["items"][0]["filename"],
            format!(
                "mcp__playwright__browser_take_screenshot-{}-1.png",
                &asset_sha[..12]
            )
        );
        journal[0].payload["plan"]["name"] = json!("plugin_browser__screenshot");
        let plugin_origins = transcript_artifact_origins(&journal, &[&journal[2]]);
        assert_eq!(
            plugin_origins[&result_event_id],
            "plugin_browser__screenshot"
        );
        let display =
            transcript_artifacts(&plugin_origins[&result_event_id], &journal[2], &message);
        assert_eq!(display["items"][0]["media_type"], "image/png");
    }
}
