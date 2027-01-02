use super::*;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
};

fn sample(seconds: u32, used: f64) -> Value {
    json!({"limit_window_seconds":seconds, "used_percent":used, "reset_at":1_800_000_000})
}

#[test]
fn identifies_periods_by_duration_and_keeps_credits_separate() {
    let usage = json!({
        "rate_limit":{"primary_window":sample(604_800,24.25), "secondary_window":sample(18_000,100.0)},
        "credits":{"has_credits":true, "unlimited":false,"balance":"9.90"},
        "code_review_rate_limit":{"primary_window":sample(604_800,100.0)},
        "user_id":"private"
    });
    assert_eq!(
        project(&usage, &[]).unwrap(),
        json!({
            "windows":[
                {"period":"week","remaining_percent":75.75,"reset_at_ms":1_800_000_000_000i64},
                {"period":"five_hour","remaining_percent":0.0,"reset_at_ms":1_800_000_000_000i64}
            ],"credits":9.9
        })
    );
}

#[test]
fn rounded_percent_does_not_imply_a_blocked_account() {
    let rate =
        json!({"allowed":true, "limit_reached":false, "primary_window":sample(604_800,100.0)});
    let row = windows(&rate).next().unwrap();
    assert_eq!(row["remaining_percent"], 0.0);
    assert_eq!(row["approximate"], true);
    let rate = json!({"allowed":false, "limit_reached":true, "primary_window":sample(604_800,0.0)});
    assert_eq!(windows(&rate).next().unwrap()["remaining_percent"], 100.0);
}

#[test]
fn matches_only_explicit_meter_names_across_saved_models() {
    let usage = json!({
        "rate_limit":{"secondary_window":sample(604_800,10.0)},
        "additional_rate_limits":[
            {"limit_name":"gpt-reserve","normal_model_slug":"gpt-a","rate_limit":{"primary_window":sample(604_800,99.0)}},
            {"limit_name":"gpt-b","rate_limit":{"primary_window":sample(604_800,25.0)}},
            {"metered_feature":"gpt-a","rate_limit":{"secondary_window":sample(3600,40.0)}},
            {"limit_name":"gpt-a-mini","rate_limit":{"primary_window":sample(18_000,90.0)}}
        ]
    });
    let data = project(&usage, &[json!("gpt-a"), json!("gpt-b")]).unwrap();
    let rows = data["windows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows[0].get("models").is_none());
    assert_eq!(rows[1]["models"], json!(["gpt-b"]));
    assert_eq!(rows[1]["model_specific"], true);
    assert_eq!(rows[2]["models"], json!(["gpt-a"]));
    assert_eq!(rows[2]["period"], "other");
    assert_eq!(rows[2]["minutes"], 60);
}

#[test]
fn unknown_usage_is_not_exhaustion() {
    let mut usage = json!({
        "rate_limit":{"primary_window":{"limit_window_seconds":604_800}, "secondary_window":sample(18_000,-1.0)},
        "credits":{"balance":"NaN"}
    });
    assert_eq!(project(&usage, &[]), Err("quota_invalid_response"));
    usage["credits"] = json!({"unlimited":true,"balance":"0"});
    assert_eq!(
        project(&usage, &[]).unwrap(),
        json!({"credits_unlimited":true,"windows":[]})
    );
    usage["rate_limit"]["primary_window"]["used_percent"] = json!(0);
    assert_eq!(
        project(&usage, &[]).unwrap()["windows"],
        json!([{"period":"week","remaining_percent":100.0}])
    );
}

#[tokio::test]
async fn usage_get_is_account_scoped_and_preserves_http_retry_hints() {
    let app = Router::new().route(
        "/backend-api/wham/usage",
        get(|headers: HeaderMap| async move {
            assert_eq!(headers["chatgpt-account-id"], "sample-account");
            assert_eq!(headers["accept"], "application/json");
            match headers["authorization"].to_str().unwrap() {
                "Bearer available" => {
                    Json(json!({"rate_limit":{"primary_window":sample(604_800,10.0)}}))
                        .into_response()
                }
                "Bearer limited" => (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "137")],
                    "private",
                )
                    .into_response(),
                _ => (StatusCode::UNAUTHORIZED, "private").into_response(),
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!(
        "http://{}/backend-api/wham/usage",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = crate::http_client(&Value::Null, 1000).unwrap();
    let credentials = |key: &str| Credentials {
        access_token: key.into(),
        account_id: "sample-account".into(),
        lite_models: Default::default(),
    };
    let success = fetch(client.get(&url), &credentials("available"), &[])
        .await
        .unwrap();
    assert_eq!(success["windows"][0]["remaining_percent"], 90.0);
    for (key, status) in [("limited", 429), ("unauthorized", 401)] {
        let error = fetch(client.get(&url), &credentials(key), &[])
            .await
            .unwrap_err();
        assert_eq!(error.http_status, Some(status));
        let wire = json!(error);
        assert!(!wire.to_string().contains("private"));
        if status == 429 {
            assert_eq!(wire["retry_after_ms"], 137000);
        }
    }
}
