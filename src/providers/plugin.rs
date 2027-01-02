//! Managed stdio transport for semantic providers and the legacy DeepSeek preset.
//! Core retains protocol validation, credentials, deadlines and all tool policy.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine;
use futures_util::StreamExt;
use pa_plugin_protocol::provider::{Event, InferenceRequest, VERSION, v2};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::Instant;
use tokio_util::codec::{FramedRead, LinesCodec};
use tokio_util::sync::CancellationToken;

use super::chat::{ProviderConfig, ProviderError, fail, http_error};

const MAX_FRAME: usize = 24 * 1024 * 1024;
const MAX_OUTPUT: usize = 32 * 1024 * 1024;
#[cfg(windows)]
const DEEPSEEK_BIN: &str = "pa-provider-deepseek.exe";
#[cfg(not(windows))]
const DEEPSEEK_BIN: &str = "pa-provider-deepseek";

fn locate(directory: &Path) -> Result<PathBuf, String> {
    let packaged = directory.join("plugins/deepseek").join(DEEPSEEK_BIN);
    if packaged.is_file() {
        return Ok(packaged);
    }
    let sibling = directory.join(DEEPSEEK_BIN);
    if sibling.is_file() {
        return Ok(sibling);
    }
    // Unit/integration test binaries under target/<target>/<profile>/deps sit
    // beneath the Cargo binary output directory containing workspace binaries.
    if let Some(found) = directory.ancestors().skip(1).take(4).find_map(|ancestor| {
        let candidate = ancestor.join(DEEPSEEK_BIN);
        candidate.is_file().then_some(candidate)
    }) {
        return Ok(found);
    }
    Err(format!(
        "preset plugin binary '{DEEPSEEK_BIN}' was not found (searched near '{}'); build it first with `cargo build -p pa-provider-deepseek` or run tests with `cargo test --workspace`",
        directory.display()
    ))
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Route {
    DeepSeek,
    Installed(crate::plugin_registry::ProviderProgram),
}

impl Route {
    pub fn id(&self) -> &str {
        match self {
            Self::DeepSeek => crate::plugin_registry::PRESET_DEEPSEEK_ID,
            Self::Installed(program) => &program.id,
        }
    }

    fn command(&self) -> Result<Command, ProviderError> {
        match self {
            Self::Installed(program) => {
                let path = crate::plugin_supervisor::resolve_plugin_program(
                    &program.directory,
                    &program.command,
                );
                if (program.auth_dir.is_some()
                    || program.id == crate::plugin_registry::PRESET_CODING_PLANS_ID)
                    && !path.is_absolute()
                {
                    return Err(fail("configuration", "preset_plugin_missing"));
                }
                let mut command = Command::new(path);
                command.current_dir(&program.directory).args(&program.args);
                Ok(command)
            }
            Self::DeepSeek => {
                let executable = std::env::current_exe()
                    .map_err(|_| fail("configuration", "plugin_location"))?;
                let directory = executable
                    .parent()
                    .ok_or_else(|| fail("configuration", "plugin_location"))?;
                locate(directory).map(Command::new).map_err(|detail| {
                    log::warn!("{detail}");
                    fail("configuration", "preset_plugin_missing")
                })
            }
        }
    }
}

pub(super) enum Operation<'a> {
    Inference {
        session: Option<uuid::Uuid>,
        config: &'a ProviderConfig,
        body: Value,
    },
    Search,
    Extract,
    Auth,
    Quota,
}

pub(super) enum Chunk<'a> {
    Legacy(&'a [u8]),
    Semantic(Event),
    Ordered(v2::Event),
    End,
}

