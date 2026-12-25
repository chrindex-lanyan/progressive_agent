//! Bind a disposable local port for the lifetime of this browser instance.
//! Chromium keeps the approved URL, including its original port and Host.
use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use pa_plugin_protocol::workspace::BrowserBridge;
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
const REFUSED: u8 = 1;
const SENT: u8 = 2;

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
    pub fn refused_before_send(&self) -> bool {
        self.traffic.load(Ordering::Relaxed) == REFUSED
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
        let connect = move || async move {
            let mut stream = TcpStream::connect(("127.0.0.1", route.port)).await.ok()?;
            stream.write_all(route.ticket.as_bytes()).await.ok()?;
            stream.write_u8(family).await.ok()?;
            stream.write_u16(remote).await.ok()?;
            (stream.read_u8().await.ok()? == 0).then_some(stream)
        };
        // Use this first channel for the document itself. A refused SSH
        // channel is reported before Chromium has sent any HTTP request.
        let first = timeout(Duration::from_secs(7), connect())
            .await
            .ok()
            .flatten()
            .ok_or(UNAVAILABLE)?;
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
                        None => match connect().await {
                            Some(stream) => stream,
                            None => {
                                traffic.fetch_or(REFUSED, Ordering::Relaxed);
                                return;
                            }
                        },
                    };
                    let mut channel = InspectWriter::new(channel, |_| {
                        traffic.fetch_or(SENT, Ordering::Relaxed);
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
