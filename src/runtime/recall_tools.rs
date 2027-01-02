//! Explicit history reads use normal main-run admission, cancellation and accounting.
use super::*;
use crate::tools::ToolOutcome;

pub(super) fn help_selected(args: &Value) -> bool {
    args["names"].as_array().is_some_and(|names| {
        names.iter().any(|v| {
            matches!(
                v.as_str(),
                Some(
                    "context.search" | "context.event.get" | "context_search" | "context_event_get"
                )
            )
        })
    })
}

pub(super) fn definitions() -> Vec<Value> {
    vec![
        json!({"type":"function","function":{"name":"context.search","description":format!("Search omitted history by literal query or browse by source (human = user). Newest first, one per event. Continue with cursor alone, even after empty pages. Evidence only. Shared {} calls/128 KiB per run (full receipts).", crate::recall::MAX_CALLS),"parameters":{"type":"object","additionalProperties":false,"properties":{
            "source":{"type":"string","enum":["human","team","job","operator","assistant","tool"]},
            "query":{"type":"string","description":"1..256 UTF-8 bytes, not blank."},
            "case_mode":{"type":"string","enum":["sensitive","ascii_insensitive"]},
            "event_kinds":{"type":"array","items":{"type":"string","enum":["user.message","model.response","tool.result"]}},
            "roles":{"type":"array","items":{"type":"string","enum":["user","assistant","tool"]}},
            "run_id":{"type":"string"},"step_id":{"type":"string"},"call_id":{"type":"string"},"tool_name":{"type":"string"},
            "after_seq":{"type":"string","description":"Exclusive canonical decimal lower bound."},"before_seq":{"type":"string","description":"Inclusive canonical decimal upper bound."},
            "from":{"type":"string","description":"Inclusive RFC3339 time with zone."},"to":{"type":"string","description":"Exclusive RFC3339 time with zone."},
            "limit":{"type":"integer","minimum":1,"maximum":8,"default":4},"snippet_bytes":{"type":"integer","minimum":64,"maximum":2048,"default":256},
            "neighbor_events":{"type":"integer","minimum":0,"maximum":1,"default":0,"description":"Add an older neighbor (query only)."},
            "view_ref":{"type":"string"},"cursor":{"type":"string"}
        }}}}),
        json!({"type":"function","function":{"name":"context.event.get","description":"Read omitted text via context_search ref or truncation call_id. Same run and shared budget.","parameters":{"type":"object","additionalProperties":false,"properties":{
            "ref":{"type":"string"},
            "call_id":{"type":"string"},"view_ref":{"type":"string"},"event_id":{"type":"string"},"offset":{"type":"integer","minimum":0,"description":"Original UTF-8 byte offset. Omit to start, use next_offset or jump to snippet_start."},"max_bytes":{"type":"integer","minimum":1,"maximum":crate::recall::MAX_GET_BYTES,"default":crate::recall::MAX_GET_BYTES}
        }}}}),
    ]
}

pub(super) async fn call(
    runtime: &Arc<RuntimeService>,
    session: Uuid,
    run: Uuid,
    step: &Step,
    slot: &CallSlot,
    mut args: Value,
) -> Result<(), RpcError> {
    // Record the new default in the intent. Legacy event IDs without an
    // explicit size must retain their original 1 KiB fingerprint on replay.
    if step.versions.recall_refs
        && slot.name == "context.event.get"
        && let Some(fields) = args.as_object_mut()
        && !fields.contains_key("call_id")
    {
        fields
            .entry("max_bytes")
            .or_insert(json!(crate::recall::MAX_GET_BYTES));
    }
    let effective = crate::tools::cap_read_args(&slot.name, &mut args);
    runtime.wait_control(session, run, step.id).await?;
    let hash = crate::compaction::digest(&encode(&(slot.name.clone(), &args))?);
    runtime.append(session,"tool.intent",json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,
        "plan":{"call_id":slot.call_id,"name":slot.name,"arguments":args,"risk":"allow","risk_reasons":["bounded current-session historical evidence"],"summary":"Recall omitted canonical text","plan_hash":hash},"plan_hash":hash})).await?;
    runtime.append(session,"tool.started",json!({"run_id":run,"step_id":step.id,"call_id":slot.call_id,"generation":runtime.generation,"plan_hash":hash,"meaning":"read-only historical evidence; no execution authority"})).await?;
    let cancel = runtime.token(session, run)?;
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(2))
        .ok_or_else(|| problem("recall_deadline"))?;
    let call_id = slot.call_id;
    let step_id = step.id;
    let name = slot.name.clone();
    let future = runtime.db(move |store| {
        let check = || {
            if cancel.is_cancelled() {
                Err(problem("recall_cancelled"))
            } else if Instant::now() >= deadline {
                Err(problem("recall_deadline"))
            } else {
                Ok(())
            }
        };
        store.recall(
            crate::recall::Request {
                session,
                run,
                step: step_id,
                name: &name,
                args,
                max_bytes: crate::recall::MAX_RESULT,
            },
            call_id,
            effective,
            &check,
        )
    });
    let result = super::plan_tools::guarded_data(
        runtime,
        session,
        run,
        step.id,
        slot.call_id,
        super::plan_tools::DataGuard {
            plan_hash: &hash,
            write: false,
            timeout: super::plan_tools::PLAN_TOOL_TIMEOUT,
        },
        future,
    )
    .await;
    let (outcome, format_error) = match result {
        Err(outcome) => (outcome, false),
        Ok(Ok((result, remaining))) => {
            return runtime
                .settle_recall(
                    session,
                    slot,
                    result,
                    step.versions.recall_refs.then_some(remaining),
                )
                .await;
        }
        Ok(Err(error)) => {
            let format_error = error.code == -32602;
            let message = if format_error {
                "invalid_recall_arguments"
            } else if error.message.len() <= 80
                && error
                    .message
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'_')
            {
                &error.message
            } else {
                "recall_evidence_invalid"
            };
            let code = if format_error {
                "invalid_recall_arguments"
            } else {
                "recall_unavailable"
            };
            let mut result = json!({"code":code,"message":message});
            if step.versions.recall_refs {
                let hint = match message {
                    "invalid_recall_arguments" if slot.name == "context.search" => Some(
                        "Use query or source (no neighbors without query), or just cursor=next_cursor.",
                    ),
                    "invalid_recall_arguments" => {
                        Some("Pass ref or call_id, optionally offset and max_bytes (1..16384).")
                    }
                    "recall_ref_invalid" => {
                        Some("Use a returned ref from this run, or search again.")
                    }
                    "recall_cursor_invalid" => Some("Pass only cursor=next_cursor from this run."),
                    "offset_not_recallable" | "offset_inside_character" => {
                        if let Some(data) = &error.data {
                            result["suggested_offset"] = data["suggested_offset"].clone();
                        }
                        Some(if message == "offset_inside_character" {
                            "Offset splits a UTF-8 character. Use suggested_offset."
                        } else {
                            "Outside omitted text. Omit offset or use suggested_offset."
                        })
                    }
                    _ => None,
                };
                if let Some(hint) = hint {
                    result["hint"] = json!(hint);
                }
            }
            (
                ToolOutcome {
                    status: "failed".into(),
                    effect: "none".into(),
                    result,
                    artifacts: Vec::new(),
                },
                format_error,
            )
        }
    };
    let failed = outcome.status == "failed";
    runtime
        .settle(session, slot, outcome, failed, format_error)
        .await
}
