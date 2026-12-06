//! An authenticated browser views a document from the same workspace that supplied its card.
use crate::preview::{Engine, MAX_SOURCE_BYTES};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use pa_plugin_protocol::{self as wire, RpcError};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{OnceCell, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const PDF: &str = "session.artifact.preview";
const OFFICE: &str = "session.artifact.office_preview";
const INPUT: &str = "session.input.documents.preview";
const CANCEL: &str = "session.artifact.preview.cancel";
const SOURCE: &str = "session.document.source";
const PAGE_BYTES: usize = 48 * 1024;
static SLOTS: Semaphore = Semaphore::const_new(2);
static ENGINE: OnceCell<Engine> = OnceCell::const_new();

fn viewer_error(code: i64, name: &str) -> RpcError {
    RpcError::new(code, "Document preview unavailable").with_data(json!({"code":name}))
}

fn unavailable() -> RpcError {
    viewer_error(wire::NOT_READY, "pdf_preview_source_unavailable")
}
fn cancelled() -> RpcError {
    viewer_error(wire::CONFLICT, "pdf_preview_cancelled")
}
fn timed_out() -> RpcError {
    viewer_error(wire::NOT_READY, "pdf_preview_timeout")
}
async fn engine() -> &'static Engine {
    ENGINE
        .get_or_init(|| async {
            let workspace =
                std::env::var_os("PA_WEBUI_WORKSPACE_ROOT").map(std::path::PathBuf::from);
            let data = std::env::var_os("PA_WEBUI_DATA_DIR").map(std::path::PathBuf::from);
            Engine::from_environment(workspace.as_deref().zip(data.as_deref())).await
        })
        .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key(Option<Uuid>, Uuid);

#[derive(Clone)]
struct Active {
    key: Key,
    cancel: CancellationToken,
    finished: CancellationToken,
    deadline: Instant,
}

#[derive(Default)]
struct Requests {
    active: Option<Active>,
    early: VecDeque<(Key, Instant)>,
}

#[derive(Default)]
pub(crate) struct Client {
    requests: Mutex<Requests>,
}

impl Client {
    fn start(&self, item: Active) -> Result<(), RpcError> {
        let mut requests = self.requests.lock().unwrap();
        let now = Instant::now();
        requests.early.retain(|(_, until)| *until > now);
        if requests.early.iter().any(|(key, _)| *key == item.key) {
            return Err(cancelled());
        }
        if requests.active.is_some() {
            return Err(viewer_error(wire::BUSY, "pdf_preview_busy"));
        }
        requests.active = Some(item);
        Ok(())
    }

    async fn cancel(&self, key: Key) -> Result<Value, RpcError> {
        let active = {
            let mut requests = self.requests.lock().unwrap();
            if let Some(item) = &requests.active
                && item.key == key
            {
                item.cancel.cancel();
                Some(item.clone())
            } else {
                // Independent HTTP requests can arrive in the opposite order.
                let now = Instant::now();
                requests
                    .early
                    .retain(|(old, until)| *old != key && *until > now);
                if requests.early.len() == 4 {
                    return Err(viewer_error(wire::BUSY, "pdf_preview_busy"));
                }
                requests
                    .early
                    .push_back((key, now + Duration::from_secs(10)));
                None
            }
        };
        if let Some(item) = active {
            tokio::time::timeout_at(item.deadline.into(), item.finished.cancelled())
                .await
                .map_err(|_| timed_out())?;
        }
        Ok(json!({"cancelled":true}))
    }
}

// The spawned operation owns this slot until the worker finishes, even if its HTTP caller leaves.
struct Completion {
    client: Arc<Client>,
    job: Active,
}
impl Drop for Completion {
    fn drop(&mut self) {
        self.client.requests.lock().unwrap().active = None;
        self.job.finished.cancel();
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    preview_id: Uuid,
    session_id: Uuid,
    expected_sha256: String,
    page: u32,
    document_id: Option<Uuid>,
    event_id: Option<Uuid>,
    artifact_index: Option<usize>,
}

impl Args {
    fn identity(&self, method: &str) -> Result<Value, RpcError> {
        if !(1..=1000).contains(&self.page) || self.expected_sha256.len() != 64 {
            return Err(RpcError::invalid_params("invalid page or source digest"));
        }
        match (method, self.document_id, self.event_id, self.artifact_index) {
            (INPUT, Some(doc), None, None) => Ok(json!({"document_id":doc})),
            (PDF | OFFICE, None, Some(event), Some(index)) => {
                Ok(json!({"event_id":event,"artifact_index":index}))
            }
            _ => Err(RpcError::invalid_params(
                "expected the selected document or artifact",
            )),
        }
    }
}

#[derive(Deserialize, PartialEq)]
struct Source {
    sha256: String,
    bytes: usize,
    media_type: String,
}

async fn call<F, Fut>(
    forward: &F,
    method: &str,
    params: Value,
    job: &Active,
) -> Result<Value, RpcError>
where
    F: Fn(Value) -> Fut,
    Fut: Future<Output = Result<Value, RpcError>>,
{
    let request = wire::request("document-view", method, params);
    let response = tokio::select! {
        _ = job.cancel.cancelled() => return Err(cancelled()),
        result = tokio::time::timeout_at(job.deadline.into(), forward(request)) =>
            result.map_err(|_| timed_out())??,
    };
    if let Some(error) = response.get("error") {
        return Err(serde_json::from_value(error.clone()).unwrap_or_else(|_| unavailable()));
    }
    response.get("result").cloned().ok_or_else(unavailable)
}

async fn view<F, Fut>(
    method: &str,
    args: Args,
    identity: Value,
    job: &Active,
    forward: F,
) -> Result<Value, RpcError>
where
    F: Fn(Value) -> Fut,
    Fut: Future<Output = Result<Value, RpcError>>,
{
    let mut locator = identity.clone();
    locator["session_id"] = json!(args.session_id);
    locator["expected_sha256"] = json!(args.expected_sha256);
    let descriptor = call(&forward, SOURCE, locator.clone(), job).await?;
    let source: Source = serde_json::from_value(descriptor.clone()).map_err(|_| unavailable())?;
    let pdf = source.media_type == "application/pdf";
    if source.sha256 != args.expected_sha256
        || !(1..=MAX_SOURCE_BYTES).contains(&source.bytes)
        || (method == PDF && !pdf)
        || (method == OFFICE && pdf)
    {
        return Err(unavailable());
    }
    let mut bytes = Vec::with_capacity(source.bytes);
    while bytes.len() < source.bytes {
        let part = call(&forward, "session.asset", json!({
            "session_id":args.session_id, "reference":{"sha256":source.sha256,"bytes":source.bytes},
            "offset":bytes.len(), "limit":PAGE_BYTES,
        }), job).await?;
        let encoded = part["data_base64"].as_str().ok_or_else(unavailable)?;
        let chunk = STANDARD.decode(encoded).map_err(|_| unavailable())?;
        if chunk.is_empty() || chunk.len() > PAGE_BYTES || chunk.len() > source.bytes - bytes.len()
        {
            return Err(unavailable());
        }
        bytes.extend_from_slice(&chunk);
        if part["next_offset"].as_u64() != Some(bytes.len() as u64)
            || part["eof"].as_bool() != Some(bytes.len() == source.bytes)
        {
            return Err(unavailable());
        }
    }
    let mut rendered = engine()
        .await
        .render(
            bytes,
            source.sha256,
            &source.media_type,
            args.page,
            job.cancel.clone(),
            job.deadline,
        )
        .await?;
    // Queued inputs and workspace/session lifecycle can change during conversion.
    if call(&forward, SOURCE, locator, job).await? != descriptor {
        return Err(unavailable());
    }
    let object = rendered.as_object_mut().ok_or_else(unavailable)?;
    object.extend(identity.as_object().unwrap().clone());
    object.insert("preview_id".into(), json!(args.preview_id));
    object.insert("session_id".into(), json!(args.session_id));
    Ok(rendered)
}

fn is_view(method: &str) -> bool {
    matches!(method, PDF | OFFICE | INPUT | CANCEL)
}

async fn add_formats(reply: &mut Value) {
    let Some(result) = reply.get_mut("result") else {
        return;
    };
    let Some(caps) = result["capabilities"].as_array_mut() else {
        return;
    };
    if !caps.iter().any(|c| c == SOURCE) {
        return;
    }
    let formats = engine().await.formats().await;
    if !formats.contains(&"pdf") {
        return;
    }
    let artifacts = caps.iter().any(|c| c == "session.transcript.artifacts");
    caps.extend([json!(INPUT), json!(CANCEL)]);
    if artifacts {
        caps.push(json!(PDF));
        if formats.contains(&"docx") {
            caps.push(json!(OFFICE));
        }
    }
    result["input_document_preview"] = json!({"version":1,"formats":formats});
}

pub(crate) async fn dispatch<F, Fut>(
    client: Arc<Client>,
    scope: Option<Uuid>,
    closed: CancellationToken,
    request: Value,
    forward: F,
) -> Result<Value, RpcError>
where
    F: Fn(Value) -> Fut + Clone + Send + Sync + 'static,
    Fut: Future<Output = Result<Value, RpcError>> + Send + 'static,
{
    if let Some(items) = request.as_array() {
        if items
            .iter()
            .any(|item| item["method"].as_str().is_some_and(is_view))
        {
            return Ok(wire::failure(
                Value::Null,
                RpcError::invalid_params("document previews require a single request"),
            ));
        }
        let info_ids: Vec<_> = items
            .iter()
            .filter(|item| item["method"] == "system.info")
            .filter_map(|item| item.get("id").cloned())
            .collect();
        let mut response = forward(request).await?;
        if !info_ids.is_empty()
            && let Some(replies) = response.as_array_mut()
        {
            for reply in replies {
                if info_ids.contains(&reply["id"]) {
                    add_formats(reply).await;
                }
            }
        }
        return Ok(response);
    }
    let method = request["method"].as_str().unwrap_or("");
    if !is_view(method) {
        let info = method == "system.info";
        let mut reply = forward(request).await?;
        if info {
            add_formats(&mut reply).await;
        }
        return Ok(reply);
    }
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let work = async {
        wire::validate_request(&request)?;
        if id.is_null() {
            return Err(RpcError::invalid_params(
                "document previews require a request id",
            ));
        }
        if method == CANCEL {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Cancel {
                preview_id: Uuid,
            }
            let params: Cancel = serde_json::from_value(request["params"].clone())
                .map_err(|_| RpcError::invalid_params("expected preview_id"))?;
            return client.cancel(Key(scope, params.preview_id)).await;
        }
        let args: Args = serde_json::from_value(request["params"].clone())
            .map_err(|_| RpcError::invalid_params("invalid document preview parameters"))?;
        let identity = args.identity(method)?;
        let duration = if method == PDF { 10 } else { 32 };
        let job = Active {
            key: Key(scope, args.preview_id),
            cancel: closed.child_token(),
            finished: CancellationToken::new(),
            deadline: Instant::now() + Duration::from_secs(duration),
        };
        let slot = SLOTS
            .try_acquire()
            .map_err(|_| viewer_error(wire::BUSY, "pdf_preview_busy"))?;
        client.start(job.clone())?;
        let completion = Completion { client, job };
        let method = method.to_owned();
        tokio::spawn(async move {
            let _slot = slot;
            let result = view(&method, args, identity, &completion.job, forward).await;
            drop(completion);
            result
        })
        .await
        .map_err(|_| unavailable())?
    }
    .await;
    Ok(match work {
        Ok(result) => wire::success(id, result),
        Err(error) => wire::failure(id, error),
    })
}
