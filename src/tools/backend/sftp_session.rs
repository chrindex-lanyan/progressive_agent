//! One bounded, serial SFTP v3 conversation. No SSH or authority decisions.
use super::sftp_v3::{self as wire, Attrs, Reply, ReplyKind, Request};
use super::*;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

const MAX_REQUESTS: u32 = 512;
const MAX_RECEIVED: usize = 1024 * 1024;

struct PendingTemp {
    path: String,
    handle: Option<Vec<u8>>,
}

pub(super) struct Session<R, W> {
    reader: R,
    writer: W,
    next_id: u32,
    received: usize,
    check: CheckRemoteSsh,
    authority: CheckRemoteSsh,
    pending_temp: Option<PendingTemp>,
    in_flight: bool,
    write_dirty: bool,
    read_dirty: bool,
}

#[cfg(test)]
#[path = "../../../tests/unit/tools/ssh_readonly.rs"]
mod tests;

enum OwnedReply {
    Handle(Vec<u8>),
    Attrs(Attrs),
    Names(Vec<(Vec<u8>, Attrs)>),
    Data(Vec<u8>),
    Status(u32),
}

pub(super) fn validate_path(path: &str) -> Result<(), ToolError> {
    if !path.starts_with('/')
        || path.len() > wire::MAX_PATH_BYTES
        || path.chars().any(|c| c.is_control() || c == '\\')
        || (path != "/"
            && path[1..]
                .split('/')
                .any(|p| p.is_empty() || p == "." || p == ".."))
    {
        return Err(format_err("invalid_ssh_path"));
    }
    Ok(())
}

fn protocol<T>(value: Result<T, wire::ProtocolError>) -> Result<T, ToolError> {
    value.map_err(|_| err("ssh_protocol_error"))
}
fn rejected(code: u32) -> ToolError {
    err(match code {
        2 => "ssh_not_found",
        3 => "ssh_permission_denied",
        10 => "ssh_no_such_path",
        11 => "ssh_file_exists",
        14 => "ssh_no_space",
        15 => "ssh_quota_exceeded",
        _ => "ssh_server_rejected",
    })
}

