//! Read-only token usage and context-budget projection.
//!
//! Pure aggregation over the journal events `state()` has already loaded: it
//! never writes state, never reads an asset body, never contacts a provider and
//! never infers a missing counter. Per-response missing fields stay `null`;
//! partial totals sum reported values, with the three base subtotals starting
//! at zero. A response without any usable numeric usage is counted as missing.

use std::collections::HashMap;

use chrono::DateTime;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::RuntimeSettings;
use crate::journal::JournalEvent;

/// Newest steps retained for the read-only projection.
const MAX_STEPS: usize = 20;
/// Maximum number of compaction history entries returned (newest first).
const MAX_COMPACTION_HISTORY: usize = 50;

/// A catalog edit can change the protocol or wire model behind a local selection.
/// Compare the same frozen fields for admission and for the usage panel.
pub(super) fn calibration_model(snapshot: &Value) -> (&Value, &Value, &Value) {
    let config = &snapshot["provider_config"];
    (&snapshot["selection"], &config["profile"], &config["model"])
}

#[cfg(test)]
pub(super) fn project(
    history: &[JournalEvent],
    configuration: &Value,
    settings: &RuntimeSettings,
) -> Value {
    project_with_checkpoint(history, configuration, settings, |_| true)
}

/// Project journal facts for the current model. Resolve its provider settings
/// only while a standalone checkpoint is the latest main projection.
pub(super) fn project_with_checkpoint(
    history: &[JournalEvent],
    configuration: &Value,
    settings: &RuntimeSettings,
    matches_provider: impl FnOnce(&Value) -> bool,
) -> Value {
    // Only a still-applicable standalone checkpoint can supersede the last
    // prompt estimate. A skipped command or an auxiliary request cannot.
    let checkpoint = history
        .iter()
        .rev()
        .find(|event| crate::projection::is_main_projection(event))
        .filter(|event| {
            event.kind == crate::projection::CHECKPOINT_KIND
                && settings.compaction.enabled
                && settings.compaction.l2_enabled
                && event.payload["projection_version"] == 4
                && event.payload["selection"] == configuration["selection"]
                && matches_provider(&event.payload["provider_config"])
        });
    let compacted_input_tokens =
        checkpoint.and_then(|event| snapshot_input_estimate(event, "context_estimate_tokens"));
    // Request body sizes are diagnostic asset references recorded by
    // request.snapshot. Only the recorded byte length is used: the body text is
    // never read and a missing reference simply yields an unknown estimate.
    let mut request_sizes: HashMap<Uuid, u64> = HashMap::new();
    let mut request_input_estimates: HashMap<Uuid, u64> = HashMap::new();
    let mut request_estimators: HashMap<Uuid, &str> = HashMap::new();
    let mut main_snapshots: HashMap<Uuid, &Value> = HashMap::new();
    let mut request_pvs: HashMap<Uuid, u64> = HashMap::new();
    let mut request_checkpoints: HashMap<Uuid, Option<Uuid>> = HashMap::new();
    let mut request_timestamps: HashMap<Uuid, i64> = HashMap::new();
    let mut last_main_request_bytes: Option<u64> = None;
    let mut last_main_output_reserve: Option<u64> = None;
    let mut last_main_snapshot_id: Option<Uuid> = None;
    let mut last_main_input_estimate: Option<u64> = None;
    let mut last_main_estimator: Option<&str> = None;
    let mut last_main_snapshot: Option<&Value> = None;
    let mut last_main_pv: Option<u64> = None;
    let mut last_main_checkpoint: Option<Uuid> = None;
    for event in history {
        if event.kind != "request.snapshot" {
            continue;
        }
        let is_main = event
            .payload
            .get("purpose")
            .and_then(Value::as_str)
            .is_none_or(|purpose| purpose == "main");
        let reserve = event.payload["provider_config"]["max_output_tokens"].as_u64();
        if is_main {
            let pv = event.payload["projection_version"].as_u64().unwrap_or(2);
            let checkpoint = event
                .payload
                .get(crate::projection::CHECKPOINT_FIELD)
                .and_then(Value::as_str)
                .and_then(|raw| Uuid::parse_str(raw).ok());
            request_pvs.insert(event.event_id, pv);
            request_checkpoints.insert(event.event_id, checkpoint);
            last_main_snapshot_id = Some(event.event_id);
            last_main_request_bytes = event.payload["request_body_asset"]["bytes"].as_u64();
            last_main_pv = Some(pv);
            last_main_checkpoint = checkpoint;
            if let Some(reserve) = reserve {
                last_main_output_reserve = Some(reserve);
            }
            last_main_snapshot = Some(&event.payload);
            if event.payload.get("selection").is_some() {
                main_snapshots.insert(event.event_id, &event.payload);
            }
        }
        if let Some(estimator) = event.payload["context_estimator"]
            .as_str()
            .filter(|e| *e == crate::compaction::ESTIMATOR)
            && let Some(total_est) = event.payload["context_estimate_tokens"].as_u64()
        {
            let input_est = total_est
                .saturating_sub(reserve.unwrap_or(0))
                .saturating_sub(256);
            request_input_estimates.insert(event.event_id, input_est);
            request_estimators.insert(event.event_id, estimator);
            if is_main {
                last_main_input_estimate = Some(input_est);
                last_main_estimator = Some(estimator);
            }
        } else if is_main {
            last_main_input_estimate = None;
            last_main_estimator = None;
        }
        if let Some(bytes) = event.payload["request_body_asset"]["bytes"].as_u64() {
            request_sizes.insert(event.event_id, bytes);
        }
        if let Some(timestamp) = timestamp_ms(&event.created_at) {
            request_timestamps.insert(event.event_id, timestamp);
        }
    }

    let mut requests = 0u64;
    let mut missing_usage = 0u64;
    let mut totals = Totals::default();
    let mut last_main_response_snapshot_id: Option<Uuid> = None;
    type UsageAnchor<'a> = (
        u64,
        &'a Value,
        &'a str,
        Option<Uuid>,
        crate::compaction::ProtocolTokenAnchor,
    );
    let mut main_anchors: Vec<UsageAnchor<'_>> = Vec::new();
    let mut steps: Vec<Value> = Vec::new();
    let mut last_usage: Option<Value> = None;

    for event in history {
        let rejected_batch =
            event.kind == "audit.note" && event.payload["action"] == "model_tool_batch_rejected";
        let failed_with_usage = event.kind == "model.failed" && event.payload["usage"].is_object();
        if event.kind != "model.response" && !rejected_batch && !failed_with_usage {
            continue;
        }
        // An inherited reply is context, not a request made by this session.
        if event.payload["forked"] == true {
            continue;
        }
        requests = requests.saturating_add(1);
        let step_id = event.payload["step_id"].as_str();
        let estimated_input_tokens =
            estimated_input_tokens(&event.payload, &request_sizes, &request_input_estimates);
        let request_duration_ms =
            request_duration_ms(&event.payload, &request_timestamps, &event.created_at);
        let usage = event.payload.get("usage").and_then(Value::as_object);
        let is_main = rejected_batch
            || event
                .payload
                .get("purpose")
                .and_then(Value::as_str)
                .is_none_or(|purpose| purpose == "main");
        totals.begin_event();
        if let Some(usage) = usage {
            totals.observe(usage, is_main);
            if is_main
                && let Some(prompt) = usage
                    .get("prompt_tokens")
                    .and_then(Value::as_u64)
                    .filter(|&v| v > 0)
                && let Some(snap_id) = event.payload["snapshot_event_id"]
                    .as_str()
                    .and_then(|raw| Uuid::parse_str(raw).ok())
            {
                last_main_response_snapshot_id = Some(snap_id);
                if let (Some(&snapshot), Some(&estimator), Some(&body_est)) = (
                    main_snapshots.get(&snap_id),
                    request_estimators.get(&snap_id),
                    request_input_estimates.get(&snap_id),
                ) && body_est > 0
                {
                    let checkpoint = request_checkpoints.get(&snap_id).copied().flatten();
                    let pv = request_pvs.get(&snap_id).copied().unwrap_or(2);
                    main_anchors.push((
                        pv,
                        snapshot,
                        estimator,
                        checkpoint,
                        crate::compaction::ProtocolTokenAnchor {
                            prompt_tokens: prompt,
                            body_estimate_tokens: body_est,
                        },
                    ));
                }
            }
        }
        if !totals.observed_this_event {
            missing_usage = missing_usage.saturating_add(1);
        }
        let raw_usage = usage.map(|usage| Value::Object(usage.clone()));
        if let Some(usage) = &raw_usage {
            last_usage = Some(json!({
                "seq": event.seq,
                "run_id": event.payload["run_id"],
                "step_id": step_id,
                "purpose": event.payload["purpose"],
                "usage": usage,
                "estimated_input_tokens": estimated_input_tokens,
                "request_duration_ms": request_duration_ms,
            }));
        }
        steps.push(json!({
            "seq": event.seq,
            "run_id": event.payload["run_id"],
            "step_id": step_id,
            "purpose": event.payload["purpose"],
            "usage": raw_usage.unwrap_or(Value::Null),
            "inspection_candidate": event.payload.get("inspection_candidate"),
            "estimated_input_tokens": estimated_input_tokens,
            "request_duration_ms": request_duration_ms,
        }));
        if steps.len() > MAX_STEPS {
            steps.remove(0);
        }
    }

    let last_prompt_tokens = totals.last_main_prompt;
    let totals = totals.into_value();
    let context_window = configuration["capabilities"]["context_window"].as_u64();
    let context_window_source =
        capability_source(configuration["capabilities"]["context_window_source"].as_str());
    let max_output_tokens = configuration["capabilities"]["max_output_tokens"].as_u64();
    let max_output_source =
        capability_source(configuration["capabilities"]["max_output_source"].as_str());
    let model_window = context_window.and_then(|window| u32::try_from(window).ok());
    let effective_budget =
        model_window.map(|window| settings.effective_input_budget(window) as u64);
    let configured_budget = settings.context_budget_tokens;
    let context_budget_source = match (configured_budget, model_window) {
        (_, None) => "unavailable",
        (Some(cap), Some(window)) if cap <= window as usize => "operator_cap",
        _ => "model_window",
    };
    // The next request uses the resolved output setting even when the model ID
    // is unchanged. Frozen reserves still govern each historical input estimate.
    let output_reserve = configuration["output_reserve_tokens"]
        .as_u64()
        .or_else(|| checkpoint?.payload["provider_config"]["max_output_tokens"].as_u64())
        .or_else(|| {
            legacy_output_reserve(
                model_window,
                max_output_tokens,
                max_output_source,
                last_main_output_reserve,
                last_main_snapshot.and_then(|p| p.get("selection")),
                configuration
                    .get("selection")
                    .filter(|value| !value.is_null()),
            )
        });
    // A new selection can be visible before it has made its first request.
    // Its window cannot be paired with the previous selection's input.
    let switched = !configuration["selection"].is_null()
        && last_main_snapshot.is_some_and(|snapshot| {
            !snapshot["selection"].is_null() && snapshot["selection"] != configuration["selection"]
        });
    let current_input = if let Some(tokens) = compacted_input_tokens {
        (Some(tokens), Some("checkpoint_estimate"))
    } else if switched {
        (None, None)
    } else {
        resolve_current_input_tokens(
            last_prompt_tokens,
            last_main_snapshot_id,
            last_main_response_snapshot_id,
            last_main_input_estimate,
            last_main_estimator,
            last_main_snapshot,
            last_main_pv,
            last_main_checkpoint,
            &main_anchors,
            last_main_request_bytes,
        )
    };
    // Keep historical metering separate from the input of the current request.
    // A newer snapshot can be in flight or have completed without prompt usage.
    let current_is_estimate = compacted_input_tokens.is_some()
        || (last_main_snapshot_id.is_some()
            && last_main_snapshot_id != last_main_response_snapshot_id);
    let current_tokens = if current_is_estimate || switched {
        current_input.0
    } else {
        last_prompt_tokens
    };
    // Keep the last measurement visible while the next request is in flight.
    // A change of model or compression plan invalidates that measurement, but
    // not the historical meter. Admission still uses the current projection.
    let reported_input = last_prompt_tokens.filter(|&tokens| {
        if checkpoint.is_some() || switched {
            return false;
        }
        let Some(current) = last_main_snapshot else {
            return true;
        };
        // A zero placeholder has no protocol anchor. Do not associate it
        // with the previous positive measurement's snapshot.
        if tokens == 0 {
            return false;
        }
        if last_main_response_snapshot_id == last_main_snapshot_id {
            return true;
        }
        let Some(previous) = last_main_response_snapshot_id.and_then(|id| main_snapshots.get(&id))
        else {
            return false;
        };
        calibration_model(previous) == calibration_model(current)
            && previous["projection_version"] == current["projection_version"]
            && previous[crate::projection::CHECKPOINT_FIELD]
                == current[crate::projection::CHECKPOINT_FIELD]
            && previous["context_plan_summary"]["l2"]["summary_asset"]
                == current["context_plan_summary"]["l2"]["summary_asset"]
            && previous["context_plan_summary"]["l1"] == current["context_plan_summary"]["l1"]
    });
    let remaining_context_tokens = effective_budget
        .zip(current_tokens)
        .map(|(budget, input)| budget.saturating_sub(input));
    let predicted = predicted_compaction_trigger(
        model_window,
        output_reserve,
        configured_budget,
        checkpoint
            .and_then(|e| e.payload["request_body_asset"]["bytes"].as_u64())
            .or(last_main_request_bytes.filter(|_| !switched)),
        current_input,
        settings.compaction.enabled,
        settings.compaction.soft_trigger_pct,
    );
    // The hard trigger starts compaction. It is not a ceiling on sending.
    let input_limit = predicted.as_ref().map(|(budget, _)| budget.send_limit());
    let remaining_input_tokens = input_limit
        .zip(current_tokens)
        .map(|(limit, input)| limit.saturating_sub(input));
    json!({
        "requests": requests,
        "missing_usage": missing_usage,
        "totals": totals,
        "budget": {
            "context_budget_tokens": effective_budget,
            "configured_context_budget_tokens": configured_budget,
            "context_budget_source": context_budget_source,
            "context_window": context_window,
            "context_window_source": context_window_source,
            "max_output_tokens": max_output_tokens,
            "max_output_source": max_output_source,
            "last_prompt_tokens": last_prompt_tokens,
            "reported_input_tokens": reported_input,
            "current_input_tokens": current_tokens,
            "current_input_estimated": current_is_estimate && current_tokens.is_some(),
            "compacted_input_tokens": compacted_input_tokens,
            "remaining_context_tokens": remaining_context_tokens,
            "input_limit_tokens": input_limit,
            "remaining_input_tokens": remaining_input_tokens,
            // Retain the original wire key while the explicit name above makes
            // the provenance unambiguous to new consumers.
            "source": context_window_source,
        },
        "last": last_usage.unwrap_or(Value::Null),
        "steps": steps,
        "compaction": compaction_projection(history, predicted),
    })
}

