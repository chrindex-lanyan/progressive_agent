//! Private same-user Core socket transport. A connection belongs to one browser login.
use super::*;
#[cfg(target_os = "linux")]
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::{fs, path::PathBuf};
#[cfg(windows)]
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    os::windows::fs::MetadataExt,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(windows)]
use tokio::net::TcpStream as BridgeStream;
#[cfg(target_os = "linux")]
use tokio::net::UnixStream as BridgeStream;

const SOCKET_NAME: &str = "workspaces.sock";
const MAX_EVENT_CHANNELS: usize = 128;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
type EventChannels = Mutex<HashMap<Uuid, broadcast::Sender<Value>>>;

pub(super) struct Subscription {
    channels: Arc<EventChannels>,
    workspace_id: Uuid,
    receiver: Option<broadcast::Receiver<Value>>,
}

impl Subscription {
    pub(super) fn receiver(&mut self) -> &mut broadcast::Receiver<Value> {
        self.receiver.as_mut().unwrap()
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // Serialize the last receiver's removal with a new subscription.
        let mut channels = self.channels.lock().unwrap();
        drop(self.receiver.take());
        if channels
            .get(&self.workspace_id)
            .is_some_and(|s| s.receiver_count() == 0)
        {
            channels.remove(&self.workspace_id);
        }
    }
}

#[cfg(windows)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EndpointDescriptor {
    version: u32,
    port: u16,
    token: String,
}

#[cfg(windows)]
fn is_reparse_point(meta: &fs::Metadata) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

pub(in crate::transport) struct Endpoint(PathBuf);

#[cfg(target_os = "linux")]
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
            connected = tokio::time::timeout(CONNECT_TIMEOUT, BridgeStream::connect(&self.0)) =>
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

#[cfg(windows)]
impl Endpoint {
    pub(super) fn new(path: PathBuf) -> anyhow::Result<Self> {
        let endpoint = Self(path);
        endpoint.descriptor()?;
        Ok(endpoint)
    }

    fn descriptor(&self) -> anyhow::Result<EndpointDescriptor> {
        anyhow::ensure!(
            self.0.is_absolute() && self.0.file_name().is_some_and(|name| name == SOCKET_NAME),
            "invalid workspace socket path"
        );
        let parent = self
            .0
            .parent()
            .ok_or_else(|| anyhow::anyhow!("socket parent missing"))?;
        let dir = fs::symlink_metadata(parent)?;
        let file = fs::symlink_metadata(&self.0)?;
        anyhow::ensure!(
            dir.is_dir()
                && !is_reparse_point(&dir)
                && file.is_file()
                && !is_reparse_point(&file)
                && file.len() <= 2048,
            "workspace endpoint descriptor is invalid"
        );
        let bytes = fs::read(&self.0)?;
        let desc: EndpointDescriptor = serde_json::from_slice(&bytes)?;
        anyhow::ensure!(
            desc.version == 1 && desc.port != 0 && desc.token.len() >= 32,
            "workspace endpoint descriptor is invalid"
        );
        Ok(desc)
    }

    pub(super) fn available(&self) -> bool {
        self.descriptor().is_ok()
    }

