//! Bounded user search across the current workspace; positions never grant access.
use super::*;

const MAX_SOURCE_VISITS: usize = 32;
const MAX_CURSOR_BYTES: usize = 8192;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchWorkspace {
    query: String,
    case_mode: Option<String>,
    lifecycle: Option<String>,
    limit: Option<usize>,
    snippet_bytes: Option<usize>,
    cursor: Option<String>,
}
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Key {
    created_at: String,
    id: Uuid,
}
impl Key {
    fn valid(&self) -> bool {
        !self.id.is_nil()
            && self.created_at.len() <= 64
            && chrono::DateTime::parse_from_rfc3339(&self.created_at).is_ok()
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    version: u32,
    workspace_id: Uuid,
    query: String,
    case_mode: String,
    lifecycle: String,
    upper: Key,
    after: Option<Key>,
    current: Option<Key>,
    source_cursor: Option<String>,
}
impl Cursor {
    fn valid(&self) -> bool {
        self.version == 1
            && !self.workspace_id.is_nil()
            && self.upper.valid()
            && self
                .after
                .as_ref()
                .is_none_or(|k| k.valid() && k <= &self.upper)
            && self.current.as_ref().is_none_or(|k| {
                k.valid() && k <= &self.upper && self.after.as_ref().is_none_or(|a| a < k)
            })
            && self
                .source_cursor
                .as_ref()
                .is_none_or(|s| !s.is_empty() && s.len() <= 4096 && self.current.is_some())
    }
    fn complete(&mut self) {
        self.after = self.current.take();
        self.source_cursor = None;
    }
}
fn eligible(lifecycle: SessionLifecycle, filter: &str) -> bool {
    match lifecycle {
        SessionLifecycle::Active => filter != "archived",
        SessionLifecycle::Archived => filter != "active",
        SessionLifecycle::Deleted => false,
    }
}
fn bounded_title(title: &str) -> (&str, bool) {
    let end = before(title, 256);
    (&title[..end], end < title.len())
}
fn result_number(value: &Value, field: &str) -> std::result::Result<usize, RpcError> {
    value[field]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| limited("invalid session search accounting"))
}
impl Storage {
    pub(crate) fn workspace_history_search(
        &self,
        args: SearchWorkspace,
    ) -> std::result::Result<Value, RpcError> {
        self.workspace_history_search_controlled(args, &|| Ok(()))
    }
    fn workspace_history_search_controlled(
        &self,
        args: SearchWorkspace,
        control: &dyn Fn() -> std::result::Result<(), RpcError>,
    ) -> std::result::Result<Value, RpcError> {
        self.check_healthy()?;
        let limit = args.limit.unwrap_or(20);
        let snippet = args.snippet_bytes.unwrap_or(512);
        let case_mode = args.case_mode.unwrap_or_else(|| "ascii_insensitive".into());
        let lifecycle = args.lifecycle.unwrap_or_else(|| "active".into());
        if args.query.trim().is_empty()
            || args.query.len() > 256
            || !(1..=50).contains(&limit)
            || !(64..=1024).contains(&snippet)
            || !matches!(case_mode.as_str(), "sensitive" | "ascii_insensitive")
            || !matches!(lifecycle.as_str(), "active" | "archived" | "all")
        {
            return Err(invalid());
        }
        let reader = Reader::new(self, control);
        reader.check()?;
        let mut cursor = if let Some(encoded) = args.cursor {
            if encoded.len() > MAX_CURSOR_BYTES {
                return Err(invalid());
            }
            let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?;
            let cursor: Cursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            if !cursor.valid()
                || cursor.workspace_id != self.workspace_id
                || cursor.query != args.query
                || cursor.case_mode != case_mode
                || cursor.lifecycle != lifecycle
            {
                return Err(invalid());
            }
            Some(cursor)
        } else {
            let upper = self.db.query_row(
                "SELECT created_at,id FROM sessions WHERE workspace_id=?1 ORDER BY created_at DESC,id DESC LIMIT 1",
                [self.workspace_id.to_string()],
                |r| Ok(Key { created_at: r.get(0)?, id: uuid_column(r,1)? }),
            ).optional().map_err(storage_error)?;
            upper.map(|upper| Cursor {
                version: 1,
                workspace_id: self.workspace_id,
                query: args.query.clone(),
                case_mode: case_mode.clone(),
                lifecycle: lifecycle.clone(),
                upper,
                after: None,
                current: None,
                source_cursor: None,
            })
        };
        let mut hits = Vec::new();
        let mut cutoffs = serde_json::Map::new();
        let (mut visits, mut events, mut bytes) = (0usize, 0usize, 0usize);
        let mut reason = None;
        let mut has_more = false;
        if let Some(cursor) = cursor.as_mut() {
            loop {
                (reader.control)()?;
                if let Err(error) = reader.check() {
                    if visits == 0 {
                        return Err(error);
                    }
                    reason = Some("deadline");
                    has_more = true;
                    break;
                }
                if cursor.current.is_none() {
                    cursor.current = self.db.query_row(
                        "SELECT s.created_at,s.id FROM sessions s JOIN session_metadata m ON m.session_id=s.id
                         WHERE s.workspace_id=?1 AND m.lifecycle IN ('active','archived')
                         AND (?2='all' OR m.lifecycle=?2)
                         AND (s.created_at,s.id) <= (?3,?4)
                         AND (?5 IS NULL OR (s.created_at,s.id) > (?5,?6))
                         ORDER BY s.created_at,s.id LIMIT 1",
                        params![self.workspace_id.to_string(),lifecycle,cursor.upper.created_at,cursor.upper.id.to_string(),
                            cursor.after.as_ref().map(|k| &k.created_at),cursor.after.as_ref().map(|k|k.id.to_string())],
                        |r| Ok(Key { created_at:r.get(0)?, id:uuid_column(r,1)? }),
                    ).optional().map_err(storage_error)?;
                }
                let Some(key) = cursor.current.as_ref() else {
                    break;
                };
                if visits >= MAX_SOURCE_VISITS
                    || events >= MAX_SCAN_EVENTS
                    || bytes >= SCAN_BYTES
                    || hits.len() >= limit
                {
                    reason = Some(if hits.len() >= limit {
                        "results"
                    } else if visits >= MAX_SOURCE_VISITS {
                        "scan_sessions"
                    } else if events >= MAX_SCAN_EVENTS {
                        "scan_events"
                    } else {
                        "scan_bytes"
                    });
                    has_more = true;
                    break;
                }
                let id = key.id;
                // Recheck the canonical row even when a cursor names it.
                let info = self.find_session(id).map_err(storage_error)?;
                let visible = if let Some(info) = info {
                    if info.workspace_id == self.workspace_id && info.created_at == key.created_at {
                        let metadata = self.session_metadata(id)?;
                        eligible(metadata.lifecycle, &lifecycle).then_some((info, metadata))
                    } else {
                        None
                    }
                } else {
                    None
                };
                let Some((info, metadata)) = visible else {
                    visits += 1;
                    cursor.complete();
                    continue;
                };
                let page = self.session_search_with_reader(
                    SearchSession {
                        session_id: id,
                        query: args.query.clone(),
                        case_mode: Some(case_mode.clone()),
                        limit: Some(limit - hits.len()),
                        snippet_bytes: Some(snippet),
                        cursor: cursor.source_cursor.clone(),
                    },
                    &reader,
                    MAX_SCAN_EVENTS - events,
                    SCAN_BYTES - bytes,
                );
                let page = match page {
                    Ok(page) => page,
                    Err(error)
                        if visits > 0
                            && matches!(
                                error.message.as_str(),
                                "session_history_deadline" | "session_history_asset_bytes"
                            ) =>
                    {
                        reason = Some(if error.message == "session_history_deadline" {
                            "deadline"
                        } else {
                            "asset_bytes"
                        });
                        has_more = true;
                        break;
                    }
                    Err(error) => return Err(error),
                };
                visits += 1;
                events += result_number(&page, "scanned_events")?;
                bytes += result_number(&page, "scanned_bytes")?;
                cutoffs.insert(id.to_string(), page["source_cutoff"].clone());
                let (title, truncated) = bounded_title(&info.title);
                for hit in page["matches"].as_array().ok_or_else(invalid)? {
                    let mut hit = hit.clone();
                    hit["session_title"] = json!(title);
                    hit["session_title_truncated"] = json!(truncated);
                    hit["session_lifecycle"] = json!(metadata.lifecycle);
                    hit["session_revision"] = json!(metadata.revision);
                    hits.push(hit);
                }
                if page["has_more"] == true {
                    cursor.source_cursor =
                        Some(page["next_cursor"].as_str().ok_or_else(invalid)?.to_owned());
                    // Keep reasons owned in the final report, not references into this page.
                    reason = Some(match page["limit_reason"].as_str().ok_or_else(invalid)? {
                        "results" => "results",
                        "scan_events" => "scan_events",
                        "scan_bytes" => "scan_bytes",
                        "deadline" => "deadline",
                        "asset_bytes" => "asset_bytes",
                        _ => return Err(invalid()),
                    });
                    has_more = true;
                    break;
                }
                cursor.complete();
            }
        }
        (reader.control)()?;
        let next = if has_more {
            let encoded =
                URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).map_err(storage_error)?);
            if encoded.len() > MAX_CURSOR_BYTES {
                return Err(limited("workspace history cursor exceeds byte budget"));
            }
            Some(encoded)
        } else {
            None
        };
        let result = json!({"workspace_id":self.workspace_id,"text_version":TEXT_VERSION,"matches":hits,
            "source_cutoffs":cutoffs,"has_more":has_more,"next_cursor":next,"limit_reason":if has_more {reason} else {None},
            "scanned_sessions":visits,"scanned_events":events,"scanned_bytes":bytes,
            "historical_evidence":true,"instruction_authority":"none"});
        if serde_json::to_vec(&result).map_err(storage_error)?.len() > 128 * 1024 {
            return Err(limited("workspace history result exceeds byte budget"));
        }
        Ok(result)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/storage/session_history_workspace.rs"]
mod tests;
