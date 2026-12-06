//! Read-only document bridge. All source access stays in the confined Core host.
use super::document_write_args::{MAX_OPS, MAX_SPEC, MAX_WRITE, WriteArgs as DocumentWriteArgs};
use super::*;
use base64::Engine;
use futures_util::StreamExt;
use serde_json::value::RawValue;
use tokio::io::AsyncWriteExt;
use tokio_util::codec::{FramedRead, LinesCodec};

pub(super) const MAX_INPUT: usize = 8 * 1024 * 1024;
const MAX_OUTPUT: usize = 256 * 1024;
const ROOT_SOURCE_LIMIT: usize = 4 * 1024 * 1024;
const ROOT_PARSE_LIMIT: Duration = Duration::from_secs(20);
const MAX_REPLY: usize = MAX_OUTPUT + 4096;
const PUBLIC_OPERATIONS: [&str; 2] = ["document.inspect", "document.write"];
const WORKER_OPERATIONS: [&str; 3] = [
    PUBLIC_OPERATIONS[0],
    PUBLIC_OPERATIONS[1],
    "document.validate",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EmptyArgs {}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InspectArgs {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub path: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    document_id: Option<String>,
    format: String,
    #[serde(default = "first")]
    start: usize,
    #[serde(default = "ten")]
    limit: usize,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    sheet: Option<usize>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    column_start: Option<usize>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    column_limit: Option<usize>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    expected_sha256: Option<String>,
}
fn first() -> usize {
    1
}
fn ten() -> usize {
    10
}

fn media_type(format: &str) -> Option<&'static str> {
    match format {
        "docx" => Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        "xlsx" => Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        "pptx" => Some("application/vnd.openxmlformats-officedocument.presentationml.presentation"),
        "pdf" => Some("application/pdf"),
        _ => None,
    }
}
impl InspectArgs {
    pub(super) fn root_relative_path(&self) -> Result<&str, ToolError> {
        let path = self
            .path
            .as_deref()
            .ok_or_else(|| format_err("invalid_document_source"))?;
        let scheme = path.split_once(':').is_some_and(|(scheme, _)| {
            let mut chars = scheme.bytes();
            chars.next().is_some_and(|c| c.is_ascii_alphabetic())
                && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
        });
        if self.document_id.is_some()
            || Path::new(path).is_absolute()
            || path.contains('\\')
            || path.contains("://")
            || scheme
        {
            return Err(format_err("invalid_document_source"));
        }
        Ok(path)
    }

    pub(super) fn format(&self) -> &str {
        &self.format
    }

    pub(super) fn document_id(&self) -> Result<Option<Uuid>, ToolError> {
        self.document_id
            .as_deref()
            .map(|value| {
                let id = Uuid::parse_str(value).map_err(|_| format_err("invalid_document_id"))?;
                if id.is_nil() || id.to_string() != value {
                    return Err(format_err("invalid_document_id"));
                }
                Ok(id)
            })
            .transpose()
    }

    pub(super) fn verify_digest(&self, digest: &str) -> Result<(), ToolError> {
        if self
            .expected_sha256
            .as_deref()
            .is_some_and(|expected| expected != digest)
        {
            return Err(err("conflict"));
        }
        Ok(())
    }

    pub(super) fn validate(&self) -> Result<(), ToolError> {
        if self.path.is_some() == self.document_id()?.is_some() {
            return Err(format_err("invalid_document_source"));
        }
        if media_type(&self.format).is_none() {
            return Err(format_err("unsupported_document_format"));
        }
        if self.start == 0
            || self.start
                > if self.format == "xlsx" {
                    1_048_576
                } else {
                    10_000
                }
            || self.limit == 0
            || self.limit > if self.format == "pdf" { 10 } else { 64 }
            || self.sheet.is_some_and(|v| v == 0 || v > 100)
            || self.column_start.is_some_and(|v| v == 0 || v > 16_384)
            || self.column_limit.is_some_and(|v| v == 0 || v > 64)
            || self.column_start.unwrap_or(1) + self.column_limit.unwrap_or(16) > 16_385
            || (self.format != "xlsx"
                && (self.sheet.is_some()
                    || self.column_start.is_some()
                    || self.column_limit.is_some()))
        {
            return Err(format_err("invalid_document_range"));
        }
        if self.expected_sha256.as_ref().is_some_and(|value| {
            value.len() != 64
                || !value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }) {
            return Err(format_err("invalid_document_hash"));
        }
        Ok(())
    }
}

const BWRAP: &str = "/usr/bin/bwrap";
const SANDBOX_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
static SANDBOX_READY: OnceLock<bool> = OnceLock::new();
static SANDBOX_PROBE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone)]
pub(super) struct Launch {
    program: PathBuf,
    program_stamp: Value,
    sandbox_stamp: Value,
    prefix: Option<PathBuf>,
    script: String,
    script_hash: String,
    #[cfg(test)]
    pub(super) spawn_hook: Option<Arc<dyn Fn(u32) + Send + Sync>>,
}

fn file_stamp(metadata: &std::fs::Metadata) -> Value {
    json!([
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mode(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec()
    ])
}

fn sandbox_unavailable() -> ToolError {
    err("document_sandbox_unavailable")
}

fn bwrap_stamp(path: &Path) -> Result<Value, ToolError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|_| sandbox_unavailable())?;
    if !metadata.is_file()
        || metadata.uid() != 0
        || metadata.mode() & 0o6022 != 0
        || metadata.mode() & 0o111 == 0
    {
        return Err(sandbox_unavailable());
    }
    Ok(file_stamp(&metadata))
}

fn program_stamp(path: &Path) -> Result<Value, ToolError> {
    let metadata = std::fs::metadata(path).map_err(|_| err("document_python_unavailable"))?;
    let euid = nix::unistd::geteuid().as_raw();
    let owner = metadata.uid();
    // The configured interpreter is operator-trusted code. Root-owned system
    // interpreters and the operator's own virtualenv are accepted, but never a
    // set-id binary, a world-writable file, or a group-writable root binary.
    let mutable = metadata.mode() & 0o002 != 0 || (owner == 0 && metadata.mode() & 0o020 != 0);
    if !metadata.is_file()
        || metadata.mode() & 0o111 == 0
        || metadata.mode() & 0o6000 != 0
        || mutable
        || (owner != 0 && owner != euid)
    {
        return Err(err("document_python_unavailable"));
    }
    Ok(file_stamp(&metadata))
}

