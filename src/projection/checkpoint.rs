use super::*;

pub(crate) const CHECKPOINT_FIELD: &str = "context_checkpoint_snapshot_id";
pub(crate) const CHECKPOINT_KIND: &str = "context.checkpoint";
pub(crate) const CHECKPOINT_HINT_FIELD: &str = "context_checkpoint_blackboard_hint";
pub(crate) const RETAIN_NOTE_FIELD: &str = "context_summary_retain_blackboard_note";
pub(crate) struct CheckpointSummary {
    pub(super) cutoff: String,
    pub(crate) text: String,
    pub(crate) note: Option<String>,
}
pub(crate) struct ContextCheckpoint {
    pub(crate) snapshot_id: Uuid,
    pub(crate) projected_len: usize,
    pub(crate) last_seq: String,
    // Frozen order through last_seq. A protected group may separate summaries.
    pub(crate) prefix: Vec<Uuid>,
    pub(crate) summaries: HashMap<Uuid, CheckpointSummary>,
}

impl ContextCheckpoint {
    pub(crate) fn summary_message(
        &self,
        id: Uuid,
        config: &ProviderConfig,
        include_notes: bool,
        pending: Option<&str>,
    ) -> Option<Value> {
        let summary = self.summaries.get(&id)?;
        let note = if !include_notes {
            None
        } else if id == self.snapshot_id {
            summary.note.as_deref().or(pending)
        } else {
            summary.note.as_deref()
        };
        Some(crate::compaction::l2_summary_message_with_hint(
            &summary.text,
            note,
            config,
        ))
    }

    /// Legacy standalone checkpoints delivered their note on the first main
    /// request only. Auxiliary snapshots do not consume that reminder.
    pub(crate) fn pending_blackboard_hint(
        &self,
        read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
        prior: &[JournalEvent],
    ) -> Result<Option<String>, RpcError> {
        let Some(source) = prior.iter().rev().find(|e| is_main_projection(e)) else {
            return Ok(None);
        };
        if source.kind != CHECKPOINT_KIND
            || source.event_id != self.snapshot_id
            || source.payload[RETAIN_NOTE_FIELD] == true
        {
            return Ok(None);
        }
        Ok(checked_context_plan(read, source, 4)?
            .l2
            .and_then(|l2| l2.blackboard_hint))
    }
}

// A standalone compaction freezes the same projection as a main request,
// but never delivers notices, consumes inputs or counts as a model request.
pub(crate) fn is_main_projection(event: &JournalEvent) -> bool {
    matches!(event.kind.as_str(), "request.snapshot" | CHECKPOINT_KIND)
        && event.payload["purpose"] == "main"
}

fn checkpoint_source(event: &JournalEvent) -> bool {
    let p = &event.payload;
    is_main_projection(event)
        && (event.kind != CHECKPOINT_KIND
            || ((p["manual_compact"] == true || p["context_summary_segmented"] == true)
                && p["input_ids"].as_array().is_some_and(Vec::is_empty)))
        && p["projection_version"] == 4
        && p["context_summary_candidate_event_id"].is_string()
}

// Older snapshots only expose the gap through the retained history.
// New plans can also identify an oversized tool group by measuring the wire.
// Keep the completed interval so the next pass can start on the far side.
fn segmented_checkpoint(last: &JournalEvent, prior: &[JournalEvent]) -> bool {
    let summary = &last.payload["context_plan_summary"]["l2"];
    if last.payload["context_summary_segmented"] == true
        || summary["insertion_index"].as_u64().is_some_and(|i| i > 0)
    {
        return true;
    }
    let Some(end) = summary["covered"]["last_event_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return false;
    };
    prior
        .iter()
        .rev()
        .take_while(|e| e.event_id != end)
        .any(|e| {
            (e.kind == "tool.result" && e.payload["effect"] == "unknown")
                || (e.kind == "user.message" && e.payload.get("images").is_some())
        })
}

/// Transport deadlines do not affect a checkpoint's token measurements.
pub(crate) fn checkpoint_config_matches(frozen: &Value, current: &Value) -> bool {
    let (Some(frozen), Some(current)) = (frozen.as_object(), current.as_object()) else {
        return false;
    };
    frozen.len() == current.len()
        && frozen.iter().all(|(key, old)| {
            current.get(key).is_some_and(|new| {
                old == new
                    || matches!(
                        key.as_str(),
                        "connect_timeout_ms" | "idle_timeout_ms" | "total_timeout_ms"
                    )
            })
        })
}

