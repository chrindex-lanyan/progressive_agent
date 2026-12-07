//! Sandboxed Office-to-PDF conversion. The PDF is an in-memory intermediate.
use std::{path::Path, time::Instant};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use pa_plugin_protocol::{CONFLICT, NOT_READY, RpcError};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum OfficeFormat {
    Docx,
    Xlsx,
    Pptx,
}

#[derive(Debug)]
pub(super) struct Converted {
    pub(super) source_sha256: String,
    pub(super) pdf_bytes: Vec<u8>,
    pub(super) pdf_sha256: String,
}

#[derive(Clone)]
pub(super) struct Converter {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    bundle: std::path::PathBuf,
}

impl Converter {
    /// Call once at startup. A configured bundle is administrator-trusted code.
    /// Each conversion verifies the executable's reported version and build.
    pub(super) fn from_environment(roots: Option<(&Path, &Path)>) -> Option<Self> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        return linux::from_environment(roots);
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = roots;
            None
        }
    }

    pub(super) async fn convert(
        &self,
        format: OfficeFormat,
        source: Vec<u8>,
        expected_sha256: String,
        cancel: CancellationToken,
        deadline: Instant,
    ) -> Result<Converted, RpcError> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        return linux::convert(self, format, source, expected_sha256, cancel, deadline).await;
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            let _ = (format, source, expected_sha256, cancel, deadline);
            Err(error("office_preview_converter_unavailable"))
        }
    }
}