fn capability_source(source: Option<&str>) -> &'static str {
    match source {
        Some("declared") => "declared",
        Some("legacy_harness_budget") => "legacy_harness_budget",
        Some("default_fallback") => "default_fallback",
        _ => "unavailable",
    }
}

/// Read-only compaction projection. It uses only frozen event payloads, never
/// reads a summary/plan asset body and never repeats summary text.
#[allow(clippy::too_many_arguments)]
fn resolve_current_input_tokens<'a>(
    last_prompt_tokens: Option<u64>,
    last_main_snapshot_id: Option<Uuid>,
    last_main_response_snapshot_id: Option<Uuid>,
    last_main_input_estimate: Option<u64>,
    last_main_estimator: Option<&str>,
    last_main_snapshot: Option<&Value>,
    last_main_pv: Option<u64>,
    last_main_checkpoint: Option<Uuid>,
    main_anchors: &[(
        u64,
        &'a Value,
        &'a str,
        Option<Uuid>,
        crate::compaction::ProtocolTokenAnchor,
    )],
    last_main_request_bytes: Option<u64>,
) -> (Option<u64>, Option<&'static str>) {
    if let Some(prompt) = last_prompt_tokens.filter(|&v| v > 0)
        && last_main_snapshot_id.is_some()
        && last_main_response_snapshot_id == last_main_snapshot_id
    {
        if let Some(est) = last_main_input_estimate.filter(|&v| v > 0) {
            let (cal, src) = crate::compaction::calibrate_input_tokens(
                est,
                Some(crate::compaction::ProtocolTokenAnchor {
                    prompt_tokens: prompt,
                    body_estimate_tokens: est,
                }),
            );
            return (Some(cal), Some(src));
        }
        return (Some(prompt), Some("protocol"));
    }
    if let Some(est) = last_main_input_estimate {
        let current_model = last_main_snapshot.map(calibration_model);
        let matches_regime = |entry: &(
            u64,
            &Value,
            &str,
            Option<Uuid>,
            crate::compaction::ProtocolTokenAnchor,
        )| {
            current_model == Some(calibration_model(entry.1))
                && last_main_estimator == Some(entry.2)
                && last_main_checkpoint == entry.3
        };
        let want_pv = last_main_pv.unwrap_or(2);
        let matching_anchor = main_anchors
            .iter()
            .rev()
            .find(|entry| matches_regime(entry) && entry.0 == want_pv)
            .or_else(|| {
                main_anchors
                    .iter()
                    .rev()
                    .find(|entry| matches_regime(entry) && entry.0 < want_pv)
            })
            .map(|entry| entry.4);
        let (calibrated, source) = crate::compaction::calibrate_input_tokens(est, matching_anchor);
        return (Some(calibrated), Some(source));
    }
    if last_main_snapshot_id.is_none()
        && let Some(prompt) = last_prompt_tokens.filter(|&v| v > 0)
    {
        return (Some(prompt), Some("protocol"));
    }
    if let Some(bytes) = last_main_request_bytes {
        return (
            Some(crate::compaction::estimate_tokens_for_bytes(bytes)),
            Some("byte_heuristic"),
        );
    }
    (None, None)
}

