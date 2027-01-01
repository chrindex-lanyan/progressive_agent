//! Both backends expose the same CDP page commands and events. WebView2
//! already addresses a single page, so it needs no browser Target session.
use super::*;
use crate::forward::Forward;
#[cfg(windows)]
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf},
    net::windows::named_pipe::{ClientOptions, NamedPipeClient},
};

pub(super) enum Connection {
    External {
        socket: Box<launch::Socket>,
        instance: launch::Instance,
    },
    #[cfg(windows)]
    Desktop {
        reader: Lines<BufReader<ReadHalf<NamedPipeClient>>>,
        writer: WriteHalf<NamedPipeClient>,
        view: String,
        forward: Option<Forward>,
    },
}

impl Connection {
    pub async fn open(
        dir: &Path,
        headless: bool,
        forward: Option<Forward>,
        proxy: &BrowserProxy,
    ) -> Result<Self> {
        #[cfg(windows)]
        if headless && let Some(token) = super::DESKTOP.get() {
            let name = format!(r"\\.\pipe\pa-browser-{}", &token[..16]);
            let client = connect(&name).await?;
            let (read, mut writer) = tokio::io::split(client);
            let mut reader = BufReader::new(read).lines();
            let request =
                json!({"token":token,"ports":forward.as_ref().map(Forward::ports),"proxy":proxy});
            writer
                .write_all(format!("{request}\n").as_bytes())
                .await
                .map_err(|_| CLOSED)?;
            let reply = reader
                .next_line()
                .await
                .map_err(|_| CLOSED)?
                .ok_or(CLOSED)?;
            let mut reply: Value = serde_json::from_str(&reply).map_err(|_| CLOSED)?;
            let Value::String(view) = reply["view"].take() else {
                return Err("browser_desktop_unavailable");
            };
            return Ok(Self::Desktop {
                reader,
                writer,
                view,
                forward,
            });
        }
        let (instance, socket) = launch::launch(dir, headless, forward, proxy).await?;
        Ok(Self::External {
            socket: Box::new(socket),
            instance,
        })
    }
    pub fn native_id(&self) -> Option<&str> {
        match self {
            Self::External { .. } => None,
            #[cfg(windows)]
            Self::Desktop { view, .. } => Some(view),
        }
    }
    pub fn headed(&self) -> bool {
        matches!(self,Self::External{instance,..} if instance.headed)
    }
    pub fn forward(&self) -> Option<&Forward> {
        match self {
            Self::External { instance, .. } => instance.forward.as_ref(),
            #[cfg(windows)]
            Self::Desktop { forward, .. } => forward.as_ref(),
        }
    }
    pub async fn send(&mut self, frame: Value) -> Result<()> {
        match self {
            Self::External { socket, .. } => socket
                .send(Message::Text(frame.to_string().into()))
                .await
                .map_err(|_| CLOSED),
            #[cfg(windows)]
            Self::Desktop { writer, .. } => writer
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .map_err(|_| CLOSED),
        }
    }
    pub async fn next(&mut self) -> Result<Message> {
        match self {
            Self::External { socket, .. } => socket.next().await.ok_or(CLOSED)?.map_err(|_| CLOSED),
            #[cfg(windows)]
            Self::Desktop { reader, .. } => Ok(Message::Text(
                reader
                    .next_line()
                    .await
                    .map_err(|_| CLOSED)?
                    .ok_or(CLOSED)?
                    .into(),
            )),
        }
    }
    pub async fn close(&mut self) {
        match self {
            Self::External { instance, .. } => {
                if timeout(Duration::from_secs(2), instance.child.wait())
                    .await
                    .is_err()
                {
                    let _ = instance.child.kill().await;
                }
            }
            #[cfg(windows)]
            Self::Desktop { writer, .. } => {
                let _ = writer.shutdown().await;
            }
        }
    }
}

// The listener replaces its pending instance after accepting a page.
// Concurrent launches may overlap this short gap. Page::open bounds the wait.
#[cfg(windows)]
async fn connect(name: &str) -> Result<NamedPipeClient> {
    const ERROR_PIPE_BUSY: i32 = 231;
    loop {
        match ClientOptions::new().open(name) {
            Ok(pipe) => return Ok(pipe),
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                tokio::time::sleep(Duration::from_millis(20)).await
            }
            Err(_) => return Err("browser_desktop_unavailable"),
        }
    }
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn waits_for_another_pipe_instance() {
    use tokio::net::windows::named_pipe::ServerOptions;
    let name = format!(r"\\.\pipe\pa-test-{}", uuid::Uuid::new_v4());
    let first = ServerOptions::new().create(&name).unwrap();
    let _occupied = ClientOptions::new().open(&name).unwrap();
    first.connect().await.unwrap();
    let pending = connect(&name);
    tokio::pin!(pending);
    assert!(
        timeout(Duration::from_millis(25), &mut pending)
            .await
            .is_err()
    );
    let _next = ServerOptions::new().create(&name).unwrap();
    timeout(Duration::from_secs(1), pending)
        .await
        .unwrap()
        .unwrap();
}
