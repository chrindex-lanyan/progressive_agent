//! Read the ChatGPT account's Codex windows independently of inference.
#[cfg(test)]
mod tests;

use crate::{
    auth::Credentials,
    infer::{Failure, get_json},
};
use pa_plugin_protocol::inference_error::uncapped_retry_after;
use reqwest::RequestBuilder;
use serde_json::{Value, json};

pub const USAGE: &str = "https://chatgpt.com/backend-api/wham/usage";

pub async fn fetch(
    request: RequestBuilder,
    credentials: &Credentials,
    models: &[Value],
) -> Result<Value, Failure> {
    let body = get_json(request, credentials, 256 * 1024, uncapped_retry_after).await?;
    project(&body, models).map_err(Into::into)
}

fn window(raw: &Value) -> Option<Value> {
    let seconds = raw["limit_window_seconds"].as_u64().filter(|s| *s > 0)?;
    let used = raw["used_percent"]
        .as_f64()
        .filter(|v| (0.0..=100.0).contains(v))?;
    let mut row = match seconds {
        604_800 => json!({"period":"week"}),
        18_000 => json!({"period":"five_hour"}),
        _ => json!({"period":"other","minutes":seconds.div_ceil(60)}),
    };
    row["remaining_percent"] = json!(100.0 - used);
    if let Some(at) = raw["reset_at"]
        .as_i64()
        .filter(|t| *t > 0)
        .and_then(|t| t.checked_mul(1000))
    {
        row["reset_at_ms"] = json!(at);
    }
    Some(row)
}

fn windows(rate: &Value) -> impl Iterator<Item = Value> {
    ["primary_window", "secondary_window"]
        .into_iter()
        .filter_map(|key| window(&rate[key]))
        .map(|mut row| {
            // The displayed percentage can round to 100 while the pool is still usable.
            if (rate["allowed"] == true || rate["limit_reached"] == false)
                && row["remaining_percent"].as_f64() == Some(0.0)
            {
                row["approximate"] = json!(true);
            }
            row
        })
}

fn project(body: &Value, models: &[Value]) -> Result<Value, &'static str> {
    let mut rows: Vec<_> = windows(&body["rate_limit"]).collect();
    for extra in body["additional_rate_limits"]
        .as_array()
        .into_iter()
        .flatten()
    {
        // A reserve pool may borrow another model's normal_model_slug for
        // presentation. Only an exact meter or limit name identifies a match.
        let applicable: Vec<_> = models
            .iter()
            .filter_map(Value::as_str)
            .filter(|&model| extra["limit_name"] == model || extra["metered_feature"] == model)
            .collect();
        if !applicable.is_empty() {
            for mut row in windows(&extra["rate_limit"]) {
                row["models"] = json!(applicable);
                row["model_specific"] = json!(true);
                rows.push(row);
            }
        }
    }
    let mut result = serde_json::Map::new();
    let credits = &body["credits"];
    if credits["unlimited"] == true {
        result.insert("credits_unlimited".into(), json!(true));
    } else if credits["has_credits"] != false {
        let balance = &credits["balance"];
        if let Some(amount) = balance
            .as_f64()
            .or_else(|| balance.as_str()?.parse().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
        {
            result.insert("credits".into(), json!(amount));
        }
    }
    if rows.is_empty() && result.is_empty() {
        return Err("quota_invalid_response");
    }
    result.insert("windows".into(), Value::Array(rows));
    Ok(Value::Object(result))
}
