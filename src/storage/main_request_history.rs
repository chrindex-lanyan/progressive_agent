//! Per-observation input for live main requests. Export, replay and explicit history
//! reads use the original records. No result or file offset survives this observation.
use super::*;

struct Deferred {
    index: usize,
    offset: u64,
    bytes: usize,
}

impl Deferred {
    fn restore(&self, file: &mut File, record: &mut JournalEvent) -> Result<()> {
        file.seek(SeekFrom::Start(self.offset))?;
        let mut bytes = vec![0; self.bytes];
        file.read_exact(&mut bytes)?;
        ensure!(bytes.last() == Some(&b'\n'), "main history framing changed");
        let original: JournalEvent = serde_json::from_slice(&bytes)?;
        validate_event(&original, &mut Vec::new())?;
        ensure!(
            original.event_id == record.event_id && original.checksum == record.checksum,
            "main history record changed after verification"
        );
        *record = original;
        Ok(())
    }
}

// Retain the IDs needed to prove notice delivery and observation of unknown
// tool results. L2 donors will get their exact list back below.
fn trim_observation(event: &mut JournalEvent, retained: &HashSet<Uuid>) -> bool {
    if event.kind == "context.summary" {
        // The exported audit has the full list. Live L2 consumes the candidate and plan.
        return event
            .payload
            .as_object_mut()
            .is_some_and(|p| p.remove("covered_event_ids").is_some());
    }
    if !crate::projection::is_main_projection(event) {
        return false;
    }
    let Some(ids) = event
        .payload
        .get_mut("context_event_ids")
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let count = ids.len();
    if count == 0 {
        return false;
    }
    if retained.is_empty() {
        *ids = Vec::new();
    } else {
        ids.retain(|value| {
            value
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .is_some_and(|id| retained.contains(&id))
        });
        ids.shrink_to_fit();
    }
    ids.len() != count
}

impl Storage {
    pub(crate) fn main_request_history(
        &self,
        session: Uuid,
        checkpoint_enabled: bool,
    ) -> std::result::Result<(Vec<JournalEvent>, bool), RpcError> {
        let mut history = Vec::new();
        let mut deferred = Vec::new();
        let mut retained = HashSet::new();
        let mut exact = false;
        let accessed_source = false;
        let mut recall_runs = HashSet::new();
        let mut file = self.visit_observed_file(session, |offset, end, mut event| {
            if !exact {
                exact = event.payload.get("root_image_projection").is_some()
                    || event.payload.get("shared_image_projection").is_some();
                if event.kind == "tool.intent"
                    && event.payload["plan"]["name"]
                        .as_str()
                        .is_some_and(|name| crate::recall::NAMES.contains(&name))
                {
                    if let Some(run) = event.payload["run_id"]
                        .as_str()
                        .and_then(|run| Uuid::parse_str(run).ok())
                    {
                        recall_runs.insert(run);
                    } else {
                        exact = true;
                    }
                }
                if matches!(
                    event.kind.as_str(),
                    crate::context::CLOCK_NOTICE_EVENT | "progress.reminder"
                ) || crate::projection::is_unknown_result(&event)
                {
                    retained.insert(event.event_id);
                }
                if !exact && trim_observation(&mut event, &retained) {
                    deferred.push(Deferred {
                        index: history.len(),
                        offset,
                        bytes: (end - offset) as usize,
                    });
                }
            }
            history.push(event);
            Ok(())
        })?;
        if exact {
            // These proof readers take references to historical snapshots or their original bytes.
            for row in deferred {
                row.restore(&mut file, &mut history[row.index])
                    .map_err(storage_error)?;
            }
        } else if checkpoint_enabled || !recall_runs.is_empty() {
            // A recall view may select an earlier main snapshot only in its own run.
            // Both it and the live view may name earlier L2 donors across runs.
            let mut latest = checkpoint_enabled;
            let mut ancestors = HashSet::new();
            for index in (0..history.len()).rev() {
                if !latest && ancestors.is_empty() && recall_runs.is_empty() {
                    break;
                }
                let event = &history[index];
                let main = crate::projection::is_main_projection(event);
                let current = main && std::mem::take(&mut latest);
                let recalled = main
                    && event.kind == "request.snapshot"
                    && !recall_runs.is_empty()
                    && event.payload["run_id"]
                        .as_str()
                        .and_then(|run| Uuid::parse_str(run).ok())
                        .is_some_and(|run| recall_runs.contains(&run));
                if !ancestors.remove(&event.event_id) && !current && !recalled {
                    continue;
                }
                if let Ok(row) = deferred.binary_search_by_key(&index, |row| row.index) {
                    deferred[row]
                        .restore(&mut file, &mut history[index])
                        .map_err(storage_error)?;
                }
                if let Some(parent) = history[index]
                    .payload
                    .get(crate::projection::CHECKPOINT_FIELD)
                    .and_then(Value::as_str)
                    .and_then(|id| Uuid::parse_str(id).ok())
                {
                    ancestors.insert(parent);
                }
            }
        }
        Ok((
            history,
            !exact && !accessed_source && recall_runs.is_empty(),
        ))
    }
}
