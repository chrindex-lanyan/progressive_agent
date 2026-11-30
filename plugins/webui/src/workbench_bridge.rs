//! Private same-user Core socket transport. A connection belongs to one browser login.
use super::*;
use std::{
    fs,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::PathBuf,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

const SOCKET_NAME: &str = "workspaces.sock";
const MAX_EVENT_CHANNELS: usize = 128;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
type EventChannels = Mutex<HashMap<Uuid, broadcast::Sender<Value>>>;

pub(in crate::transport) struct Endpoint(PathBuf);

impl Endpoint {
    pub(super) fn new(path: PathBuf) -> anyhow::Result<Self> {
        let endpoint = Self(path);
        endpoint.identity()?;
        Ok(endpoint)
    }

    fn identity(&self) -> anyhow::Result<((u64, u64), (u64, u64))> {
        // SAFETY: geteuid takes no arguments and does not access caller memory.
        let owner = unsafe { libc::geteuid() };
        anyhow::ensure!(
            self.0.is_absolute() && self.0.file_name().is_some_and(|name| name == SOCKET_NAME),
            "invalid workspace socket path"
        );
        let parent = self
            .0
            .parent()
            .ok_or_else(|| anyhow::anyhow!("socket parent missing"))?;
        let dir = fs::symlink_metadata(parent)?;
        let socket = fs::symlink_metadata(&self.0)?;
        anyhow::ensure!(
            dir.is_dir()
                && dir.uid() == owner
                && dir.mode() & 0o777 == 0o700
                && socket.file_type().is_socket()
                && socket.uid() == owner
                && socket.mode() & 0o077 == 0,
            "workspace socket must belong to the same user in a private directory"
        );
        Ok(((dir.dev(), dir.ino()), (socket.dev(), socket.ino())))
    }

    pub(super) fn available(&self) -> bool {
        self.identity().is_ok()
    }

    pub(super) async fn connect(&self, owner: &CancellationToken) -> Result<Connection, RpcError> {
        let identity = self.identity().map_err(|_| offline())?;
        let stream = tokio::select! {
            biased;
            _ = owner.cancelled() => return Err(offline()),
            connected = tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(&self.0)) =>
                connected.map_err(|_| offline())?.map_err(|_| offline())?,
        };
        // SAFETY: geteuid takes no arguments and does not access caller memory.
        let uid = unsafe { libc::geteuid() };
        if stream.peer_cred().map_err(|_| offline())?.uid() != uid
            || self.identity().map_err(|_| offline())? != identity
        {
            return Err(offline());
        }
        Ok(Connection::new(stream, owner.child_token()))
    }
}

pub(super) struct Connection {
    bridge: Arc<Bridge>,
    channels: Arc<EventChannels>,
    pub(super) done: CancellationToken,
}

impl Connection {
    fn new(stream: UnixStream, stop: CancellationToken) -> Self {
        let (output, mut queue) = mpsc::channel::<OutputFrame>(QUEUE_LIMIT);
        let bridge = Arc::new(Bridge {
            output,
            pending: Mutex::new(HashMap::new()),
            counter: AtomicU64::new(1),
            stop,
        });
        let channels = Arc::new(EventChannels::default());
        let done = CancellationToken::new();
        let pipe_done = done.clone();
        let read_bridge = bridge.clone();
        let write_bridge = bridge.clone();
        let event_channels = channels.clone();
        let (input, mut output) = stream.into_split();
        tokio::spawn(async move {
            let reader = async {
                let mut input = BufReader::new(input);
                loop {
                    let frame = tokio::select! {
                        biased;
                        _ = read_bridge.stop.cancelled() => break,
                        frame = read_frame(&mut input) => frame,
                    };
                    let Ok(Some(frame)) = frame else { break };
                    let Ok(value) = crate::strict_json::parse(&frame) else {
                        break;
                    };
                    let valid = if value.get("method").is_some() {
                        route_event(value, &event_channels)
                    } else {
                        read_bridge.response(&value)
                    };
                    if valid.is_err() {
                        break;
                    }
                }
                read_bridge.disconnect();
            };
            let writer = async {
                loop {
                    let frame = tokio::select! {
                        biased;
                        _ = write_bridge.stop.cancelled() => break,
                        frame = queue.recv() => frame,
                    };
                    let Some(frame) = frame else { break };
                    let result = tokio::select! {
                        biased;
                        _ = write_bridge.stop.cancelled() => Err(()),
                        result = output.write_all(&frame.bytes) => result.map_err(|_| ()),
                    };
                    let _ = frame.flushed.send(result);
                    if result.is_err() {
                        break;
                    }
                }
                write_bridge.disconnect();
            };
            // Closing/dropping both halves is how the Core releases this login.
            // Never send a Core process or worker shutdown command from here.
            tokio::join!(reader, writer);
            pipe_done.cancel();
        });
        Self {
            bridge,
            channels,
            done,
        }
    }

