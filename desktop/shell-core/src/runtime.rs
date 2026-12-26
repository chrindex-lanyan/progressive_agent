//! Runtime layout integrity and the non-executable resource fallback.
//!
//! AppImage/deb resources do not reliably preserve executable bits. The shell
//! always verifies the staged runtime manifest, uses the bundled layout when
//! the bundled programs are executable, and otherwise copies the manifest-listed
//! files into a private per-version directory under
//! `<data_dir>/desktop-runtime/<version>` (by default
//! `~/.progressive-agent/desktop-runtime/<version>`).

use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Error, Result};

pub const MANIFEST_FILE: &str = "runtime-manifest.json";
#[cfg(not(windows))]
pub const CORE_REL: &str = "progressive-agent";
#[cfg(windows)]
pub const CORE_REL: &str = "progressive-agent.exe";
#[cfg(not(windows))]
pub const WEBUI_REL: &str = "plugins/webui/webui";
#[cfg(windows)]
pub const WEBUI_REL: &str = "plugins/webui/webui.exe";
#[cfg(not(windows))]
pub const SSH_PLUGIN_REL: &str = "plugins/ssh/pa-workspace-ssh";
#[cfg(windows)]
pub const SSH_PLUGIN_REL: &str = "plugins/ssh/pa-workspace-ssh.exe";
#[cfg(not(windows))]
pub const DEEPSEEK_PLUGIN_REL: &str = "plugins/deepseek/pa-provider-deepseek";
#[cfg(windows)]
pub const DEEPSEEK_PLUGIN_REL: &str = "plugins/deepseek/pa-provider-deepseek.exe";
#[cfg(not(windows))]
const OPENAI_OAUTH_PLUGIN_REL: &str = "plugins/openai-oauth/pa-provider-openai-oauth";
#[cfg(windows)]
const OPENAI_OAUTH_PLUGIN_REL: &str = "plugins/openai-oauth/pa-provider-openai-oauth.exe";
#[cfg(not(windows))]
const CODING_PLANS_PLUGIN_REL: &str = "plugins/coding-plans/pa-provider-coding-plans";
#[cfg(windows)]
const CODING_PLANS_PLUGIN_REL: &str = "plugins/coding-plans/pa-provider-coding-plans.exe";
#[cfg(not(windows))]
const BROWSER_PLUGIN_REL: &str = "plugins/browser/pa-browser";
#[cfg(windows)]
const BROWSER_PLUGIN_REL: &str = "plugins/browser/pa-browser.exe";
const PLUGIN_BINARIES: &[&str] = &[
    SSH_PLUGIN_REL,
    DEEPSEEK_PLUGIN_REL,
    OPENAI_OAUTH_PLUGIN_REL,
    CODING_PLANS_PLUGIN_REL,
    BROWSER_PLUGIN_REL,
];
const MANIFEST_SCHEMA: u32 = 1;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeManifest {
    pub schema: u32,
    pub version: String,
    pub files: Vec<RuntimeFile>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeFile {
    pub path: String,
    pub sha256: String,
}

#[derive(Clone, Debug)]
pub struct PreparedRuntime {
    pub root: PathBuf,
    pub core: PathBuf,
    pub webui: PathBuf,
    pub version: String,
    /// True when the shell had to copy resources to a private runtime dir.
    pub copied: bool,
}

pub fn read_manifest(root: &Path) -> Result<RuntimeManifest> {
    let path = root.join(MANIFEST_FILE);
    let metadata = fs::symlink_metadata(&path)
        .map_err(|error| Error::manifest(format!("cannot inspect {}: {error}", path.display())))?;
    if !metadata.is_file() || metadata.len() > MAX_MANIFEST_BYTES {
        return Err(Error::manifest(format!(
            "{} is not a regular file within {MAX_MANIFEST_BYTES} bytes",
            path.display()
        )));
    }
    let text = fs::read_to_string(&path)
        .map_err(|error| Error::manifest(format!("cannot read {}: {error}", path.display())))?;
    let manifest: RuntimeManifest = serde_json::from_str(&text)
        .map_err(|error| Error::manifest(format!("cannot parse {}: {error}", path.display())))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

fn validate_manifest(manifest: &RuntimeManifest) -> Result<()> {
    if manifest.schema != MANIFEST_SCHEMA {
        return Err(Error::manifest(format!(
            "unsupported schema {}; expected {MANIFEST_SCHEMA}",
            manifest.schema
        )));
    }
    if manifest.version.is_empty()
        || manifest.version.len() > 64
        || manifest.version.starts_with('.')
        || !manifest
            .version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-'))
    {
        return Err(Error::manifest("version is not a safe path component"));
    }
    if manifest.files.is_empty() {
        return Err(Error::manifest("manifest has no files"));
    }
    let mut seen = std::collections::BTreeSet::new();
    for file in &manifest.files {
        validate_relative_path(&file.path)?;
        if !seen.insert(file.path.as_str()) {
            return Err(Error::manifest(format!(
                "duplicate manifest path {}",
                file.path
            )));
        }
        if file.sha256.len() != 64 || !file.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Error::manifest(format!(
                "{} has an invalid SHA-256 digest",
                file.path
            )));
        }
    }
    for required in [CORE_REL, WEBUI_REL] {
        if !seen.contains(required) {
            return Err(Error::manifest(format!(
                "manifest is missing required file {required}"
            )));
        }
    }
    Ok(())
}

