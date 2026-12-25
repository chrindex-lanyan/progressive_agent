//! Bind a disposable local port for the lifetime of this browser instance.
//! Chromium keeps the approved URL, including its original port and Host.
use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use pa_plugin_protocol::workspace::{BrowserBridge, BrowserBridgeFailure};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tokio_util::io::InspectWriter;
use url::{Host, Origin};

use crate::Result;

const UNAVAILABLE: &str = "browser_forward_unavailable";
const SENT: u8 = u8::MAX;

pub(super) struct Forward {
    local: u16,
    remote: u16,
    traffic: Arc<AtomicU8>,
    task: JoinHandle<()>,
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Forward {
    pub fn begin_navigation(&self) {
        self.traffic.store(0, Ordering::Relaxed);
    }

    // Chromium can open several sockets, including speculative connections.
    // A single failed socket cannot rule out a request sent on another one.
    pub fn failure_before_send(&self) -> Option<&'static str> {
        match self.traffic.load(Ordering::Relaxed) {
            0 | SENT => None,
            status => Some(BrowserBridgeFailure::from_status(status).code()),
        }
    }

    #[cfg(windows)]
    pub fn ports(&self) -> [u16; 2] {
        [self.remote, self.local]
    }

    pub fn resolver_rule(&self) -> String {
        format!(
            "--host-resolver-rules=MAP *:{} 127.0.0.1:{}, MAP * ~NOTFOUND",
            self.remote, self.local
        )
    }

    pub async fn open(route: BrowserBridge, origin: &Origin) -> Result<Self> {
        let Origin::Tuple(_, host, remote) = origin else {
            return Err(crate::DENIED);
        };
        let remote = *remote;
        let family = if matches!(host, Host::Ipv6(_)) { 6 } else { 4 };
        // Use this first channel for the document itself. A refused SSH
        // channel is reported before Chromium has sent any HTTP request.
        let first = connect(route, family, remote)
            .await
            .map_err(BrowserBridgeFailure::code)?;
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|_| UNAVAILABLE)?;
        let local = listener.local_addr().map_err(|_| UNAVAILABLE)?.port();
        let traffic = Arc::new(AtomicU8::new(0));
        let activity = traffic.clone();
        let task = tokio::spawn(async move {
            let mut first = Some(first);
            let mut streams = JoinSet::new();
            while let Ok((mut socket, _)) = listener.accept().await {
                while streams.try_join_next().is_some() {}
                let initial = first.take();
                let traffic = activity.clone();
                streams.spawn(async move {
                    let channel = match initial {
                        Some(stream) => stream,
                        None => match connect(route, family, remote).await {
                            Ok(stream) => stream,
                            Err(reason) => {
                                // Record the first failure, never overwrite SENT.
                                let _ = traffic.compare_exchange(
                                    0,
                                    reason as u8,
                                    Ordering::Relaxed,
                                    Ordering::Relaxed,
                                );
                                return;
                            }
                        },
                    };
                    let mut channel = InspectWriter::new(channel, |_| {
                        traffic.store(SENT, Ordering::Relaxed);
                    });
                    let _ = copy_bidirectional(&mut socket, &mut channel).await;
                });
            }
        });
        Ok(Self {
            local,
            remote,
            traffic,
            task,
        })
    }
}

async fn connect(
    route: BrowserBridge,
    family: u8,
    remote: u16,
) -> std::result::Result<TcpStream, BrowserBridgeFailure> {
    let handshake = async {
        let mut stream = TcpStream::connect(("127.0.0.1", route.port)).await?;
        stream.write_all(route.ticket.as_bytes()).await?;
        stream.write_u8(family).await?;
        stream.write_u16(remote).await?;
        let status = stream.read_u8().await?;
        Ok::<_, std::io::Error>((status, stream))
    };
    match timeout(Duration::from_secs(7), handshake).await {
        Ok(Ok((0, stream))) => Ok(stream),
        Ok(Ok((status, _))) => Err(BrowserBridgeFailure::from_status(status)),
        _ => Err(BrowserBridgeFailure::Unavailable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn reply(listener: &TcpListener, status: u8) -> TcpStream {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut header = [0; 19];
        socket.read_exact(&mut header).await.unwrap();
        assert_eq!(header[16], 4);
        assert_eq!(u16::from_be_bytes([header[17], header[18]]), 18080);
        socket.write_u8(status).await.unwrap();
        socket
    }

    #[tokio::test]
    async fn bridge_errors_are_classified_before_but_not_after_sending() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let route = BrowserBridge {
            port: listener.local_addr().unwrap().port(),
            ticket: uuid::Uuid::new_v4(),
        };
        let origin = url::Url::parse("http://127.0.0.1:18080").unwrap().origin();
        for (status, expected) in [
            (BrowserBridgeFailure::Denied as u8, "browser_forward_denied"),
            (
                BrowserBridgeFailure::Unreachable as u8,
                "browser_remote_unreachable",
            ),
            (
                BrowserBridgeFailure::Disconnected as u8,
                "browser_ssh_disconnected",
            ),
            (255, "browser_forward_unavailable"),
        ] {
            let (result, _) = tokio::join!(Forward::open(route, &origin), reply(&listener, status));
            assert_eq!(result.err(), Some(expected));
        }
        let (forward, mut upstream) =
            tokio::join!(Forward::open(route, &origin), reply(&listener, 0));
        let forward = forward.unwrap();
        let local = ("127.0.0.1", forward.local);
        let mut page = TcpStream::connect(local).await.unwrap();
        page.write_u8(1).await.unwrap();
        assert_eq!(upstream.read_u8().await.unwrap(), 1);
        let refuse = || async {
            let mut extra = TcpStream::connect(local).await.unwrap();
            let _ = reply(&listener, BrowserBridgeFailure::Unreachable as u8).await;
            assert!(extra.read_u8().await.is_err());
        };
        refuse().await;
        assert_eq!(forward.failure_before_send(), None);
        forward.begin_navigation();
        refuse().await;
        assert_eq!(
            forward.failure_before_send(),
            Some("browser_remote_unreachable")
        );
        // The original keep-alive socket is still usable for this navigation.
        page.write_u8(2).await.unwrap();
        assert_eq!(upstream.read_u8().await.unwrap(), 2);
        assert_eq!(forward.failure_before_send(), None);
    }
}
