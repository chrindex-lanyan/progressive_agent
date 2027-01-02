//! Account limits are independent of inference, token usage and paid add-ons.
use super::{Client, Duration, INVALID, RequestBuilder, Value, api_key, json, network, plan};
use pa_plugin_protocol::inference_error::uncapped_retry_after;

const INVALID_RESPONSE: &str = "quota_invalid_response";
const MAX_BYTES: usize = 128 * 1024;

fn request(client: &Client, params: &Value) -> Result<(String, RequestBuilder), &'static str> {
    let id = plan(params["base_url"].as_str().ok_or(INVALID)?)?;
    let url = match id.as_str() {
        "minimax-m-plan" => "https://api.minimax.cn/backend/account/token_plan/remains_percent",
        "kimi-code" => "https://api.kimi.com/coding/v1/usages",
        _ => return Err(INVALID),
    };
    // Both quota endpoints use Bearer, including Kimi's non-Messages endpoint.
    let request = client
        .get(url)
        .bearer_auth(api_key(params)?)
        .header("accept", "application/json");
    Ok((id, request))
}

async fn read(request: RequestBuilder) -> Result<Value, Value> {
    let mut response = request.send().await.map_err(network)?;
    if !response.status().is_success() {
        let retry_after_ms = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(uncapped_retry_after)
            .and_then(|d| u64::try_from(d.as_millis()).ok());
        return Err(
            json!({"code":"quota_unavailable","http_status":response.status().as_u16(),"retry_after_ms":retry_after_ms}),
        );
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network)? {
        if body.len() + chunk.len() > MAX_BYTES {
            return Err(json!({"code":"response_too_large"}));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| json!({"code":INVALID_RESPONSE}))
}

pub(super) async fn query(
    client: &Client,
    params: &Value,
    timeout: Duration,
) -> Result<Value, Value> {
    let models = params["models"]
        .as_array()
        .filter(|items| !items.is_empty())
        .and_then(|items| items.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
        .ok_or_else(|| json!({"code":INVALID}))?;
    let (id, request) = request(client, params).map_err(|code| json!({"code":code}))?;
    let body = read(request.timeout(timeout)).await?;
    parse(&id, &models, &body).map_err(|code| json!({"code":code}))
}

fn parse(id: &str, models: &[&str], body: &Value) -> Result<Value, &'static str> {
    let windows = match id {
        "minimax-m-plan" => minimax(models, body)?,
        "kimi-code" => kimi(body),
        _ => return Err(INVALID),
    };
    if windows.is_empty() {
        return Err(INVALID_RESPONSE);
    }
    Ok(json!({"windows":windows}))
}

fn window(period: &str, used_percent: f64, reset: Option<i64>) -> Option<Value> {
    if !(0.0..=100.0).contains(&used_percent) {
        return None;
    }
    let mut row = json!({"period":period,"remaining_percent":100.0-used_percent});
    if let Some(ms) = reset.filter(|&ms| ms > 0) {
        row["reset_at_ms"] = json!(ms);
    }
    Some(row)
}

fn minimax(models: &[&str], body: &Value) -> Result<Vec<Value>, &'static str> {
    if let Some(status) = body.pointer("/base_resp/status_code")
        && *status != 0
    {
        return Err(match status.as_u64() {
            Some(1003 | 1016) => "quota_unauthorized",
            _ => "quota_unavailable",
        });
    }
    let pool = body["model_remains"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["model_name"] == "general"))
        .ok_or(INVALID_RESPONSE)?;
    // Only the weekly pool applies to M4 and DeepSeek Flash on M Plan.
    let short_models: Vec<_> = models
        .iter()
        .copied()
        .filter(|model| {
            !matches!(
                model.to_ascii_lowercase().as_str(),
                "minimax-m4"
                    | "minimax-m4-highspeed"
                    | "deepseek-flash"
                    | "deepseek-v4.1-flash"
                    | "deepseek-v4.1-flash-1214"
            )
        })
        .collect();
    let mut windows = Vec::new();
    for (period, status, used, end) in [
        (
            "week",
            "current_weekly_status",
            "current_weekly_used_percent",
            "weekly_end_time",
        ),
        (
            "five_hour",
            "current_interval_status",
            "current_interval_used_percent",
            "end_time",
        ),
    ] {
        let row = match pool[status].as_u64() {
            Some(3) => Some(json!({"period":period,"unlimited":true})),
            Some(2) => window(period, 100.0, pool[end].as_i64()),
            Some(1) | None => pool[used]
                .as_str()
                .and_then(|text| text.trim().strip_suffix('%')?.trim().parse().ok())
                .and_then(|used| window(period, used, pool[end].as_i64())),
            _ => None,
        };
        let Some(mut row) = row else { continue };
        if pool[status] == 1 && row["remaining_percent"].as_f64() == Some(0.0) {
            row["approximate"] = json!(true);
        }
        if period == "five_hour" {
            if short_models.is_empty() {
                continue;
            }
            if short_models.len() < models.len() {
                row["models"] = json!(short_models);
            }
        }
        windows.push(row);
    }
    Ok(windows)
}

