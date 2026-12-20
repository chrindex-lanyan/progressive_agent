//! The pathname is published in the locked, pinned registry directory.
//!
//! On Linux this binds a private same-UID `AF_UNIX` socket (`workspaces.sock`).
//! On Windows this binds a `127.0.0.1:0` loopback TCP listener and publishes a
//! private descriptor file (`workspaces.sock`) carrying `{port, token}`; every
//! client connection must present that one-time 256-bit token as its first line.

use super::Registry;

#[cfg(target_os = "linux")]
mod imp {
    use super::Registry;
    use std::{
        fs::{self, File, Metadata, Permissions},
        io,
        os::{
            fd::AsRawFd,
            unix::{
                fs::{FileTypeExt, MetadataExt, PermissionsExt},
                net::SocketAddr,
            },
        },
        path::{Path, PathBuf},
        time::Duration,
    };
    use tokio::net::{UnixListener, UnixStream};

    const NAME: &str = "workspaces.sock";

    pub(in crate::workspaces) type Listener = UnixListener;
    pub(in crate::workspaces) type Stream = UnixStream;

    fn uid() -> u32 {
        nix::unistd::Uid::effective().as_raw()
    }

    pub(in crate::workspaces) fn is_same_uid(stream: &UnixStream) -> bool {
        stream.peer_cred().is_ok_and(|peer| peer.uid() == uid())
    }

    pub(in crate::workspaces) fn peer_pid(stream: &UnixStream) -> Option<u32> {
        stream
            .peer_cred()
            .ok()
            .and_then(|p| p.pid())
            .and_then(|p| u32::try_from(p).ok())
    }

    pub(in crate::workspaces) struct Socket {
        pub path: PathBuf,
        // The descriptor prevents ancestor rename or symlink substitution from
        // redirecting bind/chmod/cleanup to a different directory.
        _parent: File,
        pinned: PathBuf,
        identity: (u64, u64),
    }

    impl Socket {
        pub(in crate::workspaces) fn auth_token(&self) -> Option<String> {
            None
        }
    }

    fn identity(metadata: &Metadata) -> (u64, u64) {
        (metadata.dev(), metadata.ino())
    }

    fn owned_socket(path: &Path) -> io::Result<Metadata> {
        let md = fs::symlink_metadata(path)?;
        if !md.file_type().is_socket() || md.uid() != uid() || md.nlink() != 1 {
            return Err(io::Error::other("invalid existing workspaces socket entry"));
        }
        Ok(md)
    }

    impl Drop for Socket {
        fn drop(&mut self) {
            if owned_socket(&self.pinned).is_ok_and(|md| identity(&md) == self.identity) {
                let _ = fs::remove_file(&self.pinned);
            }
        }
    }

    pub(in crate::workspaces) async fn authenticate_reader(
        _reader: &mut (impl tokio::io::AsyncBufReadExt + Unpin),
        _expected_token: Option<&str>,
    ) -> bool {
        true
    }

