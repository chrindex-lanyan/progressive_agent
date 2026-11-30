//! Host-side temporary listener for one managed ingress launch.
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream::FuturesUnordered};
use pa_plugin_protocol::loopback as wire;
use std::{net::Ipv4Addr, time::Duration};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    process::ChildStdin,
    time::{Instant, sleep_until, timeout_at},
};
use uuid::Uuid;
use zeroize::Zeroizing;

const HANDSHAKE_SLOTS: usize = 8;
const PROOF_TIME: Duration = Duration::from_millis(750);
const ACCEPT_PERIOD: Duration = Duration::from_millis(10);

type Reader = BufReader<OwnedReadHalf>;

pub(super) struct Listener {
    socket: TcpListener,
    bootstrap: wire::Bootstrap,
}

impl Listener {
    pub(super) async fn bind(instance: Uuid) -> Result<Self> {
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .context("could not bind managed plugin loopback")?;
        let port = socket.local_addr()?.port();
        let nonce = wire::Secret::random()
            .map_err(|_| anyhow::anyhow!("plugin bootstrap randomness unavailable"))?;
        Ok(Self {
            socket,
            bootstrap: wire::Bootstrap {
                port,
                instance,
                nonce,
            },
        })
    }

    pub(super) async fn connect(self, mut stdin: ChildStdin) -> Result<(Reader, OwnedWriteHalf)> {
        {
            let bootstrap = Zeroizing::new(wire::encode_line(&self.bootstrap)?);
            stdin
                .write_all(&bootstrap)
                .await
                .context("cannot write managed plugin bootstrap")?;
            stdin
                .shutdown()
                .await
                .context("cannot close managed plugin bootstrap")?;
        }
        drop(stdin);
        self.accept().await
    }

    async fn accept(&self) -> Result<(Reader, OwnedWriteHalf)> {
        // Keep unauthenticated work in this future, not detached tasks. First
        // success or cancellation drops all losing sockets and the listener.
        let mut candidates = FuturesUnordered::new();
        let mut next_accept = Instant::now();
        loop {
            tokio::select! {
                biased;
                outcome = candidates.next(), if !candidates.is_empty() => {
                    if let Some(Ok(Ok(connection))) = outcome { return Ok(connection); }
                }
                result = async {
                    sleep_until(next_accept).await;
                    self.socket.accept().await
                }, if candidates.len() < HANDSHAKE_SLOTS => {
                    let (stream, remote) = result.context("plugin loopback accept failed")?;
                    let now = Instant::now();
                    next_accept = now + ACCEPT_PERIOD;
                    if remote.ip().is_loopback() {
                        candidates.push(timeout_at(now + PROOF_TIME, self.authenticate(stream)));
                    }
                }
            }
        }
    }

    async fn authenticate(&self, stream: TcpStream) -> Result<(Reader, OwnedWriteHalf)> {
        stream.set_nodelay(true)?;
        let (reader, mut writer) = stream.into_split();
        let mut input = BufReader::new(reader);
        let hello: wire::ClientHello = wire::decode_line(&wire::read_line(&mut input).await?)?;
        ensure!(
            hello.instance == self.bootstrap.instance && input.buffer().is_empty(),
            "plugin loopback hello rejected"
        );
        let challenge = wire::Secret::random()
            .map_err(|_| anyhow::anyhow!("plugin handshake randomness unavailable"))?;
        let proof = wire::host_proof(&self.bootstrap.nonce, &hello, &challenge);
        let message = wire::HostProof { challenge, proof };
        writer.write_all(&wire::encode_line(&message)?).await?;
        let reply: wire::ClientProof = wire::decode_line(&wire::read_line(&mut input).await?)?;
        ensure!(
            input.buffer().is_empty()
                && wire::verify_client(
                    &self.bootstrap.nonce,
                    &hello,
                    &message.challenge,
                    &reply.proof
                ),
            "plugin loopback authentication rejected"
        );
        Ok((input, writer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    fn hello(instance: Uuid) -> wire::ClientHello {
        wire::ClientHello {
            instance,
            challenge: wire::Secret::random().unwrap(),
        }
    }
    async fn socket(listener: &Listener) -> TcpStream {
        TcpStream::connect((Ipv4Addr::LOCALHOST, listener.bootstrap.port))
            .await
            .unwrap()
    }
    async fn prove(
        listener: &Listener,
        previous: Option<&wire::ClientProof>,
    ) -> (TcpStream, wire::ClientProof) {
        let stream = socket(listener).await;
        let hello = hello(listener.bootstrap.instance);
        let mut stream = BufReader::new(stream);
        let line = wire::encode_line(&hello).unwrap();
        // Fragment at ordinary network boundaries.
        stream.get_mut().write_all(&line[..12]).await.unwrap();
        stream.get_mut().write_all(&line[12..]).await.unwrap();
        let reply: wire::HostProof =
            wire::decode_line(&wire::read_line(&mut stream).await.unwrap()).unwrap();
        assert!(wire::verify_host(
            &listener.bootstrap.nonce,
            &hello,
            &reply.challenge,
            &reply.proof
        ));
        let proof = wire::ClientProof {
            proof: wire::client_proof(&listener.bootstrap.nonce, &hello, &reply.challenge),
        };
        stream
            .get_mut()
            .write_all(&wire::encode_line(previous.unwrap_or(&proof)).unwrap())
            .await
            .unwrap();
        (stream.into_inner(), proof)
    }

    #[tokio::test]
    async fn managed_loopback_accepts_live_child_without_waiting_for_stalled_hello() {
        let listener = Listener::bind(Uuid::new_v4()).await.unwrap();
        let slow = socket(&listener).await;
        let result = timeout(Duration::from_millis(500), async {
            let (accepted, (_, _)) = tokio::join!(listener.accept(), prove(&listener, None));
            accepted.unwrap();
        })
        .await;
        drop(slow);
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn managed_loopback_rejects_replayed_proof_and_wrong_instance_without_early_lockout() {
        use tokio::io::AsyncReadExt;
        let old = Listener::bind(Uuid::new_v4()).await.unwrap();
        let (_, (_, previous)) = tokio::join!(old.accept(), prove(&old, None));
        drop(old);
        let listener = Listener::bind(Uuid::new_v4()).await.unwrap();
        let clients = async {
            let mut wrong = socket(&listener).await;
            wrong
                .write_all(&wire::encode_line(&hello(Uuid::new_v4())).unwrap())
                .await
                .unwrap();
            assert_eq!(wrong.read(&mut [0u8; 1]).await.unwrap(), 0);
            let (mut replay, _) = prove(&listener, Some(&previous)).await;
            assert_eq!(replay.read(&mut [0u8; 1]).await.unwrap(), 0);
            let mut oversized = socket(&listener).await;
            oversized
                .write_all(&vec![b'x'; wire::MAX_LINE_BYTES])
                .await
                .unwrap();
            assert_eq!(oversized.read(&mut [0u8; 1]).await.unwrap(), 0);
            prove(&listener, None).await;
        };
        timeout(Duration::from_secs(2), async {
            let (accepted, ()) = tokio::join!(listener.accept(), clients);
            accepted.unwrap();
        })
        .await
        .unwrap();
    }
}