fn interpreter_prefix(program: &Path) -> Result<Option<PathBuf>, ToolError> {
    // A standard virtualenv is identified by pyvenv.cfg next to bin/. Its
    // executable normally links to the system interpreter, so both the venv
    // prefix and /usr must be visible in the sandbox.
    let declared = program
        .parent()
        .and_then(Path::parent)
        .filter(|prefix| prefix.join("pyvenv.cfg").is_file());
    let canonical =
        std::fs::canonicalize(program).map_err(|_| err("document_python_unavailable"))?;
    if !canonical.starts_with("/usr") {
        return Err(err("document_python_unsupported"));
    }
    let Some(prefix) = declared else {
        return Ok(None);
    };
    let resolved = std::fs::canonicalize(prefix).map_err(|_| err("document_python_unavailable"))?;
    if resolved.starts_with("/usr") {
        // /usr is already mounted read-only.
        return Ok(None);
    }
    if !permitted_prefix(&resolved) {
        // Never turn an accidental system/home directory into a sandbox mount.
        return Err(err("document_python_unsupported"));
    }
    Ok(Some(prefix.to_path_buf()))
}

fn permitted_prefix(prefix: &Path) -> bool {
    if prefix == Path::new("/")
        || [
            "/home", "/root", "/etc", "/var", "/tmp", "/opt", "/boot", "/run", "/srv",
        ]
        .iter()
        .any(|root| prefix == Path::new(root))
    {
        return false;
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .is_none_or(|home| prefix != home)
}

fn sandbox_args(prefix: Option<&Path>) -> Vec<OsString> {
    // Same namespace profile as the preview workers: no workspace, no user
    // home, no network. /tmp is a private tmpfs, so the final --remount-ro /
    // cannot make it read-only and Python libraries may still use a temp dir.
    let mut args: Vec<OsString> = [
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
        "--tmpfs",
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
        "/etc/ld.so.cache",
        "/etc/ld.so.cache",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    if let Some(prefix) = prefix {
        args.push(OsString::from("--ro-bind"));
        args.push(prefix.as_os_str().to_owned());
        args.push(prefix.as_os_str().to_owned());
    }
    args.extend(
        [
            "--remount-ro",
            "/",
            "--setenv",
            "HOME",
            "/nonexistent",
            "--setenv",
            "TMPDIR",
            "/tmp",
            "--setenv",
            "LANG",
            "C.UTF-8",
            "--chdir",
            "/tmp",
        ]
        .into_iter()
        .map(OsString::from),
    );
    args
}

fn sandbox_argv(launch: &Launch) -> (PathBuf, Vec<OsString>) {
    let mut args = sandbox_args(launch.prefix.as_deref());
    args.push(launch.program.as_os_str().to_owned());
    args.extend(["-I", "-B", "-u", "-c"].map(OsString::from));
    args.push(OsString::from(&launch.script));
    (PathBuf::from(BWRAP), args)
}

fn probe_sandbox(bwrap: &Path, prefix: Option<&Path>) -> Result<(), ToolError> {
    let mut args = sandbox_args(prefix);
    args.push(OsString::from("/usr/bin/true"));
    let mut child = std::process::Command::new(bwrap)
        .args(args)
        .current_dir("/")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| sandbox_unavailable())?;
    let deadline = std::time::Instant::now() + SANDBOX_PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => return Err(sandbox_unavailable()),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(sandbox_unavailable());
            }
        }
    }
}

