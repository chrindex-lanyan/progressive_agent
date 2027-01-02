//! A PA oneshot provider. Only this process reads or rotates OAuth tokens.
mod auth;
mod infer;
mod quota;

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use pa_plugin_protocol::provider::v2::{self, Event};
use reqwest::Client;
use serde_json::{Value, json};

use infer::Failure;

const INVALID: &str = "oauth_invalid_request";
const EXPIRED: &str = "oauth_session_expired";
const CODEX_BASE: &str = "https://chatgpt.com/backend-api/codex";

fn send(frame: Value) {
    let mut out = io::stdout().lock();
    if writeln!(out, "{frame}").and_then(|_| out.flush()).is_err() {
        std::process::exit(1);
    }
}

fn event(id: &Value, event: Event) {
    send(
        json!({"jsonrpc":"2.0","method":"provider.event","params":{"request_id":id,"event":event}}),
    );
}

async fn run(
    dir: &Path,
    client: &Client,
    auth_client: &Client,
    method: &str,
    mut params: Value,
    id: &Value,
) -> Result<Value, Failure> {
    let request = match method {
        "provider.auth" if params["action"] != "models" => {
            return auth::action(dir, auth_client, &params).await;
        }
        "provider.auth" => None,
        "provider.quota" if params["base_url"] == CODEX_BASE => {
            let models = params["models"].as_array().ok_or(INVALID)?;
            let account = params["account_ref"].as_str().ok_or(INVALID)?;
            let credentials = auth::credentials(dir, auth_client, account).await?;
            // A refusal from the usage endpoint says nothing about access to inference.
            return quota::fetch(client.get(quota::USAGE), &credentials, models).await;
        }
        "provider.infer"
            if params["base_url"] == CODEX_BASE
                && params.get("api_key").is_none()
                && params["headers"].as_object().is_none_or(|h| h.is_empty()) =>
        {
            Some(
                serde_json::from_value::<v2::InferenceRequest>(params["request"].take())
                    .map_err(|_| INVALID)?,
            )
        }
        _ => return Err(INVALID.into()),
    };
    let account = params["account_ref"].as_str().ok_or(INVALID)?;
    let idle = Duration::from_millis(params["idle_timeout_ms"].as_u64().unwrap_or(30_000));
    let mut credentials = auth::credentials(dir, auth_client, account).await?;
    // Only a rejected HTTP request before the stream starts is safe to repeat.
    for attempt in 0..=1 {
        let result = match &request {
            Some(request) => infer::infer(client, &credentials, request, idle, |e| event(id, e))
                .await
                .map(|_| json!({"stream_end":true})),
            None => match infer::models(client, &credentials).await {
                Ok((view, lite_models)) => {
                    auth::save_lite_models(dir, account, lite_models).await?;
                    Ok(view)
                }
                Err(err) => Err(err),
            },
        };
        if !matches!(&result, Err(e) if e.http_status == Some(401)) {
            return result;
        }
        if attempt == 0 {
            credentials = auth::refresh_after_unauthorized(
                dir,
                auth_client,
                account,
                &credentials.access_token,
            )
            .await?;
        } else if !auth::expire_rejected(dir, account, &credentials.access_token).await? {
            // A newer login superseded this request. Its 401 only applies to this request.
            return result;
        }
    }
    Err(EXPIRED.into())
}

fn http_client(proxy: &Value, timeout_ms: u64) -> Result<Client, Failure> {
    let mut builder = Client::builder().no_proxy();
    if !proxy.is_null() {
        let url = proxy.as_str().ok_or(INVALID)?;
        builder = builder.proxy(reqwest::Proxy::all(url).map_err(|_| INVALID)?);
    }
    builder
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_millis(timeout_ms))
        .user_agent(concat!("PA-Harness/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| "oauth_network".into())
}

async fn dispatch(method: &str, params: Value, id: &Value) -> Result<Value, Failure> {
    let dir = std::env::var_os("PA_PROVIDER_DATA_DIR")
        .map(PathBuf::from)
        .ok_or("oauth_storage")?;
    let timeout = params["connect_timeout_ms"].as_u64().unwrap_or(10000);
    let client = http_client(&params["proxy"], timeout)?;
    let auth_client = match params.get("auth_proxy") {
        Some(proxy) => http_client(proxy, timeout)?,
        None => client.clone(),
    };
    run(&dir, &client, &auth_client, method, params, id).await
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let Ok(mut frame) = serde_json::from_str::<Value>(&line) else {
            return;
        };
        let id = frame["id"].take();
        let params = frame["params"].take();
        let Some(method) = frame["method"].as_str() else {
            return;
        };
        if method == "initialize" {
            send(json!({"jsonrpc":"2.0","id":id,"result":{
                "protocol_version":1,"provider_version":v2::VERSION,"name":"openai-oauth",
                "capabilities":["provider.infer","provider.auth","provider.quota"]
            }}));
            continue;
        }
        match dispatch(method, params, &id).await {
            Ok(result) => send(json!({"jsonrpc":"2.0","id":id,"result":result})),
            Err(error) if error.code == EXPIRED && method == "provider.infer" => {
                event(&id, Event::SessionExpired);
                send(json!({"jsonrpc":"2.0","id":id,"result":{"stream_end":true}}));
            }
            Err(error) => {
                send(
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":error.code,"data":error}}),
                );
            }
        }
        break;
    }
}
