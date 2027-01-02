//! One PA v2 process per request. The shipped catalog, not the workspace,
//! decides which subscription endpoints may receive the key.
mod messages;
mod quota;
mod stream;
#[cfg(test)]
mod tests;

use pa_plugin_protocol::inference_error::{InferenceErrorBody, error_body_timeout, retry_after};
use pa_plugin_protocol::provider::v2::{self, Event, InferenceRequest};
use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::time::Duration;

const INVALID: &str = "invalid_subscription_request";
const CATALOG: &str = include_str!("../plugin.json");

fn plan(url: &str) -> Result<String, &'static str> {
    let catalog: Value = serde_json::from_str(CATALOG).map_err(|_| INVALID)?;
    catalog["provides"]["providers"][0]["plans"]
        .as_array()
        .ok_or(INVALID)?
        .iter()
        .find(|p| p["base_url"] == url)
        .and_then(|p| p["id"].as_str())
        .map(str::to_owned)
        .ok_or(INVALID)
}

fn api_key(params: &Value) -> Result<&str, &'static str> {
    params["api_key"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(INVALID)
}

fn request(
    client: &Client,
    params: &Value,
    input: &InferenceRequest,
) -> Result<RequestBuilder, &'static str> {
    let url = params["base_url"].as_str().ok_or(INVALID)?;
    let key = api_key(params)?;
    let id = plan(url)?;
    let mut builder = client
        .post(format!("{url}/messages"))
        .header("anthropic-version", "2023-06-01")
        .header("accept", "text/event-stream");
    builder = match id.as_str() {
        "minimax-m-plan" => builder
            .bearer_auth(key)
            .header("anthropic-beta", "interleaved-thinking-2025-05-14"),
        "kimi-code" => builder.header("x-api-key", key).query(&[("beta", "true")]),
        "qianwen-token-plan" => builder.bearer_auth(key),
        "opencode-go" => builder.bearer_auth(key).header(
            "x-opencode-session",
            params["session_id"].as_str().ok_or(INVALID)?,
        ),
        _ => return Err(INVALID),
    };
    Ok(builder.json(&messages::payload(&id, input)?))
}

fn network(error: reqwest::Error) -> Value {
    json!({"code":if error.is_timeout() {"timeout"} else {"transport"}})
}

async fn send(
    builder: RequestBuilder,
    idle: Duration,
    emit: impl FnMut(Event),
) -> Result<(), Value> {
    let mut response = builder.send().await.map_err(network)?;
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let delay = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(retry_after);
        let mut data = json!({"http_status":status,"retry_after_ms":delay.map(|d|d.as_millis())});
        if let Some(mut body) = InferenceErrorBody::new(status, response.content_length()) {
            let read = async {
                while let Some(bytes) = response.chunk().await.ok()? {
                    if !body.push(&bytes) {
                        return None;
                    }
                }
                body.finish()
            };
            if let Ok(Some(code)) = tokio::time::timeout(error_body_timeout(idle), read).await {
                data["inference_code"] = json!(code);
            }
        }
        return Err(data);
    }
    stream::read(response, emit)
        .await
        .map_err(|code| json!({"code":code}))
}

async fn dispatch(
    method: &str,
    mut params: Value,
    emit: impl FnMut(Event),
) -> Result<Value, Value> {
    let invalid = || json!({"code":INVALID});
    let timeout = |key: &str| Duration::from_millis(params[key].as_u64().unwrap_or(30000));
    let mut builder = Client::builder().no_proxy();
    if !params["proxy"].is_null() {
        let url = params["proxy"].as_str().ok_or_else(invalid)?;
        builder = builder.proxy(reqwest::Proxy::all(url).map_err(|_| invalid())?);
    }
    let client = builder
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(timeout("connect_timeout_ms"))
        .user_agent(concat!("PA-Harness/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(network)?;
    let idle = timeout("idle_timeout_ms");
    if method == "provider.quota" {
        return quota::query(&client, &params, idle).await;
    }
    let input = serde_json::from_value(params["request"].take()).map_err(|_| invalid())?;
    let builder = request(&client, &params, &input).map_err(|_| invalid())?;
    send(builder, idle, emit).await?;
    Ok(json!({"stream_end":true}))
}

fn write(frame: Value) {
    let mut out = io::stdout().lock();
    if writeln!(out, "{frame}").and_then(|_| out.flush()).is_err() {
        std::process::exit(1);
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let Ok(mut frame) = serde_json::from_str::<Value>(&line) else {
            return;
        };
        let id = frame["id"].take();
        match frame["method"].take().as_str() {
            Some("initialize") => write(json!({"jsonrpc":"2.0","id":id,"result":{
                "protocol_version":1,"provider_version":v2::VERSION,"name":"coding-plans",
                "capabilities":["provider.infer","provider.session_id","provider.quota"]
            }})),
            Some(method @ ("provider.infer" | "provider.quota")) => {
                let emit = |event| {
                    write(
                        json!({"jsonrpc":"2.0","method":"provider.event","params":{"request_id":id,"event":event}}),
                    )
                };
                match dispatch(method, frame["params"].take(), emit).await {
                    Ok(result) => write(json!({"jsonrpc":"2.0","id":id,"result":result})),
                    Err(data) => write(
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"subscription request failed","data":data}}),
                    ),
                }
                return;
            }
            _ => return,
        }
    }
}