/// One verified anchor per worker. Only live history uses this shortcut.
/// The store verifies the append-only prefix before calling us. New records
/// can still change visibility of earlier reminders and preempted goal rounds.
pub(crate) struct LiveCheckpoint {
    session: Uuid,
    committed_body: bool,
    visible: Vec<bool>,
    base: ContextCheckpoint,
}

pub(crate) fn live_checkpoint<'a>(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    history: &[JournalEvent],
    selection: &Value,
    config: &ProviderConfig,
    committed_body: bool,
    live: &impl Fn(&JournalEvent) -> bool,
    cached: &'a mut Option<LiveCheckpoint>,
) -> Result<Option<&'a ContextCheckpoint>, RpcError> {
    let Some(index) = history.iter().rposition(is_main_projection) else {
        return Ok(None);
    };
    let last = &history[index];
    // A committed summary is visible history. Resolve it under the original
    // request's configuration, then render the text for the current route.
    // Across routes even a short summary must travel as a checkpoint:
    // reusing the old route's pending candidate is not an option.
    let anchor = if checkpoint_source(last)
        && (last.payload["manual_compact"] == true
            // Replanning from the original input would hit the same limit and
            // could repeat a provider rejection on every step.
            || last.payload["context_summary_excerpted"] == true
            || crate::providers::continuation::enabled(config)
            || last.payload["selection"] != *selection
            || !checkpoint_config_matches(&last.payload["provider_config"], &json!(config))
            || last.payload["context_plan_summary"]["l2"]["covered"]["count"]
                .as_u64()
                .is_some_and(|count| {
                    count >= (crate::compaction::MAX_L2_COVERED_MESSAGES / 2) as u64
                })
            || segmented_checkpoint(last, &history[..index]))
    {
        index
    } else if let Some(value) = last.payload.get(CHECKPOINT_FIELD) {
        let id: Uuid = parse(value.clone())?;
        history[..index]
            .iter()
            .rposition(|e| e.event_id == id && e.session_id == last.session_id)
            .ok_or_else(|| problem("missing earlier context checkpoint"))?
    } else {
        return Ok(None);
    };
    let row = &history[anchor];
    let visible = || history[..anchor].iter().map(live);
    if !cached.as_ref().is_some_and(|entry| {
        entry.session == row.session_id
            && entry.base.snapshot_id == row.event_id
            && entry.committed_body == committed_body
            && entry.visible.iter().copied().eq(visible())
    }) {
        *cached = resolve(read, history, anchor, committed_body)?.map(|base| LiveCheckpoint {
            session: row.session_id,
            committed_body,
            visible: visible().collect(),
            base,
        });
    }
    Ok(cached.as_ref().map(|entry| &entry.base))
}

pub(crate) fn context_checkpoint(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    history: &[JournalEvent],
    snapshot: &JournalEvent,
) -> Result<Option<ContextCheckpoint>, RpcError> {
    let Some(value) = snapshot.payload.get(CHECKPOINT_FIELD) else {
        return Ok(None);
    };
    let id: Uuid = parse(value.clone())?;
    let p = &snapshot.payload;
    let seq: u64 = snapshot
        .seq
        .parse()
        .map_err(|_| problem("invalid checkpoint snapshot sequence"))?;
    if p["purpose"] != "main"
        || p.get("root_image_projection").is_some()
        || p.get("shared_image_projection").is_some()
    {
        return Err(problem("invalid context checkpoint binding"));
    }
    let prior =
        &history[..history.partition_point(|e| e.seq.parse::<u64>().is_ok_and(|n| n < seq))];
    let index = prior
        .iter()
        .position(|e| e.event_id == id && e.session_id == snapshot.session_id)
        .ok_or_else(|| problem("missing earlier context checkpoint"))?;
    let base = resolve(read, prior, index, false)?
        .ok_or_else(|| problem("context checkpoint history changed"))?;
    verify_suffix(prior, snapshot, &base)?;
    Ok(Some(base))
}

