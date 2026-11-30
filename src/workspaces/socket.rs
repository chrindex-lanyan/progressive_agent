//! The pathname is published in the locked, pinned registry directory.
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
fn uid() -> u32 {
    nix::unistd::Uid::effective().as_raw()
}

pub(super) fn is_same_uid(stream: &UnixStream) -> bool {
    stream.peer_cred().is_ok_and(|peer| peer.uid() == uid())
}

pub(super) struct Socket {
    pub path: PathBuf,
    // The descriptor prevents ancestor rename or symlink substitution from
    // redirecting bind/chmod/cleanup to a different directory.
    _parent: File,
    pinned: PathBuf,
    identity: (u64, u64),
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

pub(super) async fn bind(registry: &Registry) -> anyhow::Result<(UnixListener, Socket)> {
    let parent = registry.socket_directory()?;
    let path = registry.data.join(NAME);
    // The public path must fit sockaddr_un even though we bind via the fd.
    // Configuration validation normally rejects an over-long layout earlier
    // with a bounded message; keep the failure actionable if the registry path
    // changed after validation.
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
            // The registry lock excludes another supported Core process. Do
            // not unlink an unrelated live socket, even under this UID.
            match tokio::time::timeout(Duration::from_secs(1), UnixStream::connect(&pinned)).await {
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