fn sandbox_available() -> Result<(), ToolError> {
    if let Some(ready) = SANDBOX_READY.get() {
        return if *ready {
            Ok(())
        } else {
            Err(sandbox_unavailable())
        };
    }
    let _guard = SANDBOX_PROBE_LOCK
        .lock()
        .map_err(|_| sandbox_unavailable())?;
    if let Some(ready) = SANDBOX_READY.get() {
        return if *ready {
            Ok(())
        } else {
            Err(sandbox_unavailable())
        };
    }
    let ready = probe_sandbox(Path::new(BWRAP), None).is_ok();
    let _ = SANDBOX_READY.set(ready);
    if ready {
        Ok(())
    } else {
        Err(sandbox_unavailable())
    }
}
fn locate(directory: &Path) -> Option<PathBuf> {
    let packaged = directory.join("plugins/python-documents/run.py");
    if packaged.is_file() {
        return Some(packaged);
    }
    directory.ancestors().take(5).find_map(|root| {
        let path = root.join("plugins/python-documents/run.py");
        (root.join("Cargo.toml").is_file() && path.is_file()).then_some(path)
    })
}
impl Launch {
    pub(super) fn freeze(settings: &ToolSettings) -> Result<Self, ToolError> {
        // Preserve an explicitly configured virtualenv path: canonicalizing the
        // Python symlink would silently switch back to the system environment.
        let program = settings
            .document_python
            .clone()
            .or_else(|| {
                let python = PathBuf::from(std::env::var_os("HOME")?)
                    .join(".local/share/progressive-agent/document-tools/bin/python");
                python.is_file().then_some(python)
            })
            .or_else(|| {
                crate::tools::discovery::discover_env()
                    .into_iter()
                    .find(|item| item.name == "python3")
                    .map(|item| item.program)
            })
            .ok_or_else(|| err("document_python_unavailable"))?;
        let stamp = program_stamp(&program)?;
        let sandbox_stamp = bwrap_stamp(Path::new(BWRAP))?;
        sandbox_available()?;
        let prefix = interpreter_prefix(&program)?;
        let path = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().and_then(locate))
            .ok_or_else(|| err("document_plugin_missing"))?;
        let mut file = std::fs::File::open(&path).map_err(|_| err("document_plugin_missing"))?;
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take(65_537)
            .read_to_end(&mut bytes)
            .map_err(|_| err("document_plugin_missing"))?;
        if bytes.len() > 65_536 {
            return Err(err("document_plugin_invalid"));
        }
        let script_hash = hash(&bytes);
        let script = String::from_utf8(bytes).map_err(|_| err("document_plugin_invalid"))?;
        Ok(Self {
            program,
            program_stamp: stamp,
            sandbox_stamp,
            prefix,
            script,
            script_hash,
            #[cfg(test)]
            spawn_hook: None,
        })
    }
    pub(super) fn binding(&self) -> Value {
        json!({"program":self.program,"program_stamp":self.program_stamp,"script_sha256":self.script_hash,
            "sandbox":"bubblewrap","cwd":"/tmp","protocol_version":1})
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    jsonrpc: String,
    id: u64,
    #[serde(default, deserialize_with = "present")]
    result: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "present")]
    error: Option<PluginError>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginError {
    code: i64,
    message: String,
    data: ErrorData,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorData {
    code: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    protocol_version: u64,
    name: String,
    operations: Vec<String>,
    formats: BTreeMap<String, Format>,
    limits: BTreeMap<String, u64>,
    local_only: bool,
    writes: bool,
    os_sandbox: bool,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Format {
    inspect: bool,
    generate: bool,
    edit: bool,
    unit: String,
    dependencies: Vec<Dependency>,
    limitations: Vec<String>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Dependency {
    package: String,
    required_version: String,
    version: Option<String>,
    ready: bool,
    code: String,
}
impl Hello {
    fn validate(&self, operations: &[&str]) -> Result<(), ToolError> {
        let formats = ["docx", "pdf", "pptx", "xlsx"];
        let limits: BTreeMap<String, u64> = [
            ("input_bytes", MAX_INPUT as u64),
            ("output_bytes", MAX_OUTPUT as u64),
            ("archive_bytes", 32 * 1024 * 1024),
            ("archive_members", 2048),
            ("units", 10_000),
            ("selection_units", 64),
            ("pdf_selection_pages", 10),
            ("cell_columns", 64),
            ("text_utf8_bytes", 16_384),
            ("address_space_bytes", 512 * 1024 * 1024),
            ("cpu_seconds", 20),
            ("write_bytes", MAX_WRITE as u64),
            ("write_operations", MAX_OPS as u64),
            ("write_spec_bytes", MAX_SPEC as u64),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
        if self.protocol_version != 1
            || self.name != "documents"
            || !self
                .operations
                .iter()
                .map(String::as_str)
                .eq(operations.iter().copied())
            || !self.local_only
            || !self.writes
            || self.os_sandbox
            || self.formats.keys().map(String::as_str).collect::<Vec<_>>() != formats
            || self.limits != limits
        {
            return Err(err("document_plugin_handshake"));
        }
        for (name, format) in &self.formats {
            let unit = match name.as_str() {
                "docx" => "block",
                "xlsx" => "row",
                "pptx" => "slide",
                _ => "page",
            };
            let writable = name != "pdf" && format.inspect;
            if format.generate != writable
                || format.edit != format.inspect
                || format.unit != unit
                || format.dependencies.is_empty()
                || format.dependencies.len() > 2
                || format.limitations.len() > 8
                || format.limitations.iter().any(|v| v.len() > 1024)
                || format.inspect != format.dependencies.iter().all(|d| d.ready)
                || format.dependencies.iter().any(|d| {
                    d.package.len() > 64
                        || d.required_version.len() > 64
                        || d.version.as_ref().is_some_and(|v| v.len() > 128)
                        || ![
                            "ready",
                            "missing_dependency",
                            "incompatible_dependency",
                            "dependency_import_failed",
                        ]
                        .contains(&d.code.as_str())
                        || d.ready != (d.code == "ready")
                        || (d.ready && d.version.as_ref() != Some(&d.required_version))
                })
            {
                return Err(err("document_plugin_handshake"));
            }
        }
        Ok(())
    }
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Inspection {
    format: String,
    sha256: String,
    unit: String,
    total_units: usize,
    start: usize,
    next_start: Option<usize>,
    units: Vec<Value>,
    structure: Value,
    limitations: Vec<String>,
    untrusted: bool,
    writes: bool,
}
impl Inspection {
    fn validate(&self, args: &InspectArgs, digest: &str, hello: &Hello) -> Result<(), ToolError> {
        let format = &hello.formats[&args.format];
        if self.format != args.format
            || self.sha256 != digest
            || self.unit != format.unit
            || self.start != args.start
            || self.units.len() > args.limit
            || !self.untrusted
            || self.writes
            || self.limitations != format.limitations
            || !self.structure.is_object()
            || self.total_units
                > if self.format == "xlsx" {
                    1_048_576
                } else {
                    10_000
                }
            || self.start > self.total_units.saturating_add(1)
            || (self.units.is_empty() && self.start <= self.total_units)
        {
            return Err(err("document_plugin_result"));
        }
        for (offset, unit) in self.units.iter().enumerate() {
            let index = args.start + offset;
            let kinds: &[&str] = match args.format.as_str() {
                "docx" => &["paragraph", "table"],
                "xlsx" => &["row"],
                "pptx" => &["slide"],
                _ => &["page"],
            };
            if unit["index"].as_u64() != Some(index as u64)
                || index > self.total_units
                || !unit["kind"]
                    .as_str()
                    .is_some_and(|kind| kinds.contains(&kind))
                || !valid_unit(unit, args)
            {
                return Err(err("document_plugin_result"));
            }
        }
        let end = args.start + self.units.len();
        let next = (!self.units.is_empty() && end <= self.total_units).then_some(end);
        if self.next_start != next {
            return Err(err("document_plugin_result"));
        }
        if args.format == "xlsx" {
            if !exact_keys(
                &self.structure,
                &[
                    "sheet",
                    "sheets",
                    "formula_calculation",
                    "column_start",
                    "column_limit",
                ],
            ) || self.structure["sheet"].as_u64() != Some(args.sheet.unwrap_or(1) as u64)
                || self.structure["column_start"].as_u64()
                    != Some(args.column_start.unwrap_or(1) as u64)
                || self.structure["column_limit"].as_u64()
                    != Some(args.column_limit.unwrap_or(16) as u64)
                || self.structure["formula_calculation"] != false
                || !self.structure["sheets"].as_array().is_some_and(|sheets| {
                    !sheets.is_empty()
                        && sheets.len() <= 100
                        && sheets.iter().enumerate().all(|(i, sheet)| {
                            exact_keys(sheet, &["index", "name"])
                                && sheet["index"].as_u64() == Some(i as u64 + 1)
                                && sheet["name"].as_str().is_some_and(|name| name.len() <= 256)
                        })
                })
            {
                return Err(err("document_plugin_result"));
            }
        } else if !exact_keys(&self.structure, &[]) {
            return Err(err("document_plugin_result"));
        }
        Ok(())
    }
}

fn exact_keys(value: &Value, keys: &[&str]) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key))
    })
}
fn valid_text(value: &Value) -> bool {
    value["text"]
        .as_str()
        .is_some_and(|text| text.len() <= 16_384)
        && value["text_truncated"].is_boolean()
}
fn valid_rows(value: &Value) -> bool {
    value.as_array().is_some_and(|rows| {
        rows.len() <= 256
            && rows.iter().all(|row| {
                row.as_array().is_some_and(|cells| {
                    cells.len() <= 64
                        && cells.iter().enumerate().all(|(i, cell)| {
                            exact_keys(cell, &["column", "text", "text_truncated"])
                                && cell["column"].as_u64() == Some(i as u64 + 1)
                                && valid_text(cell)
                        })
                })
            })
    })
}
fn valid_unit(value: &Value, args: &InspectArgs) -> bool {
    match value["kind"].as_str() {
        Some("paragraph") => {
            exact_keys(value, &["index", "kind", "text", "text_truncated"]) && valid_text(value)
        }
        Some("table") => {
            exact_keys(value, &["index", "kind", "rows"]) && valid_rows(&value["rows"])
        }
        Some("row") => {
            exact_keys(value, &["index", "kind", "cells"])
                && value["cells"].as_array().is_some_and(|cells| {
                    cells.len() == args.column_limit.unwrap_or(16)
                        && cells.iter().enumerate().all(|(i, cell)| {
                            exact_keys(cell, &["column", "value", "type", "text_truncated"])
                                && cell["column"].as_u64()
                                    == Some((args.column_start.unwrap_or(1) + i) as u64)
                                && cell["type"].as_str().is_some_and(|kind| {
                                    ["n", "s", "f", "b", "e", "d", "inlineStr"].contains(&kind)
                                })
                                && cell["text_truncated"].is_boolean()
                                && (cell["value"].is_null()
                                    || cell["value"].is_number()
                                    || cell["value"].is_boolean()
                                    || cell["value"]
                                        .as_str()
                                        .is_some_and(|text| text.len() <= 16_384))
                        })
                })
        }
        Some("slide") => {
            exact_keys(value, &["index", "kind", "shapes"])
                && value["shapes"].as_array().is_some_and(|shapes| {
                    shapes.len() <= 512
                        && shapes.iter().all(|shape| {
                            shape["id"].as_u64().is_some_and(|id| id > 0)
                                && match shape["kind"].as_str() {
                                    Some("text") => {
                                        exact_keys(shape, &["id", "kind", "text", "text_truncated"])
                                            && valid_text(shape)
                                    }
                                    Some("table") => {
                                        exact_keys(shape, &["id", "kind", "rows"])
                                            && valid_rows(&shape["rows"])
                                    }
                                    Some("group" | "omitted") => exact_keys(shape, &["id", "kind"]),
                                    _ => false,
                                }
                        })
                })
        }
        Some("page") => {
            exact_keys(
                value,
                &[
                    "index",
                    "kind",
                    "text",
                    "text_truncated",
                    "width",
                    "height",
                    "rotation",
                ],
            ) && valid_text(value)
                && ["width", "height"].iter().all(|key| {
                    value[*key]
                        .as_f64()
                        .is_some_and(|size| size.is_finite() && size > 0.0)
                })
                && value["rotation"]
                    .as_i64()
                    .is_some_and(|angle| angle % 90 == 0)
        }
        _ => false,
    }
}