fn verify_suffix(
    prior: &[JournalEvent],
    snapshot: &JournalEvent,
    base: &ContextCheckpoint,
) -> Result<(), RpcError> {
    let p = &snapshot.payload;
    let cutoff = base
        .last_seq
        .parse::<u64>()
        .map_err(|_| problem("invalid checkpoint cutoff"))?;
    let selected = p["context_event_ids"]
        .as_array()
        .ok_or_else(|| problem("invalid context checkpoint suffix"))?;
    let live = live_model_history(prior);
    let run: Uuid = parse(p["run_id"].clone())?;
    let step: Uuid = parse(p["step_id"].clone())?;
    let expected = prior.iter().filter(|e| {
        e.seq.parse::<u64>().is_ok_and(|n| n > cutoff)
            && (live(e) || is_pending_periodic_notice(e, run, step, &p["step_clock"]))
    });
    if !base
        .prefix
        .iter()
        .copied()
        .chain(expected.map(|e| e.event_id))
        .map(|id| json!(id))
        .eq(selected.iter().cloned())
    {
        return Err(problem("context checkpoint suffix does not match history"));
    }
    Ok(())
}

fn checkpoint_text(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    p: &Value,
) -> Result<String, RpcError> {
    let reference = parse(p["context_plan_summary"]["l2"]["summary_asset"].clone())?;
    String::from_utf8(verified_asset(read, &reference)?)
        .map_err(|_| problem("invalid context checkpoint summary"))
}

fn stored_summary(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    snapshot: &JournalEvent,
) -> Result<Option<(String, Option<String>)>, RpcError> {
    let p = &snapshot.payload;
    let Some(reference) = p.get("request_body_asset") else {
        return Ok(None);
    };
    // Only the native DeepSeek wire message retains the summary's exact
    // reasoning_content. Select by the frozen route, even after a model switch.
    let config: ProviderConfig = parse(p["provider_config"].clone())?;
    if config.deepseek_projection().is_none() || config.provider_v2.is_some() {
        return Ok(None);
    }
    let body: AssetRef = parse(reference.clone())?;
    if p["request_sha256"] != body.sha256 {
        return Ok(None);
    }
    let wire: Value = serde_json::from_slice(&verified_asset(read, &body)?)
        .map_err(|_| problem("invalid checkpoint request body"))?;
    let summary = checkpoint_text(read, p)?;
    let plan = checked_context_plan(read, snapshot, 4)?;
    let Some(l2) = plan.l2 else {
        return Ok(None);
    };
    let message = crate::compaction::l2_summary_message_with_hint(
        &summary,
        l2.blackboard_hint.as_deref(),
        &config,
    );
    if wire["messages"].get(1) != Some(&message) {
        return Ok(None);
    }
    let Some(ids) = p["context_event_ids"].as_array() else {
        return Ok(None);
    };
    let matches = l2
        .covered
        .messages
        .iter()
        .map(|e| json!(e.event_id))
        .eq(ids.iter().take(l2.covered.messages.len()).cloned());
    Ok(matches.then_some((summary, l2.blackboard_hint)))
}

/// Older snapshots reset the full projected history, including any tool tail.
pub(super) fn reset_prefix(p: &Value, full: usize) -> Result<usize, RpcError> {
    let Some(value) = p.get("context_v2_reset_prefix") else {
        return Ok(full);
    };
    let prefix: usize = parse(value.clone())?;
    if !(1..full).contains(&prefix) || !p["provider_config"]["provider_v2"].is_object() {
        return Err(problem("invalid v2 checkpoint prefix"));
    }
    Ok(prefix)
}

