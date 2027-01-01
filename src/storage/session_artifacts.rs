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
/// The page and its witnesses borrow the same verified, sequence-ordered
/// journal. Follow only calls with a result on the requested page.
pub(crate) struct TranscriptTools<'a> {
    calls: HashMap<Uuid, (CallEvidence, Option<&'a str>)>,
    origins: HashMap<Uuid, Tool>,
}

impl<'a> TranscriptTools<'a> {
    pub(crate) fn new(window: &[JournalEvent]) -> Self {
        Self {
            calls: window
                .iter()
                .filter(|event| event.kind == "tool.result")
                .filter_map(event_call)
                .map(|id| (id, (CallEvidence::Unseen, None)))
                .collect(),
            origins: HashMap::new(),
        }
    }

    pub(crate) fn visit(&mut self, event: &'a JournalEvent) {
        if self.calls.is_empty() {
            return;
        }
        let Some(call) = event_call(event) else {
            return;
        };
        let Some((evidence, started)) = self.calls.get_mut(&call) else {
            return;
        };
        // Legacy receipts lack execution_ms and may have no corresponding intent.
        if event.kind == "tool.started" {
            started.get_or_insert(&event.created_at);
        }
        if let Some(tool) = evidence.observe(event, call, true) {
            self.origins.insert(event.event_id, tool);
        }
    }

    pub(crate) fn started_at(&self, call: Uuid) -> Option<&str> {
        self.calls.get(&call)?.1
    }

    pub(crate) fn origin(&self, result: Uuid) -> Option<&str> {
        self.origins.get(&result).map(Tool::name)
    }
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
        let mut origins = TranscriptTools::new(&journal[2..]);
        for event in &journal {
            origins.visit(event);
        }
        let tool_name = origins
            .origin(result_event_id)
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
        let mut plugin_origins = TranscriptTools::new(&journal[2..]);
        for event in &journal {
            plugin_origins.visit(event);
        }
        assert_eq!(
            plugin_origins.origin(result_event_id),
            Some("plugin_browser__screenshot")
        );
        let display = transcript_artifacts(
            plugin_origins.origin(result_event_id).unwrap(),
            &journal[2],
            &message,
        );
        assert_eq!(display["items"][0]["media_type"], "image/png");
        // The page includes only the result. Conflicting witnesses before
        // that window must still invalidate the origin.
        for duplicate in [&journal[0], &journal[1]] {
            let mut invalid = TranscriptTools::new(&journal[2..]);
            for event in [&journal[0], duplicate, &journal[1], &journal[2]] {
                invalid.visit(event);
            }
            assert_eq!(invalid.origin(result_event_id), None);
        }
    }
}
