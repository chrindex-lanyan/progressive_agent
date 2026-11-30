use super::*;

pub(super) struct OutputFrame {
    pub(super) bytes: Vec<u8>,
    pub(super) flushed: oneshot::Sender<Result<(), ()>>,
}
pub(super) struct Bridge {
    pub(super) output: mpsc::Sender<OutputFrame>,
    pub(super) pending: Mutex<HashMap<String, PendingReply>>,
    pub(super) counter: AtomicU64,
    pub(super) stop: CancellationToken,
}
struct PendingGuard {
    bridge: Arc<Bridge>,
    id: String,
}
impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.bridge.pending.lock().unwrap().remove(&self.id);
    }
}
pub(super) fn offline() -> RpcError {
    RpcError::new(BRIDGE_OFFLINE, "core bridge unavailable")
}
impl Bridge {
    async fn write(&self, value: Value) -> Result<(), RpcError> {
        let mut bytes = serde_json::to_vec(&value)
            .map_err(|_| RpcError::new(-32603, "protocol serialization failed"))?;
        if bytes.len() > wire::MAX_FRAME_BYTES {
            log::debug!("workspaces: outgoing managed frame exceeds limit");
            return Err(RpcError::new(-32600, "managed frame exceeds limit"));
        }
        bytes.push(b'\n');
        let (flushed, receipt) = oneshot::channel();
        tokio::select! {
            _ = self.stop.cancelled() => Err(offline()),
            result = tokio::time::timeout(WRITE_TIMEOUT, async {
                self.output.send(OutputFrame { bytes, flushed }).await.map_err(|_| offline())?;
                receipt.await.map_err(|_| offline())?.map_err(|_| offline())
            }) => match result {
                Ok(result) => result,
                Err(_) => {
                    log::debug!("workspaces: managed output stalled");
                    self.stop.cancel();
                    Err(offline())
                }
            }
        }
    }
    pub(super) async fn request_with_timeout(
        self: &Arc<Self>,
        method: &str,
        params: Value,
        request_timeout: Duration,
    ) -> Result<Value, RpcError> {
        if self.stop.is_cancelled() {
            return Err(offline());
        }
        let counter = self.counter.fetch_add(1, Ordering::Relaxed);
        if counter == u64::MAX {
            self.stop.cancel();
            return Err(offline());
        }
        let id = format!("p:{counter}");
        let (send, receive) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap();
            if pending.len() >= QUEUE_LIMIT {
                return Err(RpcError::new(wire::BUSY, "core bridge busy"));
            }
            pending.insert(id.clone(), send);
        }
        let _guard = PendingGuard {
            bridge: self.clone(),
            id: id.clone(),
        };
        tokio::select! {
            _ = self.stop.cancelled() => Err(offline()),
            result = tokio::time::timeout(request_timeout, async {
                self.write(wire::request(id, method, params)).await?;
                receive.await.map_err(|_| offline())?
            }) => result.unwrap_or_else(|_| {
                log::debug!("workspaces: core request timed out");
                Err(RpcError::new(BRIDGE_TIMEOUT, "core request timed out"))
            })
        }
    }
    pub(super) fn disconnect(&self) {
        self.stop.cancel();
        for (_, pending) in self.pending.lock().unwrap().drain() {
            let _ = pending.send(Err(offline()));
        }
    }
    pub(super) fn response(&self, value: &Value) -> Result<(), ()> {
        let object = value.as_object().ok_or(())?;
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || object.contains_key("method")
            || object.contains_key("params")
            || object.contains_key("result") == object.contains_key("error")
        {
            return Err(());
        }
        let id = object.get("id").filter(|id| wire::valid_id(id)).ok_or(())?;
        let result = if let Some(error) = object.get("error") {
            Err(serde_json::from_value::<RpcError>(error.clone()).map_err(|_| ())?)
        } else {
            Ok(object["result"].clone())
        };
        let Some(id) = id.as_str() else {
            log::debug!("workspaces: response has unknown request id");
            return Ok(());
        };
        let pending = self.pending.lock().unwrap().remove(id);
        match pending {
            Some(pending) => {
                let _ = pending.send(result);
            }
            None => log::debug!("workspaces: response has unknown or expired request id"),
        }
        Ok(())
    }
}

pub(super) fn dispatch_timeout(request: &Value) -> Duration {
    let timeout = |item: &Value| match item.get("method").and_then(Value::as_str) {
        Some("provider.models.discover") => DISCOVERY_REQUEST_TIMEOUT,
        Some(
            "session.artifact.office_preview"
            | "session.artifact.preview.cancel"
            | "session.input.documents.preview",
        ) => PAGE_PREVIEW_REQUEST_TIMEOUT,
        Some("job.wait" | "job.cancel" | "session.stop") => JOB_CONTROL_REQUEST_TIMEOUT,
        _ => REQUEST_TIMEOUT,
    };
    request.as_array().map_or_else(
        || timeout(request),
        // Core executes a batch sequentially. parse_business_request bounds
        // it to 64 items; a maximum would cut off later legitimate waits.
        |items| {
            items
                .iter()
                .map(timeout)
                .sum::<Duration>()
                .max(REQUEST_TIMEOUT)
        },
    )
}