async fn frame<R: tokio::io::AsyncRead + Unpin>(
    lines: &mut FramedRead<R, LinesCodec>,
    id: u64,
) -> Result<Box<RawValue>, ToolError> {
    let line = lines
        .next()
        .await
        .ok_or_else(|| err("document_plugin_exited"))?
        .map_err(|_| err("document_plugin_frame"))?;
    let value: Frame = serde_json::from_str(&line).map_err(|_| err("document_plugin_frame"))?;
    if value.jsonrpc != "2.0" || value.id != id || value.result.is_some() == value.error.is_some() {
        return Err(err("document_plugin_frame"));
    }
    if let Some(error) = value.error {
        if error.code != -32000 || error.message.len() > 128 {
            return Err(err("document_plugin_frame"));
        }
        let code = match error.data.code.as_str() {
            "document_dependency_unavailable" => "document_dependency_unavailable",
            "document_archive_limit"
            | "document_units_limit"
            | "document_table_limit"
            | "document_shape_limit"
            | "document_page_stream_limit"
            | "document_resource_limit" => "document_resource_limit",
            "document_unit_output_limit" | "document_output_limit" => "document_output_limit",
            "encrypted_document_unsupported" => "encrypted_document_unsupported",
            "active_document_unsupported" => "active_document_unsupported",
            "unsupported_cell_value" => "unsupported_document_cell",
            "document_range" => "invalid_document_range",
            "document_format_mismatch" => "document_format_mismatch",
            "unsafe_or_invalid_document_xml"
            | "invalid_document_archive"
            | "unsupported_document_archive" => "invalid_document_archive",
            "document_parse_failed" => "document_parse_failed",
            "invalid_document_write" | "invalid_params" => "invalid_document_write",
            "document_write_spec_too_large" | "document_write_spec_limit" => {
                "document_write_spec_too_large"
            }
            "document_target_kind" => "document_target_kind",
            "document_sheet_name_conflict" => "document_sheet_name_conflict",
            "document_source_mismatch" => "conflict",
            _ => "document_plugin_failed",
        };
        return Err(err(code));
    }
    value.result.ok_or_else(|| err("document_plugin_result"))
}

pub(super) struct RootDocumentPlan {
    pub(super) args: InspectArgs,
    pub(super) root_id: Uuid,
    pub(super) target: Target,
    pub(super) launch: Launch,
    pub(super) source_not_after: std::time::Instant,
}

impl RootDocumentPlan {
    pub(super) fn binding(&self) -> Value {
        json!({"root_id":self.root_id,"target":target_binding(&self.target),"plugin":self.launch.binding()})
    }
}

pub(super) fn check_root_document(
    check: &CheckRootDocument,
    cancel: &CancellationToken,
    deadline: std::time::Instant,
) -> Result<(), ToolError> {
    check_start(cancel, Some(deadline))?;
    check()?;
    check_start(cancel, Some(deadline))
}

#[derive(Clone, Copy)]
enum InspectAdmission<'a> {
    WorkspacePath,
    BoundAttachment,
    AttachedRoot(&'a CheckRootDocument),
}

struct InspectInput<'a> {
    args: &'a InspectArgs,
    bytes: &'a [u8],
    digest: &'a str,
    output_bytes: usize,
    admission: InspectAdmission<'a>,
}