pub(super) fn kind(attrs: &Attrs) -> Result<&'static str, ToolError> {
    match attrs.permissions.map(|p| p & 0o170000) {
        Some(0o100000) => Ok("file"),
        Some(0o040000) => Ok("directory"),
        Some(0o120000) => Ok("symlink"),
        Some(0o010000) => Ok("fifo"),
        Some(0o020000) => Ok("character_device"),
        Some(0o060000) => Ok("block_device"),
        Some(0o140000) => Ok("socket"),
        _ => Err(err("ssh_type_unavailable")),
    }
}
fn attributes(attrs: Attrs) -> Result<Value, ToolError> {
    let mut result = json!({"type":kind(&attrs)?});
    if let Some(size) = attrs.size {
        result["size"] = json!(size);
    }
    if let Some((_, mtime)) = attrs.atime_mtime {
        result["mtime"] = json!(mtime);
    }
    Ok(result)
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Session<R, W> {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) async fn connect(
        reader: R,
        writer: W,
        check: CheckRemoteSsh,
    ) -> Result<Self, ToolError> {
        Self::connect_with_authority(reader, writer, check.clone(), check).await
    }

    pub(super) async fn connect_with_authority(
        reader: R,
        writer: W,
        check: CheckRemoteSsh,
        authority: CheckRemoteSsh,
    ) -> Result<Self, ToolError> {
        check()?;
        let mut session = Self {
            reader,
            writer,
            next_id: 1,
            received: 0,
            check,
            authority,
            pending_temp: None,
            in_flight: false,
            write_dirty: false,
            read_dirty: false,
        };
        session.write(&wire::encode_init()).await?;
        session.in_flight = true;
        let packet = session.frame().await?;
        session.in_flight = false;
        protocol(wire::decode_version(&packet))?;
        Ok(session)
    }
    async fn write(&mut self, bytes: &[u8]) -> Result<(), ToolError> {
        self.write_dirty = true;
        self.writer
            .write_all(bytes)
            .await
            .map_err(|_| err("ssh_transport_io"))?;
        self.writer
            .flush()
            .await
            .map_err(|_| err("ssh_transport_io"))?;
        self.write_dirty = false;
        Ok(())
    }
    async fn frame(&mut self) -> Result<Vec<u8>, ToolError> {
        self.read_dirty = true;
        let mut header = [0; 4];
        self.reader
            .read_exact(&mut header)
            .await
            .map_err(|_| err("ssh_transport_eof"))?;
        let size = protocol(wire::frame_payload_len(header))?;
        self.received = self
            .received
            .checked_add(size + 4)
            .ok_or_else(|| err("ssh_receive_limit"))?;
        if self.received > MAX_RECEIVED {
            return Err(err("ssh_receive_limit"));
        }
        let mut packet = vec![0; size];
        self.reader
            .read_exact(&mut packet)
            .await
            .map_err(|_| err("ssh_transport_eof"))?;
        self.read_dirty = false;
        Ok(packet)
    }
    async fn send_rpc(
        &mut self,
        request: Request<'_>,
        expected: ReplyKind,
    ) -> Result<OwnedReply, ToolError> {
        let id = self.next_id;
        if id > MAX_REQUESTS {
            return Err(err("ssh_request_limit"));
        }
        self.next_id += 1;
        self.write(&protocol(wire::encode_request(id, request))?)
            .await?;
        self.in_flight = true;
        let packet = self.frame().await?;
        self.in_flight = false;
        Ok(match protocol(wire::decode_reply(id, expected, &packet))? {
            Reply::Handle(handle) => OwnedReply::Handle(handle.to_vec()),
            Reply::Attrs(attrs) => OwnedReply::Attrs(attrs),
            Reply::Names(names) => OwnedReply::Names(
                names
                    .into_iter()
                    .map(|n| (n.filename.to_vec(), n.attrs))
                    .collect(),
            ),
            Reply::Data(bytes) => OwnedReply::Data(bytes.to_vec()),
            Reply::Status { code } => OwnedReply::Status(code),
        })
    }
    async fn rpc(
        &mut self,
        request: Request<'_>,
        expected: ReplyKind,
    ) -> Result<OwnedReply, ToolError> {
        (self.check)()?;
        self.send_rpc(request, expected).await
    }
    async fn cleanup_rpc(
        &mut self,
        request: Request<'_>,
        expected: ReplyKind,
    ) -> Result<OwnedReply, ToolError> {
        (self.authority)()?;
        self.send_rpc(request, expected).await
    }
    /// Bounded best-effort cleanup of an uncommitted `.pa-*.tmp` or `create_new`
    /// file after a non-revoked cancellation, timeout, or write error. If
    /// authorization was revoked, returns immediately without sending traffic.
    pub(super) async fn cleanup_pending_temp(&mut self) {
        let Some(pending) = self.pending_temp.take() else {
            return;
        };
        if (self.authority)().is_err() || self.write_dirty || self.read_dirty {
            return;
        }
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            if self.in_flight {
                if self.frame().await.is_err() {
                    return;
                }
                self.in_flight = false;
            }
            if let Some(handle) = pending.handle {
                if (self.authority)().is_err() {
                    return;
                }
                if self
                    .cleanup_rpc(Request::Close(&handle), ReplyKind::Close)
                    .await
                    .is_err()
                {
                    return;
                }
            }
            if (self.authority)().is_err() {
                return;
            }
            let _ = self
                .cleanup_rpc(Request::Remove(pending.path.as_bytes()), ReplyKind::Status)
                .await;
        })
        .await;
    }
    async fn handle(&mut self, request: Request<'_>) -> Result<Vec<u8>, ToolError> {
        match self.rpc(request, ReplyKind::Handle).await? {
            OwnedReply::Handle(handle) => Ok(handle),
            OwnedReply::Status(code) => Err(rejected(code)),
            _ => Err(err("ssh_protocol_error")),
        }
    }
    async fn attrs(&mut self, request: Request<'_>) -> Result<Attrs, ToolError> {
        match self.rpc(request, ReplyKind::Attrs).await? {
            OwnedReply::Attrs(attrs) => Ok(attrs),
            OwnedReply::Status(code) => Err(rejected(code)),
            _ => Err(err("ssh_protocol_error")),
        }
    }
    async fn close(&mut self, handle: &[u8]) -> Result<(), ToolError> {
        match self.rpc(Request::Close(handle), ReplyKind::Close).await? {
            OwnedReply::Status(0) => Ok(()),
            OwnedReply::Status(code) => Err(rejected(code)),
            _ => Err(err("ssh_protocol_error")),
        }
    }
    pub(super) async fn canonical(&mut self, path: &str) -> Result<String, ToolError> {
        match self
            .rpc(Request::Realpath(path.as_bytes()), ReplyKind::Names)
            .await?
        {
            OwnedReply::Names(names) if names.len() == 1 => {
                let name = String::from_utf8(
                    names
                        .into_iter()
                        .next()
                        .ok_or_else(|| err("ssh_protocol_error"))?
                        .0,
                )
                .map_err(|_| err("ssh_path_encoding"))?;
                validate_path(&name).map_err(|_| err("ssh_path_encoding"))?;
                Ok(name)
            }
            OwnedReply::Status(code) => Err(rejected(code)),
            _ => Err(err("ssh_protocol_error")),
        }
    }
    pub(super) async fn read(&mut self, path: &str, max: usize) -> Result<Value, ToolError> {
        let initial = self.attrs(Request::Lstat(path.as_bytes())).await?;
        if !matches!(kind(&initial)?, "file" | "symlink") {
            return Err(err("ssh_regular_file_required"));
        }
        let handle = self.handle(Request::OpenRead(path.as_bytes())).await?;
        let before = self.attrs(Request::Fstat(&handle)).await?;
        if kind(&before)? != "file" {
            return Err(err("ssh_regular_file_required"));
        }
        let size = before
            .size
            .ok_or_else(|| err("ssh_attributes_unavailable"))?;
        if size > max as u64 {
            return Err(err("ssh_file_too_large"));
        }
        let mut bytes = Vec::new();
        loop {
            let length = (max + 1 - bytes.len()).min(wire::MAX_READ_BYTES);
            match self
                .rpc(
                    Request::Read {
                        handle: &handle,
                        offset: bytes.len() as u64,
                        len: length as u32,
                    },
                    ReplyKind::Data { max_len: length },
                )
                .await?
            {
                OwnedReply::Status(1) => break,
                OwnedReply::Status(code) => return Err(rejected(code)),
                OwnedReply::Data(data) if !data.is_empty() => {
                    bytes.extend_from_slice(&data);
                    if bytes.len() > max {
                        return Err(err("ssh_file_too_large"));
                    }
                }
                _ => return Err(err("ssh_no_progress")),
            }
        }
        let after = self.attrs(Request::Fstat(&handle)).await?;
        if kind(&after)? != "file"
            || before.size != after.size
            || before.permissions != after.permissions
            || before.atime_mtime.map(|v| v.1) != after.atime_mtime.map(|v| v.1)
            || bytes.len() as u64 != size
        {
            return Err(err("ssh_file_changed"));
        }
        self.close(&handle).await?;
        let sha256 = hash(&bytes);
        let text = String::from_utf8(bytes).map_err(|_| err("ssh_utf8_required"))?;
        if text.contains('\0') {
            return Err(err("ssh_text_required"));
        }
        Ok(json!({"text":text,"bytes":size,"sha256":sha256,"attributes":attributes(after)?}))
    }
    pub(super) async fn list(
        &mut self,
        path: &str,
        mut result: Value,
        max: usize,
    ) -> Result<Value, ToolError> {
        let initial = self.attrs(Request::Lstat(path.as_bytes())).await?;
        if !matches!(kind(&initial)?, "directory" | "symlink") {
            return Err(err("ssh_directory_required"));
        }
        let handle = self.handle(Request::Opendir(path.as_bytes())).await?;
        result["entries"] = json!([]);
        result["truncated"] = json!(false);
        let mut seen = BTreeSet::new();
        let mut count = 0;
        'listing: loop {
            match self
                .rpc(Request::Readdir(&handle), ReplyKind::Names)
                .await?
            {
                OwnedReply::Status(1) => break,
                OwnedReply::Status(code) => return Err(rejected(code)),
                OwnedReply::Names(names) if !names.is_empty() => {
                    for (bytes, attrs) in names {
                        let name =
                            String::from_utf8(bytes).map_err(|_| err("ssh_name_encoding"))?;
                        if name == "." || name == ".." {
                            continue;
                        }
                        if name.is_empty()
                            || name.len() > wire::MAX_PATH_BYTES
                            || name
                                .chars()
                                .any(|c| c.is_control() || c == '/' || c == '\\')
                        {
                            return Err(err("ssh_name_encoding"));
                        }
                        if !seen.insert(name.clone()) {
                            return Err(err("ssh_duplicate_entry"));
                        }
                        if count == 256 {
                            result["truncated"] = json!(true);
                            break 'listing;
                        }
                        let mut entry = attributes(attrs)?;
                        entry["name"] = json!(name);
                        result["entries"]
                            .as_array_mut()
                            .ok_or_else(|| err("ssh_protocol_error"))?
                            .push(entry);
                        if serde_json::to_vec(&result)
                            .map_err(|_| err("ssh_output_limit"))?
                            .len()
                            > max
                        {
                            result["entries"]
                                .as_array_mut()
                                .ok_or_else(|| err("ssh_protocol_error"))?
                                .pop();
                            result["truncated"] = json!(true);
                            break 'listing;
                        }
                        count += 1;
                    }
                }
                _ => return Err(err("ssh_no_progress")),
            }
        }
        self.close(&handle).await?;
        Ok(result)
    }
    async fn status(&mut self, request: Request<'_>) -> Result<(), ToolError> {
        match self.rpc(request, ReplyKind::Status).await? {
            OwnedReply::Status(0) => Ok(()),
            OwnedReply::Status(code) => Err(rejected(code)),
            _ => Err(err("ssh_protocol_error")),
        }
    }
    async fn try_attrs(&mut self, request: Request<'_>) -> Result<Option<Attrs>, ToolError> {
        match self.rpc(request, ReplyKind::Attrs).await? {
            OwnedReply::Attrs(attrs) => Ok(Some(attrs)),
            // SFTP v3 uses NO_SUCH_FILE for a missing LSTAT target. Absence is
            // data here, not an error, so create_new and overwrite can differ.
            OwnedReply::Status(2) => Ok(None),
            OwnedReply::Status(code) => Err(rejected(code)),
            _ => Err(err("ssh_protocol_error")),
        }
    }
    async fn open_write(&mut self, path: &str) -> Result<Vec<u8>, ToolError> {
        self.handle(Request::OpenWrite {
            path: path.as_bytes(),
            flags: wire::OPEN_WRITE_CREATE_EXCL,
        })
        .await
    }
    async fn write_chunks(&mut self, handle: &[u8], content: &[u8]) -> Result<(), ToolError> {
        let mut offset = 0usize;
        while offset < content.len() {
            let end = (offset + wire::MAX_WRITE_BYTES).min(content.len());
            self.status(Request::Write {
                handle,
                offset: offset as u64,
                data: &content[offset..end],
            })
            .await?;
            offset = end;
        }
        Ok(())
    }
    async fn write_new(
        &mut self,
        path: &str,
        content: &[u8],
        permissions: Option<u32>,
        keep_pending_after_close: bool,
    ) -> Result<(), ToolError> {
        let handle = self.open_write(path).await?;
        self.pending_temp = Some(PendingTemp {
            path: path.to_owned(),
            handle: Some(handle.clone()),
        });
        let result = async {
            self.write_chunks(&handle, content).await?;
            if let Some(permissions) = permissions {
                self.status(Request::Fsetstat {
                    handle: &handle,
                    permissions: permissions & 0o0777,
                })
                .await?;
            }
            let attrs = self.attrs(Request::Fstat(&handle)).await?;
            if kind(&attrs)? != "file" || attrs.size != Some(content.len() as u64) {
                return Err(err("ssh_file_changed"));
            }
            self.close(&handle).await
        }
        .await;
        if result.is_ok() {
            if keep_pending_after_close {
                if let Some(pending) = &mut self.pending_temp {
                    pending.handle = None;
                }
            } else {
                self.pending_temp = None;
            }
        } else {
            // We created this name with EXCL, so removing it cannot delete a
            // pre-existing user file. Best-effort cleanup keeps a failed or
            // non-revoked cancelled write from leaving partial files behind.
            self.cleanup_pending_temp().await;
        }
        result
    }
    async fn verify_written(&mut self, path: &str, len: usize) -> Result<Attrs, ToolError> {
        let attrs = self
            .try_attrs(Request::Lstat(path.as_bytes()))
            .await?
            .ok_or_else(|| err("ssh_write_unverified"))?;
        if kind(&attrs)? != "file" || attrs.size != Some(len as u64) {
            return Err(err("ssh_write_unverified"));
        }
        Ok(attrs)
    }
    pub(super) async fn write_file(
        &mut self,
        path: &str,
        content: &[u8],
        create_new: bool,
        max: usize,
    ) -> Result<Value, ToolError> {
        validate_path(path)?;
        if content.len() > max {
            return Err(err("ssh_file_too_large"));
        }
        let initial = self.try_attrs(Request::Lstat(path.as_bytes())).await?;
        if create_new && initial.is_some() {
            return Err(err("ssh_file_exists"));
        }
        if let Some(attrs) = &initial
            && kind(attrs)? != "file"
        {
            return Err(err("ssh_regular_file_required"));
        }
        let permissions = initial
            .as_ref()
            .and_then(|attrs| attrs.permissions)
            .map(|mode| mode & 0o0777);
        let created = initial.is_none();
        if create_new {
            self.write_new(path, content, permissions, false).await?;
        } else {
            // The target name is replaced by a single posix-rename after the
            // complete content is written and closed, so a failed transfer does
            // not truncate or partially overwrite an existing file.
            let temp = format!("{path}.pa-{}.tmp", Uuid::new_v4().simple());
            validate_path(&temp)?;
            self.write_new(&temp, content, permissions, true).await?;
            match self
                .status(Request::PosixRename {
                    old: temp.as_bytes(),
                    new: path.as_bytes(),
                })
                .await
            {
                Ok(()) => self.pending_temp = None,
                Err(error) => {
                    self.cleanup_pending_temp().await;
                    return Err(error);
                }
            }
        }
        let attrs = self.verify_written(path, content.len()).await?;
        let canonical = self.canonical(path).await?;
        Ok(json!({
            "path": path,
            "canonical_path_observed": canonical,
            "observed_at": chrono::Utc::now().to_rfc3339(),
            "bytes": content.len(),
            "sha256": hash(content),
            "created": created,
            "attributes": attributes(attrs)?
        }))
    }
    pub(super) async fn shutdown(&mut self) -> Result<(), ToolError> {
        self.writer
            .shutdown()
            .await
            .map_err(|_| err("ssh_transport_io"))
    }
}