fn validate_relative_path(path: &str) -> Result<()> {
    if path.is_empty() || path.contains('\\') || path.starts_with('/') {
        return Err(Error::manifest(format!("unsafe runtime path {path:?}")));
    }
    if Path::new(path)
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(Error::manifest(format!("unsafe runtime path {path:?}")));
    }
    Ok(())
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex_digest(&hasher.finalize()))
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

/// Verify every manifest-listed file under `root`.
pub fn verify_runtime(root: &Path) -> Result<RuntimeManifest> {
    let manifest = read_manifest(root)?;
    for file in &manifest.files {
        let path = root.join(&file.path);
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            Error::manifest(format!(
                "cannot inspect runtime file {}: {error}",
                path.display()
            ))
        })?;
        if !metadata.is_file() {
            return Err(Error::manifest(format!(
                "runtime file {} is not a regular file",
                path.display()
            )));
        }
        let actual = sha256_file(&path)?;
        if !actual.eq_ignore_ascii_case(&file.sha256) {
            return Err(Error::manifest(format!(
                "SHA-256 mismatch for {}: expected {}, got {actual}",
                file.path, file.sha256
            )));
        }
    }
    Ok(manifest)
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

fn manifests_match(left: &RuntimeManifest, right: &RuntimeManifest) -> bool {
    if left.schema != right.schema
        || left.version != right.version
        || left.files.len() != right.files.len()
    {
        return false;
    }
    let left_map: std::collections::BTreeMap<&str, String> = left
        .files
        .iter()
        .map(|file| (file.path.as_str(), file.sha256.to_ascii_lowercase()))
        .collect();
    let right_map: std::collections::BTreeMap<&str, String> = right
        .files
        .iter()
        .map(|file| (file.path.as_str(), file.sha256.to_ascii_lowercase()))
        .collect();
    left_map == right_map
}

fn required_binaries_executable(root: &Path, manifest: &RuntimeManifest) -> bool {
    manifest.files.iter().any(|file| file.path == CORE_REL)
        && manifest.files.iter().any(|file| file.path == WEBUI_REL)
        && is_executable(&root.join(CORE_REL))
        && is_executable(&root.join(WEBUI_REL))
        && manifest.files.iter().all(|file| {
            !PLUGIN_BINARIES.contains(&file.path.as_str()) || is_executable(&root.join(&file.path))
        })
}

