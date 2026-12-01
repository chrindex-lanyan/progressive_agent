//! One bounded binary preface on the existing private worker stdin pipe.
use crate::providers::catalog::{MAX_KEY_FILE_BYTES, MAX_PROVIDERS};
#[cfg(target_os = "linux")]
use std::{ffi::OsString, os::unix::ffi::OsStringExt};
use std::{io, os::unix::ffi::OsStrExt, path::PathBuf};
#[cfg(target_os = "linux")]
use tokio::io::{AsyncRead, AsyncReadExt};

const MAX_PAIRS: usize = MAX_PROVIDERS * 2;
// A canonical Linux ancestor can be PATH_MAX bytes, and a missing suffix
// comes from the configured name. Do not reject that combined registration
// merely because its original (resolvable) name is shorter.
const MAX_REGISTERED_BYTES: usize = nix::libc::PATH_MAX as usize + MAX_KEY_FILE_BYTES;
const MAX_PAYLOAD_BYTES: usize = MAX_PAIRS * (MAX_KEY_FILE_BYTES + MAX_REGISTERED_BYTES);

fn invalid() -> io::Error {
    io::Error::other("invalid worker credential reservation preface")
}

fn charge(total: &mut usize, len: usize, limit: usize) -> io::Result<()> {
    if len == 0 || len > limit || len > MAX_PAYLOAD_BYTES - *total {
        return Err(invalid());
    }
    *total += len;
    Ok(())
}

fn append_length(frame: &mut Vec<u8>, len: usize) -> io::Result<()> {
    frame.extend(u32::try_from(len).map_err(|_| invalid())?.to_be_bytes());
    Ok(())
}

pub(crate) fn encode(pairs: &[(PathBuf, PathBuf)]) -> io::Result<Vec<u8>> {
    if pairs.is_empty() || pairs.len() > MAX_PAIRS {
        return Err(invalid());
    }
    let mut frame = Vec::new();
    append_length(&mut frame, pairs.len())?;
    let mut total = 0;
    for (original, registered) in pairs {
        for (path, limit) in [
            (original, MAX_KEY_FILE_BYTES),
            (registered, MAX_REGISTERED_BYTES),
        ] {
            let bytes = path.as_os_str().as_bytes();
            charge(&mut total, bytes.len(), limit)?;
            append_length(&mut frame, bytes.len())?;
            frame.extend_from_slice(bytes);
        }
    }
    Ok(frame)
}

#[cfg(target_os = "linux")]
pub(super) async fn read(
    reader: &mut (impl AsyncRead + Unpin),
) -> io::Result<Vec<(PathBuf, PathBuf)>> {
    let count = reader.read_u32().await.map_err(|_| invalid())? as usize;
    if count == 0 || count > MAX_PAIRS {
        return Err(invalid());
    }
    let mut pairs = Vec::with_capacity(count);
    let mut total = 0;
    for _ in 0..count {
        let original = read_path(reader, &mut total, MAX_KEY_FILE_BYTES).await?;
        let registered = read_path(reader, &mut total, MAX_REGISTERED_BYTES).await?;
        pairs.push((original, registered));
    }
    Ok(pairs)
}

#[cfg(target_os = "linux")]
async fn read_path(
    reader: &mut (impl AsyncRead + Unpin),
    total: &mut usize,
    limit: usize,
) -> io::Result<PathBuf> {
    let len = reader.read_u32().await.map_err(|_| invalid())? as usize;
    charge(total, len, limit)?;
    let mut bytes = vec![0; len];
    // Read exactly the advertised bytes: subsequent RPC bytes stay on the pipe
    // for the normal line codec.
    reader.read_exact(&mut bytes).await.map_err(|_| invalid())?;
    if bytes.contains(&0) {
        return Err(invalid());
    }
    let path = PathBuf::from(OsString::from_vec(bytes));
    if !crate::provider_settings::valid_workbench_reference_name(&path) {
        return Err(invalid());
    }
    Ok(path)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn credential_preface_rejects_oversized_and_incomplete_input() {
        let pair = (PathBuf::from("/original"), PathBuf::from("/registered"));
        let complete = encode(&[pair]).unwrap();
        assert_eq!(
            complete.as_slice(),
            b"\0\0\0\x01\0\0\0\x09/original\0\0\0\x0b/registered"
        );
        for cut in 0..complete.len() {
            assert!(read(&mut &complete[..cut]).await.is_err());
        }
        let mut frame = Vec::new();
        append_length(&mut frame, MAX_PAIRS + 1).unwrap();
        assert!(read(&mut frame.as_slice()).await.is_err());
        frame.clear();
        append_length(&mut frame, 1).unwrap();
        append_length(&mut frame, MAX_KEY_FILE_BYTES + 1).unwrap();
        assert!(read(&mut frame.as_slice()).await.is_err());
        let mut full = MAX_PAYLOAD_BYTES;
        assert!(charge(&mut full, 1, MAX_REGISTERED_BYTES).is_err());
    }

    #[tokio::test]
    async fn credential_preface_preserves_native_paths_beyond_argv_budget() {
        let pairs: Vec<_> = (0..MAX_PAIRS)
            .map(|index| {
                let mut original = format!("/fixture/{index}/");
                while original.len() < 4080 {
                    let len = (4080 - original.len()).min(200);
                    original.push_str(&"a".repeat(len));
                    if original.len() < 4080 {
                        original.push('/');
                    }
                }
                let mut registered = original.as_bytes().to_vec();
                *registered.last_mut().unwrap() = 0xff;
                (
                    PathBuf::from(original),
                    PathBuf::from(OsString::from_vec(registered)),
                )
            })
            .collect();
        let mut frame = encode(&pairs).unwrap();
        // The equivalent argv needs 32 bytes per flag plus two NULs,
        // whereas the binary frame needs only eight length bytes per pair.
        assert!(frame.len() - 4 + MAX_PAIRS * (32 + 2 - 8) > 2 * 1024 * 1024);
        frame.extend_from_slice(b"next rpc frame\n");
        let mut input = frame.as_slice();
        assert_eq!(read(&mut input).await.unwrap(), pairs);
        assert_eq!(input, b"next rpc frame\n");
    }
}
