//! Copy conversation data, never live run, approval, or execution state.
use super::*;

pub(crate) fn history(
    store: &mut Storage,
    source: Uuid,
    through: Uuid,
) -> Result<Vec<JournalEvent>, RpcError> {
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
            found = event.event_id == through && event.kind == "model.response";
            journal.push(event.clone());
        }
        Ok(())
    })?;
    if !found {
        return Err(RpcError::invalid_params(
            "assistant answer not found in this session",
        ));
    }
    let mut messages = Vec::with_capacity(journal.len());
    let mut pending = std::collections::HashMap::new();
    for mut event in journal {
        let end = event.event_id == through;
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
                if end {
                    let message = message_from(store, &event)?;
                    if !slots.is_empty()
                        || !pending.is_empty()
                        || message["content"]
                            .as_str()
                            .is_none_or(|s| s.trim().is_empty())
                    {
                        return Err(RpcError::invalid_params(
                            "fork requires a complete assistant answer",
                        ));
                    }
                }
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
    Ok(messages)
}