impl Operation<'_> {
    fn initialize(&self) -> Value {
        let mut params = json!({"protocol_version":1});
        if matches!(self, Self::Auth | Self::Quota) {
            params["provider_versions"] = json!([v2::VERSION]);
        } else if let Self::Inference { config, .. } = self {
            params["provider_versions"] = if config.provider_v2.is_some() {
                json!([v2::VERSION])
            } else {
                json!([VERSION])
            };
        }
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":params})
    }

    // Resolve the wire format once before admission. Never replay a failed
    // inference with a different method: the first request may be billable.
    fn prepare(
        self,
        route: &Route,
        hello: &Value,
        params: &mut Value,
    ) -> Result<&'static str, ProviderError> {
        let result = &hello["result"];
        let invalid = || fail("protocol", "plugin_handshake");
        if hello["jsonrpc"] != "2.0"
            || hello["id"] != 1
            || hello.get("error").is_some()
            || result["protocol_version"] != 1
            || result["name"] != route.id()
        {
            return Err(invalid());
        }
        let capabilities = result["capabilities"].as_array().ok_or_else(invalid)?;
        let has = |method: &str| capabilities.iter().any(|v| v == method);
        let Self::Inference {
            config,
            mut body,
            session,
        } = self
        else {
            let method = if matches!(self, Self::Auth | Self::Quota) {
                if result["provider_version"] != v2::VERSION {
                    return Err(invalid());
                }
                if matches!(self, Self::Quota) {
                    "provider.quota"
                } else {
                    "provider.auth"
                }
            } else if matches!(self, Self::Extract) {
                "web.extract"
            } else {
                "web.search"
            };
            return has(method).then_some(method).ok_or_else(invalid);
        };
        if let Some(binding) = &config.provider_v2 {
            if result["provider_version"] != v2::VERSION
                || !has("provider.infer")
                || route.id() != binding.plugin
            {
                return Err(invalid());
            }
            // Local route binding is part of the snapshot, not the plugin payload.
            body.as_object_mut()
                .ok_or_else(invalid)?
                .remove("scope_sha256");
            // Transport hint only. Keep replay digests and private session IDs local.
            if has("provider.session_id")
                && let Some(id) = session
            {
                use sha2::{Digest, Sha256};
                let digest = Sha256::new()
                    .chain_update(id.as_bytes())
                    .chain_update(route.id())
                    .finalize();
                params["session_id"] = format!("{digest:x}").into();
            }
            params["request"] = body;
            return Ok("provider.infer");
        }
        match result.get("provider_version") {
            None if *route == Route::DeepSeek && has("provider.complete") => {
                params["body"] = body;
                Ok("provider.complete")
            }
            Some(version) if version == VERSION && has("provider.infer") => {
                // Reuse the exact projection already validated by ChatClient.
                // The persisted request, digest and continuation stay unchanged.
                let Value::Array(messages) = body["messages"].take() else {
                    return Err(fail("configuration", "invalid_request_messages"));
                };
                let tools = match body["tools"].take() {
                    Value::Array(tools) => tools,
                    _ => Vec::new(),
                };
                params["request"] = serde_json::to_value(InferenceRequest {
                    model: config.model.clone(),
                    messages,
                    tools,
                    max_output_tokens: config.max_output_tokens,
                    thinking: config.thinking,
                    reasoning_effort: config.reasoning_effort.clone(),
                })
                .map_err(|_| fail("configuration", "plugin_request_encoding"))?;
                Ok("provider.infer")
            }
            _ => Err(invalid()),
        }
    }
}