fn error(code: &'static str) -> RpcError {
    let error = match code {
        "office_preview_source_mismatch" => {
            RpcError::new(CONFLICT, "Office preview source changed")
        }
        "office_preview_invalid_office" => {
            RpcError::invalid_params("Office source could not be converted")
        }
        "office_preview_active_document" => RpcError::invalid_params(
            "Office source contains active content or external relationships",
        ),
        "office_preview_limit" => RpcError::invalid_params("Office preview limit exceeded"),
        "office_preview_cancelled" => RpcError::new(NOT_READY, "Office preview was cancelled"),
        "office_preview_timeout" => RpcError::new(NOT_READY, "Office preview conversion timed out"),
        "office_preview_converter_unavailable" => {
            RpcError::new(NOT_READY, "Office preview converter is unavailable")
        }
        "office_preview_converter_version_mismatch" => {
            RpcError::new(NOT_READY, "Office preview converter version is unsupported")
        }
        _ => RpcError::new(NOT_READY, "Office preview converter failed"),
    };
    error.with_data(serde_json::json!({"code": code}))
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux {
    use super::{Converted, Converter, OfficeFormat, error};
    use serde::{Deserialize, de::DeserializeOwned};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        future::Future,
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
        path::{Path, PathBuf},
        process::Stdio,
        time::{Duration, Instant},
    };
    use tokio::{
        io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
        process::{ChildStdin, ChildStdout, Command},
    };
    use tokio_util::sync::CancellationToken;

    use pa_plugin_protocol::RpcError;

    const BWRAP: &str = "/usr/bin/bwrap";
    const PYTHON: &str = "/usr/bin/python3";
    const SYSTEM_OFFICE: &str = "/usr/lib/libreoffice";
    const MIN_LIBREOFFICE_VERSION: (u32, u32, u32) = (26, 8, 2);
    const WORKER: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../python-office-preview/run.py"
    ));
    const HEADER: usize = 4096;
    const MAX_BUNDLE_ENTRIES: usize = 25_000;
    const MAX_BUNDLE_DEPTH: usize = 32;
    const STDERR_LIMIT: u64 = 16 * 1024;
    const TIME_LIMIT: Duration = Duration::from_secs(20);
    const LIMITS: Limits = Limits {
        input_bytes: 8 * 1024 * 1024,
        pdf_bytes: 8 * 1024 * 1024,
    };
    const INIT: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocol_version\":1}}\n";
    const SANDBOX_ARGS: &[&str] = &[
        "--die-with-parent",
        "--new-session",
        "--unshare-all",
        "--unshare-user",
        "--unshare-net",
        "--unshare-pid",
        "--disable-userns",
        "--cap-drop",
        "ALL",
        "--clearenv",
        "--ro-bind",
        "/usr",
        "/usr",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--symlink",
        "usr/bin",
        "/bin",
        "--symlink",
        "usr/lib",
        "/lib",
        "--symlink",
        "usr/lib64",
        "/lib64",
        "--ro-bind",
        "/etc/fonts",
        "/etc/fonts",
        "--ro-bind",
        "/etc/ld.so.cache",
        "/etc/ld.so.cache",
    ];
    const WORK_ARGS: &[&str] = &[
        "/opt/office",
        "--size",
        "100663296",
        "--tmpfs",
        "/work",
        "--symlink",
        "work",
        "/scratch",
        "--symlink",
        "work",
        "/tmp",
        "--remount-ro",
        "/",
        "--setenv",
        "HOME",
        "/nonexistent",
        "--setenv",
        "TMPDIR",
        "/work",
        "--chdir",
        "/work",
        PYTHON,
        "-I",
        "-B",
        "-u",
        "-c",
    ];

    #[derive(Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    struct Limits {
        input_bytes: usize,
        pdf_bytes: usize,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Hello {
        protocol_version: u32,
        name: String,
        converter: String,
        converter_version: String,
        limits: Limits,
        os_sandbox: bool,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Pdf {
        source_format: OfficeFormat,
        source_sha256: String,
        pdf_bytes: usize,
        pdf_sha256: String,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Reply<T> {
        Success(Success<T>),
        Failure(Failure),
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Success<T> {
        jsonrpc: String,
        id: u32,
        result: T,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Failure {
        jsonrpc: String,
        id: u32,
        error: WorkerError,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct WorkerError {
        code: i64,
        message: String,
        data: Refusal,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Refusal {
        code: String,
    }

    fn unavailable() -> RpcError {
        error("office_preview_converter_unavailable")
    }

    fn malformed() -> RpcError {
        error("office_preview_converter_failed")
    }

    fn worker_error(id: u32, value: WorkerError) -> RpcError {
        if value.code != -32000 || value.message != "Office preview refused" {
            return malformed();
        }
        error(match (id, value.data.code.as_str()) {
            (1, "converter_unavailable") => "office_preview_converter_unavailable",
            (1, "converter_version_mismatch") => "office_preview_converter_version_mismatch",
            (1 | 2, "conversion_timeout") => "office_preview_timeout",
            (2, "source_mismatch") => "office_preview_source_mismatch",
            (2, "invalid_office" | "unsafe_archive") => "office_preview_invalid_office",
            (2, "active_document") => "office_preview_active_document",
            (2, "input_limit" | "archive_limit" | "pdf_limit") => "office_preview_limit",
            _ => "office_preview_converter_failed",
        })
    }

    fn trusted_executable_mode(mode: u32) -> bool {
        mode & 0o111 != 0 && mode & 0o6022 == 0
    }

    fn trusted_bwrap(path: &str) -> bool {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        meta.is_file()
            && meta.uid() == 0
            && trusted_executable_mode(meta.mode())
            && fs::canonicalize(path)
                .ok()
                .is_some_and(|target| target.starts_with("/usr"))
    }

    fn trusted_system_python(path: &str) -> bool {
        // `/usr/bin/python3` is normally a symlink to `python3.x` under `/usr`.
        fs::canonicalize(path)
            .ok()
            .filter(|target| target.starts_with("/usr"))
            .and_then(|target| fs::metadata(target).ok())
            .is_some_and(|meta| {
                meta.is_file() && meta.uid() == 0 && trusted_executable_mode(meta.mode())
            })
    }

    fn host_available() -> bool {
        trusted_bwrap(BWRAP) && trusted_system_python(PYTHON)
    }

    fn usable_directory(path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && meta.mode() & 0o4022 == 0)
    }

    fn valid_versionrc(content: &str, system_package: bool) -> bool {
        let has_section = content.lines().any(|line| line.trim() == "[Version]");
        if !has_section {
            return false;
        }
        let mut buildids = content
            .lines()
            .filter_map(|line| line.strip_prefix("buildid="));
        let Some(id) = buildids.next() else {
            return false;
        };
        if buildids.next().is_some() {
            return false;
        }
        if let Ok(strict) = std::env::var("PA_OFFICE_PREVIEW_BUILDID")
            && !strict.is_empty()
        {
            return id == strict;
        }
        !id.is_empty()
            && (system_package
                || ((7..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())))
    }

    fn bundle_library(mut path: PathBuf) -> Option<fs::Metadata> {
        // Use Linux's 40-hop limit without following any unchecked link.
        for _ in 0..=40 {
            let meta = fs::symlink_metadata(&path).ok()?;
            if meta.is_file() {
                return (meta.mode() & 0o6022 == 0).then_some(meta);
            }
            if !meta.is_symlink() {
                return None;
            }
            let (_, suffix) = path.file_name()?.to_str()?.rsplit_once(".so")?;
            if !suffix.is_empty() && !suffix.starts_with('.') {
                return None;
            }
            let target = fs::read_link(&path).ok()?;
            let target = target.strip_prefix(".").unwrap_or(&target);
            // A sibling basename still resolves after mounting at /opt/office.
            if target.file_name()? != target.as_os_str() {
                return None;
            }
            path.set_file_name(target.as_os_str());
        }
        None
    }

    fn bundle_build(path: &Path) -> bool {
        let program = path.join("program");
        if !usable_directory(path)
            || !usable_directory(&program)
            || !usable_directory(&path.join("share"))
        {
            return false;
        }
        for name in ["soffice", "soffice.bin"] {
            if !fs::symlink_metadata(program.join(name))
                .is_ok_and(|meta| meta.is_file() && trusted_executable_mode(meta.mode()))
            {
                return false;
            }
        }
        for name in ["bootstraprc", "fundamentalrc"] {
            if !fs::symlink_metadata(program.join(name))
                .is_ok_and(|meta| meta.is_file() && meta.len() > 0 && meta.mode() & 0o6022 == 0)
            {
                return false;
            }
        }
        if bundle_library(program.join("libmergedlo.so")).is_none_or(|meta| meta.len() == 0) {
            return false;
        }
        let Ok(file) = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(program.join("versionrc"))
        else {
            return false;
        };
        if !file
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.mode() & 0o6022 == 0)
        {
            return false;
        }
        let mut version = String::new();
        file.take((HEADER + 1) as u64)
            .read_to_string(&mut version)
            .is_ok()
            && version.len() <= HEADER
            && valid_versionrc(&version, path == Path::new(SYSTEM_OFFICE))
    }

    fn safe_bundle_tree(root: &Path, root_owned: bool) -> Option<()> {
        let device = fs::symlink_metadata(root).ok()?.dev();
        let mut directories = vec![(root.to_owned(), 0)];
        let mut total = 0;
        while let Some((directory, depth)) = directories.pop() {
            for entry in fs::read_dir(directory).ok()? {
                let path = entry.ok()?.path();
                let meta = fs::symlink_metadata(&path).ok()?;
                total += 1;
                if total > MAX_BUNDLE_ENTRIES
                    || meta.dev() != device
                    || (root_owned && meta.uid() != 0)
                {
                    return None;
                }
                if meta.is_symlink() {
                    bundle_library(path)?;
                    continue;
                }
                let forbidden_bits = if meta.is_file() { 0o6022 } else { 0o4022 };
                if meta.mode() & forbidden_bits != 0 {
                    return None;
                }
                if meta.is_dir() && depth < MAX_BUNDLE_DEPTH {
                    directories.push((path, depth + 1));
                } else if !meta.is_file() {
                    return None;
                }
            }
        }
        Some(())
    }

    fn configured_bundle(
        path: PathBuf,
        roots: Option<(&Path, &Path)>,
        home: Option<&Path>,
    ) -> Option<PathBuf> {
        if !path.is_absolute() || fs::canonicalize(&path).ok()? != path || !bundle_build(&path) {
            return None;
        }
        let system = path == Path::new(SYSTEM_OFFICE);
        let root_owned = roots.is_none() && !system;
        if let Some((workspace, data)) = roots {
            for directory in [workspace, data] {
                let directory = fs::canonicalize(directory).ok()?;
                if directory.starts_with(&path) || path.starts_with(&directory) {
                    return None;
                }
            }
        } else if root_owned {
            // A standalone viewer cannot establish a private bundle's separation
            // from a worker. Allow only fixed administrator installation roots
            // whose complete directory chain and contents are administrator-owned.
            if ![Path::new("/opt"), Path::new("/usr/local")]
                .iter()
                .any(|root| path.starts_with(root) && path != **root)
                || !path.ancestors().all(|directory| {
                    fs::symlink_metadata(directory)
                        .is_ok_and(|m| m.is_dir() && m.uid() == 0 && m.mode() & 0o4022 == 0)
                })
            {
                return None;
            }
        }
        // Keep unidirectional check for `home` so unpacking under `~/opt/...` works.
        if home
            .and_then(|home| fs::canonicalize(home).ok())
            .is_some_and(|home| home.starts_with(&path))
        {
            return None;
        }
        // The distro installation is already mounted read-only under /usr.
        if !system {
            safe_bundle_tree(&path, root_owned)?;
        }
        Some(path)
    }

    pub(super) fn from_environment(roots: Option<(&Path, &Path)>) -> Option<Converter> {
        let path = std::env::var_os("PA_OFFICE_PREVIEW_HOME")
            .map_or_else(|| PathBuf::from(SYSTEM_OFFICE), PathBuf::from);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        if !path.is_dir() || !host_available() {
            return None;
        }
        Some(Converter {
            bundle: configured_bundle(path, roots, home.as_deref())?,
        })
    }

    async fn read_reply<T: DeserializeOwned>(
        stdout: &mut (impl AsyncBufRead + Unpin),
        id: u32,
    ) -> Result<T, RpcError> {
        let mut line = Vec::new();
        loop {
            let buffer = stdout.fill_buf().await.map_err(|_| malformed())?;
            if buffer.is_empty() {
                return Err(if id == 1 && line.is_empty() {
                    unavailable()
                } else {
                    malformed()
                });
            }
            let newline = buffer.iter().position(|byte| *byte == b'\n');
            let count = newline.map_or(buffer.len(), |index| index + 1);
            if line.len() + count > HEADER {
                return Err(malformed());
            }
            line.extend_from_slice(&buffer[..count]);
            stdout.consume(count);
            if newline.is_some() {
                break;
            }
        }
        match serde_json::from_slice(&line).map_err(|_| malformed())? {
            Reply::Success(value) if value.id == id && value.jsonrpc == "2.0" => Ok(value.result),
            Reply::Failure(value) if value.id == id && value.jsonrpc == "2.0" => {
                Err(worker_error(id, value.error))
            }
            _ => Err(malformed()),
        }
    }

    fn parse_libreoffice_version(value: &str) -> Option<(u32, u32, u32)> {
        if value.len() > 64 {
            return None;
        }
        let mut parts = value.split('.');
        let major = parts.next()?.parse::<u32>().ok()?;
        let minor = parts.next()?.parse::<u32>().ok()?;
        let patch = parts.next()?.parse::<u32>().ok()?;
        if let Some(build) = parts.next() {
            build.parse::<u32>().ok()?;
        }
        if parts.next().is_some() {
            return None;
        }
        Some((major, minor, patch))
    }

    fn libreoffice_version_supported(version: &str) -> bool {
        if let Ok(strict) = std::env::var("PA_OFFICE_PREVIEW_VERSION")
            && !strict.is_empty()
        {
            return version == strict;
        }
        parse_libreoffice_version(version).is_some_and(|parsed| parsed >= MIN_LIBREOFFICE_VERSION)
    }

    fn validate_hello(hello: Hello) -> Result<(), RpcError> {
        if hello.protocol_version != 1
            || hello.name != "office-preview"
            || hello.converter != "libreoffice"
            || hello.limits != LIMITS
            || hello.os_sandbox
        {
            return Err(malformed());
        }
        if !libreoffice_version_supported(&hello.converter_version) {
            return Err(error("office_preview_converter_version_mismatch"));
        }
        Ok(())
    }

    fn is_digest(value: &str) -> bool {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }

    async fn read_pdf(
        stdout: &mut (impl AsyncRead + Unpin),
        pdf: Pdf,
        format: OfficeFormat,
        digest: &str,
    ) -> Result<Converted, RpcError> {
        if pdf.source_format != format
            || pdf.source_sha256 != digest
            || !(1..=LIMITS.pdf_bytes).contains(&pdf.pdf_bytes)
            || !is_digest(&pdf.pdf_sha256)
        {
            return Err(malformed());
        }
        let mut bytes = vec![0; pdf.pdf_bytes];
        stdout
            .read_exact(&mut bytes)
            .await
            .map_err(|_| malformed())?;
        if stdout.read(&mut [0; 1]).await.map_err(|_| malformed())? != 0 {
            return Err(malformed());
        }
        let end = bytes
            .iter()
            .rposition(|&byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0c | 0));
        if !bytes.starts_with(b"%PDF-")
            || !end.is_some_and(|end| bytes[..=end].ends_with(b"%%EOF"))
            || format!("{:x}", Sha256::digest(&bytes)) != pdf.pdf_sha256
        {
            return Err(malformed());
        }
        Ok(Converted {
            source_sha256: pdf.source_sha256,
            pdf_bytes: bytes,
            pdf_sha256: pdf.pdf_sha256,
        })
    }

    async fn exchange(
        mut stdin: ChildStdin,
        stdout: ChildStdout,
        format: OfficeFormat,
        source: &[u8],
        digest: &str,
    ) -> Result<Converted, RpcError> {
        let mut stdout = BufReader::new(stdout);
        stdin.write_all(INIT).await.map_err(|_| unavailable())?;
        validate_hello(read_reply(&mut stdout, 1).await?)?;
        let mut request = serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "office.convert",
            "params": { "format": format, "sha256": digest, "bytes": source.len() },
        }))
        .map_err(|_| malformed())?;
        request.push(b'\n');
        if request.len() > HEADER {
            return Err(malformed());
        }
        stdin.write_all(&request).await.map_err(|_| malformed())?;
        stdin.write_all(source).await.map_err(|_| malformed())?;
        stdin.shutdown().await.map_err(|_| malformed())?;
        drop(stdin);

        let pdf = read_reply(&mut stdout, 2).await?;
        read_pdf(&mut stdout, pdf, format, digest).await
    }

    fn check_start(cancel: &CancellationToken, deadline: Instant) -> Result<(), RpcError> {
        if cancel.is_cancelled() {
            return Err(error("office_preview_cancelled"));
        }
        if Instant::now() >= deadline {
            return Err(error("office_preview_timeout"));
        }
        Ok(())
    }

    async fn run(
        bundle: PathBuf,
        format: OfficeFormat,
        source: Vec<u8>,
        digest: String,
        cancel: CancellationToken,
        deadline: Instant,
    ) -> Result<Converted, RpcError> {
        check_start(&cancel, deadline)?;
        if !(1..=LIMITS.input_bytes).contains(&source.len()) {
            return Err(error("office_preview_limit"));
        }
        if !is_digest(&digest) || format!("{:x}", Sha256::digest(&source)) != digest {
            return Err(error("office_preview_source_mismatch"));
        }
        if !source.starts_with(b"PK\x03\x04") {
            return Err(error("office_preview_invalid_office"));
        }
        if !host_available()
            || fs::canonicalize(&bundle).ok().as_ref() != Some(&bundle)
            || !bundle_build(&bundle)
        {
            return Err(unavailable());
        }
        check_start(&cancel, deadline)?;
        // Keep distro-relative links under /usr; unpacked bundles get their own bind mount.
        let mut command = Command::new(BWRAP);
        command.args(SANDBOX_ARGS);
        if bundle == Path::new(SYSTEM_OFFICE) {
            command.args([
                "--ro-bind-try",
                "/etc/libreoffice",
                "/etc/libreoffice",
                "--symlink",
            ]);
        } else {
            command.arg("--ro-bind");
        }
        let mut child = command
            .arg(bundle)
            .args(WORK_ARGS)
            .arg(WORKER)
            .current_dir("/")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| unavailable())?;
        let work = async {
            let stdin = child.stdin.take().ok_or_else(malformed)?;
            let stdout = child.stdout.take().ok_or_else(malformed)?;
            let stderr = child.stderr.take().ok_or_else(malformed)?;
            let diagnostics = async {
                let mut bounded = stderr.take(STDERR_LIMIT + 1);
                let length = tokio::io::copy(&mut bounded, &mut tokio::io::sink())
                    .await
                    .map_err(|_| malformed())?;
                if length > STDERR_LIMIT {
                    return Err(malformed());
                }
                Ok(())
            };
            let (pdf, ()) = tokio::try_join!(
                exchange(stdin, stdout, format, &source, &digest),
                diagnostics
            )?;
            if !child.wait().await.map_err(|_| malformed())?.success() {
                return Err(malformed());
            }
            Ok(pdf)
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(error("office_preview_cancelled")),
            _ = tokio::time::sleep_until(deadline.into()) => Err(error("office_preview_timeout")),
            result = work => result,
        };
        if result.is_err() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        } else {
            check_start(&cancel, deadline)?;
        }
        result
    }

    async fn supervise(
        cancel: CancellationToken,
        work: impl Future<Output = Result<Converted, RpcError>> + Send + 'static,
    ) -> Result<Converted, RpcError> {
        let guard = cancel.drop_guard();
        let result = tokio::spawn(work).await.map_err(|_| malformed())?;
        let _ = guard.disarm();
        result
    }

    pub(super) async fn convert(
        converter: &Converter,
        format: OfficeFormat,
        source: Vec<u8>,
        digest: String,
        cancel: CancellationToken,
        deadline: Instant,
    ) -> Result<Converted, RpcError> {
        let deadline = deadline.min(Instant::now() + TIME_LIMIT);
        check_start(&cancel, deadline)?;
        let worker_cancel = cancel.child_token();
        supervise(
            worker_cancel.clone(),
            run(
                converter.bundle.clone(),
                format,
                source,
                digest,
                worker_cancel,
                deadline,
            ),
        )
        .await
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::{PermissionsExt, symlink};
        use tokio::sync::oneshot;

        fn make_bundle(bundle: &Path) {
            let program = bundle.join("program");
            fs::create_dir_all(&program).unwrap();
            fs::create_dir(bundle.join("share")).unwrap();
            // The product rejects group/other-writable converter trees. Pin the
            // fixture modes instead of inheriting the caller's umask (0002 left
            // these directories and files writable by the group).
            for directory in [bundle, program.as_path(), bundle.join("share").as_path()] {
                fs::set_permissions(directory, fs::Permissions::from_mode(0o755)).unwrap();
            }
            for name in [
                "soffice",
                "soffice.bin",
                "bootstraprc",
                "fundamentalrc",
                "libmergedlo.so",
            ] {
                let file = program.join(name);
                fs::write(&file, b"fixture").unwrap();
                fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
            }
            fs::write(
                program.join("versionrc"),
                "[Version]\nbuildid=9dea406ab7695df6325b11b0e19fdca8db4b7276\n",
            )
            .unwrap();
            fs::set_permissions(program.join("versionrc"), fs::Permissions::from_mode(0o644))
                .unwrap();
        }

        #[test]
        fn configured_office_mount_is_an_independent_canonical_tree() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let workspace = root.join("workspace");
            let data = root.join("data");
            fs::create_dir(&workspace).unwrap();
            fs::create_dir(&data).unwrap();
            // Placing the bundle under `home` (`root`), outside `workspace` and `data`, succeeds.
            let bundle = root.join("independent-converter");
            make_bundle(&bundle);
            assert!(configured_bundle(bundle.clone(), None, Some(&root)).is_none());
            assert_eq!(
                configured_bundle(bundle.clone(), Some((&workspace, &data)), Some(&root)),
                Some(bundle.clone())
            );
            // Any valid hex git buildid is accepted (no exact commit pin).
            fs::write(
                bundle.join("program/versionrc"),
                "[Version]\nbuildid=0123456789abcdef0123456789abcdef01234567\n",
            )
            .unwrap();
            assert_eq!(
                configured_bundle(bundle.clone(), Some((&workspace, &data)), Some(&root)),
                Some(bundle.clone())
            );
            // Placing the bundle INSIDE workspace or data_dir MUST be rejected (bidirectional).
            let inside_workspace = workspace.join("inside-converter");
            make_bundle(&inside_workspace);
            assert!(
                configured_bundle(inside_workspace, Some((&workspace, &data)), Some(&root))
                    .is_none()
            );
            let inside_data = data.join("inside-converter");
            make_bundle(&inside_data);
            assert!(
                configured_bundle(inside_data, Some((&workspace, &data)), Some(&root)).is_none()
            );
            // Workspace or data_dir being inside the bundle MUST also be rejected.
            make_bundle(&workspace);
            assert!(
                configured_bundle(workspace.clone(), Some((&workspace, &data)), None).is_none()
            );
            assert!(
                configured_bundle(
                    bundle.clone(),
                    Some((&workspace, &bundle.join("share"))),
                    None
                )
                .is_none()
            );
            // Bundle matching or enclosing `home` is rejected.
            assert!(
                configured_bundle(bundle.clone(), Some((&workspace, &data)), Some(&bundle))
                    .is_none()
            );
            assert!(
                configured_bundle("relative".into(), Some((&workspace, &data)), None).is_none()
            );
            let alias = root.join("alias");
            symlink(&bundle, &alias).unwrap();
            assert!(configured_bundle(alias, Some((&workspace, &data)), None).is_none());
            let escape = bundle.join("share/escape");
            symlink(&data, &escape).unwrap();
            assert!(configured_bundle(bundle.clone(), Some((&workspace, &data)), None).is_none());
            fs::remove_file(escape).unwrap();
            // Setuid / setgid bits on bundle executables or helper files MUST be rejected.
            let soffice = bundle.join("program/soffice");
            fs::set_permissions(&soffice, fs::Permissions::from_mode(0o4755)).unwrap();
            assert!(configured_bundle(bundle.clone(), Some((&workspace, &data)), None).is_none());
            fs::set_permissions(&soffice, fs::Permissions::from_mode(0o2755)).unwrap();
            assert!(configured_bundle(bundle.clone(), Some((&workspace, &data)), None).is_none());
            fs::set_permissions(&soffice, fs::Permissions::from_mode(0o755)).unwrap();
            let extra = bundle.join("share/helper");
            fs::write(&extra, b"helper").unwrap();
            fs::set_permissions(&extra, fs::Permissions::from_mode(0o2644)).unwrap();
            assert!(configured_bundle(bundle.clone(), Some((&workspace, &data)), None).is_none());
            fs::remove_file(extra).unwrap();
            // Malformed versionrc is still rejected.
            fs::write(bundle.join("program/versionrc"), "buildid=wrong\n").unwrap();
            assert!(configured_bundle(bundle, Some((&workspace, &data)), None).is_none());
        }

        #[test]
        fn configured_office_mount_accepts_only_local_library_links() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let workspace = root.join("workspace");
            let data = root.join("data");
            fs::create_dir(&workspace).unwrap();
            fs::create_dir(&data).unwrap();
            fs::write(data.join("escaped.so"), b"outside").unwrap();
            let bundle = root.join("converter");
            make_bundle(&bundle);
            let program = bundle.join("program");
            let library = program.join("libmergedlo.so");
            let soname = program.join("libmergedlo.so.1");
            let contents = program.join("libmergedlo.so.1.2");
            fs::rename(&library, &contents).unwrap();
            symlink("./libmergedlo.so.1", &library).unwrap();
            symlink("libmergedlo.so.1.2", &soname).unwrap();
            let accepts =
                || configured_bundle(bundle.clone(), Some((&workspace, &data)), None).is_some();
            assert_eq!(
                (bundle_build(&bundle), accepts()),
                (true, true),
                "a local SONAME chain must pass both launch and startup checks"
            );

            fs::create_dir(program.join("library-dir")).unwrap();
            for target in [
                contents.as_path(),
                Path::new("../../data/escaped.so"),
                Path::new("missing.so"),
                Path::new("libmergedlo.so"),
                Path::new("library-dir"),
            ] {
                fs::remove_file(&soname).unwrap();
                symlink(target, &soname).unwrap();
                assert!(!bundle_build(&bundle), "launch accepted {target:?}");
                assert!(!accepts(), "startup accepted {target:?}");
            }
            fs::remove_file(&soname).unwrap();
            symlink("libmergedlo.so.1.2", &soname).unwrap();
            let extra = program.join("extra.so");
            symlink("../../data/escaped.so", &extra).unwrap();
            assert!(!accepts(), "the tree must check optional library links");
            fs::remove_file(&extra).unwrap();
            fs::set_permissions(&contents, fs::Permissions::from_mode(0o666)).unwrap();
            assert!(
                !bundle_build(&bundle),
                "a linked library cannot be group-writable"
            );
            assert!(!accepts());
        }

        #[tokio::test]
        async fn office_handshake_requires_closed_exact_metadata_and_bounded_framing() {
            let valid = json!({"jsonrpc":"2.0","id":1,"result":{
                "protocol_version":1,"name":"office-preview","converter":"libreoffice",
                "converter_version":"26.8.2.2","limits":{"input_bytes":8388608,"pdf_bytes":8388608},
                "os_sandbox":false,
            }});
            let mut frame = serde_json::to_vec(&valid).unwrap();
            frame.resize(HEADER - 1, b' ');
            frame.push(b'\n');
            assert!(
                validate_hello(
                    read_reply(&mut BufReader::new(frame.as_slice()), 1)
                        .await
                        .unwrap()
                )
                .is_ok()
            );
            // Newer versions >= (26, 8, 2) are accepted without exact build pin.
            for newer in ["26.8.2", "26.8.2.3", "26.9.0.0", "27.2.0.1"] {
                let mut ok = valid.clone();
                ok["result"]["converter_version"] = json!(newer);
                let line = format!("{ok}\n");
                assert!(
                    validate_hello(
                        read_reply(&mut BufReader::new(line.as_bytes()), 1)
                            .await
                            .unwrap()
                    )
                    .is_ok(),
                    "version {newer} should be accepted"
                );
            }
            frame.insert(HEADER - 1, b' ');
            assert!(
                read_reply::<Hello>(&mut BufReader::new(frame.as_slice()), 1)
                    .await
                    .is_err()
            );
            assert!(
                read_reply::<Hello>(
                    &mut BufReader::new(serde_json::to_vec(&valid).unwrap().as_slice()),
                    1
                )
                .await
                .is_err()
            );
            for (key, replacement) in [
                ("protocol_version", json!(2)),
                ("converter_version", json!("26.8.1.9")),
                ("converter_version", json!("25.2.0.0")),
                ("converter_version", json!("not-a-version")),
                ("os_sandbox", json!(true)),
                ("limits", json!({"input_bytes":1,"pdf_bytes":8388608})),
            ] {
                let mut wrong = valid.clone();
                wrong["result"][key] = replacement;
                let line = format!("{wrong}\n");
                assert!(
                    validate_hello(
                        read_reply(&mut BufReader::new(line.as_bytes()), 1)
                            .await
                            .unwrap()
                    )
                    .is_err()
                );
            }
            let extra = format!(
                "{}\n",
                valid
                    .to_string()
                    .replacen("\"id\":1", "\"id\":1,\"id\":1", 1)
            );
            assert!(
                read_reply::<Hello>(&mut BufReader::new(extra.as_bytes()), 1)
                    .await
                    .is_err()
            );
            let mut extra = valid;
            extra["result"]["path"] = json!("/host");
            let line = format!("{extra}\n");
            assert!(
                read_reply::<Hello>(&mut BufReader::new(line.as_bytes()), 1)
                    .await
                    .is_err()
            );
            // Embedded office worker must parse LibreOffice version dynamically
            // rather than pinning a single release or commit hash.
            assert!(!WORKER.contains("26.8.2.2"));
            assert!(!WORKER.contains("9dea406ab7695df6325b11b0e19fdca8db4b7276"));
        }

        fn pdf_metadata(bytes: &[u8], source_sha256: &str) -> Pdf {
            Pdf {
                source_format: OfficeFormat::Docx,
                source_sha256: source_sha256.to_owned(),
                pdf_bytes: bytes.len(),
                pdf_sha256: format!("{:x}", Sha256::digest(bytes)),
            }
        }

        #[tokio::test]
        async fn office_binary_pdf_requires_exact_binding_length_eof_and_digest() {
            let body = b"%PDF-1.7\n\x00\x80\xff\n%%EOF\n";
            let source = "a".repeat(64);
            let result = read_pdf(
                &mut body.as_slice(),
                pdf_metadata(body, &source),
                OfficeFormat::Docx,
                &source,
            )
            .await
            .unwrap();
            assert_eq!(result.pdf_bytes.as_slice(), body);
            assert_eq!(result.source_sha256, source);
            assert_eq!(result.pdf_sha256, pdf_metadata(body, &source).pdf_sha256);
            for invalid in [
                &body[..body.len() - 1],
                &[body.as_slice(), b"tail"].concat(),
            ] {
                assert!(
                    read_pdf(
                        &mut &invalid[..],
                        pdf_metadata(body, &source),
                        OfficeFormat::Docx,
                        &source
                    )
                    .await
                    .is_err()
                );
            }
            assert!(
                read_pdf(
                    &mut body.as_slice(),
                    pdf_metadata(body, &source),
                    OfficeFormat::Xlsx,
                    &source
                )
                .await
                .is_err()
            );
            assert!(
                read_pdf(
                    &mut body.as_slice(),
                    pdf_metadata(body, "foreign"),
                    OfficeFormat::Docx,
                    &source
                )
                .await
                .is_err()
            );
            let mut mismatch = pdf_metadata(body, &source);
            mismatch.pdf_sha256 = "b".repeat(64);
            assert!(
                read_pdf(&mut body.as_slice(), mismatch, OfficeFormat::Docx, &source)
                    .await
                    .is_err()
            );
            let mut oversized = pdf_metadata(body, &source);
            oversized.pdf_bytes = LIMITS.pdf_bytes + 1;
            assert!(
                read_pdf(
                    &mut tokio::io::empty(),
                    oversized,
                    OfficeFormat::Docx,
                    &source
                )
                .await
                .is_err()
            );
        }

        #[tokio::test]
        async fn office_supervisor_keeps_lease_until_cancelled_work_settles() {
            let cancel = CancellationToken::new();
            let (started_tx, started) = oneshot::channel();
            let (stopping_tx, stopping) = oneshot::channel();
            let (finish, cleanup) = oneshot::channel();
            let (lease, mut released) = oneshot::channel::<()>();
            let caller = tokio::spawn(supervise(cancel.clone(), {
                async move {
                    let _held_resource = lease;
                    started_tx.send(()).unwrap();
                    cancel.cancelled().await;
                    stopping_tx.send(()).unwrap();
                    cleanup.await.unwrap();
                    Err(error("office_preview_cancelled"))
                }
            }));
            started.await.unwrap();
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
            stopping.await.unwrap();
            assert!(matches!(
                released.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            finish.send(()).unwrap();
            assert!(released.await.is_err());
        }
    }
}