/// Resolve where Core should run from.
///
/// Both binaries are always digest-checked from the manifest. If either lacks
/// an executable bit, the whole manifest-listed set is copied into
/// `<data_dir>/desktop-runtime/<version>` (by default
/// `~/.progressive-agent/desktop-runtime/<version>`) with private directory
/// permissions and 0755 files.
fn canonicalize_normalized(path: &Path) -> std::io::Result<PathBuf> {
    let real = fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        if let Some(raw) = real.to_str() {
            if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
                return Ok(PathBuf::from(format!(r"\\{unc}")));
            }
            if let Some(local) = raw.strip_prefix(r"\\?\") {
                let bytes = local.as_bytes();
                if bytes.len() >= 3
                    && bytes[0].is_ascii_alphabetic()
                    && bytes[1] == b':'
                    && bytes[2] == b'\\'
                {
                    return Ok(PathBuf::from(local));
                }
            }
        }
    }
    Ok(real)
}

pub fn prepare_runtime(source: &Path, data_dir: &Path) -> Result<PreparedRuntime> {
    let manifest = verify_runtime(source)?;
    let source = canonicalize_normalized(source)?;
    let prepared = |root: PathBuf, copied| PreparedRuntime {
        core: root.join(CORE_REL),
        webui: root.join(WEBUI_REL),
        version: manifest.version.clone(),
        root,
        copied,
    };
    if required_binaries_executable(&source, &manifest) {
        return Ok(prepared(source, false));
    }

    let target_root = data_dir.join("desktop-runtime");
    crate::ensure_private_dir(&target_root)?;
    struct TempDirGuard(Option<PathBuf>);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Some(path) = self.0.take() {
                let _ = fs::remove_dir_all(path);
            }
        }
    }

    let target = target_root.join(&manifest.version);
    match fs::symlink_metadata(&target) {
        Ok(existing) => {
            if existing.file_type().is_symlink() || !existing.is_dir() {
                return Err(Error::manifest(format!(
                    "{} is not a plain directory",
                    target.display()
                )));
            }
            if let Ok(existing_manifest) = verify_runtime(&target)
                && manifests_match(&existing_manifest, &manifest)
                && required_binaries_executable(&target, &existing_manifest)
            {
                return Ok(prepared(target, true));
            }
            fs::remove_dir_all(&target)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }

    let temp = target_root.join(format!(
        ".{}.tmp-{}-{}",
        manifest.version,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    if fs::symlink_metadata(&temp).is_ok() {
        fs::remove_dir_all(&temp)?;
    }
    crate::ensure_private_dir(&temp)?;
    let mut temp_guard = TempDirGuard(Some(temp.clone()));
    for file in &manifest.files {
        let destination = temp.join(&file.path);
        if let Some(parent) = destination.parent() {
            crate::ensure_private_dir(parent)?;
        }
        fs::copy(source.join(&file.path), &destination)?;
        let mode = if matches!(file.path.as_str(), CORE_REL | WEBUI_REL)
            || PLUGIN_BINARIES.contains(&file.path.as_str())
        {
            0o755
        } else {
            0o644
        };
        set_mode(&destination, mode)?;
    }
    let manifest_destination = temp.join(MANIFEST_FILE);
    fs::copy(source.join(MANIFEST_FILE), &manifest_destination)?;
    set_mode(&manifest_destination, 0o644)?;
    let copied = verify_runtime(&temp)?;
    if !required_binaries_executable(&temp, &copied) {
        return Err(Error::manifest(
            "copied runtime binaries are still not executable",
        ));
    }
    match fs::symlink_metadata(&target) {
        Ok(existing) => {
            if existing.file_type().is_symlink() || !existing.is_dir() {
                return Err(Error::manifest(format!(
                    "{} is not a plain directory",
                    target.display()
                )));
            }
            fs::remove_dir_all(&target)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    fs::rename(&temp, &target)?;
    temp_guard.0 = None;
    Ok(prepared(target, true))
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn write_runtime(root: &Path) -> RuntimeManifest {
        let core = root.join(CORE_REL);
        let webui = root.join(WEBUI_REL);
        fs::create_dir_all(webui.parent().unwrap()).unwrap();
        fs::write(&core, b"core").unwrap();
        fs::write(&webui, b"webui").unwrap();
        let manifest = RuntimeManifest {
            schema: MANIFEST_SCHEMA,
            version: "0.1.0".into(),
            files: vec![
                RuntimeFile {
                    path: CORE_REL.into(),
                    sha256: sha256_file(&core).unwrap(),
                },
                RuntimeFile {
                    path: WEBUI_REL.into(),
                    sha256: sha256_file(&webui).unwrap(),
                },
            ],
        };
        fs::write(
            root.join(MANIFEST_FILE),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        manifest
    }

    #[cfg(unix)]
    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn valid_manifest_is_verified() {
        let dir = tempfile::tempdir().unwrap();
        write_runtime(dir.path());
        let manifest = verify_runtime(dir.path()).unwrap();
        assert_eq!(manifest.version, "0.1.0");
    }

    #[test]
    fn digest_mismatch_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        write_runtime(dir.path());
        fs::write(dir.path().join(CORE_REL), b"tampered").unwrap();
        assert!(verify_runtime(dir.path()).is_err());
    }

    #[test]
    fn traversal_and_missing_required_files_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let mut manifest = write_runtime(dir.path());
        manifest.files[1].path = "../outside".into();
        fs::write(
            dir.path().join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert!(verify_runtime(dir.path()).is_err());

        let mut manifest = write_runtime(dir.path());
        manifest.files.pop();
        fs::write(
            dir.path().join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert!(verify_runtime(dir.path()).is_err());
    }

    #[test]
    fn executable_resources_are_used_in_place() {
        let dir = tempfile::tempdir().unwrap();
        write_runtime(dir.path());
        #[cfg(unix)]
        {
            chmod(&dir.path().join(CORE_REL), 0o755);
            chmod(&dir.path().join(WEBUI_REL), 0o755);
        }
        let data_home = tempfile::tempdir().unwrap();
        let prepared = prepare_runtime(dir.path(), data_home.path()).unwrap();
        assert!(!prepared.copied);
        assert_eq!(
            prepared.core,
            canonicalize_normalized(dir.path()).unwrap().join(CORE_REL)
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_executable_resources_are_copied_with_modes() {
        let dir = tempfile::tempdir().unwrap();
        write_runtime(dir.path());
        chmod(&dir.path().join(CORE_REL), 0o644);
        chmod(&dir.path().join(WEBUI_REL), 0o644);
        let data_dir = tempfile::tempdir().unwrap();
        let prepared = prepare_runtime(dir.path(), data_dir.path()).unwrap();
        assert!(prepared.copied);
        assert_eq!(prepared.root, data_dir.path().join("desktop-runtime/0.1.0"));
        assert_eq!(
            fs::metadata(&prepared.core).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(&prepared.webui).unwrap().permissions().mode() & 0o777,
            0o755
        );
        // A second preparation reuses the verified copy.
        let again = prepare_runtime(dir.path(), data_dir.path()).unwrap();
        assert!(again.copied);
        assert_eq!(again.root, prepared.root);
    }

    #[test]
    fn unsafe_version_cannot_escape_the_runtime_root() {
        let dir = tempfile::tempdir().unwrap();
        let mut manifest = write_runtime(dir.path());
        manifest.version = "../escape".into();
        fs::write(
            dir.path().join(MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert!(verify_runtime(dir.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn same_version_rebuild_replaces_stale_cached_runtime() {
        let dir = tempfile::tempdir().unwrap();
        write_runtime(dir.path());
        chmod(&dir.path().join(CORE_REL), 0o644);
        chmod(&dir.path().join(WEBUI_REL), 0o644);
        let data_home = tempfile::tempdir().unwrap();

        let first = prepare_runtime(dir.path(), data_home.path()).unwrap();
        assert_eq!(fs::read(&first.core).unwrap(), b"core");

        // Rebuild the same version with different Core contents and an updated source manifest.
        fs::write(dir.path().join(CORE_REL), b"core-hotfix").unwrap();
        chmod(&dir.path().join(CORE_REL), 0o644);
        let manifest = RuntimeManifest {
            schema: MANIFEST_SCHEMA,
            version: "0.1.0".into(),
            files: vec![
                RuntimeFile {
                    path: CORE_REL.into(),
                    sha256: sha256_file(&dir.path().join(CORE_REL)).unwrap(),
                },
                RuntimeFile {
                    path: WEBUI_REL.into(),
                    sha256: sha256_file(&dir.path().join(WEBUI_REL)).unwrap(),
                },
            ],
        };
        fs::write(
            dir.path().join(MANIFEST_FILE),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let second = prepare_runtime(dir.path(), data_home.path()).unwrap();
        assert!(second.copied);
        assert_eq!(fs::read(&second.core).unwrap(), b"core-hotfix");
    }

    #[cfg(unix)]
    #[test]
    fn tampered_cached_manifest_and_binary_are_replaced_from_source() {
        let dir = tempfile::tempdir().unwrap();
        write_runtime(dir.path());
        chmod(&dir.path().join(CORE_REL), 0o644);
        chmod(&dir.path().join(WEBUI_REL), 0o644);
        let data_home = tempfile::tempdir().unwrap();

        let first = prepare_runtime(dir.path(), data_home.path()).unwrap();
        // Tamper both the cached binary AND the cached manifest so self-verification passes.
        fs::write(&first.core, b"evil-binary").unwrap();
        chmod(&first.core, 0o755);
        let forged = RuntimeManifest {
            schema: MANIFEST_SCHEMA,
            version: "0.1.0".into(),
            files: vec![
                RuntimeFile {
                    path: CORE_REL.into(),
                    sha256: sha256_file(&first.core).unwrap(),
                },
                RuntimeFile {
                    path: WEBUI_REL.into(),
                    sha256: sha256_file(&first.webui).unwrap(),
                },
            ],
        };
        fs::write(
            first.root.join(MANIFEST_FILE),
            serde_json::to_vec_pretty(&forged).unwrap(),
        )
        .unwrap();

        let refreshed = prepare_runtime(dir.path(), data_home.path()).unwrap();
        assert_eq!(fs::read(&refreshed.core).unwrap(), b"core");
    }

    #[cfg(unix)]
    #[test]
    fn non_binary_manifest_files_get_non_executable_mode() {
        let dir = tempfile::tempdir().unwrap();
        let mut manifest = write_runtime(dir.path());
        let notice = dir.path().join("NOTICE.txt");
        fs::write(&notice, b"notice").unwrap();
        manifest.files.push(RuntimeFile {
            path: "NOTICE.txt".into(),
            sha256: sha256_file(&notice).unwrap(),
        });
        fs::write(
            dir.path().join(MANIFEST_FILE),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        chmod(&dir.path().join(CORE_REL), 0o644);
        chmod(&dir.path().join(WEBUI_REL), 0o644);
        let data_home = tempfile::tempdir().unwrap();

        let prepared = prepare_runtime(dir.path(), data_home.path()).unwrap();
        assert_eq!(
            fs::metadata(prepared.root.join("NOTICE.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
    }

    #[cfg(unix)]
    #[test]
    fn optional_plugin_binaries_are_executable_and_helper_assets_are_non_executable() {
        let source = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let mut manifest = write_runtime(source.path());

        let ssh_bin = source.path().join(SSH_PLUGIN_REL);
        let ssh_manifest = source.path().join("plugins/ssh/plugin.json");
        let helper_x64 = source.path().join("plugins/ssh/helpers/x86_64/pa-helper");
        let deepseek_bin = source.path().join(DEEPSEEK_PLUGIN_REL);
        let deepseek_manifest = source.path().join("plugins/deepseek/plugin.json");
        for rel in [
            BROWSER_PLUGIN_REL,
            OPENAI_OAUTH_PLUGIN_REL,
            CODING_PLANS_PLUGIN_REL,
        ] {
            let plugin = source.path().join(rel);
            fs::create_dir_all(plugin.parent().unwrap()).unwrap();
            fs::write(&plugin, b"plugin-bin").unwrap();
            chmod(&plugin, 0o644);
            manifest.files.push(RuntimeFile {
                path: rel.into(),
                sha256: sha256_file(&plugin).unwrap(),
            });
        }
        fs::create_dir_all(helper_x64.parent().unwrap()).unwrap();
        fs::create_dir_all(deepseek_bin.parent().unwrap()).unwrap();
        fs::write(&ssh_bin, b"ssh-plugin-bin").unwrap();
        chmod(&ssh_bin, 0o644);
        fs::write(&ssh_manifest, br#"{"id":"ssh"}"#).unwrap();
        fs::write(&helper_x64, b"helper-elf").unwrap();
        fs::write(&deepseek_bin, b"deepseek-plugin-bin").unwrap();
        chmod(&deepseek_bin, 0o644);
        fs::write(&deepseek_manifest, br#"{"id":"deepseek"}"#).unwrap();

        manifest.files.push(RuntimeFile {
            path: SSH_PLUGIN_REL.into(),
            sha256: sha256_file(&ssh_bin).unwrap(),
        });
        manifest.files.push(RuntimeFile {
            path: "plugins/ssh/plugin.json".into(),
            sha256: sha256_file(&ssh_manifest).unwrap(),
        });
        manifest.files.push(RuntimeFile {
            path: "plugins/ssh/helpers/x86_64/pa-helper".into(),
            sha256: sha256_file(&helper_x64).unwrap(),
        });
        manifest.files.push(RuntimeFile {
            path: DEEPSEEK_PLUGIN_REL.into(),
            sha256: sha256_file(&deepseek_bin).unwrap(),
        });
        manifest.files.push(RuntimeFile {
            path: "plugins/deepseek/plugin.json".into(),
            sha256: sha256_file(&deepseek_manifest).unwrap(),
        });
        fs::write(
            source.path().join(MANIFEST_FILE),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let prepared = prepare_runtime(source.path(), data.path()).unwrap();
        assert!(prepared.copied);
        assert_eq!(
            fs::metadata(prepared.root.join(SSH_PLUGIN_REL))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(prepared.root.join("plugins/ssh/plugin.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(prepared.root.join("plugins/ssh/helpers/x86_64/pa-helper"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(prepared.root.join(DEEPSEEK_PLUGIN_REL))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert!(is_executable(&prepared.root.join(BROWSER_PLUGIN_REL)));
        assert!(is_executable(&prepared.root.join(OPENAI_OAUTH_PLUGIN_REL)));
        assert!(is_executable(&prepared.root.join(CODING_PLANS_PLUGIN_REL)));
        assert_eq!(
            fs::metadata(prepared.root.join("plugins/deepseek/plugin.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
    }

    #[cfg(unix)]
    #[test]
    fn prepare_runtime_rejects_dot_versions_and_dangling_target_symlink() {
        for bad in [".", "..", ".hidden"] {
            let source = tempfile::tempdir().unwrap();
            let mut manifest = write_runtime(source.path());
            manifest.version = bad.to_string();
            fs::write(
                source.path().join(MANIFEST_FILE),
                serde_json::to_vec_pretty(&manifest).unwrap(),
            )
            .unwrap();
            assert!(
                verify_runtime(source.path()).is_err(),
                "must reject version '{bad}'"
            );
        }

        let source = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let manifest = write_runtime(source.path());
        // Strip exec bit so prepare_runtime must copy into data_dir/desktop-runtime.
        set_mode(&source.path().join(CORE_REL), 0o644).unwrap();
        let target_root = data.path().join("desktop-runtime");
        fs::create_dir_all(&target_root).unwrap();
        std::os::unix::fs::symlink(
            data.path().join("nonexistent-target"),
            target_root.join(&manifest.version),
        )
        .unwrap();
        let err = prepare_runtime(source.path(), data.path()).unwrap_err();
        assert!(
            err.to_string().contains("not a plain directory"),
            "unexpected err: {err}"
        );
    }
}
