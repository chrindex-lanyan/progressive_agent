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

// The live reminder projector only looks for previously staged clock/progress notices
// in other requests' context lists. L2 donors will get their exact list back below.
fn trim_observation(event: &mut JournalEvent, notices: &HashSet<Uuid>) -> bool {
    if event.kind == "context.summary" {
        // The exported audit has the full list. Live L2 consumes the candidate and plan.
        return event
            .payload
            .as_object_mut()
            .is_some_and(|p| p.remove("covered_event_ids").is_some());
    }
    if event.kind != "request.snapshot" || event.payload["purpose"] != "main" {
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
    if notices.is_empty() {
        *ids = Vec::new();
    } else {
        ids.retain(|value| {
            value
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .is_some_and(|id| notices.contains(&id))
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
    ) -> std::result::Result<Vec<JournalEvent>, RpcError> {
        let mut history = Vec::new();
        let mut deferred = Vec::new();
        let mut notices = HashSet::new();
        let mut exact = false;
        let mut file = self.visit_observed_file(session, |offset, end, mut event| {
            if !exact {
                exact = crate::root_images::has_root_image_evidence(&event)
                    || crate::remote_ssh_records::has_evidence(&event)
                    || event
                        .payload
                        .get(crate::projection::shared_images::RECEIPT)
                        .is_some()
                    || event
                        .payload
                        .get(crate::projection::shared_images::MARKER)
                        .is_some()
                    || (event.kind == "tool.intent"
                        && event.payload["plan"]["name"]
                            .as_str()
                            .is_some_and(|name| crate::recall::NAMES.contains(&name)));
                if matches!(
                    event.kind.as_str(),
                    crate::context::CLOCK_NOTICE_EVENT | crate::progress::REMINDER_EVENT
                ) {
                    notices.insert(event.event_id);
                }
                if !exact && trim_observation(&mut event, &notices) {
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
        } else if checkpoint_enabled {
            // live_checkpoint selects the last main snapshot or a predecessor it names.
            // Restore that chain alone. The usual projector still authenticates the links,
            // their order, the exact suffix, covered bytes and request/summary digests.
            let mut cursor = history
                .iter()
                .rposition(|e| e.kind == "request.snapshot" && e.payload["purpose"] == "main");
            while let Some(index) = cursor {
                if let Ok(row) = deferred.binary_search_by_key(&index, |row| row.index) {
                    deferred[row]
                        .restore(&mut file, &mut history[index])
                        .map_err(storage_error)?;
                }
                cursor = history[index]
                    .payload
                    .get(crate::projection::CHECKPOINT_FIELD)
                    .and_then(Value::as_str)
                    .and_then(|id| Uuid::parse_str(id).ok())
                    .and_then(|id| history[..index].iter().rposition(|e| e.event_id == id));
            }
        }
        Ok(history)
    }
}
