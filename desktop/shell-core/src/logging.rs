//! Small size-rotated shell log.
//!
//! Callers must never pass tokens, cookies, request bodies or model keys. The
//! shell only records lifecycle events, ports, versions and error categories.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_MAX_BYTES: u64 = 1024 * 1024;

pub struct DesktopLogger {
    path: PathBuf,
    max_bytes: u64,
    file: Mutex<File>,
}

impl DesktopLogger {
    pub fn open(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            crate::ensure_private_dir(parent).map_err(io::Error::other)?;
        }
        let file = open_private(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            max_bytes: DEFAULT_MAX_BYTES,
            file: Mutex::new(file),
        })
    }

    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = max_bytes.max(1024);
        self
    }

    pub fn log(&self, level: &str, message: &str) {
        let Ok(mut file) = self.file.lock() else {
            return;
        };
        if file.metadata().map(|meta| meta.len()).unwrap_or(0) >= self.max_bytes {
            self.rotate(&mut file);
        }
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let _ = writeln!(file, "unix={seconds} level={level} {message}");
        let _ = file.flush();
    }

    fn rotate(&self, file: &mut File) {
        let rotated = self.path.with_file_name(format!(
            "{}.1",
            self.path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("desktop.log")
        ));
        let _ = std::fs::rename(&self.path, rotated);
        if let Ok(replacement) = open_private(&self.path) {
            *file = replacement;
        }
    }
}

fn open_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Current file length in bytes, or `0` if the file does not exist yet.
pub fn file_len_or_zero(path: &Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

/// Read up to `max_bytes` from the tail of bytes appended at or after
/// `start_offset`. If the file shrank (for example after rotation), reading
/// starts from `0`.
pub fn read_tail_since(path: &Path, start_offset: u64, max_bytes: u64) -> Vec<u8> {
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(metadata) = file.metadata() else {
        return Vec::new();
    };
    let len = metadata.len();
    let effective_start = if start_offset <= len { start_offset } else { 0 };
    let available = len.saturating_sub(effective_start);
    let seek_to = if available > max_bytes {
        len.saturating_sub(max_bytes)
    } else {
        effective_start
    };
    if file.seek(SeekFrom::Start(seek_to)).is_err() {
        return Vec::new();
    }
    let mut tail = Vec::new();
    if file.take(max_bytes).read_to_end(&mut tail).is_err() {
        return Vec::new();
    }
    tail
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_are_private_and_rotated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("desktop.log");
        let logger = DesktopLogger::open(&path).unwrap().with_max_bytes(1024);
        for index in 0..40 {
            logger.log("info", &format!("message {index} {}", "x".repeat(40)));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(path.exists());
        assert!(dir.path().join("desktop.log.1").exists());
    }

    #[test]
    fn read_tail_since_ignores_bytes_before_offset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core.stderr.log");
        std::fs::write(&path, b"old: workbench state is in use\n").unwrap();
        let offset = file_len_or_zero(&path);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"new: bind failed\n").unwrap();
        let tail = read_tail_since(&path, offset, 64 * 1024);
        assert_eq!(tail, b"new: bind failed\n");
    }

    #[test]
    fn read_tail_since_bounds_length_and_handles_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("core.stderr.log");
        std::fs::write(&path, b"0123456789abcdef").unwrap();
        assert_eq!(read_tail_since(&path, 2, 6), b"abcdef");
        // If offset exceeds file length (file was truncated/rotated), read from 0.
        assert_eq!(read_tail_since(&path, 999, 6), b"abcdef");
    }
}