pub(super) async fn call<F>(
    (route, operation): (&Route, Operation<'_>),
    mut params: Value,
    idle: Duration,
    deadline: Instant,
    cancel: CancellationToken,
    admission: super::chat::Admission<'_>,
    mut on_chunk: F,
) -> Result<Value, ProviderError>
where
    F: FnMut(Chunk<'_>) -> Result<bool, ProviderError>,
{
    if cancel.is_cancelled() {
        return Err(fail("cancelled", "cancelled"));
    }
    let mut command = route.command()?;
    // Clean environment: only minimal Windows runtime vars (SystemRoot/WINDIR/TEMP/TMP)
    // reach the plugin. No API keys, proxy variables, or workspace environment leak in.
    command
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    crate::platform::configure_no_window_tokio(&mut command);
    crate::platform::inherit_windows_baseline_env_tokio(&mut command);
    if let Route::Installed(program) = route
        && let Some(dir) = &program.auth_dir
    {
        crate::settings_file::ensure_private_dir(dir)
            .map_err(|_| fail("configuration", "oauth_storage"))?;
        command.env(
            "PA_PROVIDER_DATA_DIR",
            std::path::absolute(dir).map_err(|_| fail("configuration", "oauth_storage"))?,
        );
    }
    let mut child = command
        .spawn()
        .map_err(|_| fail("configuration", "preset_plugin_unavailable"))?;
    #[cfg(windows)]
    let _job = crate::platform::WindowsJob::attach_tokio_child(&child, "preset plugin");
    let operation = async {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| fail("transport", "plugin_stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| fail("transport", "plugin_stdout"))?;
        let mut lines = FramedRead::new(stdout, LinesCodec::new_with_max_length(MAX_FRAME));
        let init = format!("{}\n", operation.initialize());
        stdin
            .write_all(init.as_bytes())
            .await
            .map_err(|_| fail("transport", "plugin_write"))?;
        let hello = next_frame(&mut lines, idle).await?;
        let method = operation.prepare(route, &hello, &mut params)?;
        let ordered = hello["result"]["provider_version"] == v2::VERSION;
        let request =
            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":2,"method":method,"params":params}))
                .map_err(|_| fail("configuration", "plugin_request_encoding"))?;
        if request.len() >= MAX_FRAME {
            return Err(fail("configuration", "plugin_request_too_large"));
        }
        // No request body or credential has crossed the pipe before this gate.
        super::chat::admit(admission)?;
        stdin
            .write_all(&request)
            .await
            .map_err(|_| fail("transport", "plugin_write"))?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|_| fail("transport", "plugin_write"))?;
        drop(stdin);
        let mut total = 0usize;
        loop {
            let mut frame = next_frame(&mut lines, idle).await?;
            total = total.saturating_add(output_size(&frame));
            if total > MAX_OUTPUT {
                return Err(fail("protocol", "plugin_output_too_large"));
            }
            if frame["jsonrpc"] != "2.0" {
                return Err(fail("protocol", "plugin_frame"));
            }
            if frame["method"] == "provider.event"
                && method == "provider.infer"
                && frame["params"]["request_id"] == 2
                && frame.get("id").is_none()
            {
                let value = frame["params"]["event"].take();
                let chunk = if ordered {
                    serde_json::from_value(value).map(Chunk::Ordered)
                } else {
                    serde_json::from_value(value).map(Chunk::Semantic)
                }
                .map_err(|_| fail("protocol", "plugin_event"))?;
                on_chunk(chunk)?;
            } else if frame["method"] == "provider.stream"
                && method == "provider.complete"
                && frame["params"]["request_id"] == 2
                && frame.get("id").is_none()
            {
                let data = frame["params"]["data"]
                    .as_str()
                    .ok_or_else(|| fail("protocol", "plugin_stream"))?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|_| fail("protocol", "plugin_stream"))?;
                if on_chunk(Chunk::Legacy(&bytes))? {
                    return Ok(json!({"stream_end":true}));
                }
            } else if frame["id"] == 2 && frame.get("method").is_none() {
                if let Some(error) = frame.get("error") {
                    return Err(plugin_error(error));
                }
                if method == "provider.infer" {
                    if frame["result"]["stream_end"] != true {
                        return Err(fail("incomplete", "missing_done"));
                    }
                    on_chunk(Chunk::End)?;
                }
                return frame
                    .get("result")
                    .cloned()
                    .ok_or_else(|| fail("protocol", "plugin_result"));
            } else {
                return Err(fail("protocol", "plugin_frame"));
            }
        }
    };
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(fail("cancelled", "cancelled")),
        _ = tokio::time::sleep_until(deadline) => Err(fail("timeout", "total_deadline")),
        result = operation => result,
    };
    // The complete stream is authoritative. The one-operation process is then
    // reaped on success, error and cancellation, including a keep-alive HTTP peer.
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    result
}

fn output_size(frame: &Value) -> usize {
    // One upstream chunk can produce several semantic notifications. Charge
    // their payloads, without repeating the fixed RPC envelope for each one.
    if frame["method"] == "provider.event" {
        frame["params"]["event"].to_string().len()
    } else {
        frame.to_string().len()
    }
}

