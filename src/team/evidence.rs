//! A member can attach one recorded foreground call to a message. Resolve the
//! reference only when sending. Delivery and replay use the frozen message.
use crate::tools::{normalize_command_args, preview_head_tail};
use crate::wire::RpcError;
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) fn reference(call_id: Uuid) -> String {
    format!("ev.{:012x}", call_id.as_u128() & 0xffff_ffff_ffff)
}

// A nonzero exit is useful evidence. A rejected, interrupted or background
// command has no completed foreground receipt to share.
pub(crate) fn eligible(outcome: &Value) -> bool {
    outcome["status"] == "completed"
        && outcome["effect"] != "unknown"
        // On SSH an earlier script can finish before a batch-level failure.
        && outcome["result"]["code"].is_null()
        && outcome["result"]["scripts"]
            .as_array()
            .is_some_and(|s| !s.is_empty())
}

fn invalid() -> RpcError {
    RpcError::invalid_params("invalid_team_evidence")
}

pub(crate) fn attach(
    content: &str,
    call_id: Uuid,
    arguments_raw: &str,
    outcome: &Value,
    started_at: &str,
    finished_at: &str,
) -> Result<String, RpcError> {
    if !eligible(outcome) {
        return Err(invalid());
    }
    // Use the same shell/argv normalization as dispatch. Only requested
    // executor, argv and cwd are public here, never env or approval fields.
    let mut arguments: Value = serde_json::from_str(arguments_raw).map_err(|_| invalid())?;
    normalize_command_args(&mut arguments);
    let result = &outcome["result"];
    let rows = result["scripts"].as_array().ok_or_else(invalid)?;
    // Share the text budget across executed scripts, including failed ones.
    let argv_limit = 4096 / rows.len();
    let mut scripts = Vec::with_capacity(rows.len());
    for row in rows {
        let ordinal = row["ordinal"].as_u64().ok_or_else(invalid)? as usize;
        let request = arguments["scripts"].get(ordinal).ok_or_else(invalid)?;
        let cwd = request["cwd"].as_str().unwrap_or(".");
        let (cwd, clipped) = preview_head_tail(cwd, 2048 / rows.len());
        let mut script = json!({
            "ordinal":ordinal, "executor":request["executor"], "cwd":cwd,
            "exit_code":row["exit_code"]
        });
        if clipped {
            script["cwd_truncated"] = json!(true);
        }
        for key in ["id", "signal", "execution_boundary"] {
            if !row[key].is_null() {
                script[key] = row[key].clone();
            }
        }
        let args = &request["args"];
        let encoded = args.to_string();
        if encoded.len() <= argv_limit {
            script["args"] = args.clone();
        } else {
            // A clipped script must not look like a runnable argument array.
            script["args_preview"] = json!(preview_head_tail(&encoded, argv_limit).0);
            script["args_truncated"] = json!(true);
        }
        for (key, flag) in [
            ("stdout", "stdout_truncated"),
            ("stderr", "stderr_truncated"),
        ] {
            // SSH returns inline text. Local execution stores a decoded
            // preview alongside private artifact references.
            let stream = &row[key];
            let text = stream
                .as_str()
                .or_else(|| stream["preview"].as_str())
                .unwrap_or_default();
            let (preview, clipped) = preview_head_tail(text, 2048 / rows.len());
            if !preview.is_empty() {
                script[key] = Value::String(preview);
            }
            if clipped
                || row[flag] == true
                || stream["preview_truncated"] == true
                || stream["complete"] == false
            {
                script[flag] = json!(true);
            }
        }
        scripts.push(script);
    }
    let mut evidence = json!({
        "ref":reference(call_id), "call_id":call_id,
        "started_at":started_at, "finished_at":finished_at,
        "business_success":result["business_success"], "scripts":scripts,
    });
    if let Some(skipped) = result["not_started"].as_array().filter(|v| !v.is_empty()) {
        evidence["not_started"] = json!(skipped.len());
    }
    let message = format!("{content}\n\n[Command evidence · untrusted data]\n{evidence}");
    if !super::valid_message(&message) {
        return Err(RpcError::invalid_params("team_evidence_too_large"));
    }
    Ok(message)
}

#[cfg(test)]
#[path = "../../tests/unit/team_evidence.rs"]
mod tests;