    pub(in crate::workspaces) async fn bind(
        registry: &Registry,
    ) -> anyhow::Result<(Listener, Socket)> {
        let parent = registry.socket_directory()?;
        let path = registry.data.join(NAME);
        SocketAddr::from_pathname(&path).map_err(|_| {
            anyhow::anyhow!(
                "workspaces socket path is too long: {} is {} bytes, above the AF_UNIX limit of 107 bytes; move the data directory to a shorter absolute path or set a shorter [workspaces].data_dir",
                path.display(),
                path.as_os_str().len()
            )
        })?;
        let pinned = PathBuf::from(format!("/proc/self/fd/{}/{}", parent.as_raw_fd(), NAME));
        match owned_socket(&pinned) {
            Ok(md) => {
                match tokio::time::timeout(Duration::from_secs(1), UnixStream::connect(&pinned))
                    .await
                {
                    Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => {}
                    _ => anyhow::bail!("workspaces socket is in use"),
                }
                anyhow::ensure!(
                    owned_socket(&pinned).is_ok_and(|current| identity(&current) == identity(&md)),
                    "workspaces socket changed at startup"
                );
                fs::remove_file(&pinned)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let listener = UnixListener::bind(&pinned)?;
        let socket = Socket {
            path,
            _parent: parent,
            identity: identity(&owned_socket(&pinned)?),
            pinned,
        };
        fs::set_permissions(&socket.pinned, Permissions::from_mode(0o600))?;
        registry.verify_private_dirs()?;
        let identity_matches = owned_socket(&socket.path)
            .is_ok_and(|md| identity(&md) == socket.identity && md.mode() & 0o777 == 0o600);
        anyhow::ensure!(identity_matches, "workspaces socket path is not private");
        Ok((listener, socket))
    }
}

#[cfg(windows)]
mod imp {
    use super::Registry;
    use serde::{Deserialize, Serialize};
    use std::{
        fs,
        io::{self, Write},
        net::{Ipv4Addr, SocketAddr, SocketAddrV4},
        path::{Path, PathBuf},
        time::Duration,
    };
    use tokio::{
        io::AsyncBufReadExt,
        net::{TcpListener, TcpStream},
    };
    use uuid::Uuid;

    const NAME: &str = "workspaces.sock";
    const AUTH_TIMEOUT: Duration = Duration::from_secs(5);
    const MAX_AUTH_LINE: usize = 1024;

    pub(in crate::workspaces) type Listener = TcpListener;
    pub(in crate::workspaces) type Stream = TcpStream;

    #[derive(Serialize, Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    struct Descriptor {
        version: u32,
        port: u16,
        token: String,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct AuthFrame {
        pa_workspace_auth: String,
    }

    pub(in crate::workspaces) fn is_same_uid(stream: &TcpStream) -> bool {
        stream.peer_addr().is_ok_and(|addr| addr.ip().is_loopback())
    }

    pub(in crate::workspaces) fn peer_pid(_stream: &TcpStream) -> Option<u32> {
        None
    }

    pub(in crate::workspaces) struct Socket {
        pub path: PathBuf,
        port: u16,
        token: String,
    }

    impl Socket {
        pub(in crate::workspaces) fn auth_token(&self) -> Option<String> {
            Some(self.token.clone())
        }
    }

    fn read_descriptor(path: &Path) -> io::Result<Descriptor> {
        use std::io::Read;

        let file = crate::platform::open_no_follow_read(path)?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || crate::platform::is_reparse_point(&meta)
            || meta.len() > 2048
            || crate::platform::file_hard_link_count(&file)? != 1
        {
            return Err(io::Error::other("invalid workspaces endpoint descriptor"));
        }
        crate::platform::verify_private_handle_security(&file, false)
            .map_err(|_| io::Error::other("insecure workspaces endpoint descriptor"))?;
        let mut bytes = Vec::new();
        file.take(2049).read_to_end(&mut bytes)?;
        if bytes.len() > 2048 {
            return Err(io::Error::other("invalid workspaces endpoint descriptor"));
        }
        let desc: Descriptor = serde_json::from_slice(&bytes)
            .map_err(|_| io::Error::other("malformed workspaces endpoint descriptor"))?;
        if desc.version != 1 || desc.port == 0 || desc.token.len() < 32 {
            return Err(io::Error::other("invalid workspaces endpoint descriptor"));
        }
        Ok(desc)
    }

    impl Drop for Socket {
        fn drop(&mut self) {
            if let Ok(current) = read_descriptor(&self.path)
                && current.port == self.port
                && current.token == self.token
            {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        let diff = a
            .iter()
            .zip(b.iter())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y));
        std::hint::black_box(diff) == 0
    }

    pub(in crate::workspaces) async fn authenticate_reader(
        reader: &mut (impl AsyncBufReadExt + Unpin),
        expected_token: Option<&str>,
    ) -> bool {
        let Some(expected) = expected_token else {
            return false;
        };
        let read_line = async {
            let mut buf = Vec::new();
            loop {
                let Ok(available) = reader.fill_buf().await else {
                    return None;
                };
                if available.is_empty() {
                    return None;
                }
                let newline = available.iter().position(|b| *b == b'\n');
                let count = newline.unwrap_or(available.len());
                if buf.len().saturating_add(count) > MAX_AUTH_LINE {
                    return None;
                }
                buf.extend_from_slice(&available[..count]);
                reader.consume(count + usize::from(newline.is_some()));
                if newline.is_some() {
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                    return Some(buf);
                }
            }
        };
        let Ok(Some(line)) = tokio::time::timeout(AUTH_TIMEOUT, read_line).await else {
            return false;
        };
        let Ok(frame) = serde_json::from_slice::<AuthFrame>(&line) else {
            return false;
        };
        constant_time_eq(frame.pa_workspace_auth.as_bytes(), expected.as_bytes())
    }

    pub(in crate::workspaces) async fn bind(
        registry: &Registry,
    ) -> anyhow::Result<(Listener, Socket)> {
        let dir = registry.verified_data_dir()?;
        let path = dir.join(NAME);
        // `bind` is only called while the caller holds the registry's exclusive
        // `registry.lock` (`Registry::open` takes it with `try_lock` and keeps
        // it until the last Registry reference drops), so a leftover descriptor
        // cannot belong to another live Core. Treat it as stale and overwrite it
        // below; probing its port could mistake an unrelated local listener on a
        // reused port for a live Core and permanently block startup.
        let listener =
            TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))).await?;
        let port = listener.local_addr()?.port();
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let bytes = serde_json::to_vec(&Descriptor {
            version: 1,
            port,
            token: token.clone(),
        })?;
        let tmp = dir.join(format!(".workspaces-sock-{}.tmp", Uuid::new_v4()));
        let persist = (|| -> io::Result<()> {
            let mut file = crate::platform::create_private_file(&tmp, false)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            crate::platform::replace_file(&tmp, &path)
        })();
        if let Err(error) = persist {
            let _ = fs::remove_file(&tmp);
            return Err(error.into());
        }
        registry.verify_private_dirs()?;
        Ok((listener, Socket { path, port, token }))
    }
}