/// Rebuild each frozen interval in order, retaining events outside its coverage.
pub(super) fn resolve(
    read: &dyn Fn(&AssetRef) -> Result<Vec<u8>, RpcError>,
    history: &[JournalEvent],
    mut index: usize,
    committed_body: bool,
) -> Result<Option<ContextCheckpoint>, RpcError> {
    let mut chain = Vec::new();
    loop {
        let row = &history[index];
        if !checkpoint_source(row) {
            return Err(problem("invalid context checkpoint source"));
        }
        chain.push(index);
        let Some(parent) = row.payload.get(CHECKPOINT_FIELD) else {
            break;
        };
        let id: Uuid = parse(parent.clone())?;
        index = history[..index]
            .iter()
            .rposition(|e| e.event_id == id && e.session_id == row.session_id)
            .ok_or_else(|| problem("missing earlier context checkpoint"))?;
    }
    let live = live_model_history(history);
    let mut checkpoint: Option<ContextCheckpoint> = None;
    let mut after = 0;
    for index in chain.into_iter().rev() {
        let row = &history[index];
        let p = &row.payload;
        if let Some(base) = &checkpoint {
            verify_suffix(&history[..index], row, base)?;
        }
        // A changed or unavailable optional request body can still be rebuilt
        // from the authoritative sources. Explicit replay always does so.
        // A standalone manual plan did not send a main request. Rebuild it
        // from the frozen plan and its L2 candidate, even with a debug copy.
        let saved = if committed_body
            && row.kind != CHECKPOINT_KIND
            && p["context_plan_summary"]["l2"]["insertion_index"] == 0
        {
            stored_summary(read, row).ok().flatten()
        } else {
            None
        };
        let (text, note) = if let Some(saved) = saved {
            saved
        } else {
            let projected =
                project_with_checkpoint(read, row, &history[..=index], checkpoint.as_ref(), None)?;
            if p["request_sha256"] != digest(&projected.bytes) {
                return Err(problem("context checkpoint request digest mismatch"));
            }
            let text = projected
                .summary
                .ok_or_else(|| problem("missing checkpoint summary"))?;
            let note = projected
                .plan
                .and_then(|plan| plan.l2)
                .and_then(|l2| l2.blackboard_hint);
            (text, note)
        };
        let summary = &p["context_plan_summary"]["l2"];
        let last: Uuid = parse(summary["covered"]["last_event_id"].clone())?;
        let last_pos = history[after..index]
            .iter()
            .position(|e| e.event_id == last)
            .map(|pos| pos + after)
            .ok_or_else(|| problem("context checkpoint cutoff is missing"))?;
        let count = summary["covered"]["count"].as_u64().unwrap_or(0) as usize;
        let start: usize = parse(summary["insertion_index"].clone())?;
        let ids = p["context_event_ids"]
            .as_array()
            .and_then(|v| v.get(..start.checked_add(count)?))
            .ok_or_else(|| problem("context checkpoint coverage is incomplete"))?;
        let previous = checkpoint
            .as_ref()
            .into_iter()
            .flat_map(|base| base.prefix.iter().copied());
        let additional = history[after..=last_pos]
            .iter()
            .filter(|e| live(e))
            .map(|e| e.event_id);
        if !previous
            .chain(additional)
            .map(|id| json!(id))
            .eq(ids.iter().cloned())
        {
            return Ok(None);
        }
        // The note belongs to the same historical interval as the summary.
        // Old receipts still use one-shot delivery.
        let retain_note = p[RETAIN_NOTE_FIELD] == true;
        let mut note = note.filter(|_| retain_note);
        // A direct reuse can be promoted while the board is disabled. Its
        // plan then has no visible hint. Recover the exact frozen wording.
        if retain_note
            && note.is_none()
            && let Some(source) = history[..index].iter().find(|e| {
                is_main_projection(e)
                    && e.payload["context_summary_candidate_event_id"]
                        == p["context_summary_candidate_event_id"]
            })
        {
            note = checked_context_plan(read, source, 4)?
                .l2
                .and_then(|l2| l2.blackboard_hint);
        }
        let mut prefix = ids[..start]
            .iter()
            .map(|id| parse(id.clone()))
            .collect::<Result<Vec<Uuid>, _>>()?;
        let mut summaries = checkpoint
            .take()
            .map(|base| base.summaries)
            .unwrap_or_default();
        summaries.retain(|id, _| prefix.contains(id));
        prefix.push(row.event_id);
        let last_seq = history[last_pos].seq.clone();
        summaries.insert(
            row.event_id,
            CheckpointSummary {
                cutoff: last_seq.clone(),
                text,
                note,
            },
        );
        checkpoint = Some(ContextCheckpoint {
            snapshot_id: row.event_id,
            projected_len: reset_prefix(
                p,
                p["context_event_ids"].as_array().unwrap().len() - count + 1,
            )?,
            last_seq,
            prefix,
            summaries,
        });
        after = last_pos + 1;
    }
    Ok(checkpoint)
}
