#![forbid(unsafe_code)]
//! Remote Linux/arch detection, versioned `pa-helper` SHA-256 verification,
//! user-confirmed atomic installation (preserving old versions for rollback),
//! and helper stdio handshake.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use pa_plugin_protocol::{
    CONFLICT, NOT_READY, RpcError,
    workspace::{
        HELPER_METHOD_HANDSHAKE, HelperHandshakeParams, HelperHandshakeResult,
        RemoteWorkspaceState, SshBrowseEntry, SshBrowseParams, SshBrowseResult,
        SshInstallHelperParams, SshInstallHelperResult, SshOpenParams, SshOpenResult,
        SshProbeParams, SshProbeResult, helper_protocol_version, normalize_linux_arch,
    },
};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    known_hosts::KnownHostsStore,
    ssh_client::{HelperChannel, SshConnection, SshError, shell_quote},
};

pub const EXPECTED_HELPER_VERSION: &str = pa_plugin_protocol::APP_VERSION;
const MAX_PROBE_OUTPUT: usize = 64 * 1024;
const MAX_BROWSE_OUTPUT: usize = 256 * 1024;
const MAX_BROWSE_ENTRIES: usize = 500;
const MAX_HELPER_BINARY_BYTES: u64 = 64 * 1024 * 1024;
const HELPER_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

struct RemoteEnvProbe {
    os: String,
    arch_raw: String,
    home: String,
    bwrap_available: bool,
    bwrap_error: Option<String>,
    installed_versions: Vec<String>,
    expected_helper_sha256: Option<String>,
    canonical_root: Option<String>,
}

pub struct OpenedHelperSession {
    pub connection_id: String,
    pub remote_root: String,
    pub handshake: HelperHandshakeResult,
    pub bwrap_error: Option<String>,
    pub channel: HelperChannel,
}

fn remote_helper_base(home: &str) -> String {
    format!(
        "{}/.progressive-agent-server/helper",
        home.trim_end_matches('/')
    )
}

fn remote_helper_path(home: &str, version: &str) -> String {
    format!("{}/{}/pa-helper", remote_helper_base(home), version)
}