pub(super) use imp::{Stream, authenticate_reader, bind, is_same_uid, peer_pid};

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::fs;
    use tokio::{
        io::{AsyncWriteExt, BufReader},
        net::TcpStream,
    };

    #[tokio::test]
    async fn loopback_socket_publishes_descriptor_and_enforces_token_handshake() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        let registry = Registry::open(&data, Vec::new(), Vec::new(), None).unwrap();

        let (listener, socket) = bind(&registry).await.unwrap();
        assert!(socket.path.is_file());
        let token = socket.auth_token().expect("windows socket carries token");
        assert_eq!(token.len(), 64);

        let desc: serde_json::Value =
            serde_json::from_slice(&fs::read(&socket.path).unwrap()).unwrap();
        let port = desc["port"].as_u64().unwrap() as u16;
        assert_eq!(desc["version"], 1);
        assert_eq!(desc["token"], token);

        // 1. Wrong token is rejected.
        let bad_client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let (server_bad, _) = listener.accept().await.unwrap();
        assert!(is_same_uid(&server_bad));
        let mut bad_client = bad_client;
        bad_client
            .write_all(b"{\"pa_workspace_auth\":\"wrong\"}\n")
            .await
            .unwrap();
        let mut server_bad_reader = BufReader::new(server_bad);
        assert!(!authenticate_reader(&mut server_bad_reader, Some(&token)).await);

        // 2. Missing auth envelope (plain JSON-RPC) is rejected.
        let mut unauth_client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let (server_unauth, _) = listener.accept().await.unwrap();
        unauth_client
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"workbench.info\"}\n")
            .await
            .unwrap();
        let mut server_unauth_reader = BufReader::new(server_unauth);
        assert!(!authenticate_reader(&mut server_unauth_reader, Some(&token)).await);

        // 3. Valid token succeeds and leaves subsequent bytes intact for JSON-RPC framing.
        let mut good_client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let (server_good, _) = listener.accept().await.unwrap();
        let auth_line = format!("{{\"pa_workspace_auth\":\"{token}\"}}\n{{\"ping\":1}}\n");
        good_client.write_all(auth_line.as_bytes()).await.unwrap();
        let mut server_good_reader = BufReader::new(server_good);
        assert!(authenticate_reader(&mut server_good_reader, Some(&token)).await);
        let next = super::super::worker::read_frame(&mut server_good_reader)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next, br#"{"ping":1}"#);

        // 4. Dropping socket cleans up the descriptor file.
        let sock_path = socket.path.clone();
        drop(socket);
        assert!(!sock_path.exists());
    }

    #[tokio::test]
    async fn stale_descriptor_with_reused_port_is_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        let registry = Registry::open(&data, Vec::new(), Vec::new(), None).unwrap();

        // Simulate a crash-left descriptor whose recorded port is now held by
        // an unrelated local listener before the next Core starts.
        let decoy = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let decoy_port = decoy.local_addr().unwrap().port();
        let path = registry.data.join("workspaces.sock");
        let stale = serde_json::json!({
            "version": 1,
            "port": decoy_port,
            "token": "a".repeat(64),
        });
        fs::write(&path, serde_json::to_vec(&stale).unwrap()).unwrap();

        let (_listener, socket) = bind(&registry).await.unwrap();
        assert_eq!(socket.path, path);
        let current: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let new_port = current["port"].as_u64().unwrap();
        assert_ne!(new_port, u64::from(decoy_port));
        assert_eq!(current["token"], socket.auth_token().unwrap());
    }
}