fn predicted_compaction_trigger(
    model_window: Option<u32>,
    max_output_tokens: Option<u64>,
    operator_cap: Option<usize>,
    current_request_bytes: Option<u64>,
    current_input: (Option<u64>, Option<&'static str>),
    enabled: bool,
    soft_trigger_pct: Option<u8>,
) -> Option<(crate::compaction::ContextBudget, Value)> {
    let window = model_window?;
    let reserve = max_output_tokens
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let budget = crate::compaction::ContextBudget::new(window, reserve, operator_cap)
        .with_soft_trigger_pct(soft_trigger_pct);
    let strict_limit_tokens = budget.hard_trigger_limit();
    let soft_pressure_tokens = budget.soft_pressure_token_limit();
    let pressure_threshold_tokens = (soft_pressure_tokens > 0).then_some(soft_pressure_tokens);
    let (current_input_tokens, current_source) = current_input;
    let soft_pressure_percent = match (current_input_tokens, soft_pressure_tokens) {
        (Some(current), soft) if soft > 0 => {
            let tenths = u128::from(current)
                .saturating_mul(1000)
                .checked_div(u128::from(soft))
                .unwrap_or(0);
            Some((tenths.min(100_000) as f64) / 10.0)
        }
        _ => None,
    };
    Some((
        budget,
        json!({
            "enabled": enabled,
            "unit": "tokens",
            "strict_limit_tokens": strict_limit_tokens,
            "input_limit_tokens": budget.send_limit(),
            "soft_pressure_tokens": soft_pressure_tokens,
            "current_input_tokens": current_input_tokens,
            "current_source": current_source,
            // Legacy wire keys retained for backward compatibility with older clients.
            "strict_limit_bytes": strict_limit_tokens,
            "soft_pressure_bytes": soft_pressure_tokens,
            "pressure_threshold_tokens": pressure_threshold_tokens,
            "current_request_bytes": current_request_bytes,
            "soft_pressure_percent": soft_pressure_percent,
        }),
    ))
}

fn legacy_output_reserve(
    model_window: Option<u32>,
    max_output_tokens: Option<u64>,
    max_output_source: &str,
    last_main_output_reserve: Option<u64>,
    last_main_selection: Option<&Value>,
    current_selection: Option<&Value>,
) -> Option<u64> {
    if let Some(reserve) = last_main_output_reserve
        && (current_selection.is_none() || last_main_selection == current_selection)
    {
        return Some(reserve);
    }
    let raw = max_output_tokens?;
    if max_output_source == "default_fallback"
        && let Some(window) = model_window
    {
        let default_cap = u64::from(crate::providers::catalog::DEFAULT_OUTPUT_TOKENS);
        let quarter_window = u64::from((window / 4).max(1));
        return Some(raw.min(default_cap).min(quarter_window));
    }
    Some(raw)
}

fn snapshot_input_estimate(event: &JournalEvent, field: &str) -> Option<u64> {
    let total = event.payload[field].as_u64()?;
    if event.payload["context_estimator"]
        .as_str()
        .is_some_and(|e| e == crate::compaction::ESTIMATOR || e.contains("_plus_output_plus_256"))
    {
        let reserve = event.payload["provider_config"]["max_output_tokens"]
            .as_u64()
            .unwrap_or(0);
        Some(total.saturating_sub(reserve).saturating_sub(256))
    } else {
        Some(total)
    }
}

#[derive(PartialEq, Eq)]
enum CompactionRunSig {
    Pv3 {
        transforms: u64,
        replaced_bytes: Option<u64>,
        checkpoint: Option<Uuid>,
    },
    Pv4 {
        summary_asset: String,
        l1_transforms: Option<u64>,
        l1_replaced_bytes: Option<u64>,
    },
}

fn compaction_projection(
    history: &[JournalEvent],
    predicted: Option<(crate::compaction::ContextBudget, Value)>,
) -> Value {
    let (strict_limit_bytes, predicted_trigger) = match predicted {
        Some((budget, value)) => (Some(budget.hard_trigger_limit()), value),
        None => (None, Value::Null),
    };
    let mut summary_requests = 0u64;
    let mut plans: Vec<(Uuid, String, Value)> = Vec::new();
    let mut summary_by_snapshot: HashMap<Uuid, (&'static str, Option<bool>)> = HashMap::new();
    let mut summary_by_sha: HashMap<String, (&'static str, Option<bool>)> = HashMap::new();
    // Attach the skip to a usable plan from the same step, so consecutive
    // L1 previews or reused summaries still fold into one history entry.
    let mut plan_skips = HashMap::new();
    let mut pending_skip = None;
    for event in history {
        if event.kind == "audit.note" && event.payload["action"] == "automatic_compact_skipped" {
            pending_skip = event.payload["step_id"]
                .as_str()
                .zip(event.payload["reason"].as_str());
        } else if event.kind == "request.snapshot"
            && event.payload["purpose"] == "main"
            && let Some((id, reason)) = pending_skip.take()
            && event.payload["step_id"] == id
            && matches!(event.payload["projection_version"].as_u64(), Some(3 | 4))
            && event.payload["manual_l1_reuse"] != true
        {
            plan_skips.insert(id, reason);
        }
        if event.kind != "context.summary" || event.payload["status"] != "ok" {
            continue;
        }
        let mode = match event.payload["mode"].as_str() {
            Some("manual") => "manual",
            _ => "automatic",
        };
        let reused = event.payload["reused"].as_bool();
        if let Some(id) = event.payload["main_snapshot_event_id"]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
        {
            summary_by_snapshot.insert(id, (mode, reused));
        } else if let Some(sha) = event.payload["summary_asset"]["sha256"].as_str()
            && !sha.is_empty()
        {
            summary_by_sha.insert(sha.to_owned(), (mode, reused));
        }
    }
    let mut history_rows: Vec<Value> = Vec::new();
    let mut last_compaction_sig: Option<CompactionRunSig> = None;
    let mut last_preview_count = None;
    let mut mode = None;
    for event in history {
        if event.kind == "audit.note" && event.payload["action"] == "context_blocked" {
            let manual = event.payload["mode"] == "manual";
            history_rows.push(json!({
                "seq": event.seq, "created_at": event.created_at,
                "run_id": event.payload["run_id"],
                "mode": if manual { "manual" } else { "automatic" },
                "trigger": if manual { "manual" } else { "hard_gate" },
                "outcome": "blocked", "reason": event.payload["reason"],
                "summary_failure":event.payload["summary_failure"],
            }));
            last_compaction_sig = None;
            continue;
        }
        if event.kind == "audit.note"
            && matches!(
                event.payload["action"].as_str(),
                Some(
                    "manual_compact_failed"
                        | "automatic_compact_failed"
                        | "automatic_compact_skipped"
                )
            )
        {
            let mode = if event.payload["action"] == "manual_compact_failed" {
                "manual"
            } else {
                "automatic"
            };
            let reason = event.payload["reason"].as_str();
            let skipped = reason.is_some_and(super::compaction_skipped);
            if event.payload["action"] == "automatic_compact_skipped"
                && event.payload["step_id"]
                    .as_str()
                    .is_some_and(|id| plan_skips.contains_key(id))
            {
                continue;
            }
            if skipped
                && mode == "automatic"
                && let Some(previous) = history_rows.last_mut()
                && previous["mode"] == "automatic"
                && previous["outcome"] == "skipped"
                && previous["reason"] == event.payload["reason"]
            {
                previous["skip_count"] = json!(previous["skip_count"].as_u64().unwrap_or(1) + 1);
                previous["latest_seq"] = json!(event.seq);
                previous["latest_created_at"] = json!(event.created_at);
                continue;
            }
            history_rows.push(json!({
                "seq": event.seq, "created_at": event.created_at,
                "mode": mode, "trigger": mode,
                "outcome": if skipped { "skipped" } else { "failed" },
                "reason": reason,
                "summary_failure":event.payload["summary_failure"],
            }));
            last_compaction_sig = None;
            continue;
        }
        if event.kind == "context.summary" && event.payload["status"] != "ok" {
            let status = event.payload["status"].as_str().unwrap_or("unknown");
            let mode = match event.payload["mode"].as_str() {
                Some("manual") => "manual",
                _ => "automatic",
            };
            let reason = event.payload["reason"]
                .as_str()
                .or_else(|| event.payload["error"]["code"].as_str());
            history_rows.push(json!({
                "seq": event.seq,
                "created_at": event.created_at,
                "mode": mode,
                "trigger": if mode == "manual" { "manual" } else { "automatic" },
                "outcome": status,
                "reason": reason,
            }));
            last_compaction_sig = None;
            continue;
        }
        if event.kind == "request.snapshot" && event.payload["purpose"] == "context_summary" {
            summary_requests = summary_requests.saturating_add(1);
        }
        if !matches!(
            event.kind.as_str(),
            "request.snapshot" | crate::projection::CHECKPOINT_KIND
        ) {
            continue;
        }
        let is_main = event
            .payload
            .get("purpose")
            .and_then(Value::as_str)
            .is_none_or(|purpose| purpose == "main");
        let version = event.payload["projection_version"].as_u64();
        // Reusing existing manual previews is still a real main request, but
        // it does not replace the last compaction plan or add a history row.
        if !matches!(version, Some(3 | 4)) || event.payload["manual_l1_reuse"] == true {
            if is_main {
                last_compaction_sig = None;
            }
            continue;
        }
        let summary = &event.payload["context_plan_summary"];
        let l2 = if version == Some(4) {
            // Both counts include a preceding checkpoint as one message.
            // The state cache keeps only the length of the original ID list.
            let total = event.payload["context_event_count"].as_u64().or_else(|| {
                event.payload["context_event_ids"]
                    .as_array()
                    .map(|ids| ids.len() as u64)
            });
            let remaining = total
                .zip(summary["l2"]["covered"]["count"].as_u64())
                .and_then(|(total, covered)| total.checked_sub(covered));
            json!({
                "count": summary["l2"]["covered"]["count"],
                "covered_count": summary["l2"]["covered"]["count"],
                "remaining_count": remaining,
                "insertion_index": summary["l2"]["insertion_index"],
                "keep_recent_messages": summary["l2"]["keep_recent_messages"],
                "l1_keep_recent_messages": summary["l2"]["l1_keep_recent_messages"],
                "summary_asset": summary["l2"]["summary_asset"],
            })
        } else {
            Value::Null
        };
        let before_input = snapshot_input_estimate(event, "context_estimate_before_tokens");
        let after_input = snapshot_input_estimate(event, "context_estimate_tokens");
        let plan = json!({
            "projection_version": version,
            "format_version": event.payload["context_plan_format_version"],
            "before_estimate_tokens": before_input,
            "after_estimate_tokens": after_input,
            "l1": {
                "applied": summary["l1"]["transforms"],
                "replaced_bytes": summary["l1"]["replaced_bytes"],
            },
            "l2": l2,
        });
        let summary_asset = summary["l2"]["summary_asset"]["sha256"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let saved_input = match (before_input, after_input) {
            (Some(before), Some(after)) => Some(before.saturating_sub(after)),
            _ => None,
        };
        // A committed checkpoint can be observed before its summary audit.
        // The explicit marker takes precedence over legacy asset matching.
        let manual = event.payload["manual_compact"] == true
            || (event.kind == crate::projection::CHECKPOINT_KIND
                && event.payload["context_summary_segmented"] != true);
        let audit = if version == Some(4) {
            summary_by_snapshot
                .get(&event.event_id)
                .or_else(|| summary_by_sha.get(&summary_asset).filter(|_| !manual))
                .copied()
        } else {
            Some(("automatic", None))
        };
        mode = if manual {
            Some("manual")
        } else {
            audit.map(|(mode, _)| mode)
        };
        let row_mode = mode.unwrap_or("automatic");
        let l2_reused = audit.and_then(|(_, reused)| reused);
        let l1_transforms = summary["l1"]["transforms"]
            .as_array()
            .map(|items| items.len() as u64)
            .or_else(|| summary["l1"]["transforms"].as_u64());
        let l1_replaced_bytes = summary["l1"]["replaced_bytes"].as_u64();
        // The plan total includes previews consumed by L2. Only the snapshot
        // can distinguish new and reused previews still visible to the model.
        let delta = &event.payload["l1_preview_delta"];
        let previews = delta["added"].as_u64().zip(delta["reused"].as_u64());
        let row_unit = "tokens";
        let trigger = if row_mode == "manual" {
            "manual"
        } else if matches!((before_input, strict_limit_bytes), (Some(b), Some(limit)) if limit > 0 && b > limit)
        {
            "hard_gate"
        } else {
            "soft_pressure"
        };
        let sig = if version == Some(3) {
            l1_transforms
                .filter(|&n| n > 0)
                .map(|transforms| CompactionRunSig::Pv3 {
                    transforms,
                    replaced_bytes: l1_replaced_bytes,
                    checkpoint: event.payload[crate::projection::CHECKPOINT_FIELD]
                        .as_str()
                        .and_then(|id| Uuid::parse_str(id).ok()),
                })
        } else if !summary_asset.is_empty() {
            Some(CompactionRunSig::Pv4 {
                summary_asset: summary_asset.clone(),
                l1_transforms,
                l1_replaced_bytes,
            })
        } else {
            None
        };
        let l2_skip = event.payload["step_id"]
            .as_str()
            .and_then(|id| plan_skips.remove(id));
        // Equal byte and transform counts alone can hide swapped previews.
        // Keep the old signature comparison for snapshots without deltas.
        let same_previews =
            previews.is_none_or(|(added, reused)| added == 0 && Some(reused) == last_preview_count);
        let fold_into_previous = if !same_previews
            || row_mode == "manual"
            || history_rows.last().and_then(|row| row["l2_skip"].as_str()) != l2_skip
        {
            false
        } else {
            match (&sig, &last_compaction_sig) {
                // The first step after an automatic checkpoint can restore its
                // exact tail without issuing another summary.
                (
                    Some(CompactionRunSig::Pv3 {
                        checkpoint: Some(id),
                        ..
                    }),
                    Some(CompactionRunSig::Pv4 { .. }),
                ) => {
                    previews.is_some()
                        && plans.last().is_some_and(|(prev_id, _, _)| id == prev_id)
                        && history_rows
                            .last()
                            .is_some_and(|row| row["mode"] == "automatic")
                }
                (Some(curr @ CompactionRunSig::Pv3 { .. }), Some(prev)) => curr == prev,
                (Some(curr @ CompactionRunSig::Pv4 { .. }), Some(prev)) => {
                    l2_reused == Some(true) && curr == prev
                }
                _ => false,
            }
        };
        if fold_into_previous && let Some(prev_row) = history_rows.last_mut() {
            let next_count = prev_row["reused_steps"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(1);
            prev_row["reused_steps"] = json!(next_count);
            prev_row["latest_seq"] = json!(event.seq);
            prev_row["latest_created_at"] = json!(event.created_at);
        } else {
            let mut row = json!({
                "seq": event.seq,
                "created_at": event.created_at,
                "projection_version": version,
                "mode": row_mode,
                "trigger": trigger,
                "outcome": if l2_reused == Some(true) { "reused" } else { "applied" },
                "unit": row_unit,
                "before_bytes": before_input,
                "after_bytes": after_input,
                "saved_bytes": saved_input,
                "l1_transforms": l1_transforms,
                "l1_replaced_bytes": l1_replaced_bytes,
                "l2_covered_count": if version == Some(4) { summary["l2"]["covered"]["count"].as_u64() } else { None },
                "l2_reused": l2_reused,
                "l2_excerpted": event.payload["context_summary_excerpted"] == true,
                "l2_skip": l2_skip,
            });
            if let Some((added, reused)) = previews {
                row["l1_added"] = json!(added);
                row["l1_reused"] = json!(reused);
            }
            history_rows.push(row);
        }
        last_compaction_sig = sig;
        last_preview_count = previews.map(|(added, reused)| added.saturating_add(reused));
        plans.push((event.event_id, summary_asset, plan));
    }
    history_rows.sort_by(|a, b| {
        let sa = a["seq"]
            .as_str()
            .and_then(|s| s.parse::<u128>().ok())
            .unwrap_or(0);
        let sb = b["seq"]
            .as_str()
            .and_then(|s| s.parse::<u128>().ok())
            .unwrap_or(0);
        sb.cmp(&sa)
    });
    let history_total = history_rows.len();
    history_rows.truncate(MAX_COMPACTION_HISTORY);
    let last_plan = plans.last();
    let mut last_summary: Option<Value> = None;
    for event in history {
        if event.kind != "context.summary" || event.payload["status"] != "ok" {
            continue;
        }
        let mode = match event.payload["mode"].as_str() {
            Some("manual") => "manual",
            _ => "automatic",
        };
        let asset_sha = event.payload["summary_asset"]["sha256"]
            .as_str()
            .unwrap_or("");
        let main_id = event.payload["main_snapshot_event_id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok());
        let matches_plan = |(id, sha, _): &(Uuid, String, Value)| {
            main_id.map_or(sha == asset_sha, |main_id| *id == main_id)
        };
        let estimates = plans
            .iter()
            .rev()
            .find(|plan| matches_plan(plan))
            .map(|(_, _, plan)| plan);
        let mut projected = json!({
            "mode": mode,
            "covered_count": event.payload.get("covered_count").cloned().unwrap_or(Value::Null),
            "before_estimate_tokens": estimates
                .map(|plan| plan["before_estimate_tokens"].clone())
                .unwrap_or(Value::Null),
            "after_estimate_tokens": estimates
                .map(|plan| plan["after_estimate_tokens"].clone())
                .unwrap_or(Value::Null),
            "summary_asset": event.payload.get("summary_asset").cloned().unwrap_or(Value::Null),
            "usage": event.payload.get("usage").cloned().unwrap_or(Value::Null),
        });
        if let Some(reused) = event.payload["reused"].as_bool() {
            projected["reused"] = json!(reused);
        }
        last_summary = Some(projected);
    }
    json!({
        "mode": mode,
        "summary_requests": summary_requests,
        "last_summary": last_summary.unwrap_or(Value::Null),
        "plan": last_plan.map(|(_, _, plan)| plan.clone()).unwrap_or(Value::Null),
        "predicted_trigger": predicted_trigger,
        "history_total": history_total,
        "history": history_rows,
    })
}

pub(super) fn timestamp_ms(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|timestamp| timestamp.timestamp_millis())
}

/// Non-negative wall-clock elapsed time between two durable timestamps.
/// Missing, malformed or backwards timestamps stay unknown instead of becoming 0 ms.
pub(super) fn elapsed_ms(started_ms: i64, finished_timestamp: &str) -> Option<u64> {
    let duration = timestamp_ms(finished_timestamp)?.checked_sub(started_ms)?;
    (duration >= 0).then_some(duration as u64)
}

/// Whole-request wall time derived only from durable snapshot/response timestamps.
/// Missing, malformed or backwards timestamps stay unknown instead of becoming 0 ms.
pub(super) fn request_duration_ms(
    payload: &Value,
    request_timestamps: &HashMap<Uuid, i64>,
    response_timestamp: &str,
) -> Option<u64> {
    let snapshot = payload["snapshot_event_id"].as_str()?;
    let event_id = Uuid::parse_str(snapshot).ok()?;
    let started = *request_timestamps.get(&event_id)?;
    elapsed_ms(started, response_timestamp)
}

fn estimated_input_tokens(
    payload: &Value,
    request_sizes: &HashMap<Uuid, u64>,
    request_input_estimates: &HashMap<Uuid, u64>,
) -> Option<u64> {
    let snapshot = payload["snapshot_event_id"].as_str()?;
    let event_id = Uuid::parse_str(snapshot).ok()?;
    if let Some(&script_est) = request_input_estimates.get(&event_id) {
        return Some(script_est);
    }
    // Legacy v1 snapshot fallback: byte length divided by four.
    Some(request_sizes.get(&event_id)?.div_euclid(4))
}

#[derive(Default)]
struct Totals {
    last_main_prompt: Option<u64>,
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    cached_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    cache_hit_tokens: Option<u64>,
    cache_rate_tokens: Option<(u64, u64)>,
    /// At least one tracked numeric field was aggregated across all events.
    has_numbers: bool,
    /// The event currently being observed carried at least one numeric field.
    observed_this_event: bool,
}

impl Totals {
    fn begin_event(&mut self) {
        self.observed_this_event = false;
    }

    /// Observes one raw usage object. Only numeric `u64` fields participate;
    /// explicit `null`, strings, negative or fractional values are ignored and
    /// never throw. Details counters are `null` until at least one event
    /// reports them.
    fn observe(&mut self, usage: &Map<String, Value>, is_main: bool) {
        let prompt = usage.get("prompt_tokens").and_then(Value::as_u64);
        if let Some(value) = prompt {
            self.prompt_tokens = self.prompt_tokens.saturating_add(value);
            if is_main {
                self.last_main_prompt = Some(value);
            }
            self.record_number();
        }
        if let Some(value) = usage.get("completion_tokens").and_then(Value::as_u64) {
            self.completion_tokens = self.completion_tokens.saturating_add(value);
            self.record_number();
        }
        if let Some(value) = usage.get("total_tokens").and_then(Value::as_u64) {
            self.total_tokens = self.total_tokens.saturating_add(value);
            self.record_number();
        }
        // One cached counter per event: the OpenAI detail wins over the
        // DeepSeek-compatible alias so a response reporting both is not
        // double counted.
        let cached = usage
            .get("prompt_tokens_details")
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_u64)
            .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64));
        // Auxiliary calls have a separate prompt. Their usage still counts
        // toward totals, but only paired main counters measure chat cache hits.
        if is_main
            && let (Some(hit), Some(input)) = (cached, prompt)
            && input > 0
            && hit <= input
        {
            let (hits, inputs) = self.cache_rate_tokens.get_or_insert((0, 0));
            *hits = hits.saturating_add(hit);
            *inputs = inputs.saturating_add(input);
        }
        if let Some(value) = cached {
            self.cached_tokens = Some(self.cached_tokens.unwrap_or(0).saturating_add(value));
            self.record_number();
        }
        if let Some(value) = usage
            .get("completion_tokens_details")
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(Value::as_u64)
        {
            self.reasoning_tokens = Some(self.reasoning_tokens.unwrap_or(0).saturating_add(value));
            self.record_number();
        }
        if let Some(value) = usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64) {
            self.cache_hit_tokens = Some(self.cache_hit_tokens.unwrap_or(0).saturating_add(value));
            self.record_number();
        }
    }

    fn record_number(&mut self) {
        self.has_numbers = true;
        self.observed_this_event = true;
    }

    /// `null` when no event reported a usable numeric usage at all; a missing
    /// base counter stays `0` only inside a non-null totals object, and detail
    /// counters remain `null` unless at least one event supplied them.
    fn into_value(self) -> Value {
        if !self.has_numbers {
            return Value::Null;
        }
        json!({
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "total_tokens": self.total_tokens,
            "cached_tokens": self.cached_tokens,
            "reasoning_tokens": self.reasoning_tokens,
            "cache_hit_tokens": self.cache_hit_tokens,
            "cache_rate_tokens": self.cache_rate_tokens.map(|(cached, prompt)| json!({
                "cached_tokens": cached, "prompt_tokens": prompt,
            })),
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/runtime/usage.rs"]
mod tests;