fn kimi(body: &Value) -> Vec<Value> {
    [
        ("week", "limit_7d"),
        ("month", "limit_month_total"),
        ("code_month", "limit_month_code"),
        ("five_hour", "limit_5h"),
    ]
    .into_iter()
    .filter_map(|(period, key)| {
        let pool = &body["usages"][key];
        let value = &pool["used_ratio"];
        let ratio = value
            .as_f64()
            .or_else(|| value.as_str()?.trim().parse().ok())?;
        let reset = pool["reset_time"]
            .as_str()
            .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
            .map(|v| v.timestamp_millis());
        window(period, ratio * 100.0, reset)
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_saved_china_plans_use_their_own_quota_endpoint() {
        let client = Client::new();
        for plan in crate::tests::routes() {
            let params = json!({"base_url":plan["base_url"],"api_key":"fixture-key","models":["private-model"]});
            let expected = match plan["id"].as_str().unwrap() {
                "minimax-m-plan" => {
                    "https://api.minimax.cn/backend/account/token_plan/remains_percent"
                }
                "kimi-code" => "https://api.kimi.com/coding/v1/usages",
                _ => {
                    assert!(request(&client, &params).is_err());
                    continue;
                }
            };
            let (id, builder) = request(&client, &params).unwrap();
            let req = builder.build().unwrap();
            assert_eq!(id, plan["id"]);
            assert_eq!(req.url().as_str(), expected);
            assert_eq!(req.method(), reqwest::Method::GET);
            assert!(req.body().is_none());
            assert_eq!(req.headers()["authorization"], "Bearer fixture-key");
            assert!(!req.headers().contains_key("x-api-key"));
        }
        for base in [
            "https://api.kimi.ai/coding/v1",
            "https://api.minimax.cn/other",
        ] {
            assert!(request(&client, &json!({"base_url":base,"api_key":"fixture-key"})).is_err());
        }
    }

    #[test]
    fn minimax_weekly_pool_and_short_window_are_model_scoped() {
        let body = json!({
            "base_resp":{"status_code":0,"status_msg":"hidden"},
            "model_remains":[
                {"model_name":"other","current_weekly_status":2},
                {"model_name":"general","current_weekly_used_percent":"19%","current_weekly_status":1,
                 "weekly_end_time":1797274352477_u64, "current_interval_status":2,"end_time":1796731215319_u64}
            ]
        });
        let weekly = [
            "MiniMax-M4",
            "DeepSeek-Flash",
            "deepseek-v4.1-flash",
            "DeepSeek-V4.1-Flash-1214",
        ];
        let value = parse("minimax-m-plan", &weekly, &body).unwrap();
        assert_eq!(
            value,
            json!({"windows":[{"period":"week","remaining_percent":81.0,"reset_at_ms":1797274352477_u64}]})
        );
        let mixed = ["MiniMax-M4", "DeepSeek-Flash", "MiniMax-M3"];
        let value = parse("minimax-m-plan", &mixed, &body).unwrap();
        assert_eq!(
            value["windows"][1],
            json!({
                "period":"five_hour","remaining_percent":0.0,"reset_at_ms":1796731215319_u64,"models":["MiniMax-M3"]
            })
        );
    }

    #[test]
    fn minimax_distinguishes_unlimited_missing_and_denied() {
        let mut body = json!({"model_remains":[{
            "model_name":"general","current_weekly_status":3,"current_weekly_used_percent":"100%",
            "current_interval_used_percent":"8.5%","current_interval_status":1
        }]});
        let parse_plan = |v: &Value| parse("minimax-m-plan", &["MiniMax-M3"], v);
        assert_eq!(
            parse_plan(&body).unwrap(),
            json!({"windows":[
                {"period":"week","unlimited":true},
                {"period":"five_hour","remaining_percent":91.5}
            ]})
        );
        body["model_remains"][0]["current_interval_used_percent"] = json!("100%");
        assert_eq!(
            parse_plan(&body).unwrap()["windows"][1]["approximate"],
            true
        );
        for (status, code) in [
            (1016, "quota_unauthorized"),
            (1003, "quota_unauthorized"),
            (1000, "quota_unavailable"),
        ] {
            body["base_resp"] = json!({"status_code":status,"status_msg":"hidden"});
            assert_eq!(parse_plan(&body), Err(code));
        }
        let missing = json!({"model_remains":[{"model_name":"general",
            "current_interval_usage_count":0,"current_weekly_used_percent":"-1%"}]});
        assert_eq!(parse_plan(&missing), Err(INVALID_RESPONSE));
    }

    #[test]
    fn kimi_distinguishes_monthly_pools_and_preserves_only_reported_windows() {
        let body = json!({"usages":{
            "limit_month_total":{"used_ratio":0.25,"reset_time":"2027-01-01T08:00:00+08:00"},
            "limit_month_code":{"used_ratio":"0.125","reset_time":"2027-01-01T00:00:00.250Z"},
            "limit_5h":{"used_ratio":1}
        },"boosterWallet":{"balanceCents":100}});
        assert_eq!(
            parse("kimi-code", &["k3"], &body).unwrap(),
            json!({"windows":[
                {"period":"month","remaining_percent":75.0,"reset_at_ms":1798761600000_u64},
                {"period":"code_month","remaining_percent":87.5,"reset_at_ms":1798761600250_u64},
                {"period":"five_hour","remaining_percent":0.0}
            ]})
        );
        for (key, period) in [
            ("limit_5h", "five_hour"),
            ("limit_7d", "week"),
            ("limit_month_code", "code_month"),
        ] {
            let partial = json!({"usages":{key:{"used_ratio":"0","reset_time":"unknown"}}});
            assert_eq!(
                kimi(&partial),
                vec![json!({"period":period,"remaining_percent":100.0})]
            );
        }
        let unavailable = json!({"usages":{"limit_7d":{"used_ratio":-1},"limit_month_total":{"used_ratio":"NaN"},"limit_month_code":{}}});
        assert_eq!(parse("kimi-code", &[], &unavailable), Err(INVALID_RESPONSE));
    }

    #[tokio::test]
    async fn quota_http_reports_only_safe_errors_and_preserves_retry_after() {
        use axum::{Router, routing::get};
        let router = Router::new()
            .route(
                "/limited",
                get(|| async {
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        [("retry-after", "180")],
                        "private provider text",
                    )
                }),
            )
            .route("/bad", get(|| async { "private provider text" }))
            .route("/large", get(|| async { "x".repeat(MAX_BYTES + 1) }))
            .route(
                "/ok",
                get(|| async { axum::Json(json!({"usages":{"limit_5h":{"used_ratio":0.4}}})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = Client::builder().no_proxy().build().unwrap();
        let call = |path| read(client.get(format!("http://{addr}/{path}")));
        assert_eq!(
            call("limited").await,
            Err(json!({"code":"quota_unavailable","http_status":429,"retry_after_ms":180000}))
        );
        assert_eq!(call("bad").await, Err(json!({"code":INVALID_RESPONSE})));
        assert_eq!(
            call("large").await,
            Err(json!({"code":"response_too_large"}))
        );
        assert_eq!(
            kimi(&call("ok").await.unwrap()),
            vec![json!({"period":"five_hour","remaining_percent":60.0})]
        );
    }
}