enum Input<'a> {
    Inspect(InspectInput<'a>),
    Write(&'a DocumentWriteArgs, Option<(&'a [u8], &'a str)>, usize),
    Validate(crate::document_uploads::DocumentFormat, &'a [u8], &'a str),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Validated {
    format: crate::document_uploads::DocumentFormat,
    sha256: String,
    bytes: usize,
}

pub(super) async fn validate_upload(
    launch: &Launch,
    format: crate::document_uploads::DocumentFormat,
    bytes: &[u8],
    digest: &str,
    bound: usize,
    cancel: &CancellationToken,
    deadline: std::time::Instant,
) -> Result<(), ToolError> {
    check_start(cancel, Some(deadline))?;
    if bytes.is_empty() || bytes.len() > bound {
        return Err(err("document_resource_limit"));
    }
    if hash(bytes) != digest {
        return Err(err("conflict"));
    }
    call(
        launch.clone(),
        Some(Input::Validate(format, bytes, digest)),
        cancel,
        Instant::from_std(deadline),
    )
    .await?;
    check_start(cancel, Some(deadline))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Written {
    format: String,
    sha256: String,
    data: String,
    bytes: usize,
    operation_count: usize,
    limitations: Vec<String>,
}
impl Written {
    fn bytes(&self, args: &DocumentWriteArgs, bound: usize) -> Result<Vec<u8>, ToolError> {
        if self.format != args.format
            || self.operation_count != args.operations.len()
            || self.bytes == 0
            || self.bytes > bound
            || self.data.len() > bound.div_ceil(3) * 4
            || self.limitations.is_empty()
            || self.limitations.len() > 8
            || self.limitations.iter().any(|line| line.len() > 1024)
        {
            return Err(err("document_plugin_result"));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&self.data)
            .map_err(|_| err("document_plugin_result"))?;
        if bytes.len() != self.bytes
            || (args.format != "pdf" && !bytes.starts_with(b"PK\x03\x04"))
            || hash(&bytes) != self.sha256
        {
            return Err(err("document_plugin_result"));
        }
        if args.format == "pdf" {
            validate_written_pdf(&bytes)?;
        } else {
            validate_written_archive(&bytes, &args.format)?;
        }
        Ok(bytes)
    }
}

// Independently check binary transport and container bounds before publication.
// Format semantics and XML parsing remain the pinned document plugin's job.
fn validate_written_archive(bytes: &[u8], format: &str) -> Result<(), ToolError> {
    let invalid = || err("document_plugin_result");
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|_| invalid())?;
    if archive.is_empty() || archive.len() > 2048 {
        return Err(invalid());
    }
    let main = match format {
        "docx" => "word/document.xml",
        "xlsx" => "xl/workbook.xml",
        "pptx" => "ppt/presentation.xml",
        _ => return Err(invalid()),
    };
    let mut names = BTreeSet::new();
    let mut expanded = 0_u64;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|_| invalid())?;
        let name = entry.name().to_owned();
        if name.starts_with('/')
            || name.contains('\\')
            || name.split('/').any(|part| matches!(part, "." | ".."))
            || name.to_ascii_lowercase().contains("vbaproject")
            || !names.insert(name)
            || entry.size() > MAX_INPUT as u64
            || !matches!(
                entry.compression(),
                zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated
            )
        {
            return Err(invalid());
        }
        expanded = expanded.checked_add(entry.size()).ok_or_else(invalid)?;
        if expanded > 32 * 1024 * 1024 {
            return Err(invalid());
        }
        let expected = entry.size();
        let read = std::io::copy(&mut entry.by_ref().take(expected + 1), &mut std::io::sink())
            .map_err(|_| invalid())?;
        if read != expected {
            return Err(invalid());
        }
    }
    if !["[Content_Types].xml", "_rels/.rels", main]
        .iter()
        .all(|name| names.contains(*name))
    {
        return Err(invalid());
    }
    Ok(())
}

// Check the classic xref envelope emitted by our pinned PDF writer. Parsing
// and page semantics are checked in the plugin before returning any bytes.
fn validate_written_pdf(bytes: &[u8]) -> Result<(), ToolError> {
    let invalid = || err("document_plugin_result");
    let header = bytes.get(..8).ok_or_else(invalid)?;
    if !(header.starts_with(b"%PDF-1.") && (b'0'..=b'7').contains(&header[7])
        || header == b"%PDF-2.0")
    {
        return Err(invalid());
    }
    let mut lines = bytes
        .rsplit(|byte| *byte == b'\n')
        .map(|line| line.trim_ascii())
        .filter(|line| !line.is_empty());
    if lines.next() != Some(b"%%EOF".as_slice()) {
        return Err(invalid());
    }
    let offset = lines
        .next()
        .filter(|line| line.len() <= 20 && line.iter().all(u8::is_ascii_digit))
        .and_then(|line| std::str::from_utf8(line).ok())
        .and_then(|line| line.parse::<usize>().ok())
        .filter(|offset| *offset >= 9)
        .ok_or_else(invalid)?;
    if lines.next() != Some(b"startxref".as_slice())
        || !bytes
            .get(offset..)
            .is_some_and(|tail| tail.starts_with(b"xref\n") || tail.starts_with(b"xref\r\n"))
    {
        return Err(invalid());
    }
    Ok(())
}

