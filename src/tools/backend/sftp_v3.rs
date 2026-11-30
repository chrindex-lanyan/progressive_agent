//! Bounded SFTP v3 wire codec. No I/O, authentication, or path authority policy.
//!
//! Based on draft-ietf-secsh-filexfer-02. All replies borrow their packet;
//! callers own framing, request sequencing, cancellation and EOF semantics.

pub(crate) const MAX_PACKET_BYTES: usize = 65_536;
pub(crate) const MAX_PATH_BYTES: usize = 4_096;
pub(crate) const MAX_HANDLE_BYTES: usize = 256;
pub(crate) const MAX_READ_BYTES: usize = 32_768;
pub(crate) const MAX_WRITE_BYTES: usize = 32_768;
/// SSH_FXF_WRITE | SSH_FXF_CREAT | SSH_FXF_EXCL: create a new file and fail if it exists.
pub(crate) const OPEN_WRITE_CREATE_EXCL: u32 = 0x0000_0002 | 0x0000_0008 | 0x0000_0020;
const MAX_NAMES: usize = MAX_PACKET_BYTES / 12;
const MAX_EXTENSIONS: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProtocolError {
    InvalidLength,
    InvalidId,
    InvalidPath,
    InvalidHandle,
    InvalidReadLength,
    InvalidWriteLength,
    InvalidWriteFlags,
    UnexpectedType,
    UnsupportedVersion,
    UnknownAttributeFlags,
    Truncated,
    TrailingBytes,
    TooManyEntries,
    UnexpectedSuccess,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Request<'a> {
    Realpath(&'a [u8]),
    Lstat(&'a [u8]),
    OpenRead(&'a [u8]),
    OpenWrite {
        path: &'a [u8],
        flags: u32,
    },
    Fstat(&'a [u8]),
    Read {
        handle: &'a [u8],
        offset: u64,
        len: u32,
    },
    Write {
        handle: &'a [u8],
        offset: u64,
        data: &'a [u8],
    },
    Fsetstat {
        handle: &'a [u8],
        permissions: u32,
    },
    Close(&'a [u8]),
    Opendir(&'a [u8]),
    Readdir(&'a [u8]),
    Remove(&'a [u8]),
    PosixRename {
        old: &'a [u8],
        new: &'a [u8],
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplyKind {
    Handle,
    Attrs,
    Names,
    Data { max_len: usize },
    Close,
    Status,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Attrs {
    pub(crate) size: Option<u64>,
    pub(crate) uid_gid: Option<(u32, u32)>,
    pub(crate) permissions: Option<u32>,
    pub(crate) atime_mtime: Option<(u32, u32)>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Name<'a> {
    pub(crate) filename: &'a [u8],
    pub(crate) attrs: Attrs,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reply<'a> {
    Handle(&'a [u8]),
    Attrs(Attrs),
    Names(Vec<Name<'a>>),
    Data(&'a [u8]),
    Status { code: u32 },
}

pub(crate) fn encode_init() -> [u8; 9] {
    [0, 0, 0, 5, 1, 0, 0, 0, 3]
}

pub(crate) fn frame_payload_len(header: [u8; 4]) -> Result<usize, ProtocolError> {
    let len =
        usize::try_from(u32::from_be_bytes(header)).map_err(|_| ProtocolError::InvalidLength)?;
    if len == 0 || len > MAX_PACKET_BYTES {
        return Err(ProtocolError::InvalidLength);
    }
    Ok(len)
}

pub(crate) fn encode_request(id: u32, request: Request<'_>) -> Result<Vec<u8>, ProtocolError> {
    if id == 0 {
        return Err(ProtocolError::InvalidId);
    }
    // SSH_FXP_EXTENDED posix-rename@openssh.com carries the extension name
    // and two path strings; it atomically replaces an existing target.
    if let Request::PosixRename { old, new } = request {
        for path in [old, new] {
            if path.len() > MAX_PATH_BYTES || path.contains(&0) {
                return Err(ProtocolError::InvalidPath);
            }
        }
        let name = b"posix-rename@openssh.com";
        let body_len = 5usize
            .checked_add(4 + name.len())
            .and_then(|n| n.checked_add(4 + old.len()))
            .and_then(|n| n.checked_add(4 + new.len()))
            .filter(|&n| n <= MAX_PACKET_BYTES)
            .ok_or(ProtocolError::InvalidLength)?;
        let mut out = Vec::with_capacity(body_len + 4);
        out.extend_from_slice(
            &u32::try_from(body_len)
                .map_err(|_| ProtocolError::InvalidLength)?
                .to_be_bytes(),
        );
        out.push(200);
        out.extend_from_slice(&id.to_be_bytes());
        for value in [name.as_slice(), old, new] {
            out.extend_from_slice(
                &u32::try_from(value.len())
                    .map_err(|_| ProtocolError::InvalidLength)?
                    .to_be_bytes(),
            );
            out.extend_from_slice(value);
        }
        return Ok(out);
    }
    let (kind, field, extra, is_path) = match request {
        Request::Realpath(path) => (16, path, 0, true),
        Request::Lstat(path) => (7, path, 0, true),
        Request::OpenRead(path) => (3, path, 8, true),
        Request::OpenWrite { path, flags } => {
            if flags != OPEN_WRITE_CREATE_EXCL {
                return Err(ProtocolError::InvalidWriteFlags);
            }
            (3, path, 8, true)
        }
        Request::Fstat(handle) => (8, handle, 0, false),
        Request::Read { handle, len, .. } => {
            let len = usize::try_from(len).map_err(|_| ProtocolError::InvalidReadLength)?;
            validate_read_len(len)?;
            (5, handle, 12, false)
        }
        Request::Write {
            handle,
            data,
            offset: _,
            ..
        } => {
            if data.is_empty() || data.len() > MAX_WRITE_BYTES {
                return Err(ProtocolError::InvalidWriteLength);
            }
            let extra = 8usize
                .checked_add(4 + data.len())
                .ok_or(ProtocolError::InvalidLength)?;
            (6, handle, extra, false)
        }
        Request::Fsetstat { handle, .. } => (10, handle, 8, false),
        Request::Close(handle) => (4, handle, 0, false),
        Request::Opendir(path) => (11, path, 0, true),
        Request::Readdir(handle) => (12, handle, 0, false),
        Request::Remove(path) => (13, path, 0, true),
        Request::PosixRename { .. } => unreachable!(),
    };
    if is_path {
        // Empty and non-UTF8 paths are protocol facts, not authorization decisions.
        if field.len() > MAX_PATH_BYTES || field.contains(&0) {
            return Err(ProtocolError::InvalidPath);
        }
    } else if field.len() > MAX_HANDLE_BYTES {
        return Err(ProtocolError::InvalidHandle);
    }
    let body_len = 9usize
        .checked_add(field.len())
        .and_then(|n| n.checked_add(extra))
        .filter(|&n| n <= MAX_PACKET_BYTES)
        .ok_or(ProtocolError::InvalidLength)?;
    let wire_len = u32::try_from(body_len).map_err(|_| ProtocolError::InvalidLength)?;
    let field_len = u32::try_from(field.len()).map_err(|_| ProtocolError::InvalidLength)?;
    let capacity = body_len
        .checked_add(4)
        .ok_or(ProtocolError::InvalidLength)?;
    let mut out = Vec::with_capacity(capacity);
    out.extend_from_slice(&wire_len.to_be_bytes());
    out.push(kind);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&field_len.to_be_bytes());
    out.extend_from_slice(field);
    match request {
        Request::OpenRead(_) => {
            out.extend_from_slice(&1u32.to_be_bytes()); // SSH_FXF_READ only
            out.extend_from_slice(&0u32.to_be_bytes()); // no attributes
        }
        Request::OpenWrite { flags, .. } => {
            out.extend_from_slice(&flags.to_be_bytes());
            out.extend_from_slice(&0u32.to_be_bytes()); // no create attributes
        }
        Request::Read { offset, len, .. } => {
            out.extend_from_slice(&offset.to_be_bytes());
            out.extend_from_slice(&len.to_be_bytes());
        }
        Request::Write { offset, data, .. } => {
            out.extend_from_slice(&offset.to_be_bytes());
            out.extend_from_slice(
                &u32::try_from(data.len())
                    .map_err(|_| ProtocolError::InvalidLength)?
                    .to_be_bytes(),
            );
            out.extend_from_slice(data);
        }
        Request::Fsetstat { permissions, .. } => {
            out.extend_from_slice(&4u32.to_be_bytes()); // SSH_FILEXFER_ATTR_PERMISSIONS
            out.extend_from_slice(&permissions.to_be_bytes());
        }
        _ => {}
    }
    Ok(out)
}

pub(crate) fn decode_version(payload: &[u8]) -> Result<(), ProtocolError> {
    let mut input = Cursor::packet(payload)?;
    if input.byte()? != 2 {
        return Err(ProtocolError::UnexpectedType);
    }
    if input.u32()? != 3 {
        return Err(ProtocolError::UnsupportedVersion);
    }
    let mut pairs = 0;
    while input.remaining() != 0 {
        if pairs == MAX_EXTENSIONS {
            return Err(ProtocolError::TooManyEntries);
        }
        input.string(MAX_PACKET_BYTES)?;
        input.string(MAX_PACKET_BYTES)?;
        pairs += 1;
    }
    input.finish()
}

pub(crate) fn decode_reply(
    id: u32,
    expected: ReplyKind,
    payload: &[u8],
) -> Result<Reply<'_>, ProtocolError> {
    if id == 0 {
        return Err(ProtocolError::InvalidId);
    }
    if let ReplyKind::Data { max_len } = expected {
        validate_read_len(max_len)?;
    }
    let mut input = Cursor::packet(payload)?;
    let kind = input.byte()?;
    if input.u32()? != id {
        return Err(ProtocolError::InvalidId);
    }
    let reply = match (kind, expected) {
        (101, _) => {
            let code = input.u32()?;
            // Validate but never expose server-controlled diagnostics or language.
            input.string(MAX_PACKET_BYTES)?;
            input.string(MAX_PACKET_BYTES)?;
            if code == 0 && expected != ReplyKind::Close && expected != ReplyKind::Status {
                return Err(ProtocolError::UnexpectedSuccess);
            }
            Reply::Status { code }
        }
        (102, ReplyKind::Handle) => Reply::Handle(input.string(MAX_HANDLE_BYTES)?),
        (103, ReplyKind::Data { max_len }) => Reply::Data(input.string(max_len)?),
        (104, ReplyKind::Names) => {
            let count = input.count(MAX_NAMES, 12)?;
            let mut names = Vec::with_capacity(count);
            for _ in 0..count {
                let filename = input.string(MAX_PACKET_BYTES)?;
                input.string(MAX_PACKET_BYTES)?; // longname is presentation, never metadata
                let attrs = input.attrs()?;
                names.push(Name { filename, attrs });
            }
            Reply::Names(names)
        }
        (105, ReplyKind::Attrs) => Reply::Attrs(input.attrs()?),
        _ => return Err(ProtocolError::UnexpectedType),
    };
    input.finish()?;
    Ok(reply)
}

fn validate_read_len(len: usize) -> Result<(), ProtocolError> {
    if len == 0 || len > MAX_READ_BYTES {
        Err(ProtocolError::InvalidReadLength)
    } else {
        Ok(())
    }
}

struct Cursor<'a> {
    tail: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn packet(payload: &'a [u8]) -> Result<Self, ProtocolError> {
        if payload.is_empty() || payload.len() > MAX_PACKET_BYTES {
            return Err(ProtocolError::InvalidLength);
        }
        Ok(Self { tail: payload })
    }

    fn remaining(&self) -> usize {
        self.tail.len()
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], ProtocolError> {
        if len > self.remaining() {
            return Err(ProtocolError::Truncated);
        }
        let (value, tail) = self.tail.split_at(len);
        self.tail = tail;
        Ok(value)
    }

    fn byte(&mut self) -> Result<u8, ProtocolError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, ProtocolError> {
        let bytes = self.take(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Result<u64, ProtocolError> {
        let bytes = self.take(8)?;
        Ok(u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn string(&mut self, limit: usize) -> Result<&'a [u8], ProtocolError> {
        let len = usize::try_from(self.u32()?).map_err(|_| ProtocolError::InvalidLength)?;
        if len > limit {
            return Err(ProtocolError::InvalidLength);
        }
        self.take(len)
    }

    fn count(&mut self, limit: usize, minimum_bytes: usize) -> Result<usize, ProtocolError> {
        let count = usize::try_from(self.u32()?).map_err(|_| ProtocolError::TooManyEntries)?;
        if count > limit || count > self.remaining() / minimum_bytes {
            return Err(ProtocolError::TooManyEntries);
        }
        Ok(count)
    }

    fn attrs(&mut self) -> Result<Attrs, ProtocolError> {
        let flags = self.u32()?;
        if flags & !0x8000_000f != 0 {
            return Err(ProtocolError::UnknownAttributeFlags);
        }
        let mut attrs = Attrs::default();
        if flags & 1 != 0 {
            attrs.size = Some(self.u64()?);
        }
        if flags & 2 != 0 {
            attrs.uid_gid = Some((self.u32()?, self.u32()?));
        }
        if flags & 4 != 0 {
            attrs.permissions = Some(self.u32()?);
        }
        if flags & 8 != 0 {
            attrs.atime_mtime = Some((self.u32()?, self.u32()?));
        }
        if flags & 0x8000_0000 != 0 {
            let count = self.count(MAX_EXTENSIONS, 8)?;
            for _ in 0..count {
                self.string(MAX_PACKET_BYTES)?;
                self.string(MAX_PACKET_BYTES)?;
            }
        }
        Ok(attrs)
    }

    fn finish(self) -> Result<(), ProtocolError> {
        if self.tail.is_empty() {
            Ok(())
        } else {
            Err(ProtocolError::TrailingBytes)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![kind, 1, 2, 3, 4];
        out.extend_from_slice(body);
        out
    }

    fn reply(expected: ReplyKind, payload: &[u8]) -> Result<Reply<'_>, ProtocolError> {
        decode_reply(0x0102_0304, expected, payload)
    }

    #[test]
    fn init_and_every_request_match_literal_wire_vectors() {
        assert_eq!(encode_init(), [0, 0, 0, 5, 1, 0, 0, 0, 3]);
        for (request, kind) in [
            (Request::Realpath(b"x"), 16),
            (Request::Lstat(b"x"), 7),
            (Request::Fstat(b"x"), 8),
            (Request::Close(b"x"), 4),
            (Request::Opendir(b"x"), 11),
            (Request::Readdir(b"x"), 12),
        ] {
            assert_eq!(
                encode_request(0x0102_0304, request).unwrap(),
                [0, 0, 0, 10, kind, 1, 2, 3, 4, 0, 0, 0, 1, b'x']
            );
        }
        assert_eq!(
            encode_request(0x0102_0304, Request::OpenRead(b"x")).unwrap(),
            [
                0, 0, 0, 18, 3, 1, 2, 3, 4, 0, 0, 0, 1, b'x', 0, 0, 0, 1, 0, 0, 0, 0
            ]
        );
        assert_eq!(
            encode_request(
                0x0102_0304,
                Request::Read {
                    handle: b"x",
                    offset: 0x0102_0304_0506_0708,
                    len: 32768,
                }
            )
            .unwrap(),
            [
                0, 0, 0, 22, 5, 1, 2, 3, 4, 0, 0, 0, 1, b'x', 1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 128, 0
            ]
        );
        assert_eq!(
            encode_request(
                0x0102_0304,
                Request::OpenWrite {
                    path: b"x",
                    flags: OPEN_WRITE_CREATE_EXCL,
                }
            )
            .unwrap(),
            [
                0, 0, 0, 18, 3, 1, 2, 3, 4, 0, 0, 0, 1, b'x', 0, 0, 0, 42, 0, 0, 0, 0
            ]
        );
        assert_eq!(
            encode_request(
                0x0102_0304,
                Request::Write {
                    handle: b"x",
                    offset: 0x0102_0304_0506_0708,
                    data: b"ab",
                }
            )
            .unwrap(),
            [
                0, 0, 0, 24, 6, 1, 2, 3, 4, 0, 0, 0, 1, b'x', 1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 2,
                b'a', b'b'
            ]
        );
        assert_eq!(
            encode_request(
                0x0102_0304,
                Request::Fsetstat {
                    handle: b"x",
                    permissions: 0o100644,
                }
            )
            .unwrap(),
            [
                0, 0, 0, 18, 10, 1, 2, 3, 4, 0, 0, 0, 1, b'x', 0, 0, 0, 4, 0, 0, 129, 164
            ]
        );
        assert_eq!(
            encode_request(0x0102_0304, Request::Remove(b"x")).unwrap(),
            [0, 0, 0, 10, 13, 1, 2, 3, 4, 0, 0, 0, 1, b'x']
        );
        let rename = vec![
            0, 0, 0, 43, 200, 1, 2, 3, 4, 0, 0, 0, 24, b'p', b'o', b's', b'i', b'x', b'-', b'r',
            b'e', b'n', b'a', b'm', b'e', b'@', b'o', b'p', b'e', b'n', b's', b's', b'h', b'.',
            b'c', b'o', b'm', 0, 0, 0, 1, b'x', 0, 0, 0, 1, b'y',
        ];
        assert_eq!(
            encode_request(
                0x0102_0304,
                Request::PosixRename {
                    old: b"x",
                    new: b"y"
                }
            )
            .unwrap(),
            rename
        );
    }

    #[test]
    fn request_bounds_do_not_add_path_policy() {
        assert!(encode_request(1, Request::Realpath(b"")).is_ok());
        assert!(encode_request(1, Request::Realpath(b"../\xff")).is_ok());
        assert_eq!(
            encode_request(1, Request::Lstat(b"a\0b")),
            Err(ProtocolError::InvalidPath)
        );
        for len in [MAX_PATH_BYTES, MAX_PATH_BYTES + 1] {
            let bytes = vec![b'x'; len];
            assert_eq!(
                encode_request(1, Request::OpenRead(&bytes)).is_ok(),
                len == MAX_PATH_BYTES
            );
        }
        for len in [0, MAX_HANDLE_BYTES, MAX_HANDLE_BYTES + 1] {
            let bytes = vec![0xff; len];
            assert_eq!(
                encode_request(1, Request::Fstat(&bytes)).is_ok(),
                len <= MAX_HANDLE_BYTES
            );
        }
        for len in [0, 1, 32768, 32769, u32::MAX] {
            assert_eq!(
                encode_request(
                    1,
                    Request::Read {
                        handle: b"h",
                        offset: u64::MAX,
                        len
                    }
                )
                .is_ok(),
                (1..=32768).contains(&len)
            );
        }
        for flags in [0, 1, OPEN_WRITE_CREATE_EXCL, OPEN_WRITE_CREATE_EXCL | 1] {
            assert_eq!(
                encode_request(1, Request::OpenWrite { path: b"/x", flags }).is_ok(),
                flags == OPEN_WRITE_CREATE_EXCL
            );
        }
        for len in [0, 1, MAX_WRITE_BYTES, MAX_WRITE_BYTES + 1] {
            let data = vec![b'x'; len];
            assert_eq!(
                encode_request(
                    1,
                    Request::Write {
                        handle: b"h",
                        offset: 0,
                        data: &data
                    }
                )
                .is_ok(),
                (1..=MAX_WRITE_BYTES).contains(&len)
            );
        }
        for len in [0, MAX_HANDLE_BYTES, MAX_HANDLE_BYTES + 1] {
            let handle = vec![0xff; len];
            assert_eq!(
                encode_request(
                    1,
                    Request::Fsetstat {
                        handle: &handle,
                        permissions: 0o600
                    }
                )
                .is_ok(),
                len <= MAX_HANDLE_BYTES
            );
        }
        assert_eq!(
            encode_request(1, Request::Remove(b"a\0b")),
            Err(ProtocolError::InvalidPath)
        );
        assert_eq!(
            encode_request(
                1,
                Request::PosixRename {
                    old: b"x",
                    new: b"a\0b"
                }
            ),
            Err(ProtocolError::InvalidPath)
        );
        let long = vec![b'x'; MAX_PATH_BYTES + 1];
        assert_eq!(
            encode_request(1, Request::Remove(&long)),
            Err(ProtocolError::InvalidPath)
        );
        assert_eq!(
            encode_request(0, Request::Close(b"")),
            Err(ProtocolError::InvalidId)
        );
    }

    #[test]
    fn framing_and_version_are_bounded() {
        for (len, valid) in [
            (0, false),
            (1, true),
            (65536, true),
            (65537, false),
            (u32::MAX, false),
        ] {
            assert_eq!(frame_payload_len(len.to_be_bytes()).is_ok(), valid);
        }
        assert_eq!(decode_version(&[2, 0, 0, 0, 3]), Ok(()));
        assert_eq!(
            decode_version(&[2, 0, 0, 0, 4]),
            Err(ProtocolError::UnsupportedVersion)
        );
        assert_eq!(
            decode_version(&[1, 0, 0, 0, 3]),
            Err(ProtocolError::UnexpectedType)
        );
        assert!(decode_version(&vec![0; MAX_PACKET_BYTES + 1]).is_err());
        let mut extensions = vec![2, 0, 0, 0, 3];
        extensions.extend_from_slice(&[0, 0, 0, 1, b'x', 0, 0, 0, 2, 0xff, 0]);
        assert_eq!(decode_version(&extensions), Ok(()));
        for end in 5..extensions.len() {
            assert!(decode_version(&extensions[..end + 1]).is_err() || end + 1 == extensions.len());
        }
        let mut empty_pairs = vec![2, 0, 0, 0, 3];
        empty_pairs.extend_from_slice(&[0; 32 * 8]);
        assert!(decode_version(&empty_pairs).is_ok());
        empty_pairs.extend_from_slice(&[0; 8]);
        assert_eq!(
            decode_version(&empty_pairs),
            Err(ProtocolError::TooManyEntries)
        );
    }

    #[test]
    fn typed_replies_borrow_raw_payload_and_ignore_longname() {
        let handle = packet(102, &[0, 0, 0, 2, 0xff, 0]);
        assert_eq!(
            reply(ReplyKind::Handle, &handle),
            Ok(Reply::Handle(&handle[9..]))
        );
        if let Reply::Handle(value) = reply(ReplyKind::Handle, &handle).unwrap() {
            assert_eq!(value.as_ptr(), handle[9..].as_ptr());
        }
        let data = packet(103, &[0, 0, 0, 3, b'a', 0, 0xff]);
        assert_eq!(
            reply(ReplyKind::Data { max_len: 3 }, &data),
            Ok(Reply::Data(&data[9..]))
        );
        if let Reply::Data(value) = reply(ReplyKind::Data { max_len: 3 }, &data).unwrap() {
            assert_eq!(value.as_ptr(), data[9..].as_ptr());
        }
        // Non-UTF8 filename, arbitrary longname, and absent attributes are valid wire data.
        let names = packet(
            104,
            &[
                0, 0, 0, 1, 0, 0, 0, 1, 0xff, 0, 0, 0, 2, 0, 0xff, 0, 0, 0, 0,
            ],
        );
        if let Reply::Names(entries) = reply(ReplyKind::Names, &names).unwrap() {
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].filename, &[0xff]);
            assert_eq!(entries[0].filename.as_ptr(), names[13..].as_ptr());
            assert_eq!(entries[0].attrs, Attrs::default());
        } else {
            panic!("expected NAME");
        }
        assert_eq!(
            reply(ReplyKind::Attrs, &packet(105, &[0, 0, 0, 0])),
            Ok(Reply::Attrs(Attrs::default()))
        );
    }

    #[test]
    fn all_attributes_are_big_endian_and_extensions_are_ignored() {
        let body = [
            128, 0, 0, 15, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 9, 0, 0, 0, 10, 0, 0, 129, 164, 0, 0,
            0, 11, 0, 0, 0, 12, 0, 0, 0, 1, 0, 0, 0, 1, b'x', 0, 0, 0, 1, 0xff,
        ];
        let payload = packet(105, &body);
        assert_eq!(
            reply(ReplyKind::Attrs, &payload),
            Ok(Reply::Attrs(Attrs {
                size: Some(0x0102_0304_0506_0708),
                uid_gid: Some((9, 10)),
                permissions: Some(0o100644),
                atime_mtime: Some((11, 12)),
            }))
        );
        for end in 0..payload.len() {
            assert!(reply(ReplyKind::Attrs, &payload[..end]).is_err());
        }
        assert_eq!(
            reply(ReplyKind::Attrs, &packet(105, &[0, 0, 0, 16])),
            Err(ProtocolError::UnknownAttributeFlags)
        );
        assert_eq!(
            reply(
                ReplyKind::Attrs,
                &packet(105, &[128, 0, 0, 0, 255, 255, 255, 255])
            ),
            Err(ProtocolError::TooManyEntries)
        );
    }

    #[test]
    fn status_success_only_closes_and_diagnostics_never_escape() {
        for code in [0u32, 1, 3, u32::MAX] {
            let mut body = code.to_be_bytes().to_vec();
            body.extend_from_slice(&[0, 0, 0, 3, 0xff, 0, b'x', 0, 0, 0, 0]);
            let payload = packet(101, &body);
            for expected in [ReplyKind::Close, ReplyKind::Status] {
                assert_eq!(reply(expected, &payload), Ok(Reply::Status { code }));
            }
            for kind in [
                ReplyKind::Handle,
                ReplyKind::Attrs,
                ReplyKind::Names,
                ReplyKind::Data { max_len: 1 },
            ] {
                let decoded = reply(kind, &payload);
                if code == 0 {
                    assert_eq!(decoded, Err(ProtocolError::UnexpectedSuccess));
                } else {
                    assert_eq!(decoded, Ok(Reply::Status { code }));
                }
            }
            for end in 0..payload.len() {
                assert!(reply(ReplyKind::Close, &payload[..end]).is_err());
                assert!(reply(ReplyKind::Status, &payload[..end]).is_err());
            }
        }
    }

    #[test]
    fn malformed_ids_types_lengths_counts_and_trailing_bytes_fail() {
        let handle = packet(102, &[0, 0, 0, 1, b'h']);
        assert_eq!(
            decode_reply(9, ReplyKind::Handle, &handle),
            Err(ProtocolError::InvalidId)
        );
        assert_eq!(
            decode_reply(0, ReplyKind::Handle, &handle),
            Err(ProtocolError::InvalidId)
        );
        assert_eq!(
            reply(ReplyKind::Attrs, &handle),
            Err(ProtocolError::UnexpectedType)
        );
        assert!(reply(ReplyKind::Handle, &packet(200, &[])).is_err());
        for end in 0..handle.len() {
            assert!(reply(ReplyKind::Handle, &handle[..end]).is_err());
        }
        let mut trailing = handle.clone();
        trailing.push(0);
        assert_eq!(
            reply(ReplyKind::Handle, &trailing),
            Err(ProtocolError::TrailingBytes)
        );
        assert_eq!(
            reply(ReplyKind::Handle, &packet(102, &[255; 4])),
            Err(ProtocolError::InvalidLength)
        );
        assert_eq!(
            reply(ReplyKind::Names, &packet(104, &[255; 4])),
            Err(ProtocolError::TooManyEntries)
        );
        assert_eq!(
            reply(ReplyKind::Names, &packet(104, &[0, 0, 0, 1])),
            Err(ProtocolError::TooManyEntries)
        );
        // Empty NAME batches are protocol-valid; the driver must budget requests.
        assert_eq!(
            reply(ReplyKind::Names, &packet(104, &[0; 4])),
            Ok(Reply::Names(vec![]))
        );
        assert_eq!(
            reply(
                ReplyKind::Data { max_len: 1 },
                &packet(103, &[0, 0, 0, 2, 1, 2])
            ),
            Err(ProtocolError::InvalidLength)
        );
        for max_len in [0, MAX_READ_BYTES + 1, usize::MAX] {
            assert_eq!(
                reply(ReplyKind::Data { max_len }, &packet(103, &[0; 4])),
                Err(ProtocolError::InvalidReadLength)
            );
        }
    }

    #[test]
    fn maximal_name_count_is_checked_before_allocation() {
        let fitting_count = (MAX_PACKET_BYTES - 9) / 12;
        let mut body = (fitting_count as u32).to_be_bytes().to_vec();
        body.resize(4 + fitting_count * 12, 0);
        let payload = packet(104, &body);
        if let Reply::Names(names) = reply(ReplyKind::Names, &payload).unwrap() {
            assert_eq!(names.len(), fitting_count);
        } else {
            panic!("expected NAME");
        }
        let over = packet(104, &((MAX_NAMES + 1) as u32).to_be_bytes());
        assert_eq!(
            reply(ReplyKind::Names, &over),
            Err(ProtocolError::TooManyEntries)
        );
    }

    #[test]
    fn response_limits_and_extension_counts_accept_exact_bounds() {
        for (kind, expected, limit) in [
            (102, ReplyKind::Handle, MAX_HANDLE_BYTES),
            (
                103,
                ReplyKind::Data {
                    max_len: MAX_READ_BYTES,
                },
                MAX_READ_BYTES,
            ),
        ] {
            for len in [0, limit, limit + 1] {
                let mut body = (len as u32).to_be_bytes().to_vec();
                body.resize(4 + len, 0xff);
                assert_eq!(reply(expected, &packet(kind, &body)).is_ok(), len <= limit);
            }
        }
        for count in [0u32, 32, 33] {
            let mut body = vec![128, 0, 0, 0];
            body.extend_from_slice(&count.to_be_bytes());
            body.resize(8 + count as usize * 8, 0);
            assert_eq!(
                reply(ReplyKind::Attrs, &packet(105, &body)).is_ok(),
                count <= 32
            );
        }
        // NAME can contain an empty raw filename; presentation policy is outside the codec.
        let names = packet(104, &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(
            matches!(reply(ReplyKind::Names, &names), Ok(Reply::Names(entries)) if entries[0].filename.is_empty())
        );
    }

    #[test]
    fn structured_packet_mutations_never_panic() {
        let seeds = [
            packet(102, &[0, 0, 0, 1, b'h']),
            packet(103, &[0, 0, 0, 1, b'x']),
            packet(104, &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            packet(105, &[128, 0, 0, 0, 0, 0, 0, 0]),
            packet(101, &[0, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0]),
        ];
        let kinds = [
            ReplyKind::Handle,
            ReplyKind::Data { max_len: 1 },
            ReplyKind::Names,
            ReplyKind::Attrs,
            ReplyKind::Close,
        ];
        for seed in &seeds {
            for index in 0..seed.len() {
                for replacement in [0, 1, 0x7f, 0x80, 0xff] {
                    let mut mutated = seed.clone();
                    mutated[index] = replacement;
                    for kind in kinds {
                        let _ = reply(kind, &mutated);
                    }
                    let _ = decode_version(&mutated);
                }
            }
        }
    }
}
