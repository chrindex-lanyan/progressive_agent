//! Copy conversation data, never live run, approval, or execution state.
use super::*;

pub(crate) fn history(
    store: &mut Storage,
    source: Uuid,
    through: Option<Uuid>,
) -> Result<(Uuid, Vec<JournalEvent>), RpcError> {
    // Validate the source journal, but do not retain request snapshots,
    // intermediate state, or the potentially large tail after the chosen reply.
    let mut journal = Vec::new();
    let mut found = false;
    store.visit_observed_journal(source, |event| {
        if !found
            && matches!(
                event.kind.as_str(),
                "user.message" | "model.response" | "tool.result"
            )
            && crate::projection::is_history(event)
        {
            found = Some(event.event_id) == through && event.kind == "model.response";
            journal.push(event.clone());
        }
        Ok(())
    })?;
    if through.is_some() && !found {
        return Err(RpcError::invalid_params(
            "assistant answer not found in this session",
        ));
    }
    // The sidebar can target an unopened session. Resolve its last answer
    // from this same snapshot, excluding later questions and tool-only steps.
    let anchor = loop {
        let Some(event) = journal.last() else {
            return Err(RpcError::invalid_params("no complete assistant answer")
                .with_data(json!({"reason":"no_completed_answer"})));
        };
        if event.kind == "model.response" {
            let message = message_from(store, event)?;
            if message["content"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
                && message["tool_calls"].as_array().is_none_or(Vec::is_empty)
            {
                break event.event_id;
            }
        }
        if through.is_some() {
            return Err(RpcError::invalid_params(
                "fork requires a complete assistant answer",
            ));
        }
        journal.pop();
    };
    let mut messages = Vec::with_capacity(journal.len());
    let mut pending = std::collections::HashMap::new();
    for mut event in journal {
        let mut id = Uuid::new_v4();
        match event.kind.as_str() {
            "user.message"
                if event.payload["origin"]
                    .as_str()
                    .is_none_or(|s| s == "user" || s == "operator_verification") =>
            {
                event.payload["input_id"] = json!(id);
                event.payload["operation_id"] = json!(Uuid::new_v4());
            }
            "model.response" => {
                let mut slots = durable_slots(store, &event)?;
                for slot in &mut slots {
                    let old = slot.primary_result_event_id;
                    slot.primary_result_event_id = Uuid::new_v4();
                    slot.call_id = Uuid::new_v4();
                    pending.insert(old, (slot.primary_result_event_id, slot.call_id));
                }
                let payload = event
                    .payload
                    .as_object_mut()
                    .ok_or_else(|| problem("invalid model response"))?;
                payload.retain(|k, _| {
                    matches!(
                        k.as_str(),
                        "purpose" | "metadata" | "message" | "message_asset" | "finish_reason"
                    )
                });
                payload.insert("forked".into(), json!(true));
                if !slots.is_empty() {
                    let bytes = encode(&slots)?;
                    if bytes.len() > 65536 {
                        payload.insert("call_slots_asset".into(), json!(store.put_asset(&bytes)?));
                    } else {
                        payload.insert("call_slots".into(), json!(slots));
                    }
                }
            }
            "tool.result" => {
                let Some((primary, call)) = pending.remove(&event.event_id) else {
                    continue;
                };
                id = primary;
                event.payload["call_id"] = json!(call);
                event.payload["primary_result_event_id"] = json!(primary);
                // Preserve the historical outcome, but this session did not execute it.
                event.payload["requires_review"] = json!(false);
            }
            _ => continue,
        }
        event.event_id = id;
        messages.push(event);
    }
    if !pending.is_empty() {
        return Err(RpcError::invalid_params(
            "fork requires a complete assistant answer",
        ));
    }
    Ok((anchor, messages))
}