pub fn resolve_local_helper_binary(
    arch: &str,
    override_path: Option<&str>,
) -> Result<PathBuf, String> {
    if let Some(raw) = override_path {
        let path = PathBuf::from(raw);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!("configured helper binary not found: {raw}"));
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        // Packaged layout: plugins/ssh/helpers/<arch>/pa-helper
        let packaged = parent.join("helpers").join(arch).join("pa-helper");
        if packaged.is_file() {
            return Ok(packaged);
        }
        // Dev/test layout for matching Linux host architecture: target/<profile>/pa-helper
        if cfg!(target_os = "linux") && normalize_linux_arch(std::env::consts::ARCH) == Some(arch) {
            let sibling = parent.join("pa-helper");
            if sibling.is_file() {
                return Ok(sibling);
            }
            for ancestor in parent.ancestors().skip(1).take(4) {
                let candidate = ancestor.join("pa-helper");
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }

    Err(format!("no local pa-helper asset found for linux/{arch}"))
}

fn sha256_file_hex(path: &Path) -> Result<(Vec<u8>, String), String> {
    let meta = fs::metadata(path)
        .map_err(|err| format!("failed to stat helper binary: {}", err.kind()))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_HELPER_BINARY_BYTES {
        return Err("local pa-helper binary has invalid size".into());
    }
    let bytes =
        fs::read(path).map_err(|err| format!("failed to read helper binary: {}", err.kind()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let digest = format!("{:x}", hasher.finalize());
    Ok((bytes, digest))
}

async fn probe_remote_env(
    conn: &SshConnection,
    remote_root: &str,
) -> Result<RemoteEnvProbe, SshError> {
    let q_ver = shell_quote(EXPECTED_HELPER_VERSION);
    let q_root = shell_quote(remote_root);
    // Pure read-only POSIX `sh -c` probe (immune to zsh NOMATCH, bash failglob,
    // fish, and csh): OS, arch, HOME, installed helper versions, expected
    // version SHA-256, and canonical workspace root.
    let script = format!(
        concat!(
            "sh -c '",
            "printf \"OS=%s\\n\" \"$(uname -s 2>/dev/null || echo unknown)\"; ",
            "printf \"ARCH=%s\\n\" \"$(uname -m 2>/dev/null || echo unknown)\"; ",
            "printf \"HOME=%s\\n\" \"$HOME\"; ",
            "BWRAP_BIN=$(command -v bwrap 2>/dev/null || ([ -x /usr/bin/bwrap ] && printf /usr/bin/bwrap) || true); ",
            "if [ -n \"$BWRAP_BIN\" ]; then ",
            "  BWRAP_ARGS=\"--unshare-user --unshare-pid --unshare-net --unshare-ipc --unshare-uts --cap-drop ALL --die-with-parent --new-session --clearenv --ro-bind /usr /usr\"; ",
            "  for p in bin lib lib64 lib32 sbin; do ",
            "    if [ -L \"/$p\" ]; then BWRAP_ARGS=\"$BWRAP_ARGS --symlink usr/$p /$p\"; ",
            "    elif [ -d \"/$p\" ]; then BWRAP_ARGS=\"$BWRAP_ARGS --ro-bind /$p /$p\"; fi; ",
            "  done; ",
            "  BWRAP_OUT=$(\"$BWRAP_BIN\" $BWRAP_ARGS --dev /dev --proc /proc --tmpfs /tmp -- /bin/sh -c true 2>&1); ",
            "  if [ $? -eq 0 ]; then ",
            "    printf \"BWRAP=1\\n\"; ",
            "  else ",
            "    printf \"BWRAP=0\\n\"; ",
            "    BWRAP_LINE=$(printf \"%s\\n\" \"$BWRAP_OUT\" | awk \"NF{{print; exit}}\" | tr \"\\r\" \" \" | cut -c1-200); ",
            "    [ -n \"$BWRAP_LINE\" ] && printf \"BWRAP_ERR=%s\\n\" \"$BWRAP_LINE\"; ",
            "  fi; ",
            "else ",
            "  printf \"BWRAP=0\\n\"; ",
            "fi; ",
            "BASE=\"$HOME/.progressive-agent-server/helper\"; ",
            "if [ -d \"$BASE\" ]; then ",
            "  for d in \"$BASE\"/*; do ",
            "    [ -x \"$d/pa-helper\" ] && printf \"VER=%s\\n\" \"$(basename \"$d\")\"; ",
            "  done; ",
            "fi; ",
            "BIN=\"$BASE/$1/pa-helper\"; ",
            "if [ -x \"$BIN\" ]; then ",
            "  SHA=$( (sha256sum \"$BIN\" 2>/dev/null || shasum -a 256 \"$BIN\" 2>/dev/null) | awk \"{{print \\$1}}\"); ",
            "  printf \"SHA=%s\\n\" \"$SHA\"; ",
            "fi; ",
            "if [ -n \"$2\" ] && [ -d \"$2\" ]; then ",
            "  REAL=$(cd -- \"$2\" 2>/dev/null && pwd -P); ",
            "  printf \"ROOT=%s\\n\" \"$REAL\"; ",
            "fi",
            "' _ {ver} {root}"
        ),
        ver = q_ver,
        root = q_root,
    );
    let out = conn
        .exec_capture(&script, None, MAX_PROBE_OUTPUT, conn.default_timeout())
        .await?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut os = String::new();
    let mut arch_raw = String::new();
    let mut home = String::new();
    let mut bwrap_available = false;
    let mut bwrap_error = None;
    let mut installed_versions = Vec::new();
    let mut expected_helper_sha256 = None;
    let mut canonical_root = None;

    for line in text.lines() {
        if let Some(v) = line.strip_prefix("OS=") {
            os = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("ARCH=") {
            arch_raw = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("HOME=") {
            home = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("BWRAP=") {
            bwrap_available = v.trim() == "1";
        } else if let Some(v) = line.strip_prefix("BWRAP_ERR=") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                bwrap_error = Some(trimmed.chars().take(200).collect());
            }
        } else if let Some(v) = line.strip_prefix("VER=") {
            let v = v.trim();
            if !v.is_empty() {
                installed_versions.push(v.to_string());
            }
        } else if let Some(v) = line.strip_prefix("SHA=") {
            let v = v.trim();
            if v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
                expected_helper_sha256 = Some(v.to_ascii_lowercase());
            }
        } else if let Some(v) = line.strip_prefix("ROOT=") {
            let v = v.trim();
            if v.starts_with('/') {
                canonical_root = Some(v.to_string());
            }
        }
    }
    installed_versions.sort();
    installed_versions.dedup();

    if os.is_empty() {
        return Err(SshError::ChannelFailed(format!(
            "remote environment probe returned no OS output (exit {:?})",
            out.exit_code
        )));
    }

    Ok(RemoteEnvProbe {
        os,
        arch_raw,
        home,
        bwrap_available,
        bwrap_error,
        installed_versions,
        expected_helper_sha256,
        canonical_root,
    })
}

fn check_linux_arch(probe: &RemoteEnvProbe) -> Result<&'static str, String> {
    if !probe.os.eq_ignore_ascii_case("linux") {
        return Err(format!(
            "unsupported remote OS '{}' (only Linux x86_64/aarch64 supported)",
            probe.os
        ));
    }
    normalize_linux_arch(&probe.arch_raw).ok_or_else(|| {
        format!(
            "unsupported remote architecture '{}' (only x86_64/aarch64 supported)",
            probe.arch_raw
        )
    })
}

fn map_connect_error_probe(err: SshError) -> SshProbeResult {
    match err {
        SshError::HostKeyUntrusted(info) => SshProbeResult {
            state: RemoteWorkspaceState::HostKeyUntrusted,
            os: None,
            arch: None,
            canonical_root: None,
            remote_home: None,
            expected_helper_version: Some(EXPECTED_HELPER_VERSION.to_string()),
            installed_helper_versions: Vec::new(),
            install_confirmation_required: false,
            host_key: Some(info),
            detail: Some("confirm host key fingerprint before trusting".into()),
        },
        SshError::HostKeyMismatch(info) => SshProbeResult {
            state: RemoteWorkspaceState::HostKeyMismatch,
            os: None,
            arch: None,
            canonical_root: None,
            remote_home: None,
            expected_helper_version: Some(EXPECTED_HELPER_VERSION.to_string()),
            installed_helper_versions: Vec::new(),
            install_confirmation_required: false,
            host_key: Some(info),
            detail: Some("remote host key changed; refusing connection fail-closed".into()),
        },
        SshError::AuthFailed(msg) => SshProbeResult {
            state: RemoteWorkspaceState::AuthFailed,
            os: None,
            arch: None,
            canonical_root: None,
            remote_home: None,
            expected_helper_version: Some(EXPECTED_HELPER_VERSION.to_string()),
            installed_helper_versions: Vec::new(),
            install_confirmation_required: false,
            host_key: None,
            detail: Some(msg),
        },
        other => SshProbeResult {
            state: RemoteWorkspaceState::Unavailable,
            os: None,
            arch: None,
            canonical_root: None,
            remote_home: None,
            expected_helper_version: Some(EXPECTED_HELPER_VERSION.to_string()),
            installed_helper_versions: Vec::new(),
            install_confirmation_required: false,
            host_key: None,
            detail: Some(other.message()),
        },
    }
}

/// Strictly read-only remote probe. Never installs or upgrades `pa-helper`.
pub async fn probe(
    params: SshProbeParams,
    known_hosts: Arc<KnownHostsStore>,
) -> Result<SshProbeResult, String> {
    params.target.validate().map_err(str::to_string)?;
    let conn = match SshConnection::connect(
        &params.target,
        known_hosts,
        params.trust_host_key_sha256,
        params.auth_secret.as_deref(),
    )
    .await
    {
        Ok(conn) => conn,
        Err(err) => return Ok(map_connect_error_probe(err)),
    };

    let env_probe = match probe_remote_env(&conn, &params.target.remote_root).await {
        Ok(probe) => probe,
        Err(err) => {
            conn.disconnect().await;
            return Ok(map_connect_error_probe(err));
        }
    };
    conn.disconnect().await;

    let remote_home = (!env_probe.home.is_empty() && env_probe.home.starts_with('/'))
        .then(|| env_probe.home.clone());

    let arch = match check_linux_arch(&env_probe) {
        Ok(arch) => arch,
        Err(detail) => {
            return Ok(SshProbeResult {
                state: RemoteWorkspaceState::UnsupportedTarget,
                os: Some(env_probe.os),
                arch: Some(env_probe.arch_raw),
                canonical_root: env_probe.canonical_root,
                remote_home,
                expected_helper_version: Some(EXPECTED_HELPER_VERSION.to_string()),
                installed_helper_versions: env_probe.installed_versions,
                install_confirmation_required: false,
                host_key: None,
                detail: Some(detail),
            });
        }
    };

    let expected_sha = match resolve_local_helper_binary(arch, params.helper_binary_path.as_deref())
        .and_then(|p| sha256_file_hex(&p).map(|(_, sha)| sha))
    {
        Ok(sha) => Some(sha),
        Err(msg) if params.helper_binary_path.is_some() => {
            return Ok(SshProbeResult {
                state: RemoteWorkspaceState::Unavailable,
                os: Some("linux".to_string()),
                arch: Some(arch.to_string()),
                canonical_root: env_probe.canonical_root,
                remote_home,
                expected_helper_version: Some(EXPECTED_HELPER_VERSION.to_string()),
                installed_helper_versions: env_probe.installed_versions,
                install_confirmation_required: false,
                host_key: None,
                detail: Some(msg),
            });
        }
        Err(_) => None,
    };

    let (state, needs_confirm, mut detail) =
        classify_helper_state(&env_probe, expected_sha.as_deref());
    if !env_probe.bwrap_available
        && matches!(
            state,
            RemoteWorkspaceState::Ready
                | RemoteWorkspaceState::HelperMissing
                | RemoteWorkspaceState::HelperVersionMismatch
        )
    {
        let note = match env_probe.bwrap_error.as_deref() {
            Some(err) => format!(
                "remote bubblewrap (bwrap) sandbox self-check failed ({err}); command execution will be disabled (file tools still work)"
            ),
            None => "remote host lacks bubblewrap (bwrap); command execution will be disabled (file tools still work)".to_string(),
        };
        detail = Some(match detail {
            Some(existing) => format!("{existing}; {note}"),
            None => note,
        });
    }

    Ok(SshProbeResult {
        state,
        os: Some("linux".to_string()),
        arch: Some(arch.to_string()),
        canonical_root: env_probe.canonical_root,
        remote_home,
        expected_helper_version: Some(EXPECTED_HELPER_VERSION.to_string()),
        installed_helper_versions: env_probe.installed_versions,
        install_confirmation_required: needs_confirm,
        host_key: None,
        detail,
    })
}

fn classify_helper_state(
    probe: &RemoteEnvProbe,
    expected_sha: Option<&str>,
) -> (RemoteWorkspaceState, bool, Option<String>) {
    let has_expected_ver = probe
        .installed_versions
        .iter()
        .any(|v| v == EXPECTED_HELPER_VERSION);
    if !has_expected_ver {
        if probe.installed_versions.is_empty() {
            return (
                RemoteWorkspaceState::HelperMissing,
                true,
                Some(format!(
                    "pa-helper {EXPECTED_HELPER_VERSION} is not installed; user confirmation required"
                )),
            );
        }
        return (
            RemoteWorkspaceState::HelperVersionMismatch,
            true,
            Some(format!(
                "installed pa-helper versions {:?} do not match expected {EXPECTED_HELPER_VERSION}; upgrade confirmation required",
                probe.installed_versions
            )),
        );
    }
    if let Some(want) = expected_sha
        && probe.expected_helper_sha256.as_deref() != Some(want)
    {
        return (
            RemoteWorkspaceState::HelperVersionMismatch,
            true,
            Some(
                "remote pa-helper SHA-256 could not be verified against local release asset".into(),
            ),
        );
    }
    (RemoteWorkspaceState::Ready, false, None)
}

/// User-confirmed atomic upload, SHA-256 verification, and versioned install of `pa-helper`.
/// Never removes or overwrites existing version directories (preserving rollback).
pub(crate) fn map_ssh_error_rpc(err: SshError) -> RpcError {
    match err {
        SshError::HostKeyUntrusted(info) => RpcError::new(
            NOT_READY,
            format!(
                "untrusted host key for {} ({})",
                info.host_id, info.sha256_fingerprint
            ),
        )
        .with_data(json!({
            "code": "host_key_untrusted",
            "state": RemoteWorkspaceState::HostKeyUntrusted,
            "host_key": info,
        })),
        SshError::HostKeyMismatch(info) => {
            RpcError::new(NOT_READY, format!("host key mismatch for {}", info.host_id)).with_data(
                json!({
                    "code": "host_key_mismatch",
                    "state": RemoteWorkspaceState::HostKeyMismatch,
                    "host_key": info,
                }),
            )
        }
        SshError::AuthFailed(msg) => RpcError::new(NOT_READY, msg).with_data(json!({
            "code": "auth_failed",
            "state": RemoteWorkspaceState::AuthFailed,
        })),
        other => RpcError::new(NOT_READY, other.message()).with_data(json!({
            "code": "ssh_unavailable",
            "state": RemoteWorkspaceState::Unavailable,
        })),
    }
}

pub async fn install_helper(
    params: SshInstallHelperParams,
    known_hosts: Arc<KnownHostsStore>,
) -> Result<SshInstallHelperResult, RpcError> {
    params.target.validate().map_err(RpcError::invalid_params)?;
    if !params.confirm_install {
        return Err(RpcError::new(
            CONFLICT,
            "user confirmation is required to install or upgrade pa-helper",
        )
        .with_data(json!({"code": "helper_install_confirmation_required"})));
    }

    let conn = SshConnection::connect(
        &params.target,
        known_hosts,
        params.trust_host_key_sha256,
        params.auth_secret.as_deref(),
    )
    .await
    .map_err(map_ssh_error_rpc)?;

    let result: Result<SshInstallHelperResult, RpcError> = async {
        let env_probe = probe_remote_env(&conn, &params.target.remote_root)
            .await
            .map_err(map_ssh_error_rpc)?;
        let arch = check_linux_arch(&env_probe).map_err(|detail| {
            RpcError::new(NOT_READY, detail).with_data(json!({
                "code": "unsupported_target",
                "state": RemoteWorkspaceState::UnsupportedTarget,
            }))
        })?;
        if !env_probe.home.starts_with('/') {
            return Err(RpcError::new(NOT_READY, "remote HOME directory is invalid"));
        }

        let local_bin = resolve_local_helper_binary(arch, params.helper_binary_path.as_deref())
            .map_err(|msg| RpcError::new(NOT_READY, msg))?;
        let (bytes, expected_sha) =
            sha256_file_hex(&local_bin).map_err(|msg| RpcError::new(NOT_READY, msg))?;

        let server_dir = format!(
            "{}/.progressive-agent-server",
            env_probe.home.trim_end_matches('/')
        );
        let base_dir = remote_helper_base(&env_probe.home);
        let ver_dir = format!("{base_dir}/{EXPECTED_HELPER_VERSION}");
        let final_path = remote_helper_path(&env_probe.home, EXPECTED_HELPER_VERSION);
        let tmp_path = format!("{base_dir}/.pa-helper-{}.tmp", Uuid::new_v4());

        // Step 1: stream binary into a private temp file under ~/.progressive-agent-server/helper/
        // using POSIX `sh -c` so non-POSIX remote login shells (fish/csh/tcsh) work cleanly,
        // rejecting symlinks and tightening permissions to 0700 even on pre-existing dirs.
        let upload_cmd = format!(
            concat!(
                "sh -c '",
                "set -e; umask 077; ",
                "for d in \"$1\" \"$2\" \"$3\"; do ",
                "  if [ -L \"$d\" ]; then printf \"SYMLINK=%s\\n\" \"$d\" >&2; exit 43; fi; ",
                "done; ",
                "mkdir -p \"$1\" \"$2\" \"$3\"; ",
                "chmod 0700 \"$1\" \"$2\" \"$3\"; ",
                "cat > \"$4\"",
                "' _ {server} {base} {ver} {tmp}"
            ),
            server = shell_quote(&server_dir),
            base = shell_quote(&base_dir),
            ver = shell_quote(&ver_dir),
            tmp = shell_quote(&tmp_path),
        );
        let upload_out = match conn
            .exec_capture(
                &upload_cmd,
                Some(&bytes),
                MAX_PROBE_OUTPUT,
                Duration::from_secs(60),
            )
            .await
        {
            Ok(out) => out,
            Err(err) => {
                cleanup_remote_tmp(&conn, &tmp_path).await;
                return Err(map_ssh_error_rpc(err));
            }
        };
        if upload_out.exit_code != Some(0) {
            cleanup_remote_tmp(&conn, &tmp_path).await;
            return Err(RpcError::new(
                NOT_READY,
                format!(
                    "remote helper upload failed (exit {:?})",
                    upload_out.exit_code
                ),
            ));
        }

        // Step 2: verify remote SHA-256 matches local asset, chmod 0700, atomic rename into version dir.
        let verify_cmd = format!(
            concat!(
                "sh -c '",
                "ACTUAL=$( (sha256sum \"$1\" 2>/dev/null || shasum -a 256 \"$1\" 2>/dev/null) | awk \"{{print \\$1}}\"); ",
                "if [ \"$ACTUAL\" != \"$2\" ]; then ",
                "  rm -f \"$1\"; ",
                "  printf \"SHA_MISMATCH=%s\\n\" \"$ACTUAL\" >&2; ",
                "  exit 42; ",
                "fi; ",
                "chmod 0700 \"$1\" && mv -f \"$1\" \"$3\" && printf \"OK=%s\\n\" \"$ACTUAL\"",
                "' _ {tmp} {want} {dst}"
            ),
            tmp = shell_quote(&tmp_path),
            want = shell_quote(&expected_sha),
            dst = shell_quote(&final_path),
        );
        let verify_out = match conn
            .exec_capture(&verify_cmd, None, MAX_PROBE_OUTPUT, conn.default_timeout())
            .await
        {
            Ok(out) => out,
            Err(err) => {
                cleanup_remote_tmp(&conn, &tmp_path).await;
                return Err(map_ssh_error_rpc(err));
            }
        };
        if verify_out.exit_code != Some(0) {
            cleanup_remote_tmp(&conn, &tmp_path).await;
            let stderr_text = String::from_utf8_lossy(&verify_out.stderr);
            return Err(RpcError::new(
                NOT_READY,
                format!(
                    "remote helper verification/install failed (exit {:?}): {}",
                    verify_out.exit_code,
                    stderr_text.trim()
                ),
            ));
        }

        let preserved_previous_versions = env_probe
            .installed_versions
            .into_iter()
            .filter(|v| v != EXPECTED_HELPER_VERSION)
            .collect();

        Ok(SshInstallHelperResult {
            state: RemoteWorkspaceState::Ready,
            helper_version: EXPECTED_HELPER_VERSION.to_string(),
            arch: arch.to_string(),
            remote_path: final_path,
            sha256: expected_sha,
            preserved_previous_versions,
        })
    }
    .await;

    conn.disconnect().await;
    result
}

async fn cleanup_remote_tmp(conn: &SshConnection, tmp_path: &str) {
    let cmd = format!("rm -f {}", shell_quote(tmp_path));
    let _ = conn
        .exec_capture(&cmd, None, 1024, Duration::from_secs(5))
        .await;
}

/// Opens a remote workspace session by launching the verified versioned `pa-helper`
/// and completing `helper.handshake` over SSH exec channel stdio.
/// Never falls back to SFTP or raw SSH exec when `pa-helper` is missing or mismatched.
pub async fn open_helper_session(
    params: SshOpenParams,
    known_hosts: Arc<KnownHostsStore>,
) -> Result<Result<OpenedHelperSession, SshOpenResult>, String> {
    params.target.validate().map_err(str::to_string)?;
    let conn_id = params.target.connection_id.clone();

    let conn = match SshConnection::connect(
        &params.target,
        known_hosts,
        params.trust_host_key_sha256,
        params.auth_secret.as_deref(),
    )
    .await
    {
        Ok(conn) => conn,
        Err(err) => return Ok(Err(map_connect_error_open(conn_id, err))),
    };

    let env_probe = match probe_remote_env(&conn, &params.target.remote_root).await {
        Ok(probe) => probe,
        Err(err) => {
            conn.disconnect().await;
            return Ok(Err(map_connect_error_open(conn_id, err)));
        }
    };

    let arch = match check_linux_arch(&env_probe) {
        Ok(arch) => arch,
        Err(detail) => {
            conn.disconnect().await;
            return Ok(Err(SshOpenResult {
                state: RemoteWorkspaceState::UnsupportedTarget,
                connection_id: conn_id,
                canonical_root: env_probe.canonical_root,
                helper_version: None,
                os: Some(env_probe.os),
                arch: Some(env_probe.arch_raw),
                bwrap_available: false,
                capabilities: Vec::new(),
                host_key: None,
                detail: Some(detail),
            }));
        }
    };

    if env_probe.canonical_root.is_none() {
        conn.disconnect().await;
        return Ok(Err(SshOpenResult {
            state: RemoteWorkspaceState::Unavailable,
            connection_id: conn_id,
            canonical_root: None,
            helper_version: None,
            os: Some("linux".to_string()),
            arch: Some(arch.to_string()),
            bwrap_available: false,
            capabilities: Vec::new(),
            host_key: None,
            detail: Some(format!(
                "remote_root '{}' does not exist or is not a directory",
                params.target.remote_root
            )),
        }));
    }

    let expected_sha = match resolve_local_helper_binary(arch, params.helper_binary_path.as_deref())
        .and_then(|p| sha256_file_hex(&p).map(|(_, sha)| sha))
    {
        Ok(sha) => Some(sha),
        Err(msg) if params.helper_binary_path.is_some() => {
            conn.disconnect().await;
            return Ok(Err(SshOpenResult {
                state: RemoteWorkspaceState::Unavailable,
                connection_id: conn_id,
                canonical_root: env_probe.canonical_root,
                helper_version: None,
                os: Some("linux".to_string()),
                arch: Some(arch.to_string()),
                bwrap_available: false,
                capabilities: Vec::new(),
                host_key: None,
                detail: Some(msg),
            }));
        }
        Err(_) => None,
    };
    let (helper_state, _, detail) = classify_helper_state(&env_probe, expected_sha.as_deref());
    if helper_state != RemoteWorkspaceState::Ready {
        conn.disconnect().await;
        return Ok(Err(SshOpenResult {
            state: helper_state,
            connection_id: conn_id,
            canonical_root: env_probe.canonical_root,
            helper_version: None,
            os: Some("linux".to_string()),
            arch: Some(arch.to_string()),
            bwrap_available: false,
            capabilities: Vec::new(),
            host_key: None,
            detail,
        }));
    }

    if !env_probe.home.starts_with('/') {
        conn.disconnect().await;
        return Ok(Err(SshOpenResult {
            state: RemoteWorkspaceState::Unavailable,
            connection_id: conn_id,
            canonical_root: env_probe.canonical_root,
            helper_version: None,
            os: Some("linux".to_string()),
            arch: Some(arch.to_string()),
            bwrap_available: false,
            capabilities: Vec::new(),
            host_key: None,
            detail: Some("remote HOME directory is invalid".to_string()),
        }));
    }

    let helper_bin = remote_helper_path(&env_probe.home, EXPECTED_HELPER_VERSION);
    let channel = match conn
        .launch_helper(&helper_bin, &params.target.remote_root)
        .await
    {
        Ok(ch) => ch,
        Err(err) => {
            return Ok(Err(SshOpenResult {
                state: RemoteWorkspaceState::Unavailable,
                connection_id: conn_id,
                canonical_root: env_probe.canonical_root,
                helper_version: None,
                os: Some("linux".to_string()),
                arch: Some(arch.to_string()),
                bwrap_available: false,
                capabilities: Vec::new(),
                host_key: None,
                detail: Some(err.message()),
            }));
        }
    };

    let hs_params = json!(HelperHandshakeParams {
        protocol: helper_protocol_version(),
        expected_version: EXPECTED_HELPER_VERSION.to_string(),
        workspace_root: params.target.remote_root.clone(),
    });
    let raw_hs = match channel
        .call(HELPER_METHOD_HANDSHAKE, hs_params, HELPER_HANDSHAKE_TIMEOUT)
        .await
    {
        Ok(val) => val,
        Err(err) => {
            channel.close().await;
            let state = if err
                .data
                .as_ref()
                .is_some_and(|data| data["code"] == "helper_version_mismatch")
            {
                RemoteWorkspaceState::HelperVersionMismatch
            } else {
                RemoteWorkspaceState::Unavailable
            };
            return Ok(Err(SshOpenResult {
                state,
                connection_id: conn_id,
                canonical_root: env_probe.canonical_root,
                helper_version: None,
                os: Some("linux".to_string()),
                arch: Some(arch.to_string()),
                bwrap_available: false,
                capabilities: Vec::new(),
                host_key: None,
                detail: Some(format!("helper handshake failed: {}", err.message)),
            }));
        }
    };
    let handshake: HelperHandshakeResult = match serde_json::from_value(raw_hs) {
        Ok(hs) => hs,
        Err(_) => {
            channel.close().await;
            return Ok(Err(SshOpenResult {
                state: RemoteWorkspaceState::Unavailable,
                connection_id: conn_id,
                canonical_root: env_probe.canonical_root,
                helper_version: None,
                os: Some("linux".to_string()),
                arch: Some(arch.to_string()),
                bwrap_available: false,
                capabilities: Vec::new(),
                host_key: None,
                detail: Some("malformed helper.handshake response".into()),
            }));
        }
    };
    if let Err(code) = handshake.validate(EXPECTED_HELPER_VERSION) {
        channel.close().await;
        let state = if code == "helper_version_mismatch" {
            RemoteWorkspaceState::HelperVersionMismatch
        } else if code == "unsupported_target" {
            RemoteWorkspaceState::UnsupportedTarget
        } else {
            RemoteWorkspaceState::Unavailable
        };
        return Ok(Err(SshOpenResult {
            state,
            connection_id: conn_id,
            canonical_root: env_probe.canonical_root,
            helper_version: Some(handshake.helper_version),
            os: Some(handshake.os),
            arch: Some(handshake.arch),
            bwrap_available: handshake.bwrap_available,
            capabilities: Vec::new(),
            host_key: None,
            detail: Some(format!("helper handshake validation rejected: {code}")),
        }));
    }

    Ok(Ok(OpenedHelperSession {
        connection_id: conn_id,
        remote_root: params.target.remote_root,
        handshake,
        bwrap_error: env_probe.bwrap_error,
        channel,
    }))
}

fn map_connect_error_open(connection_id: String, err: SshError) -> SshOpenResult {
    let (state, host_key, detail) = match err {
        SshError::HostKeyUntrusted(info) => (
            RemoteWorkspaceState::HostKeyUntrusted,
            Some(info),
            "confirm host key fingerprint before trusting".to_string(),
        ),
        SshError::HostKeyMismatch(info) => (
            RemoteWorkspaceState::HostKeyMismatch,
            Some(info),
            "remote host key changed; refusing connection fail-closed".to_string(),
        ),
        SshError::AuthFailed(msg) => (RemoteWorkspaceState::AuthFailed, None, msg),
        other => (RemoteWorkspaceState::Unavailable, None, other.message()),
    };
    SshOpenResult {
        state,
        connection_id,
        canonical_root: None,
        helper_version: None,
        os: None,
        arch: None,
        bwrap_available: false,
        capabilities: Vec::new(),
        host_key,
        detail: Some(detail),
    }
}

pub(crate) enum BrowseExecError {
    Transport(SshError),
    Rpc(RpcError),
}

pub(crate) fn validate_browse_params(params: &SshBrowseParams) -> Result<Option<&str>, RpcError> {
    params.target.validate().map_err(RpcError::invalid_params)?;
    match params.directory.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(dir) => {
            if !dir.starts_with('/')
                || dir.len() > 4096
                || dir.chars().any(char::is_control)
                || dir.split('/').any(|seg| seg == "..")
            {
                return Err(RpcError::invalid_params("invalid remote directory path"));
            }
            Ok(Some(dir))
        }
    }
}

/// Strictly read-only remote subdirectory enumeration used by the workspace
/// picker after SSH authentication succeeds. Never mutates remote state.
pub(crate) async fn browse_on_connection(
    conn: &SshConnection,
    directory: Option<&str>,
    timeout: Duration,
) -> Result<SshBrowseResult, BrowseExecError> {
    let target_arg = match directory {
        Some(dir) => shell_quote(dir),
        None => "''".to_string(),
    };
    // Invoke POSIX `sh -c` explicitly so remote accounts running zsh (NOMATCH),
    // bash (failglob), fish, or csh never abort on unmatched globs or syntax.
    let script = format!(
        concat!(
            "sh -c '",
            "HOME_DIR=$(cd -- \"$HOME\" 2>/dev/null && pwd -P || printf \"/\"); ",
            "TARGET=${{1:-$HOME_DIR}}; ",
            "if [ ! -d \"$TARGET\" ]; then printf \"ERR=not_a_directory\\0\"; exit 1; fi; ",
            "CUR=$(cd -- \"$TARGET\" 2>/dev/null && pwd -P) || {{ printf \"ERR=permission_denied\\0\"; exit 1; }}; ",
            "printf \"HOME=%s\\0CUR=%s\\0\" \"$HOME_DIR\" \"$CUR\"; ",
            "cd -- \"$CUR\" 2>/dev/null || {{ printf \"ERR=permission_denied\\0\"; exit 1; }}; ",
            "COUNT=0; ",
            "for entry in * .[!.]* ..?*; do ",
            "  [ -d \"$entry\" ] || continue; ",
            "  COUNT=$((COUNT + 1)); ",
            "  if [ \"$COUNT\" -gt {limit} ]; then printf \"TRUNC=1\\0\"; break; fi; ",
            "  printf \"DIR=%s\\0\" \"$entry\"; ",
            "done; exit 0",
            "' _ {target}"
        ),
        target = target_arg,
        limit = MAX_BROWSE_ENTRIES,
    );
    let out = conn
        .exec_capture(&script, None, MAX_BROWSE_OUTPUT, timeout)
        .await
        .map_err(BrowseExecError::Transport)?;
    if out.exit_code.is_none() && out.stdout.is_empty() {
        return Err(BrowseExecError::Transport(SshError::ChannelFailed(
            "remote directory browse channel closed without output".into(),
        )));
    }
    let parsed = parse_remote_browse_output(&out.stdout).map_err(|rpc| {
        if out.exit_code.is_none() && rpc.code == NOT_READY {
            BrowseExecError::Transport(SshError::ChannelFailed(
                "remote directory browse channel closed unexpectedly".into(),
            ))
        } else {
            BrowseExecError::Rpc(rpc)
        }
    })?;
    match out.exit_code {
        Some(0) => Ok(parsed),
        None => Err(BrowseExecError::Transport(SshError::ChannelFailed(
            "remote directory browse channel closed before exit status".into(),
        ))),
        Some(code) => Err(BrowseExecError::Rpc(RpcError::new(
            NOT_READY,
            format!("remote directory browse exited with status {code}"),
        ))),
    }
}

fn posix_parent(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.rfind('/') {
        Some(0) => Some("/".to_string()),
        Some(idx) => Some(trimmed[..idx].to_string()),
        None => None,
    }
}

fn parse_remote_browse_output(stdout: &[u8]) -> Result<SshBrowseResult, RpcError> {
    let mut home: Option<String> = None;
    let mut current: Option<String> = None;
    let mut error_code: Option<String> = None;
    let mut truncated = false;
    let mut names: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for record in stdout.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(record);
        if let Some(val) = text.strip_prefix("ERR=") {
            error_code = Some(val.trim().to_string());
        } else if let Some(val) = text.strip_prefix("HOME=") {
            let trimmed = val.trim();
            if trimmed.starts_with('/') {
                home = Some(trimmed.to_string());
            }
        } else if let Some(val) = text.strip_prefix("CUR=") {
            let trimmed = val.trim();
            if trimmed.starts_with('/') {
                current = Some(trimmed.to_string());
            }
        } else if text == "TRUNC=1" {
            truncated = true;
        } else if let Some(name) = text.strip_prefix("DIR=")
            && !name.is_empty()
            && name != "."
            && name != ".."
            && !name.contains('/')
            && !name.chars().any(char::is_control)
            && seen.insert(name.to_string())
        {
            names.push(name.to_string());
        }
    }

    if let Some(code) = error_code {
        let message = match code.as_str() {
            "not_a_directory" => "remote path does not exist or is not a directory",
            "permission_denied" => "cannot access remote directory (permission denied)",
            _ => "remote directory listing failed",
        };
        return Err(RpcError::invalid_params(message).with_data(json!({ "code": code })));
    }

    let current = current.ok_or_else(|| {
        RpcError::new(NOT_READY, "remote directory probe returned no current path")
    })?;
    // Show visible folders first (case-insensitive), then dotfiles.
    names.sort_by(|a, b| {
        a.starts_with('.')
            .cmp(&b.starts_with('.'))
            .then_with(|| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
            .then_with(|| a.cmp(b))
    });
    let prefix = current.trim_end_matches('/');
    let directories = names
        .into_iter()
        .map(|name| {
            let path = if prefix.is_empty() {
                format!("/{name}")
            } else {
                format!("{prefix}/{name}")
            };
            SshBrowseEntry { name, path }
        })
        .collect();
    let parent = posix_parent(&current);

    Ok(SshBrowseResult {
        current,
        parent,
        home,
        directories,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_remote_browse_output_sorts_visible_before_hidden_and_computes_parent() {
        let raw = b"HOME=/home/dev\0CUR=/home/dev\0DIR=.config\0DIR=Projects\0DIR=alpha\0DIR=.ssh\0DIR=..\0DIR=.\0";
        let res = parse_remote_browse_output(raw).unwrap();
        assert_eq!(res.current, "/home/dev");
        assert_eq!(res.parent.as_deref(), Some("/home"));
        assert_eq!(res.home.as_deref(), Some("/home/dev"));
        assert!(!res.truncated);
        let names: Vec<&str> = res.directories.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "Projects", ".config", ".ssh"]);
        assert_eq!(res.directories[0].path, "/home/dev/alpha");

        let root_res =
            parse_remote_browse_output(b"HOME=/root\0CUR=/\0DIR=home\0TRUNC=1\0").unwrap();
        assert_eq!(root_res.parent, None);
        assert_eq!(root_res.directories[0].path, "/home");
        assert!(root_res.truncated);

        let err = parse_remote_browse_output(b"ERR=not_a_directory\0").unwrap_err();
        assert!(err.message.contains("not a directory"));
    }

    #[test]
    fn classify_helper_state_fails_closed_when_remote_sha_missing() {
        let probe = RemoteEnvProbe {
            os: "Linux".into(),
            arch_raw: "x86_64".into(),
            home: "/home/u".into(),
            bwrap_available: true,
            bwrap_error: None,
            installed_versions: vec![EXPECTED_HELPER_VERSION.to_string()],
            expected_helper_sha256: None,
            canonical_root: Some("/srv/app".into()),
        };
        let want = "a".repeat(64);
        let (state, confirm, _) = classify_helper_state(&probe, Some(want.as_str()));
        assert_eq!(state, RemoteWorkspaceState::HelperVersionMismatch);
        assert!(confirm);

        let mut matching = probe;
        matching.expected_helper_sha256 = Some(want.clone());
        let (state_ok, confirm_ok, _) = classify_helper_state(&matching, Some(want.as_str()));
        assert_eq!(state_ok, RemoteWorkspaceState::Ready);
        assert!(!confirm_ok);
    }

    #[test]
    fn remote_helper_installs_under_progressive_agent_server_home_dir() {
        assert_eq!(
            remote_helper_base("/home/dev"),
            "/home/dev/.progressive-agent-server/helper"
        );
        assert_eq!(
            remote_helper_base("/home/dev/"),
            "/home/dev/.progressive-agent-server/helper"
        );
        assert_eq!(
            remote_helper_path("/home/dev", "0.2.5"),
            "/home/dev/.progressive-agent-server/helper/0.2.5/pa-helper"
        );
    }
}