    pub(super) fn stop(&self) -> &CancellationToken {
        &self.bridge.stop
    }

    pub(super) async fn request(
        &self,
        workspace: Option<Uuid>,
        request: Value,
    ) -> Result<Value, RpcError> {
        let timeout = request
            .as_object()
            .and_then(|obj| obj.get("method"))
            .and_then(Value::as_str)
            .map_or_else(
                || dispatch_timeout(&request),
                |method| match method {
                    "workbench.open" | "workbench.add" => Duration::from_secs(60),
                    "workbench.provider.models.discover" => DISCOVERY_REQUEST_TIMEOUT,
                    _ => dispatch_timeout(&request),
                },
            );
        let params = if let Some(workspace_id) = workspace {
            json!({"workspace_id":workspace_id,"request":request})
        } else {
            json!({"request":request})
        };
        self.bridge
            .request_with_timeout("workbench.request", params, timeout)
            .await
    }

    pub(super) async fn subscribe(
        &self,
        workspace_id: Uuid,
    ) -> Result<broadcast::Receiver<Value>, RpcError> {
        let events = {
            let mut channels = self.channels.lock().unwrap();
            channels.retain(|_, channel| channel.receiver_count() > 0);
            if channels.len() >= MAX_EVENT_CHANNELS && !channels.contains_key(&workspace_id) {
                return Err(RpcError::new(
                    wire::BUSY,
                    "workspace subscription capacity full",
                ));
            }
            channels
                .entry(workspace_id)
                .or_insert_with(|| broadcast::channel(EVENT_LIMIT).0)
                .subscribe()
        };
        // Keep the receiver first: notifications may arrive before the reply.
        let reply = self
            .bridge
            .request("workbench.subscribe", json!({"workspace_id":workspace_id}))
            .await?;
        if !reply.as_object().is_some_and(|value| value.is_empty()) {
            self.bridge.disconnect();
            return Err(offline());
        }
        Ok(events)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
    workspace_id: Uuid,
    event: Value,
}

fn route_event(value: Value, channels: &EventChannels) -> Result<(), ()> {
    if wire::validate_request(&value).is_err()
        || value.get("id").is_some()
        || value.get("result").is_some()
        || value.get("error").is_some()
        || value["method"] != "workbench.event"
    {
        return Err(());
    }
    let event: Event = serde_json::from_value(value["params"].clone()).map_err(|_| ())?;
    if event.workspace_id.is_nil()
        || wire::validate_request(&event.event).is_err()
        || event.event.get("id").is_some()
        || event.event.get("result").is_some()
        || event.event.get("error").is_some()
    {
        return Err(());
    }
    if let Some(channel) = channels.lock().unwrap().get(&event.workspace_id) {
        let _ = channel.send(event.event);
    }
    Ok(())
}

/// The socket uses the same frame limit as managed Core stdio.
async fn read_frame(
    reader: &mut (impl AsyncBufReadExt + Unpin),
) -> Result<Option<Vec<u8>>, FrameError> {
    let mut frame = Vec::new();
    loop {
        let available = reader.fill_buf().await.map_err(|_| FrameError::Io)?;
        if available.is_empty() {
            return if frame.is_empty() {
                Ok(None)
            } else {
                Err(FrameError::Truncated)
            };
        }
        let newline = available.iter().position(|b| *b == b'\n');
        let count = newline.unwrap_or(available.len());
        if frame.len().saturating_add(count) > wire::MAX_FRAME_BYTES {
            return Err(FrameError::TooLarge);
        }
        frame.extend_from_slice(&available[..count]);
        reader.consume(count + usize::from(newline.is_some()));
        if newline.is_some() {
            if frame.last() == Some(&b'\r') {
                frame.pop();
            }
            return Ok(Some(frame));
        }
    }
}
