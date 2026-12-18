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
        RemoteWorkspaceState, SshInstallHelperParams, SshInstallHelperResult, SshOpenParams,
        SshOpenResult, SshProbeParams, SshProbeResult, helper_protocol_version,
        normalize_linux_arch,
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
const MAX_HELPER_BINARY_BYTES: u64 = 64 * 1024 * 1024;
const HELPER_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

struct RemoteEnvProbe {
    os: String,
    arch_raw: String,
    home: String,
    installed_versions: Vec<String>,
    expected_helper_sha256: Option<String>,
    canonical_root: Option<String>,
}

pub struct OpenedHelperSession {
    pub connection_id: String,
    pub remote_root: String,
    pub handshake: HelperHandshakeResult,
    pub channel: HelperChannel,
}

fn remote_helper_base(home: &str) -> String {
    format!("{}/.local/lib/pa/helper", home.trim_end_matches('/'))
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
        // Dev/test layout for matching host architecture: target/<profile>/pa-helper
        if normalize_linux_arch(std::env::consts::ARCH) == Some(arch) {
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
    // Pure read-only POSIX shell probe: OS, arch, HOME, installed helper versions,
    // expected version SHA-256, and canonical workspace root.
    let script = format!(
        concat!(
            "printf 'OS=%s\\n' \"$(uname -s 2>/dev/null || echo unknown)\"; ",
            "printf 'ARCH=%s\\n' \"$(uname -m 2>/dev/null || echo unknown)\"; ",
            "printf 'HOME=%s\\n' \"$HOME\"; ",
            "BASE=\"$HOME/.local/lib/pa/helper\"; ",
            "if [ -d \"$BASE\" ]; then ",
            "  for d in \"$BASE\"/*; do ",
            "    [ -x \"$d/pa-helper\" ] && printf 'VER=%s\\n' \"$(basename \"$d\")\"; ",
            "  done; ",
            "fi; ",
            "BIN=\"$BASE/\"{ver}\"/pa-helper\"; ",
            "if [ -x \"$BIN\" ]; then ",
            "  SHA=$( (sha256sum \"$BIN\" 2>/dev/null || shasum -a 256 \"$BIN\" 2>/dev/null) | awk '{{print $1}}'); ",
            "  printf 'SHA=%s\\n' \"$SHA\"; ",
            "fi; ",
            "if [ -d {root} ]; then ",
            "  REAL=$(cd {root} 2>/dev/null && pwd -P); ",
            "  printf 'ROOT=%s\\n' \"$REAL\"; ",
            "fi"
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

    let arch = match check_linux_arch(&env_probe) {
        Ok(arch) => arch,
        Err(detail) => {
            return Ok(SshProbeResult {
                state: RemoteWorkspaceState::UnsupportedTarget,
                os: Some(env_probe.os),
                arch: Some(env_probe.arch_raw),
                canonical_root: env_probe.canonical_root,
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
                expected_helper_version: Some(EXPECTED_HELPER_VERSION.to_string()),
                installed_helper_versions: env_probe.installed_versions,
                install_confirmation_required: false,
                host_key: None,
                detail: Some(msg),
            });
        }
        Err(_) => None,
    };

    let (state, needs_confirm, detail) = classify_helper_state(&env_probe, expected_sha.as_deref());

    Ok(SshProbeResult {
        state,
        os: Some("linux".to_string()),
        arch: Some(arch.to_string()),
        canonical_root: env_probe.canonical_root,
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
fn map_ssh_error_rpc(err: SshError) -> RpcError {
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

        let base_dir = remote_helper_base(&env_probe.home);
        let ver_dir = format!("{base_dir}/{EXPECTED_HELPER_VERSION}");
        let final_path = remote_helper_path(&env_probe.home, EXPECTED_HELPER_VERSION);
        let tmp_path = format!("{base_dir}/.pa-helper-{}.tmp", Uuid::new_v4());

        // Step 1: stream binary into a private temp file under ~/.local/lib/pa/helper/.
        let upload_cmd = format!(
            "umask 077 && mkdir -p {base} {ver} && cat > {tmp}",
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
                "ACTUAL=$( (sha256sum {tmp} 2>/dev/null || shasum -a 256 {tmp} 2>/dev/null) | awk '{{print $1}}'); ",
                "if [ \"$ACTUAL\" != {want} ]; then ",
                "  rm -f {tmp}; ",
                "  printf 'SHA_MISMATCH=%s\\n' \"$ACTUAL\" >&2; ",
                "  exit 42; ",
                "fi; ",
                "chmod 0700 {tmp} && mv -f {tmp} {dst} && printf 'OK=%s\\n' \"$ACTUAL\""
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_helper_state_fails_closed_when_remote_sha_missing() {
        let probe = RemoteEnvProbe {
            os: "Linux".into(),
            arch_raw: "x86_64".into(),
            home: "/home/u".into(),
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
}
