//! Managed control socket for the WebUI child, not the browser or workspace socket.
use super::{Bridge, FrameError, OutputFrame, QUEUE_LIMIT, WRITE_TIMEOUT};
use anyhow::{Context, anyhow, ensure};
use pa_plugin_protocol::{self as wire, loopback as auth};
use std::{
    ffi::OsStr,
    io::{self, Read},
    net::{Ipv4Addr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpStream, tcp::OwnedReadHalf},
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroize::Zeroizing;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn selected(value: Option<&OsStr>) -> anyhow::Result<bool> {
    match value {
        None => Ok(false),
        Some(value) if value == OsStr::new(auth::MODE) => Ok(true),
        Some(_) => Err(anyhow!("invalid managed ingress transport selector")),
    }
}

#[cfg(unix)]
fn bootstrap_stdin() -> io::Result<std::fs::File> {
    use std::os::fd::AsFd;
    Ok(std::fs::File::from(
        std::io::stdin().as_fd().try_clone_to_owned()?,
    ))
}

#[cfg(windows)]
fn bootstrap_stdin() -> io::Result<std::fs::File> {
    use std::os::windows::io::AsHandle;
    Ok(std::fs::File::from(
        std::io::stdin().as_handle().try_clone_to_owned()?,
    ))
}

fn read_bootstrap(mut input: impl Read) -> anyhow::Result<auth::Bootstrap> {
    // Do not buffer beyond LF or use the stdio global buffer for the secret.
    let mut line = Zeroizing::new([0; auth::MAX_LINE_BYTES]);
    for end in 1..=line.len() {
        input.read_exact(&mut line[end - 1..end])?;
        if line[end - 1] == b'\n' {
            let bootstrap = auth::decode_line::<auth::Bootstrap>(&line[..end])?;
            ensure!(bootstrap.valid(), "invalid bootstrap parameters");
            return Ok(bootstrap);
        }
    }
    Err(anyhow!("bootstrap record exceeds limit"))
}

async fn receive_bootstrap() -> anyhow::Result<auth::Bootstrap> {
    let (send, receive) = oneshot::channel();
    // Detached native thread, never joined. A stuck pipe must not delay runtime
    // teardown. Only the parsed record (not its serialized credential) crosses threads.
    std::thread::Builder::new()
        .name("webui-bootstrap".into())
        .spawn(move || {
            let result = bootstrap_stdin()
                .ok()
                .and_then(|stdin| read_bootstrap(stdin).ok());
            let _ = send.send(result);
        })
        .context("could not start bootstrap reader")?;
    receive
        .await
        .ok()
        .flatten()
        .context("bootstrap record rejected")
}

async fn authenticate(
    bootstrap: auth::Bootstrap,
) -> anyhow::Result<(BufReader<OwnedReadHalf>, tokio::net::tcp::OwnedWriteHalf)> {
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, bootstrap.port);
    let stream = TcpStream::connect(address)
        .await
        .context("managed loopback connect failed")?;
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let hello = auth::ClientHello {
        instance: bootstrap.instance,
        challenge: auth::Secret::random()
            .map_err(|_| anyhow!("could not create handshake challenge"))?,
    };
    writer.write_all(&auth::encode_line(&hello)?).await?;
    let line = auth::read_line(&mut reader).await?;
    let proof = auth::decode_line::<auth::HostProof>(&line)?;
    ensure!(
        reader.buffer().is_empty(),
        "unexpected data before authentication"
    );
    ensure!(
        auth::verify_host(&bootstrap.nonce, &hello, &proof.challenge, &proof.proof),
        "managed loopback host proof rejected"
    );
    let reply = auth::ClientProof {
        proof: auth::client_proof(&bootstrap.nonce, &hello, &proof.challenge),
    };
    drop(bootstrap);
    writer.write_all(&auth::encode_line(&reply)?).await?;
    Ok((reader, writer))
}

async fn read_frame(
    reader: &mut (impl AsyncBufRead + Unpin),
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
        if frame.len() + count > wire::MAX_FRAME_BYTES {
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

type Input = mpsc::Receiver<Result<Vec<u8>, FrameError>>;

pub(super) async fn start(
    stop: CancellationToken,
) -> anyhow::Result<(Arc<Bridge>, Input, Uuid, JoinHandle<()>)> {
    let (mut reader, mut writer, instance) = tokio::select! {
        _ = stop.cancelled() => return Err(anyhow!("managed loopback startup cancelled")),
        result = tokio::time::timeout(STARTUP_TIMEOUT, async {
            let bootstrap = receive_bootstrap().await?;
            let instance = bootstrap.instance;
            let (reader, writer) = authenticate(bootstrap).await?;
            Ok::<_, anyhow::Error>((reader, writer, instance))
        }) => result.context("managed loopback handshake timed out")??,
    };
    let (send, input) = mpsc::channel(16);
    let (output, mut queued) = mpsc::channel::<OutputFrame>(QUEUE_LIMIT);
    let bridge = Bridge::new(output, stop);
    let socket_bridge = bridge.clone();
    let task = tokio::spawn(async move {
        let stop = &socket_bridge.stop;
        let _cancel_on_drop = stop.clone().drop_guard();
        let read = async move {
            loop {
                let frame = tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    result = read_frame(&mut reader) => match result {
                        Ok(Some(frame)) => Ok(frame),
                        Ok(None) => break,
                        Err(error) => Err(error),
                    },
                };
                let last = frame.is_err();
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    result = send.send(frame) => if result.is_err() || last { break; },
                }
            }
            // Close the queue on EOF rather than cancelling before its consumer
            // sees confirmed responses already ahead of EOF. The consumer
            // disconnects once it has drained these bounded frames.
        };
        let write = async {
            loop {
                let frame = tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    frame = queued.recv() => match frame { Some(frame) => frame, None => break },
                };
                let result = tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    result = tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(&frame.bytes)) => {
                        if matches!(result, Ok(Ok(()))) { Ok(()) } else { Err(()) }
                    },
                };
                let _ = frame.flushed.send(result);
                if result.is_err() {
                    break;
                }
            }
            socket_bridge.disconnect();
        };
        tokio::join!(read, write);
    });
    Ok((bridge, input, instance, task))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn bootstrap_limits_include_lf_and_do_not_read_past_it() {
        let bootstrap = auth::Bootstrap {
            port: 1234,
            instance: Uuid::new_v4(),
            nonce: auth::Secret::random().unwrap(),
        };
        let mut bytes = Zeroizing::new(auth::encode_line(&bootstrap).unwrap());
        assert_eq!(bytes.pop(), Some(b'\n'));
        bytes.resize(auth::MAX_LINE_BYTES - 1, b' ');
        assert!(read_bootstrap(&bytes[..]).is_err());
        bytes.extend_from_slice(b"\nx");
        let mut input = Cursor::new(&bytes[..]);
        assert_eq!(
            read_bootstrap(&mut input).unwrap().instance,
            bootstrap.instance
        );
        assert_eq!(input.position(), auth::MAX_LINE_BYTES as u64);
        bytes[auth::MAX_LINE_BYTES - 1] = b' ';
        bytes[auth::MAX_LINE_BYTES] = b'\n';
        assert!(read_bootstrap(&bytes[..]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_selector_is_not_absence() {
        use std::os::unix::ffi::OsStrExt;
        assert!(selected(Some(OsStr::from_bytes(b"\xff"))).is_err());
    }
}