    pub(super) async fn connect(&self, owner: &CancellationToken) -> Result<Connection, RpcError> {
        let desc = self.descriptor().map_err(|_| offline())?;
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, desc.port));
        let mut stream = tokio::select! {
            biased;
            _ = owner.cancelled() => return Err(offline()),
            connected = tokio::time::timeout(CONNECT_TIMEOUT, BridgeStream::connect(addr)) =>
                connected.map_err(|_| offline())?.map_err(|_| offline())?,
        };
        let mut auth =
            serde_json::to_vec(&json!({"pa_workspace_auth": desc.token})).map_err(|_| offline())?;
        auth.push(b'\n');
        let authed = tokio::select! {
            biased;
            _ = owner.cancelled() => return Err(offline()),
            sent = tokio::time::timeout(CONNECT_TIMEOUT, async {
                stream.write_all(&auth).await?;
                stream.flush().await
            }) => sent,
        };
        if !matches!(authed, Ok(Ok(()))) {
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
    fn new(stream: BridgeStream, stop: CancellationToken) -> Self {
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
                    "workbench.open" | "workbench.add" | "workbench.add_ssh" => {
                        Duration::from_secs(60)
                    }
                    "workbench.ssh.config" => Duration::from_secs(10),
                    "workbench.ssh.probe" => Duration::from_secs(40),
                    "workbench.ssh.browse" => Duration::from_secs(35),
                    "workbench.ssh.reconnect" => Duration::from_secs(45),
                    "workbench.ssh.install_helper" => Duration::from_secs(135),
                    "workbench.provider.models.discover" => DISCOVERY_REQUEST_TIMEOUT,
                    "workbench.mcp.server.refresh" => MCP_REFRESH_REQUEST_TIMEOUT,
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

    pub(super) async fn subscribe(&self, workspace_id: Uuid) -> Result<Subscription, RpcError> {
        let subscription = {
            let mut channels = self.channels.lock().unwrap();
            if channels.len() >= MAX_EVENT_CHANNELS && !channels.contains_key(&workspace_id) {
                return Err(RpcError::new(
                    wire::BUSY,
                    "workspace subscription capacity full",
                ));
            }
            let receiver = channels
                .entry(workspace_id)
                .or_insert_with(|| broadcast::channel(EVENT_LIMIT).0)
                .subscribe();
            Subscription {
                channels: self.channels.clone(),
                workspace_id,
                receiver: Some(receiver),
            }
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
        Ok(subscription)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn websocket_scope_is_released_when_its_last_subscription_ends() {
        #[cfg(target_os = "linux")]
        let (stream, peer) = BridgeStream::pair().unwrap();
        #[cfg(windows)]
        let (stream, peer) = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (client, server) = tokio::join!(BridgeStream::connect(addr), listener.accept());
            (client.unwrap(), server.unwrap().0)
        };
        let connection = Connection::new(stream, CancellationToken::new());
        let mut peer = BufReader::new(peer);
        let [a, b, refused] = std::array::from_fn(|_| Uuid::new_v4());
        let fixture = async {
            for workspace in [a, a, b, refused] {
                let Ok(Some(frame)) = read_frame(&mut peer).await else {
                    panic!("fixture did not receive a subscription frame");
                };
                let request: Value = serde_json::from_slice(&frame).unwrap();
                assert_eq!(request["method"], "workbench.subscribe");
                assert_eq!(request["params"], json!({"workspace_id":workspace}));
                let id = request["id"].clone();
                let reply = if workspace == refused {
                    wire::failure(
                        id,
                        RpcError::new(wire::BUSY, "fixture refused subscription"),
                    )
                } else {
                    wire::success(id, json!({}))
                };
                peer.get_mut()
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        };
        let subscriptions = async {
            let first = connection.subscribe(a).await.unwrap();
            let second = connection.subscribe(a).await.unwrap();
            let other = connection.subscribe(b).await.unwrap();
            assert!(
                matches!(connection.subscribe(refused).await, Err(error) if error.code == wire::BUSY)
            );
            (first, second, other)
        };
        let ((), (first, second, other)) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(fixture, subscriptions)
        })
        .await
        .unwrap();

        drop(first);
        assert_eq!(connection.channels.lock().unwrap()[&a].receiver_count(), 1);
        drop(second);
        {
            let channels = connection.channels.lock().unwrap();
            assert!(
                !channels.contains_key(&a),
                "closed workspace kept its event buffer"
            );
            assert!(
                !channels.contains_key(&refused),
                "refused upgrade kept its event buffer"
            );
            assert_eq!(channels[&b].receiver_count(), 1);
        }
        drop(other);
        assert!(connection.channels.lock().unwrap().is_empty());
        assert!(!connection.stop().is_cancelled());
        connection.stop().cancel();
        connection.done.cancelled().await;
    }
}