async fn call(
    launch: Launch,
    input: Option<Input<'_>>,
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<Value, ToolError> {
    check_start(cancel, Some(deadline.into_std()))?;
    if program_stamp(&launch.program)? != launch.program_stamp {
        return Err(err("document_python_changed"));
    }
    if bwrap_stamp(Path::new(BWRAP))? != launch.sandbox_stamp {
        return Err(sandbox_unavailable());
    }
    sandbox_available()?;
    if let Some(Input::Inspect(InspectInput {
        admission: InspectAdmission::AttachedRoot(check),
        ..
    })) = &input
    {
        check_root_document(check, cancel, deadline.into_std())?;
    }
    let (program, args) = sandbox_argv(&launch);
    let mut child = Command::new(program)
        .args(args)
        .current_dir("/")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| sandbox_unavailable())?;
    #[cfg(test)]
    if let Some(hook) = &launch.spawn_hook
        && let Some(pid) = child.id()
    {
        hook(pid);
    }
    let reap_before_return = matches!(
        &input,
        Some(
            Input::Validate(..)
                | Input::Inspect(InspectInput {
                    admission: InspectAdmission::BoundAttachment
                        | InspectAdmission::AttachedRoot(_),
                    ..
                })
        )
    );
    let operation = async {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| err("document_plugin_stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| err("document_plugin_stdout"))?;
        let reply_bound = match &input {
            Some(Input::Write(_, _, bound)) => bound.div_ceil(3) * 4 + 16_384,
            Some(Input::Validate(..)) => 4096,
            _ => MAX_REPLY,
        };
        let mut lines = FramedRead::new(stdout, LinesCodec::new_with_max_length(reply_bound));
        stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocol_version\":1}}\n")
            .await.map_err(|_| err("document_plugin_write"))?;
        let raw = frame(&mut lines, 1).await?;
        let hello: Hello =
            serde_json::from_str(raw.get()).map_err(|_| err("document_plugin_handshake"))?;
        hello.validate(&WORKER_OPERATIONS)?;
        let result = if let Some(Input::Inspect(InspectInput {
            args,
            bytes,
            digest,
            output_bytes,
            ..
        })) = &input
        {
            if !hello.formats[&args.format].inspect {
                return Err(err("document_dependency_unavailable"));
            }
            let mut params =
                serde_json::to_value(args).map_err(|_| err("document_plugin_request"))?;
            let fields = params.as_object_mut().expect("inspect args");
            for key in ["path", "document_id", "expected_sha256"] {
                fields.remove(key);
            }
            params["data"] = json!(base64::engine::general_purpose::STANDARD.encode(bytes));
            params["sha256"] = json!(digest);
            params["output_bytes"] = json!(output_bytes);
            let mut request = serde_json::to_vec(
                &json!({"jsonrpc":"2.0","id":2,"method":"document.inspect","params":params}),
            )
            .map_err(|_| err("document_plugin_request"))?;
            request.push(b'\n');
            stdin
                .write_all(&request)
                .await
                .map_err(|_| err("document_plugin_write"))?;
            let raw = frame(&mut lines, 2).await?;
            if raw.get().len() > *output_bytes {
                return Err(err("document_output_limit"));
            }
            let result: Inspection =
                serde_json::from_str(raw.get()).map_err(|_| err("document_plugin_result"))?;
            result.validate(args, digest, &hello)?;
            serde_json::to_value(result).map_err(|_| err("document_plugin_result"))?
        } else if let Some(Input::Validate(format, bytes, digest)) = &input {
            if !hello.formats[format.as_str()].inspect {
                return Err(err("document_dependency_unavailable"));
            }
            let mut request = serde_json::to_vec(&json!({
                "jsonrpc":"2.0","id":2,"method":"document.validate",
                "params":{"format":format,"sha256":digest,"data":base64::engine::general_purpose::STANDARD.encode(bytes)}
            })).map_err(|_| err("document_plugin_request"))?;
            request.push(b'\n');
            stdin
                .write_all(&request)
                .await
                .map_err(|_| err("document_plugin_write"))?;
            let raw = frame(&mut lines, 2).await?;
            let result: Validated =
                serde_json::from_str(raw.get()).map_err(|_| err("document_plugin_result"))?;
            if result.format != *format || result.sha256 != *digest || result.bytes != bytes.len() {
                return Err(err("document_plugin_result"));
            }
            Value::Null
        } else if let Some(Input::Write(args, source, bound)) = &input {
            let format = &hello.formats[&args.format];
            let available = if source.is_some() {
                format.edit
            } else {
                format.generate
            };
            if !available {
                return Err(err("document_dependency_unavailable"));
            }
            let mut params =
                json!({"format": args.format, "operations":args.operations,"max_bytes":bound});
            if let Some((bytes, digest)) = source {
                params["data"] = json!(base64::engine::general_purpose::STANDARD.encode(bytes));
                params["sha256"] = json!(digest);
            }
            let mut request = serde_json::to_vec(
                &json!({"jsonrpc":"2.0","id":2,"method":"document.write","params":params}),
            )
            .map_err(|_| err("document_plugin_request"))?;
            request.push(b'\n');
            stdin
                .write_all(&request)
                .await
                .map_err(|_| err("document_plugin_write"))?;
            let raw = frame(&mut lines, 2).await?;
            let result: Written =
                serde_json::from_str(raw.get()).map_err(|_| err("document_plugin_result"))?;
            serde_json::to_value(result).map_err(|_| err("document_plugin_result"))?
        } else {
            serde_json::to_value(hello).map_err(|_| err("document_plugin_result"))?
        };
        drop(stdin);
        // The reader has one operation, so any extra notification/response/log is
        // a protocol failure. A result alone never hides a crash or extra reply.
        if lines.next().await.is_some() {
            return Err(err("document_plugin_extra_frame"));
        }
        if !child
            .wait()
            .await
            .map_err(|_| err("document_plugin_exited"))?
            .success()
        {
            return Err(err("document_plugin_exited"));
        }
        Ok(result)
    };
    let result = tokio::select! { biased;
        _ = cancel.cancelled() => Err(err("cancelled")),
        _ = tokio::time::sleep_until(deadline) => Err(err("timeout")),
        value = operation => value,
    };
    if result.is_err() {
        let _ = child.start_kill();
        if reap_before_return {
            let _ = child.wait().await;
        } else {
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
    }
    result
}

impl Inner {
    fn document_deadline(&self, not_after: Option<std::time::Instant>) -> Instant {
        let deadline = Instant::now() + Duration::from_millis(self.settings.timeout_ms);
        not_after
            .map(Instant::from_std)
            .map_or(deadline, |other| deadline.min(other))
    }
    pub(super) async fn document_capabilities(
        &self,
        launch: Launch,
        cancel: CancellationToken,
        not_after: Option<std::time::Instant>,
    ) -> ToolOutcome {
        match call(launch, None, &cancel, self.document_deadline(not_after)).await {
            Ok(mut value) => {
                // Upload validation is a private worker operation, not a model tool.
                value["operations"] = json!(PUBLIC_OPERATIONS);
                if value.to_string().len() > self.settings.max_output_bytes {
                    return failure(err("document_output_limit"), "none");
                }
                ToolOutcome {
                    status: "completed".into(),
                    result: value,
                    effect: "none".into(),
                    artifacts: vec![],
                }
            }
            Err(error) => before_start_failure(error),
        }
    }
    pub(super) async fn inspect_document(
        self: Arc<Self>,
        args: InspectArgs,
        target: Target,
        launch: Launch,
        cancel: CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
    ) -> ToolOutcome {
        let deadline = self.document_deadline(not_after);
        let result = async {
            let lock = target_lock(&target)?;
            let guard = tokio::select! { biased;
                _ = cancel.cancelled() => return Err(err("cancelled")),
                _ = tokio::time::sleep_until(deadline) => return Err(err("timeout")),
                guard = lock.lock_owned() => guard,
            };
            let inner = self.clone();
            let worker_cancel = cancel.clone();
            let bytes = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                let bound = inner.settings.max_file_bytes.min(MAX_INPUT);
                let dir = inner.verify(&target, false)?;
                let mut file = open_existing(&inner, &dir, &target, bound)?;
                check_start(&worker_cancel, Some(deadline.into_std()))?;
                start()?;
                inner.verify(&target, false)?;
                inner.check_handle_location(file.as_raw_fd(), &target.resolved)?;
                #[cfg(test)]
                inner.record_content_read();
                let (bytes, _) = snapshot(&mut file, bound, &worker_cancel)?;
                inner.check_handle_location(file.as_raw_fd(), &target.resolved)?;
                inner.verify(&target, false)?;
                check_start(&worker_cancel, Some(deadline.into_std()))?;
                Ok::<_, ToolError>(bytes)
            })
            .await
            .map_err(|_| err("worker_lost"))??;
            let digest = hash(&bytes);
            args.verify_digest(&digest)?;
            let mime = media_type(&args.format).expect("validated document format");
            let source =
                json!({"path":args.path,"sha256":digest,"bytes":bytes.len(),"media_type":mime});
            let value = self
                .inspect_document_bytes(
                    &args,
                    &bytes,
                    &digest,
                    source,
                    launch,
                    &cancel,
                    deadline,
                    InspectAdmission::WorkspacePath,
                )
                .await?;
            Ok(ToolOutcome {
                status: "completed".into(),
                result: value,
                effect: "none".into(),
                artifacts: vec![Artifact {
                    sha256: digest,
                    bytes,
                    media_type: mime.into(),
                }],
            })
        }
        .await;
        match result {
            Ok(outcome) => outcome,
            Err(error) => before_start_failure(error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn inspect_document_bytes(
        &self,
        args: &InspectArgs,
        bytes: &[u8],
        digest: &str,
        source: Value,
        launch: Launch,
        cancel: &CancellationToken,
        deadline: Instant,
        admission: InspectAdmission<'_>,
    ) -> Result<Value, ToolError> {
        let budget = self.settings.max_output_bytes.min(MAX_OUTPUT);
        let content_budget = budget
            .checked_sub(source.to_string().len() + 32)
            .filter(|size| *size > 0)
            .ok_or_else(|| err("document_output_limit"))?;
        let mut value = call(
            launch,
            Some(Input::Inspect(InspectInput {
                args,
                bytes,
                digest,
                output_bytes: content_budget,
                admission,
            })),
            cancel,
            deadline,
        )
        .await?;
        value["source"] = source;
        if value.to_string().len() > budget {
            return Err(err("document_output_limit"));
        }
        Ok(value)
    }

    pub(super) async fn inspect_root_document(
        self: Arc<Self>,
        plan: RootDocumentPlan,
        options: RootDocumentExecution,
    ) -> Result<RootDocumentInspection, ToolError> {
        let RootDocumentExecution {
            cancel,
            start,
            check,
            run_not_after,
            workspace,
        } = options;
        let RootDocumentPlan {
            args,
            root_id,
            target,
            launch,
            source_not_after,
        } = plan;
        let cancel = cancel.child_token();
        let cancel_on_drop = cancel.clone().drop_guard();
        let operation = tokio::spawn(async move {
            // The supervisor retains admission through parser reap. The actual
            // reader also owns it while the blocking thread is still running.
            let reader_workspace = workspace.clone();
            let _workspace = workspace;
            let source_not_after = source_not_after.min(run_not_after);
            let source_deadline = Instant::from_std(source_not_after);
            let lock = target_lock(&target)?;
            let guard = tokio::select! { biased;
                _ = cancel.cancelled() => return Err(err("cancelled")),
                _ = tokio::time::sleep_until(source_deadline) => return Err(err("timeout")),
                guard = lock.lock_owned() => guard,
            };
            let inner = self.clone();
            let worker_cancel = cancel.clone();
            let worker_check = check.clone();
            let mut worker = tokio::task::spawn_blocking(move || {
                let _workspace = reader_workspace;
                let _guard = guard;
                let validate =
                    || check_root_document(&worker_check, &worker_cancel, source_not_after);
                validate()?;
                // Only verify metadata until the one-shot start is consumed.
                inner.verify(&target, false)?;
                validate()?;
                start()?;
                validate()?;
                let dir = inner.verify(&target, false)?;
                validate()?;
                let bound = inner.settings.max_file_bytes.min(ROOT_SOURCE_LIMIT);
                let mut file = open_existing(&inner, &dir, &target, bound)?;
                validate()?;
                #[cfg(test)]
                inner.record_content_read();
                let (bytes, _) = snapshot_with_preflight(
                    &mut file,
                    bound,
                    validate,
                    #[cfg(test)]
                    None,
                )?;
                validate()?;
                inner.check_handle_location(file.as_raw_fd(), &target.resolved)?;
                inner.verify(&target, false)?;
                let digest = hash(&bytes);
                args.verify_digest(&digest)?;
                validate()?;
                let parse_started = std::time::Instant::now();
                if parse_started >= source_not_after {
                    return Err(err("timeout"));
                }
                Ok::<_, ToolError>((args, bytes, digest, parse_started))
            });
            let read = tokio::select! { biased;
                _ = cancel.cancelled() => Err(err("cancelled")),
                _ = tokio::time::sleep_until(source_deadline) => Err(err("timeout")),
                result = &mut worker => Ok(result),
            };
            let (args, bytes, digest, parse_started) = match read {
                Ok(result) => result.map_err(|_| err("worker_lost"))??,
                Err(error) => {
                    cancel.cancel();
                    worker.abort();
                    let _ = worker.await;
                    return Err(error);
                }
            };

            let parse_limit = ROOT_PARSE_LIMIT.min(Duration::from_millis(self.settings.timeout_ms));
            let publish_not_after = (parse_started + parse_limit).min(run_not_after);
            check_root_document(&check, &cancel, publish_not_after)?;
            let mime = media_type(&args.format).expect("validated document format");
            let source = json!({"root_id":root_id,"path":args.path,"sha256":digest,
                "bytes":bytes.len(),"media_type":mime});
            let value = self
                .inspect_document_bytes(
                    &args,
                    &bytes,
                    &digest,
                    source,
                    launch,
                    &cancel,
                    Instant::from_std(publish_not_after),
                    InspectAdmission::AttachedRoot(&check),
                )
                .await?;
            check_root_document(&check, &cancel, publish_not_after)?;
            Ok(RootDocumentInspection {
                outcome: ToolOutcome {
                    status: "completed".into(),
                    effect: "read".into(),
                    result: value,
                    artifacts: vec![],
                },
                publish_not_after,
            })
        })
        .await;
        let _ = cancel_on_drop.disarm();
        operation.map_err(|_| err("worker_lost"))?
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn inspect_bound_document(
        self: Arc<Self>,
        args: InspectArgs,
        bound: crate::document_uploads::BoundDocument,
        read: ReadBoundDocument,
        launch: Launch,
        cancel: CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
    ) -> ToolOutcome {
        let deadline = self.document_deadline(not_after);
        let cancel = cancel.child_token();
        let guard = cancel.clone().drop_guard();
        let operation = tokio::spawn(async move {
            let worker_cancel = cancel.clone();
            let mut worker = tokio::task::spawn_blocking(move || {
                check_start(&worker_cancel, Some(deadline.into_std()))?;
                start()?;
                read(&worker_cancel, deadline.into_std())
            });
            let stopped = tokio::select! { biased;
                _ = cancel.cancelled() => "cancelled",
                _ = tokio::time::sleep_until(deadline) => "timeout",
                result = &mut worker => {
                    let (bytes, _workspace) = result.map_err(|_| err("worker_lost"))??;
                    check_start(&cancel, Some(deadline.into_std()))?;
                    let document = bound.document;
                    let digest = document.asset.sha256;
                    if bytes.len() as u64 != document.asset.bytes || hash(&bytes) != digest {
                        return Err(err("document_attachment_unavailable"));
                    }
                    let source = json!({"document_id":document.document_id,"sha256":digest,
                        "bytes":bytes.len(),"media_type":document.media_type});
                    let value = self.inspect_document_bytes(&args, &bytes, &digest, source, launch, &cancel, deadline, InspectAdmission::BoundAttachment).await?;
                    check_start(&cancel, Some(deadline.into_std()))?;
                    return Ok(ToolOutcome {
                        status: "completed".into(),
                        result: value,
                        effect: "none".into(),
                        artifacts: vec![],
                    });
                }
            };
            // A queued worker can be removed. An active read retains its
            // workspace lease until it actually stops.
            cancel.cancel();
            worker.abort();
            let _ = worker.await;
            Err(err(stopped))
        }).await;
        let _ = guard.disarm();
        match operation {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => before_start_failure(error),
            Err(_) => before_start_failure(err("worker_lost")),
        }
    }

    pub(super) async fn write_document(
        self: Arc<Self>,
        args: DocumentWriteArgs,
        (target, source): (Target, Option<Target>),
        launch: Launch,
        cancel: CancellationToken,
        start: StartFn,
        not_after: Option<std::time::Instant>,
    ) -> ToolOutcome {
        let deadline = self.document_deadline(not_after);
        let result = async {
            // Hold both coordinated paths through publication, in a stable order.
            // The source is a frozen snapshot and is never a publication target.
            let mut targets = vec![&target];
            targets.extend(source.iter());
            targets.sort_by(|a, b| (a.parent_id, &a.name).cmp(&(b.parent_id, &b.name)));
            let mut guards = Vec::new();
            for item in targets {
                let lock = target_lock(item).map_err(|e| (e, false))?;
                guards.push(tokio::select! { biased;
                    _ = cancel.cancelled() => return Err((err("cancelled"), false)),
                    _ = tokio::time::sleep_until(deadline) => return Err((err("timeout"), false)),
                    guard = lock.lock_owned() => guard,
                });
            }
            let inner = self.clone();
            let output_target = target.clone();
            let source_target = source.clone();
            let expected = args.expected_sha256.clone();
            let worker_cancel = cancel.clone();
            let bytes = tokio::task::spawn_blocking(move || {
                inner.verify(&output_target, true)?;
                let bound = inner.settings.max_file_bytes.min(MAX_INPUT);
                let mut input = source_target
                    .as_ref()
                    .map(|target| {
                        let dir = inner.verify(target, false)?;
                        open_existing(&inner, &dir, target, bound)
                    })
                    .transpose()?;
                check_start(&worker_cancel, Some(deadline.into_std()))?;
                start()?;
                inner.verify(&output_target, true)?;
                if let (Some(file), Some(target)) = (&mut input, &source_target) {
                    inner.verify(target, false)?;
                    inner.check_handle_location(file.as_raw_fd(), &target.resolved)?;
                    #[cfg(test)]
                    inner.record_content_read();
                    let (bytes, _) = snapshot(file, bound, &worker_cancel)?;
                    inner.check_handle_location(file.as_raw_fd(), &target.resolved)?;
                    inner.verify(target, false)?;
                    if expected.as_deref() != Some(hash(&bytes).as_str()) {
                        return Err(err("conflict"));
                    }
                    check_start(&worker_cancel, Some(deadline.into_std()))?;
                    Ok(Some(bytes))
                } else {
                    Ok::<_, ToolError>(None)
                }
            })
            .await
            .map_err(|_| (err("worker_lost"), false))?
            .map_err(|e| (e, false))?;
            let bound = self.settings.max_file_bytes.min(MAX_WRITE);
            let input = bytes.as_ref().map(|bytes| {
                (
                    bytes.as_slice(),
                    args.expected_sha256
                        .as_deref()
                        .expect("validated source hash"),
                )
            });
            let generated = call(
                launch,
                Some(Input::Write(&args, input, bound)),
                &cancel,
                deadline,
            )
            .await
            .map_err(|e| (e, false))?;
            let generated: Written = serde_json::from_value(generated)
                .map_err(|_| (err("document_plugin_result"), false))?;
            let output = generated.bytes(&args, bound).map_err(|e| (e, false))?;
            let mime = media_type(&args.format).expect("validated Office format");
            let mut metadata = json!({"path":args.path,"format":args.format,
                "sha256":generated.sha256,"size":output.len(),"created":true,
                "condition_scope":"coordinated_harness_writers","permission_policy":"owner_only",
                "durability":"file_and_parent_synced","operation_count":generated.operation_count,
                "limitations":generated.limitations});
            if let Some(bytes) = &bytes {
                metadata["source"] = json!({"path":args.source,"sha256":args.expected_sha256,
                    "bytes":bytes.len(),"media_type":mime});
            }
            // Reserve the complete visible result before making a filesystem effect.
            if metadata.to_string().len() > self.settings.max_output_bytes.min(MAX_OUTPUT) {
                return Err((err("document_output_limit"), false));
            }
            let inner = self.clone();
            let worker_cancel = cancel.clone();
            tokio::task::spawn_blocking(move || {
                let _guards = guards;
                check_start(&worker_cancel, Some(deadline.into_std())).map_err(|e| (e, false))?;
                if let Some(source) = &source {
                    inner.verify(source, false).map_err(|e| (e, false))?;
                }
                let publication = inner.publish_bytes(
                    &target,
                    true,
                    None,
                    &output,
                    &worker_cancel,
                    Some(deadline.into_std()),
                )?;
                metadata
                    .as_object_mut()
                    .expect("metadata object")
                    .extend(publication.as_object().expect("publication object").clone());
                Ok(ToolOutcome {
                    status: "completed".into(),
                    result: metadata,
                    effect: "confirmed".into(),
                    artifacts: vec![Artifact {
                        sha256: generated.sha256,
                        bytes: output,
                        media_type: mime.into(),
                    }],
                })
            })
            .await
            .map_err(|_| (err("worker_lost"), true))?
        }
        .await;
        match result {
            Ok(outcome) => outcome,
            Err((error, true)) => failure(error, "unknown"),
            Err((error, false)) => before_start_failure(error),
        }
    }
}

#[cfg(test)]
include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/unit/tools/documents.rs"
));