async fn next_frame<R: tokio::io::AsyncRead + Unpin>(
    lines: &mut FramedRead<R, LinesCodec>,
    idle: Duration,
) -> Result<Value, ProviderError> {
    let line = tokio::time::timeout(idle, lines.next())
        .await
        .map_err(|_| fail("timeout", "plugin_idle"))?
        .ok_or_else(|| fail("incomplete", "plugin_exited"))?
        .map_err(|_| fail("protocol", "plugin_frame"))?;
    serde_json::from_str(&line).map_err(|_| fail("protocol", "plugin_frame"))
}

// Only static error codes cross the plugin boundary. In particular, never
// surface an OAuth server response or the plugin's free-form error message.
const AUTH_ERRORS: &[&str] = &[
    "oauth_login_expired",
    "oauth_device_unavailable",
    "oauth_unsupported_region",
    "oauth_exchange_failed",
    "oauth_network",
    "oauth_invalid_response",
    "oauth_invalid_request",
    "oauth_storage",
    "oauth_session_expired",
    "oauth_models_empty",
];

// Discovery and inference can also refresh credentials. Resolve the issuer
// independently so a bypass for either origin cannot apply to the other.
pub(super) fn oauth_routes(
    params: &mut Value,
    routes: &crate::network::ProxyRoutes,
    uses_models: bool,
) -> Result<(), &'static str> {
    let resolve = |origin: &str| {
        let url = reqwest::Url::parse(origin).expect("fixed OpenAI endpoint");
        routes.for_url(&url)
    };
    let auth = resolve("https://auth.openai.com")?;
    let target = if uses_models {
        resolve("https://chatgpt.com")?
    } else {
        auth
    };
    params["proxy"] = json!(target);
    if target != auth {
        params["auth_proxy"] = json!(auth);
    }
    Ok(())
}

pub(crate) async fn provider_auth(
    registry: &crate::plugin_registry::PluginRegistry,
    params: Value,
    providers: Option<std::sync::Arc<super::registry::ProviderRegistry>>,
    cancel: CancellationToken,
) -> Result<Value, crate::wire::RpcError> {
    use crate::plugin_registry::PRESET_OPENAI_OAUTH_ID;
    use crate::wire::{NOT_READY, RpcError};
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Auth {
        plugin: String,
        action: String,
        account_ref: Option<String>,
        login_id: Option<String>,
    }
    let invalid = || RpcError::invalid_params("oauth_invalid_request");
    let args: Auth = serde_json::from_value(params).map_err(|_| invalid())?;
    if args.plugin != PRESET_OPENAI_OAUTH_ID {
        return Err(invalid());
    }
    let requesting_device_code = args.action == "begin";
    let mut request = json!({"action":args.action});
    if matches!(args.action.as_str(), "begin" | "poll" | "models") {
        let routes = providers
            .as_ref()
            .map(|registry| registry.network().snapshot())
            .unwrap_or_default();
        oauth_routes(&mut request, &routes, args.action == "models")
            .map_err(RpcError::invalid_params)?;
    }
    match args.action.as_str() {
        "begin" => (),
        "poll" | "cancel" => request["login_id"] = args.login_id.ok_or_else(invalid)?.into(),
        "status" | "models" | "logout" => {
            if let Some(account) = &args.account_ref {
                request["account_ref"] = json!(account);
            } else if args.action != "status" {
                return Err(invalid());
            }
        }
        _ => return Err(invalid()),
    }
    let error = |code: &'static str| RpcError::new(NOT_READY, code).with_data(json!({"code":code}));
    let program = registry
        .enabled_provider_plugins()
        .into_iter()
        .find(|p| p.id == args.plugin)
        .and_then(|p| p.program)
        .filter(|p| p.auth_dir.is_some())
        .ok_or_else(|| error("oauth_plugin_unavailable"))?;
    let timeout = Duration::from_secs(20);
    let result = call(
        (&Route::Installed(program), Operation::Auth),
        request,
        timeout,
        Instant::now() + timeout,
        cancel,
        None,
        |_| Ok(false),
    )
    .await
    .map_err(|e| {
        if requesting_device_code && let Some(status) = e.http_status() {
            let code = "oauth_device_unavailable";
            return RpcError::new(NOT_READY, code)
                .with_data(json!({"code":code, "http_status":status}));
        }
        if e.http_status() == Some(403) {
            return error("oauth_forbidden");
        }
        if e.http_status() == Some(429) {
            return error("oauth_rate_limit");
        }
        error(match e.code() {
            "preset_plugin_unavailable" | "preset_plugin_missing" => "oauth_plugin_unavailable",
            "plugin_idle" | "total_deadline" | "plugin_timeout" | "plugin_transport" => {
                "oauth_network"
            }
            code => code,
        })
    })?;
    let changed = match args.action.as_str() {
        "logout" => args.account_ref.as_deref(),
        "poll" => result["account_ref"].as_str(),
        _ => None,
    };
    if let (Some(registry), Some(account)) = (providers, changed) {
        registry.clear_oauth_quota(account);
    }
    Ok(result)
}

