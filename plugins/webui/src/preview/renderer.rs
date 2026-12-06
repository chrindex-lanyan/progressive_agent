//! Private, one-page PDF rasterizer bridge.
use std::time::Instant;

use tokio_util::sync::CancellationToken;

use pa_plugin_protocol::RpcError;

pub(super) struct Renderer;

pub(super) struct Rendered {
    pub(super) page: u32,
    pub(super) pages: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) sha256: String,
    pub(super) bytes: usize,
    pub(super) data_base64: String,
}

impl Renderer {
    /// Async installation check that never blocks a Tokio worker thread.
    pub(super) async fn available_async() -> bool {
        #[cfg(target_os = "linux")]
        return linux::available_async().await;
        #[cfg(not(target_os = "linux"))]
        false
    }

    pub(super) async fn render(
        source: Vec<u8>,
        expected_sha256: String,
        page: u32,
        cancel: CancellationToken,
        deadline: Instant,
    ) -> Result<Rendered, RpcError> {
        #[cfg(target_os = "linux")]
        return linux::render(source, expected_sha256, page, cancel, deadline).await;
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (source, expected_sha256, page, cancel, deadline);
            Err(error("pdf_preview_renderer_unavailable"))
        }
    }
}

fn error(code: &'static str) -> RpcError {
    use pa_plugin_protocol::{CONFLICT, NOT_READY};
    let mut error = match code {
        "pdf_preview_source_mismatch" => RpcError::new(CONFLICT, "PDF preview source changed"),
        "pdf_preview_invalid_pdf" => RpcError::invalid_params("PDF source could not be rendered"),
        "pdf_preview_page_out_of_range" => {
            RpcError::invalid_params("PDF preview page is out of range")
        }
        "pdf_preview_limit" => RpcError::invalid_params("PDF preview limit exceeded"),
        "pdf_preview_cancelled" => RpcError::new(NOT_READY, "PDF preview was cancelled"),
        "pdf_preview_timeout" => RpcError::new(NOT_READY, "PDF preview timed out"),
        "pdf_preview_renderer_unavailable" => {
            RpcError::new(NOT_READY, "PDF preview renderer is unavailable")
        }
        "pdf_preview_renderer_version_mismatch" => {
            RpcError::new(NOT_READY, "PDF preview renderer version is unsupported")
        }
        _ => RpcError::new(NOT_READY, "PDF preview renderer failed"),
    };
    error.data = Some(serde_json::json!({ "code": code }));
    error
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{Rendered, error};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, de::DeserializeOwned};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
        path::{Path, PathBuf},
        process::Stdio,
        time::{Duration, Instant},
    };
    use tokio::{
        io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        process::{ChildStdin, ChildStdout, Command},
    };
    use tokio_util::sync::CancellationToken;

    use pa_plugin_protocol::{MAX_FRAME_BYTES, RpcError};

    const BWRAP: &str = "/usr/bin/bwrap";
    const PYTHON: &str = "/usr/bin/python3";
    const WORKER_PATH: &str = "plugins/python-pdf-preview/run.py";
    const MIN_POPPLER_VERSION: (u32, u32, u32) = (23, 12, 0);
    const PROBE_TIME_LIMIT: Duration = Duration::from_secs(3);
    const PROBE_FAILURE_TTL: Duration = Duration::from_secs(30);
    const SCRIPT_LIMIT: usize = 65_536;
    const REQUEST_FRAME: usize = 4096;
    const STDERR_LIMIT: u64 = 16 * 1024;
    const TIME_LIMIT: Duration = Duration::from_secs(10);
    const LIMITS: Limits = Limits {
        input_bytes: 8 * 1024 * 1024,
        pages: 1000,
        max_edge: 1600,
        pixels: 1_500_000,
        png_bytes: 512 * 1024,
    };
    const REPLY_FRAME: usize = LIMITS.png_bytes.div_ceil(3) * 4 + 4096;
    const INIT: &[u8] =
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocol_version\":1}}\n";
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
        "--dir",
        "/tmp",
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
        "--remount-ro",
        "/",
        "--setenv",
        "HOME",
        "/nonexistent",
        "--setenv",
        "XDG_CACHE_HOME",
        "/tmp",
        "--setenv",
        "TMPDIR",
        "/tmp",
        "--setenv",
        "LANG",
        "C.UTF-8",
        "--chdir",
        "/tmp",
    ];

    #[derive(Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    struct Limits {
        input_bytes: usize,
        pages: u32,
        max_edge: u32,
        pixels: u32,
        png_bytes: usize,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Hello {
        protocol_version: u32,
        name: String,
        renderer: String,
        renderer_version: String,
        limits: Limits,
        os_sandbox: bool,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Png {
        source_sha256: String,
        page: u32,
        pages: u32,
        width: u32,
        height: u32,
        sha256: String,
        bytes: usize,
        data: String,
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
        error("pdf_preview_renderer_unavailable")
    }

    fn malformed() -> RpcError {
        error("pdf_preview_renderer_failed")
    }

    fn worker_error(id: u32, value: WorkerError) -> RpcError {
        if value.code != -32000 || value.message != "PDF preview refused" {
            return malformed();
        }
        let code = match (id, value.data.code.as_str()) {
            (1, "renderer_unavailable" | "unsupported_platform") => {
                "pdf_preview_renderer_unavailable"
            }
            (2, "invalid_pdf" | "invalid_page_geometry") => "pdf_preview_invalid_pdf",
            (2, "page_out_of_range") => "pdf_preview_page_out_of_range",
            (2, "input_limit" | "page_limit" | "png_output_limit") => "pdf_preview_limit",
            (2, "source_mismatch") => "pdf_preview_source_mismatch",
            _ => "pdf_preview_renderer_failed",
        };
        error(code)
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

    fn worker_path(exe: &Path) -> Option<PathBuf> {
        let directory = exe.parent()?;
        if let Some(plugins) = directory.parent()
            && directory.ends_with("plugins/webui")
        {
            let sibling = plugins.join("python-pdf-preview/run.py");
            if sibling.is_file() {
                return Some(sibling);
            }
        }
        let packaged = directory.join(WORKER_PATH);
        if packaged.is_file() {
            return Some(packaged);
        }
        directory.ancestors().take(5).find_map(|root| {
            let worker = root.join(WORKER_PATH);
            (root.join("Cargo.toml").is_file() && worker.is_file()).then_some(worker)
        })
    }

    fn probe_available() -> bool {
        use std::io::Write;
        if !trusted_bwrap(BWRAP) || !trusted_system_python(PYTHON) {
            return false;
        }
        let Ok(worker) = freeze_worker() else {
            return false;
        };
        let Ok(mut child) = std::process::Command::new(BWRAP)
            .args(SANDBOX_ARGS)
            .args([PYTHON, "-I", "-B", "-u", "-c"])
            .arg(&worker)
            .current_dir("/")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        };
        if stdin.write_all(INIT).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        drop(stdin);
        let reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout
                .take((REQUEST_FRAME + 1) as u64)
                .read_to_end(&mut buf);
            buf
        });
        let deadline = Instant::now() + PROBE_TIME_LIMIT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let Ok(output) = reader.join() else {
            return false;
        };
        let Some(status) = status else {
            return false;
        };
        if !status.success() || output.is_empty() || output.len() > REQUEST_FRAME {
            return false;
        }
        let Some(nl) = output.iter().position(|byte| *byte == b'\n') else {
            return false;
        };
        if nl + 1 != output.len() {
            return false;
        }
        match serde_json::from_slice::<Reply<Hello>>(&output) {
            Ok(Reply::Success(value)) if value.id == 1 && value.jsonrpc == "2.0" => {
                validate_hello(value.result).is_ok()
            }
            _ => false,
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum ProbeState {
        Available,
        Unavailable { checked_at: Instant },
    }

    struct ProbeCache {
        state: std::sync::Mutex<Option<ProbeState>>,
        async_probe: tokio::sync::Mutex<()>,
    }

    impl ProbeCache {
        fn new() -> Self {
            Self {
                state: std::sync::Mutex::new(None),
                async_probe: tokio::sync::Mutex::new(()),
            }
        }

        fn cached(&self, now: Instant) -> Option<bool> {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match *guard {
                Some(ProbeState::Available) => Some(true),
                Some(ProbeState::Unavailable { checked_at })
                    if now.saturating_duration_since(checked_at) < PROBE_FAILURE_TTL =>
                {
                    Some(false)
                }
                _ => None,
            }
        }

        fn record(&self, available: bool, now: Instant) -> bool {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*guard, Some(ProbeState::Available)) {
                return true;
            }
            *guard = Some(if available {
                ProbeState::Available
            } else {
                ProbeState::Unavailable { checked_at: now }
            });
            available
        }

        #[cfg(test)]
        fn get_or_probe_sync(
            &self,
            now: impl Fn() -> Instant,
            probe: impl FnOnce() -> bool,
        ) -> bool {
            if let Some(cached) = self.cached(now()) {
                return cached;
            }
            let result = probe();
            self.record(result, now())
        }

        async fn get_or_probe_async<N, P>(&self, now: N, probe: P) -> bool
        where
            N: Fn() -> Instant + Send + Sync + 'static,
            P: FnOnce() -> bool + Send + 'static,
        {
            if let Some(cached) = self.cached(now()) {
                return cached;
            }
            let _guard = self.async_probe.lock().await;
            if let Some(cached) = self.cached(now()) {
                return cached;
            }
            let result = tokio::task::spawn_blocking(probe).await.unwrap_or(false);
            self.record(result, now())
        }
    }

    fn probe_cache() -> &'static ProbeCache {
        static PROBE_CACHE: std::sync::OnceLock<ProbeCache> = std::sync::OnceLock::new();
        PROBE_CACHE.get_or_init(ProbeCache::new)
    }

    pub(super) async fn available_async() -> bool {
        probe_cache()
            .get_or_probe_async(Instant::now, probe_available)
            .await
    }

    fn freeze_worker() -> Result<String, RpcError> {
        let exe = std::env::current_exe().map_err(|_| unavailable())?;
        let path = worker_path(&exe).ok_or_else(unavailable)?;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| unavailable())?;
        let meta = file.metadata().map_err(|_| unavailable())?;
        if !meta.is_file() || meta.len() == 0 || meta.len() > SCRIPT_LIMIT as u64 {
            return Err(unavailable());
        }
        let mut bytes = Vec::new();
        file.take((SCRIPT_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| unavailable())?;
        if bytes.is_empty() || bytes.len() > SCRIPT_LIMIT || bytes.contains(&0) {
            return Err(unavailable());
        }
        String::from_utf8(bytes).map_err(|_| unavailable())
    }

    async fn read_line(
        stdout: &mut (impl AsyncBufRead + Unpin),
        bound: usize,
    ) -> Result<Option<Vec<u8>>, RpcError> {
        let mut line = Vec::new();
        loop {
            let buffer = stdout.fill_buf().await.map_err(|_| malformed())?;
            if buffer.is_empty() {
                return if line.is_empty() {
                    Ok(None)
                } else {
                    Err(malformed())
                };
            }
            let newline = buffer.iter().position(|byte| *byte == b'\n');
            let count = newline.map_or(buffer.len(), |index| index + 1);
            if line.len() + count > bound {
                return Err(malformed());
            }
            line.extend_from_slice(&buffer[..count]);
            stdout.consume(count);
            if newline.is_some() {
                return Ok(Some(line));
            }
        }
    }

    async fn read_reply<T: DeserializeOwned>(
        stdout: &mut (impl AsyncBufRead + Unpin),
        id: u32,
        bound: usize,
    ) -> Result<T, RpcError> {
        let line = read_line(stdout, bound)
            .await?
            .ok_or_else(|| if id == 1 { unavailable() } else { malformed() })?;
        match serde_json::from_slice(&line).map_err(|_| malformed())? {
            Reply::Success(value) if value.id == id && value.jsonrpc == "2.0" => Ok(value.result),
            Reply::Failure(value) if value.id == id && value.jsonrpc == "2.0" => {
                Err(worker_error(id, value.error))
            }
            _ => Err(malformed()),
        }
    }

    fn parse_poppler_version(value: &str) -> Option<(u32, u32, u32)> {
        if value.len() > 64 {
            return None;
        }
        let mut parts = value.split('.');
        let major = parts.next()?.parse::<u32>().ok()?;
        let minor = parts.next()?.parse::<u32>().ok()?;
        let patch = parts.next()?.parse::<u32>().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some((major, minor, patch))
    }

    fn poppler_version_supported(version: &str) -> bool {
        if let Ok(strict) = std::env::var("PA_PDF_PREVIEW_POPPLER_VERSION")
            && !strict.is_empty()
        {
            return version == strict;
        }
        parse_poppler_version(version).is_some_and(|parsed| parsed >= MIN_POPPLER_VERSION)
    }

    fn validate_hello(hello: Hello) -> Result<(), RpcError> {
        if hello.protocol_version != 1
            || hello.name != "pdf-preview"
            || hello.renderer != "poppler-glib"
            || hello.limits != LIMITS
            || hello.os_sandbox
        {
            return Err(malformed());
        }
        if !poppler_version_supported(&hello.renderer_version) {
            return Err(error("pdf_preview_renderer_version_mismatch"));
        }
        Ok(())
    }

    fn validate_png(png: Png, digest: &str, page: u32) -> Result<Rendered, RpcError> {
        if png.source_sha256 != digest
            || png.page != page
            || !(page..=LIMITS.pages).contains(&png.pages)
            || !(1..=LIMITS.max_edge).contains(&png.width)
            || !(1..=LIMITS.max_edge).contains(&png.height)
            || png.width * png.height > LIMITS.pixels
            || !(1..=LIMITS.png_bytes).contains(&png.bytes)
            || png.data.len() != png.bytes.div_ceil(3) * 4
        {
            return Err(malformed());
        }
        let bytes = STANDARD.decode(&png.data).map_err(|_| malformed())?;
        // Check IHDR dimensions before the decoder can allocate pixel storage.
        if bytes.len() != png.bytes
            || !bytes.starts_with(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR")
            || bytes.get(16..20) != Some(png.width.to_be_bytes().as_slice())
            || bytes.get(20..24) != Some(png.height.to_be_bytes().as_slice())
            || STANDARD.encode(&bytes) != png.data
            || format!("{:x}", Sha256::digest(&bytes)) != png.sha256
        {
            return Err(malformed());
        }
        // Decode the complete raster under the page limits, including the final
        // chunk. A worker cannot append another image or return an animation.
        let mut cursor = std::io::Cursor::new(bytes.as_slice());
        let mut decoder = png::Decoder::new_with_limits(
            &mut cursor,
            png::Limits {
                bytes: 16 * 1024 * 1024,
            },
        );
        decoder.set_ignore_text_chunk(true);
        decoder.set_ignore_iccp_chunk(true);
        let mut reader = decoder.read_info().map_err(|_| malformed())?;
        let size = reader
            .output_buffer_size()
            .filter(|&n| n <= LIMITS.pixels as usize * 8)
            .ok_or_else(malformed)?;
        let mut pixels = vec![0; size];
        reader.next_frame(&mut pixels).map_err(|_| malformed())?;
        reader.finish().map_err(|_| malformed())?;
        let info = reader.info();
        if info.animation_control.is_some() || info.frame_control.is_some() {
            return Err(malformed());
        }
        drop(reader);
        if cursor.position() != bytes.len() as u64 {
            return Err(malformed());
        }
        Ok(Rendered {
            page: png.page,
            pages: png.pages,
            width: png.width,
            height: png.height,
            sha256: png.sha256,
            bytes: png.bytes,
            data_base64: png.data,
        })
    }

    async fn exchange(
        mut stdin: ChildStdin,
        stdout: ChildStdout,
        source: &[u8],
        digest: &str,
        page: u32,
    ) -> Result<Png, RpcError> {
        let mut stdout = BufReader::new(stdout);
        stdin.write_all(INIT).await.map_err(|_| unavailable())?;
        validate_hello(read_reply(&mut stdout, 1, REQUEST_FRAME).await?)?;
        let request = json!({
            "jsonrpc": "2.0", "id": 2, "method": "pdf.render",
            "params": { "sha256": digest, "page": page, "bytes": source.len() },
        });
        let mut request = serde_json::to_vec(&request).map_err(|_| malformed())?;
        request.push(b'\n');
        if request.len() > REQUEST_FRAME {
            return Err(malformed());
        }
        stdin.write_all(&request).await.map_err(|_| malformed())?;
        stdin.write_all(source).await.map_err(|_| malformed())?;
        stdin.shutdown().await.map_err(|_| malformed())?;
        drop(stdin);

        let png = read_reply(&mut stdout, 2, REPLY_FRAME.min(MAX_FRAME_BYTES)).await?;
        if stdout.read(&mut [0; 1]).await.map_err(|_| malformed())? != 0 {
            return Err(malformed());
        }
        Ok(png)
    }

    fn check_start(cancel: &CancellationToken, deadline: Instant) -> Result<(), RpcError> {
        if cancel.is_cancelled() {
            return Err(error("pdf_preview_cancelled"));
        }
        if Instant::now() >= deadline {
            return Err(error("pdf_preview_timeout"));
        }
        Ok(())
    }

    async fn run(
        source: Vec<u8>,
        digest: String,
        page: u32,
        cancel: CancellationToken,
        deadline: Instant,
    ) -> Result<Rendered, RpcError> {
        check_start(&cancel, deadline)?;
        if source.len() > LIMITS.input_bytes {
            return Err(error("pdf_preview_limit"));
        }
        if !(1..=LIMITS.pages).contains(&page) {
            return Err(error("pdf_preview_page_out_of_range"));
        }
        if format!("{:x}", Sha256::digest(&source)) != digest {
            return Err(error("pdf_preview_source_mismatch"));
        }
        if !source.starts_with(b"%PDF-") {
            return Err(error("pdf_preview_invalid_pdf"));
        }
        if !trusted_bwrap(BWRAP) || !trusted_system_python(PYTHON) {
            return Err(unavailable());
        }
        let worker = freeze_worker()?;
        check_start(&cancel, deadline)?;
        let mut child = Command::new(BWRAP)
            .args(SANDBOX_ARGS)
            .args([PYTHON, "-I", "-B", "-u", "-c"])
            .arg(worker)
            .current_dir("/")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| unavailable())?;
        let exchange = async {
            let stdin = child.stdin.take().ok_or_else(malformed)?;
            let stdout = child.stdout.take().ok_or_else(malformed)?;
            let stderr = child.stderr.take().ok_or_else(malformed)?;
            let diagnostics = async {
                let mut bounded = stderr.take(STDERR_LIMIT + 1);
                let read = tokio::io::copy(&mut bounded, &mut tokio::io::sink())
                    .await
                    .map_err(|_| malformed())?;
                if read > STDERR_LIMIT {
                    return Err(malformed());
                }
                Ok(())
            };
            let (png, ()) =
                tokio::try_join!(exchange(stdin, stdout, &source, &digest, page), diagnostics)?;
            if !child.wait().await.map_err(|_| malformed())?.success() {
                return Err(malformed());
            }
            Ok(png)
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(error("pdf_preview_cancelled")),
            _ = tokio::time::sleep_until(deadline.into()) => Err(error("pdf_preview_timeout")),
            result = exchange => result,
        };
        let png = match result {
            Ok(png) => png,
            Err(error) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return Err(error);
            }
        };
        check_start(&cancel, deadline)?;
        let validation = tokio::task::spawn_blocking(move || validate_png(png, &digest, page));
        await_validation(validation, &cancel, deadline.into()).await
    }

    async fn await_validation(
        mut validation: tokio::task::JoinHandle<Result<Rendered, RpcError>>,
        cancel: &CancellationToken,
        deadline: tokio::time::Instant,
    ) -> Result<Rendered, RpcError> {
        let reason = tokio::select! {
            biased;
            _ = cancel.cancelled() => "pdf_preview_cancelled",
            _ = tokio::time::sleep_until(deadline) => "pdf_preview_timeout",
            result = &mut validation => return result.map_err(|_| malformed())?,
        };
        // Abort queued work. An active blocking decode retains the request's
        // capacity until it finishes.
        validation.abort();
        let _ = validation.await;
        Err(error(reason))
    }

    pub(super) async fn render(
        source: Vec<u8>,
        digest: String,
        page: u32,
        cancel: CancellationToken,
        deadline: Instant,
    ) -> Result<Rendered, RpcError> {
        let deadline = deadline.min(Instant::now() + TIME_LIMIT);
        check_start(&cancel, deadline)?;
        let worker_cancel = cancel.child_token();
        // A caller dropping this future also cancels the owning supervisor task.
        let _guard = worker_cancel.clone().drop_guard();
        tokio::spawn(run(source, digest, page, worker_cancel, deadline))
            .await
            .map_err(|_| malformed())?
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test]
        async fn renderer_frames_require_lf_and_exact_bounded_envelopes() {
            let valid = b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":7}\n";
            let mut reader = BufReader::new(valid.as_slice());
            assert_eq!(
                read_reply::<u32>(&mut reader, 2, valid.len())
                    .await
                    .unwrap(),
                7
            );
            for invalid in [
                &valid[..valid.len() - 1],
                b"{\"jsonrpc\":\"2.0\",\"id\":2,\"id\":2,\"result\":7}\n",
                b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":7,\"extra\":null}\n",
                b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":7,\"error\":null}\n",
            ] {
                assert!(
                    read_reply::<u32>(&mut BufReader::new(invalid), 2, REQUEST_FRAME)
                        .await
                        .is_err()
                );
            }
            assert!(
                read_reply::<u32>(&mut BufReader::new(valid.as_slice()), 2, valid.len() - 1)
                    .await
                    .is_err()
            );
        }

        fn hello() -> Hello {
            Hello {
                protocol_version: 1,
                name: "pdf-preview".into(),
                renderer: "poppler-glib".into(),
                renderer_version: "23.12.0".into(),
                limits: LIMITS,
                os_sandbox: false,
            }
        }

        #[test]
        fn renderer_handshake_enforces_minimum_version_and_limits() {
            assert!(validate_hello(hello()).is_ok());
            for newer in ["23.12.1", "24.01.0", "25.03.0"] {
                let mut ok = hello();
                ok.renderer_version = newer.into();
                assert!(
                    validate_hello(ok).is_ok(),
                    "version {newer} should be supported"
                );
            }
            for older_or_bad in ["23.11.9", "22.12.0", "23.12", "23.12.0.1", "bad"] {
                let mut rejected = hello();
                rejected.renderer_version = older_or_bad.into();
                assert_eq!(
                    validate_hello(rejected).unwrap_err().data.unwrap()["code"],
                    "pdf_preview_renderer_version_mismatch",
                    "version {older_or_bad} should be rejected"
                );
            }
            let mut different = hello();
            different.limits.png_bytes *= 2;
            assert!(validate_hello(different).is_err());
            let mut different = hello();
            different.os_sandbox = true;
            assert!(validate_hello(different).is_err());
        }

        #[test]
        fn shipped_worker_is_a_sibling_of_the_webui_plugin() {
            let root = tempfile::tempdir().unwrap();
            let worker = root.path().join(WORKER_PATH);
            fs::create_dir_all(worker.parent().unwrap()).unwrap();
            fs::write(&worker, b"# packaged worker").unwrap();
            assert_eq!(
                worker_path(&root.path().join("plugins/webui/webui")),
                Some(worker.clone())
            );
            assert_eq!(worker_path(&root.path().join("webui")), Some(worker));
        }

        #[test]
        fn trusted_executable_mode_rejects_setuid_setgid_and_writable_bits() {
            use std::os::unix::fs::{PermissionsExt, symlink};
            assert!(trusted_executable_mode(0o100755));
            assert!(trusted_executable_mode(0o100555));
            for bad in [0o104755, 0o102755, 0o106755, 0o100775, 0o100757, 0o100644] {
                assert!(
                    !trusted_executable_mode(bad),
                    "mode {bad:#o} must be rejected"
                );
            }
            // Symlink passed to `trusted_bwrap` must always fail closed.
            let temp = tempfile::tempdir().unwrap();
            let target = temp.path().join("real-bwrap");
            fs::write(&target, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
            let link = temp.path().join("link-bwrap");
            symlink(&target, &link).unwrap();
            assert!(!trusted_bwrap(link.to_str().unwrap()));
        }

        fn preview_fixture() -> Vec<u8> {
            let mut bytes = Vec::new();
            let mut encoder = png::Encoder::new(&mut bytes, 3, 2);
            encoder.set_color(png::ColorType::Rgb);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[120; 3 * 2 * 3]).unwrap();
            writer.finish().unwrap();
            bytes
        }

        #[test]
        fn renderer_rejects_png_result_tampering_after_validating_a_real_raster() {
            let bytes = preview_fixture();
            let source = "0".repeat(64);
            let png = |bytes: &[u8]| Png {
                source_sha256: source.clone(),
                page: 1,
                pages: 2,
                width: 3,
                height: 2,
                sha256: format!("{:x}", Sha256::digest(bytes)),
                bytes: bytes.len(),
                data: STANDARD.encode(bytes),
            };
            let result = validate_png(png(&bytes), &source, 1).unwrap();
            assert_eq!(
                (result.width, result.height, result.bytes),
                (3, 2, bytes.len())
            );
            assert_eq!(STANDARD.decode(result.data_base64).unwrap(), bytes);
            let mut wrong = png(&bytes);
            wrong.sha256 = "0".repeat(64);
            assert!(validate_png(wrong, &source, 1).is_err());
            let mut wrong = png(&bytes);
            wrong.width = 4;
            assert!(validate_png(wrong, &source, 1).is_err());
            assert!(validate_png(png(&bytes), &source, 2).is_err());
            // Recomputed digest and unchanged IHDR still cannot pass a truncated PNG.
            assert!(validate_png(png(&bytes[..bytes.len() - 12]), &source, 1).is_err());
            let joined = [bytes.as_slice(), bytes.as_slice()].concat();
            assert!(validate_png(png(&joined), &source, 1).is_err());
        }

        #[tokio::test(start_paused = true)]
        async fn stopped_preview_waits_for_active_png_validation() {
            for timed_out in [false, true] {
                let cancel = CancellationToken::new();
                let (started, active) = tokio::sync::oneshot::channel();
                let (release, finished) = tokio::sync::oneshot::channel();
                let validation = tokio::task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    finished.blocking_recv().unwrap();
                    Err(malformed())
                });
                active.await.unwrap();
                let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
                let waiting = await_validation(validation, &cancel, deadline);
                tokio::pin!(waiting);
                assert!(futures_util::poll!(&mut waiting).is_pending());
                let reason = if timed_out {
                    tokio::time::advance(Duration::from_secs(1)).await;
                    "pdf_preview_timeout"
                } else {
                    cancel.cancel();
                    "pdf_preview_cancelled"
                };
                assert!(futures_util::poll!(&mut waiting).is_pending());
                release.send(()).unwrap();
                let failure = waiting.await.err().unwrap();
                assert_eq!(failure.data.unwrap()["code"], reason);
            }
        }

        #[tokio::test]
        async fn renderer_refuses_cancelled_or_expired_requests_before_discovery() {
            let cancel = CancellationToken::new();
            cancel.cancel();
            let cancelled = render(Vec::new(), String::new(), 1, cancel, Instant::now())
                .await
                .err()
                .unwrap();
            assert_eq!(cancelled.data.unwrap()["code"], "pdf_preview_cancelled");
            let expired = render(
                Vec::new(),
                String::new(),
                1,
                CancellationToken::new(),
                Instant::now(),
            )
            .await
            .err()
            .unwrap();
            assert_eq!(expired.data.unwrap()["code"], "pdf_preview_timeout");
        }

        #[test]
        fn probe_cache_expires_transient_failures_and_caches_success_permanently() {
            use std::sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            };

            let cache = ProbeCache::new();
            let base = Instant::now();
            let clock = Arc::new(std::sync::Mutex::new(base));
            let now = {
                let clock = clock.clone();
                move || *clock.lock().unwrap()
            };
            let calls = Arc::new(AtomicUsize::new(0));

            // 1. Transient failure is cached for PROBE_FAILURE_TTL.
            let c1 = calls.clone();
            assert!(!cache.get_or_probe_sync(now.clone(), move || {
                c1.fetch_add(1, Ordering::SeqCst);
                false
            }));
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            // Within TTL: served from cache without re-probing.
            *clock.lock().unwrap() = base + PROBE_FAILURE_TTL - Duration::from_secs(1);
            let c2 = calls.clone();
            assert!(!cache.get_or_probe_sync(now.clone(), move || {
                c2.fetch_add(1, Ordering::SeqCst);
                true
            }));
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            // At/past TTL: failure expires and re-probes -> succeeds.
            *clock.lock().unwrap() = base + PROBE_FAILURE_TTL;
            let c3 = calls.clone();
            assert!(cache.get_or_probe_sync(now.clone(), move || {
                c3.fetch_add(1, Ordering::SeqCst);
                true
            }));
            assert_eq!(calls.load(Ordering::SeqCst), 2);

            // Success is cached permanently even well past TTL.
            *clock.lock().unwrap() = base + PROBE_FAILURE_TTL * 100;
            let c4 = calls.clone();
            assert!(cache.get_or_probe_sync(now, move || {
                c4.fetch_add(1, Ordering::SeqCst);
                false
            }));
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }

        #[tokio::test]
        async fn probe_cache_async_runs_on_blocking_pool_coalesces_and_recovers_after_ttl() {
            use std::sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            };

            let cache = Arc::new(ProbeCache::new());
            let base = Instant::now();
            let clock = Arc::new(std::sync::Mutex::new(base));
            let calls = Arc::new(AtomicUsize::new(0));
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();

            // 1. Concurrent async probes coalesce and run off the Tokio worker thread.
            let worker_thread = std::thread::current().id();
            let probe_thread = Arc::new(std::sync::Mutex::new(None));
            let first = {
                let cache = cache.clone();
                let clock = clock.clone();
                let calls = calls.clone();
                let probe_thread = probe_thread.clone();
                tokio::spawn(async move {
                    cache
                        .get_or_probe_async(
                            move || *clock.lock().unwrap(),
                            move || {
                                *probe_thread.lock().unwrap() = Some(std::thread::current().id());
                                calls.fetch_add(1, Ordering::SeqCst);
                                let _ = entered_tx.send(());
                                let _ = release_rx.blocking_recv();
                                false
                            },
                        )
                        .await
                })
            };
            entered_rx.await.unwrap();
            let second = {
                let cache = cache.clone();
                let clock = clock.clone();
                let calls = calls.clone();
                tokio::spawn(async move {
                    cache
                        .get_or_probe_async(
                            move || *clock.lock().unwrap(),
                            move || {
                                calls.fetch_add(1, Ordering::SeqCst);
                                true
                            },
                        )
                        .await
                })
            };
            // Give second task a turn so it queues behind `async_probe`.
            tokio::task::yield_now().await;
            release_tx.send(()).unwrap();
            assert!(!first.await.unwrap());
            assert!(!second.await.unwrap());
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_ne!(
                probe_thread.lock().unwrap().unwrap(),
                worker_thread,
                "async probe must run on spawn_blocking pool, never the Tokio worker thread"
            );

            // 2. After TTL expiry, async probe retries and caches `true` permanently.
            *clock.lock().unwrap() = base + PROBE_FAILURE_TTL;
            let recovered = cache
                .get_or_probe_async(
                    {
                        let clock = clock.clone();
                        move || *clock.lock().unwrap()
                    },
                    {
                        let calls = calls.clone();
                        move || {
                            calls.fetch_add(1, Ordering::SeqCst);
                            true
                        }
                    },
                )
                .await;
            assert!(recovered);
            assert_eq!(calls.load(Ordering::SeqCst), 2);

            *clock.lock().unwrap() = base + PROBE_FAILURE_TTL * 10;
            let permanent = cache
                .get_or_probe_async(move || *clock.lock().unwrap(), {
                    let calls = calls.clone();
                    move || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        false
                    }
                })
                .await;
            assert!(permanent);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }
    }
}