fn plugin_error(error: &Value) -> ProviderError {
    use pa_plugin_protocol::inference_error::InferenceCode;

    if let Some(code) = AUTH_ERRORS
        .iter()
        .find(|code| error["data"]["code"] == **code)
    {
        return fail(
            if *code == "oauth_network" {
                "transport"
            } else {
                "configuration"
            },
            code,
        );
    }
    if let Some(status) = error["data"]["http_status"]
        .as_u64()
        .filter(|v| (100..=599).contains(v))
    {
        let status = status as u16;
        let mut failure = http_error(status);
        if failure.is_retryable()
            && let Some(ms) = error["data"]["retry_after_ms"].as_u64()
        {
            failure = failure.with_retry_after(Duration::from_millis(ms));
        }
        let code = error["data"]["inference_code"]
            .as_str()
            .and_then(|id| InferenceCode::for_status(status, id));
        return super::chat::refine_inference_error(failure, code);
    }
    match error["data"]["code"].as_str() {
        Some("unsupported_proxy_scheme") => fail("unsupported", "preset_proxy_scheme"),
        Some("timeout") => fail("timeout", "plugin_timeout"),
        Some("transport") => fail("transport", "plugin_transport"),
        Some("response_too_large") => fail("protocol", "response_too_large"),
        Some("quota_unauthorized") => fail("configuration", "quota_unauthorized"),
        Some("quota_invalid_response") => fail("protocol", "quota_invalid_response"),
        Some("invalid_search_response") => fail("protocol", "invalid_search_response"),
        Some("invalid_extract_response") => fail("protocol", "invalid_extract_response"),
        Some("missing_done") => fail("incomplete", "missing_done"),
        Some("unterminated_sse_event") => fail("incomplete", "unterminated_sse_event"),
        Some("multiple_choices") => fail("unsupported", "multiple_choices"),
        Some("choice_index") => fail("unsupported", "choice_index"),
        Some("sse_event_type") => fail("unsupported", "sse_event_type"),
        Some("invalid_subscription_request") => {
            fail("configuration", "invalid_subscription_request")
        }
        Some("invalid_tool_arguments") => {
            super::chat::tool_call_protocol_error("invalid_tool_arguments")
        }
        Some("tool_arguments_must_be_object") => {
            super::chat::tool_call_protocol_error("tool_arguments_must_be_object")
        }
        Some("conflicting_tool_arguments") => {
            super::chat::tool_call_protocol_error("conflicting_tool_arguments")
        }
        Some("invalid_messages_stream") => fail("protocol", "invalid_messages_stream"),
        Some("duplicate_output_item") => fail("protocol", "duplicate_output_item"),
        Some("invalid_json") => fail("protocol", "invalid_json"),
        Some("invalid_sse_utf8") => fail("protocol", "invalid_sse_utf8"),
        Some("sse_event_too_large") => fail("protocol", "sse_event_too_large"),
        Some("sse_decoder_poisoned") => fail("protocol", "sse_decoder_poisoned"),
        Some("provider_error_event") => fail("protocol", "provider_error_event"),
        Some("data_after_done") => fail("protocol", "data_after_done"),
        Some("expected_object") => fail("protocol", "expected_object"),
        Some("missing_choices") => fail("protocol", "missing_choices"),
        Some("missing_choice_index") => fail("protocol", "missing_choice_index"),
        Some("missing_delta") => fail("protocol", "missing_delta"),
        Some("invalid_finish_reason") => fail("protocol", "invalid_finish_reason"),
        _ => fail("protocol", "preset_plugin_failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oauth_proxy_exceptions_resolve_auth_and_model_origins_separately() {
        let proxy = "http://localhost:8080";
        for bypass in ["auth.openai.com", "chatgpt.com"] {
            let mut routes = crate::network::ProxyRoutes::fixed(Some(proxy.into()));
            routes.exceptions(bypass);
            let mut params = json!({});
            oauth_routes(&mut params, &routes, true).unwrap();
            assert_eq!(params["auth_proxy"].is_null(), bypass == "auth.openai.com");
            assert_eq!(params["proxy"].is_null(), bypass == "chatgpt.com");
            assert!(params.get("auth_proxy").is_some());
            let mut login = json!({});
            oauth_routes(&mut login, &routes, false).unwrap();
            assert_eq!(login["proxy"], params["auth_proxy"]);
        }
    }

    #[test]
    fn device_login_preserves_known_region_denial_and_generic_http_status() {
        let denied = plugin_error(&json!({"data":{
            "code":"oauth_unsupported_region","http_status":403
        }}));
        assert_eq!(denied.code(), "oauth_unsupported_region");
        let generic = plugin_error(&json!({"data":{"code":"private","http_status":403}}));
        assert_eq!(generic.http_status(), Some(403));
        assert_eq!(generic.code(), "http_status");
    }

    #[test]
    fn only_argument_errors_use_the_one_retry_tool_policy() {
        use crate::providers::chat::RetryPolicy;
        for code in [
            "invalid_tool_arguments",
            "tool_arguments_must_be_object",
            "conflicting_tool_arguments",
        ] {
            let error = plugin_error(&json!({"data":{"code":code}}));
            assert_eq!(error.code(), code);
            assert_eq!(error.retry_policy(), RetryPolicy::Once);
        }
        assert_eq!(
            plugin_error(&json!({"data":{"code":"invalid_messages_stream"}})).retry_policy(),
            RetryPolicy::Never
        );
    }

    #[test]
    fn session_hint_requires_negotiation_and_is_not_replay_data() {
        let route = Route::Installed(crate::plugin_registry::ProviderProgram {
            auth_dir: None,
            id: "coding-plans".into(),
            directory: PathBuf::new(),
            command: "fixture".into(),
            args: vec![],
        });
        let config = ProviderConfig {
            provider_v2: Some(v2::Route {
                plugin: route.id().into(),
                account_ref: None,
                key_ref_sha256: None,
            }),
            ..Default::default()
        };
        let prepare = |session, enabled| {
            let mut hello = json!({"jsonrpc":"2.0","id":1,"result":{"name":route.id(),"protocol_version":1,"provider_version":2,"capabilities":["provider.infer"]}});
            if enabled {
                hello["result"]["capabilities"] = json!(["provider.infer", "provider.session_id"]);
            }
            let mut params = json!({});
            Operation::Inference {
                session,
                config: &config,
                body: json!({"scope_sha256":"local","messages":[]}),
            }
            .prepare(&route, &hello, &mut params)
            .unwrap();
            assert_eq!(params["request"], json!({"messages":[]}));
            params["session_id"].clone()
        };
        let id = uuid::Uuid::new_v4();
        let hint = prepare(Some(id), true);
        assert_ne!(hint, id.to_string());
        assert_eq!(hint, prepare(Some(id), true));
        assert_ne!(hint, prepare(Some(uuid::Uuid::new_v4()), true));
        assert!(prepare(Some(id), false).is_null());
        assert!(prepare(None, true).is_null());
    }

    #[test]
    fn negotiation_selects_one_request_format_before_admission() {
        let config = ProviderConfig {
            thinking: Some(false),
            ..Default::default()
        };
        let body = json!({"messages":[{"role":"user","content":"hello"}],"stream":true});
        let infer = || Operation::Inference {
            session: None,
            config: &config,
            body: body.clone(),
        };
        let mut hello = json!({"jsonrpc":"2.0","id":1,"result":{
            "protocol_version":1,"name":"deepseek","capabilities":["provider.complete","web.search"]
        }});
        assert_eq!(
            infer().initialize()["params"],
            json!({"protocol_version":1, "provider_versions":[1]})
        );
        assert_eq!(
            Operation::Search.initialize()["params"],
            json!({"protocol_version":1})
        );
        let mut params = json!({});
        assert_eq!(
            infer()
                .prepare(&Route::DeepSeek, &hello, &mut params)
                .unwrap(),
            "provider.complete"
        );
        assert_eq!(params, json!({"body":body}));
        let other = Route::Installed(crate::plugin_registry::ProviderProgram {
            auth_dir: None,
            id: "second".into(),
            directory: PathBuf::new(),
            command: "fixture".into(),
            args: vec![],
        });
        let mut other_hello = hello.clone();
        other_hello["result"]["name"] = "second".into();
        assert!(
            infer()
                .prepare(&other, &other_hello, &mut json!({}))
                .is_err()
        );

        hello["result"]["provider_version"] = json!(1);
        assert!(
            infer()
                .prepare(&Route::DeepSeek, &hello, &mut json!({}))
                .is_err()
        );
        hello["result"]["capabilities"] = json!(["provider.complete", "provider.infer"]);
        assert!(infer().prepare(&other, &hello, &mut json!({})).is_err());
        let mut params = json!({});
        assert_eq!(
            infer()
                .prepare(&Route::DeepSeek, &hello, &mut params)
                .unwrap(),
            "provider.infer"
        );
        assert!(params.get("body").is_none());
        assert_eq!(params["request"]["messages"], body["messages"]);
        assert_eq!(params["request"]["thinking"], false);
        assert!(params["request"].get("stream").is_none());
        hello["result"]["provider_version"] = json!(2);
        assert_eq!(
            infer()
                .prepare(&Route::DeepSeek, &hello, &mut json!({}))
                .unwrap_err()
                .code(),
            "plugin_handshake"
        );
    }

    #[test]
    fn long_stream_budget_counts_content_once_per_event() {
        let response = json!({"id":"chatcmpl-xyzuvwxy","object":"chat.completion.chunk",
            "created":1785566473,"model":"deepseek-flash"});
        let delta = json!({"content":"abc"});
        let mut upstream = response.clone();
        upstream["usage"] = Value::Null;
        upstream["choices"] = json!([{"index":0,"delta":delta,"finish_reason":null}]);
        let chunks = 80_000;
        assert!(format!("data: {upstream}\n\n").len() * chunks < 16 * 1024 * 1024);
        let per_chunk: usize = [
            json!({"type":"metadata","response":response}),
            json!({"type":"usage","usage":null}),
            json!({"type":"delta","delta":delta}),
        ]
        .iter()
        .map(|event| {
            output_size(&json!({"jsonrpc":"2.0","method":"provider.event",
            "params":{"request_id":2,"event":event}}))
        })
        .sum();
        assert!(per_chunk * chunks < MAX_OUTPUT);
    }

    #[test]
    fn locate_finds_packaged_sibling_and_cargo_deps_parent_without_scanning_repo_target() {
        let root = tempfile::tempdir().unwrap();
        let packaged_dir = root.path().join("release");
        let packaged_bin = packaged_dir.join("plugins/deepseek").join(DEEPSEEK_BIN);
        std::fs::create_dir_all(packaged_bin.parent().unwrap()).unwrap();
        std::fs::write(&packaged_bin, b"packaged").unwrap();
        assert_eq!(locate(&packaged_dir).unwrap(), packaged_bin);

        let cargo_debug = root.path().join("target/x86_64-test/debug");
        let cargo_deps = cargo_debug.join("deps");
        std::fs::create_dir_all(&cargo_deps).unwrap();
        let built_bin = cargo_debug.join(DEEPSEEK_BIN);
        std::fs::write(&built_bin, b"built").unwrap();
        assert_eq!(locate(&cargo_debug).unwrap(), built_bin);
        assert_eq!(locate(&cargo_deps).unwrap(), built_bin);

        // A staged directory inside a Cargo repo must fail closed when its own
        // plugins/deepseek binary is missing rather than falling back to target/.
        std::fs::write(root.path().join("Cargo.toml"), b"[workspace]\n").unwrap();
        let broken_stage = root.path().join("dist/stage");
        std::fs::create_dir_all(&broken_stage).unwrap();
        assert!(locate(&broken_stage).is_err());
    }
}
