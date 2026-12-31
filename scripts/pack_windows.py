#!/usr/bin/env python3
"""Build progressive_agent Windows x64 MSVC release packages (WebUI .zip + Desktop).

Defaults to building both:
  1. WebUI release directory + `.zip` archive (+ `.sha256`), and
  2. Desktop portable `.zip` archive (+ `.sha256`) bundling `progressive-agent-desktop.exe`
     and its verified `runtime/` directory (or NSIS installer `.exe` when
     `--desktop-bundle nsis` is requested and `cargo-tauri` is installed).

Use `--package webui` or `--package desktop` to build only one artifact.
"""

from __future__ import annotations

import argparse
from collections import namedtuple
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
from typing import Sequence
import zipfile

PRODUCT = "progressive_agent"
DEFAULT_TARGET = "x86_64-pc-windows-msvc"
PACKAGE_MODES = ("all", "webui", "desktop")
DESKTOP_BUNDLES = ("portable", "nsis")
CHUNK_SIZE = 1024 * 1024
HELPER_ENV_VARS = {
    "x86_64": "PA_HELPER_X86_64",
    "aarch64": "PA_HELPER_AARCH64",
}
HELPER_LINUX_TARGETS = (
    ("x86_64", "x86_64-unknown-linux-musl"),
    ("aarch64", "aarch64-unknown-linux-musl"),
)
AMBIENT_STAGE_ENV_VARS = (
    "PA_SSH_PLUGIN",
    "PA_DEEPSEEK_PLUGIN",
    "PA_OPENAI_OAUTH_PLUGIN",
    "PA_CODING_PLANS_PLUGIN",
    "PA_BROWSER_PLUGIN",
    "PA_HELPER_X86_64",
    "PA_HELPER_AARCH64",
)
SSH_HELPER_HINT = (
    "Complete Linux musl pa-helper assets (both x86_64 and aarch64) are required "
    "for Windows packages with the SSH workspace plugin. Run in the repository root:\n"
    "  rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl\n"
    "so pack.ps1 can cross-compile both pa-helper binaries natively on Windows with "
    "rust-lld, or pass --helper-x86_64 PATH and --helper-aarch64 PATH "
    "(or set PA_HELPER_X86_64 and PA_HELPER_AARCH64)."
)

SEMVER_RE = re.compile(
    r"^v?(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-((?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*))?"
    r"(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$"
)


class PackError(RuntimeError):
    """User-facing Windows packaging error."""


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(CHUNK_SIZE)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def _run_capture(cmd: Sequence[str], cwd: Path, desc: str) -> str:
    try:
        proc = subprocess.run(
            list(cmd),
            cwd=str(cwd),
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
    except OSError as exc:
        raise PackError(f"{desc}: cannot run {cmd[0]}: {exc}") from exc
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()
        raise PackError(f"{desc} failed (exit {proc.returncode}): {detail}")
    return proc.stdout


GitState = namedtuple("GitState", ("head_commit", "dirty", "dirty_entry_count"))
BuildSource = namedtuple(
    "BuildSource",
    ("normalized_version", "release_version", "version_source", "git"),
)


def _collect_git_state(
    root: Path, *, require_clean: bool = False, warn_dirty: bool = False
) -> GitState:
    head = _run_capture(
        ["git", "-C", str(root), "rev-parse", "HEAD"],
        root,
        "git rev-parse HEAD",
    ).strip()
    if not head:
        raise PackError("git rev-parse HEAD returned an empty commit")
    status = _run_capture(
        ["git", "-C", str(root), "status", "--porcelain=v1"],
        root,
        "git status",
    )
    dirty_entries = [line for line in status.splitlines() if line.strip()]
    if dirty_entries and require_clean:
        raise PackError("--rc-version requires a clean Git worktree")
    if dirty_entries and warn_dirty:
        print(
            f"warning: Git working tree is dirty ({len(dirty_entries)} status "
            "entries); the package is built from the current working tree, not "
            "from an exact tagged snapshot.",
            file=sys.stderr,
        )
    return GitState(
        head_commit=head,
        dirty=bool(dirty_entries),
        dirty_entry_count=len(dirty_entries),
    )


def _resolve_build_source(root: Path, rc_version: str | None) -> BuildSource:
    if rc_version is not None:
        if rc_version.startswith(("v", "V")):
            raise PackError(f"--rc-version must not start with 'v': {rc_version!r}")
        m = SEMVER_RE.fullmatch(rc_version)
        if m is None or m.group(4) is None:
            raise PackError(
                f"--rc-version must be a semver prerelease (e.g. 0.3.0-rc.1): {rc_version!r}"
            )
        git = _collect_git_state(root, require_clean=True)
        return BuildSource(rc_version, f"v{rc_version}", "explicit_rc", git)

    tag = _run_capture(
        ["git", "-C", str(root), "describe", "--tags", "--abbrev=0"],
        root,
        "git describe --tags --abbrev=0",
    ).strip()
    m = SEMVER_RE.fullmatch(tag)
    if m is None:
        raise PackError(f"reachable Git tag {tag!r} is not valid semver")
    normalized = tag.lstrip("v")
    git = _collect_git_state(root, warn_dirty=True)
    return BuildSource(normalized, f"v{normalized}", "git_tag", git)


def _resolve_version(root: Path, rc_version: str | None) -> tuple[str, str, str]:
    source = _resolve_build_source(root, rc_version)
    return source.normalized_version, source.release_version, source.version_source


def _recheck_head(
    root: Path,
    expected_head: str,
    stage: str,
    *,
    require_clean: bool = False,
    ignore_paths: Sequence[Path] = (),
) -> None:
    current = _run_capture(
        ["git", "-C", str(root), "rev-parse", "HEAD"],
        root,
        "git rev-parse HEAD",
    ).strip()
    if current != expected_head:
        raise PackError(
            f"Git HEAD changed {stage} from {expected_head} to {current or '<empty>'}; "
            "the release package was not published"
        )
    if require_clean:
        ignored_prefixes: list[str] = []
        root_resolved = root.resolve()
        for path in ignore_paths:
            try:
                rel = path.resolve().relative_to(root_resolved).as_posix().rstrip("/")
            except ValueError:
                continue
            if rel and rel != ".":
                ignored_prefixes.append(rel)
        status = _run_capture(
            ["git", "-C", str(root), "-c", "core.quotepath=false", "status", "--porcelain=v1"],
            root,
            "git status",
        )
        dirty: list[str] = []
        for line in status.splitlines():
            if not line.strip():
                continue
            if line.startswith("?? "):
                entry = line[3:].strip().strip('"').replace("\\", "/").rstrip("/")
                if any(
                    entry == pref or entry.startswith(pref + "/")
                    for pref in ignored_prefixes
                ):
                    continue
            dirty.append(line)
        if dirty:
            raise PackError(
                f"Git working tree became dirty {stage}; the RC release package was not published"
            )


def _find_rust_lld(root: Path) -> Path | None:
    try:
        sysroot = _run_capture(["rustc", "--print", "sysroot"], root, "rustc --print sysroot").strip()
    except PackError:
        return None
    if not sysroot:
        return None
    rustlib = Path(sysroot) / "lib" / "rustlib"
    exe_name = "rust-lld.exe" if os.name == "nt" else "rust-lld"
    for candidate in rustlib.glob(f"*/bin/{exe_name}"):
        if candidate.is_file():
            return candidate
    return None


def _installed_rustup_targets(root: Path) -> set[str]:
    try:
        output = _run_capture(
            ["rustup", "target", "list", "--installed"],
            root,
            "rustup target list --installed",
        )
    except PackError:
        return set()
    return {line.strip() for line in output.splitlines() if line.strip()}


def _cargo_build_linux_helper(
    root: Path,
    rust_target: str,
    debug: bool,
    version: str,
    rust_lld: Path,
) -> Path:
    target_directory = _cargo_target_directory(root)
    cmd = [
        "cargo",
        "build",
        "--locked",
        "--target",
        rust_target,
        "-p",
        "pa-remote-helper",
        "--bin",
        "pa-helper",
    ]
    if not debug:
        cmd.append("--release")
    env_triple = rust_target.upper().replace("-", "_")
    env = os.environ.copy()
    env["PA_BUILD_VERSION"] = version
    env.pop("CARGO_BUILD_TARGET", None)
    env.pop("RUSTFLAGS", None)
    env.pop("CARGO_ENCODED_RUSTFLAGS", None)
    env[f"CARGO_TARGET_{env_triple}_LINKER"] = str(rust_lld)
    env[f"CARGO_TARGET_{env_triple}_RUSTFLAGS"] = (
        "-C linker-flavor=ld.lld -C target-feature=+crt-static"
    )
    print(f"cross-building Linux pa-helper ({rust_target}):", " ".join(cmd), file=sys.stderr)
    proc = subprocess.run(cmd, cwd=str(root), env=env, check=False)
    if proc.returncode != 0:
        raise PackError(
            f"cargo build Linux pa-helper ({rust_target}) failed with exit code {proc.returncode}"
        )
    profile = "debug" if debug else "release"
    helper = target_directory / rust_target / profile / "pa-helper"
    if not helper.is_file():
        raise PackError(f"built Linux pa-helper binary missing: {helper}")
    return helper


def _auto_build_linux_helpers(
    root: Path,
    helper_x86_64: Path | None,
    helper_aarch64: Path | None,
    *,
    debug: bool,
    version: str,
) -> tuple[Path | None, Path | None]:
    if helper_x86_64 is not None and helper_aarch64 is not None:
        return helper_x86_64, helper_aarch64
    if not (root / "crates" / "pa-remote-helper" / "Cargo.toml").is_file():
        return helper_x86_64, helper_aarch64
    rust_lld = _find_rust_lld(root)
    if rust_lld is None:
        raise PackError(
            "rustc bundled `rust-lld` was not found in the active sysroot; "
            f"cannot cross-compile Linux musl pa-helper assets. {SSH_HELPER_HINT}"
        )
    installed = _installed_rustup_targets(root)
    built: dict[str, Path | None] = {
        "x86_64": helper_x86_64,
        "aarch64": helper_aarch64,
    }
    needed = [
        (arch, rust_target)
        for arch, rust_target in HELPER_LINUX_TARGETS
        if built[arch] is None
    ]
    missing_targets = [
        rust_target for _arch, rust_target in needed if rust_target not in installed
    ]
    if missing_targets:
        joined = " ".join(missing_targets)
        raise PackError(
            "missing Rust target(s) required to bundle complete Linux musl "
            f"pa-helper assets (x86_64 + aarch64): {', '.join(missing_targets)}. "
            "Run in the repository root:\n"
            f"  rustup target add {joined}\n"
            "or pass --helper-x86_64 PATH and --helper-aarch64 PATH "
            "(or set PA_HELPER_X86_64 and PA_HELPER_AARCH64)."
        )
    for arch, rust_target in needed:
        built[arch] = _cargo_build_linux_helper(root, rust_target, debug, version, rust_lld)
    return built["x86_64"], built["aarch64"]


def _resolve_helper_assets(
    helper_x86_64: Path | str | None,
    helper_aarch64: Path | str | None,
) -> tuple[Path | None, Path | None]:
    resolved: list[Path | None] = []
    labels = (
        ("--helper-x86_64", HELPER_ENV_VARS["x86_64"], helper_x86_64),
        ("--helper-aarch64", HELPER_ENV_VARS["aarch64"], helper_aarch64),
    )
    for flag, env_name, raw in labels:
        if not raw:
            raw = os.environ.get(env_name)
        if not raw:
            resolved.append(None)
            continue
        path = Path(os.path.abspath(Path(raw).expanduser()))
        if not path.is_file() or path.stat().st_size <= 0:
            raise PackError(
                f"{flag} ({env_name}) pa-helper asset is missing or empty: {path}. "
                f"{SSH_HELPER_HINT}"
            )
        resolved.append(path)
    return resolved[0], resolved[1]


def _require_ssh_helper_assets(
    helper_x86_64: Path | str | None,
    helper_aarch64: Path | str | None,
    *,
    ssh_included: bool,
    strict: bool = True,
) -> tuple[Path | None, Path | None]:
    helper_x86_64, helper_aarch64 = _resolve_helper_assets(
        helper_x86_64, helper_aarch64
    )
    if ssh_included:
        missing: list[str] = []
        if helper_x86_64 is None:
            missing.append("x86_64 (x86_64-unknown-linux-musl)")
        if helper_aarch64 is None:
            missing.append("aarch64 (aarch64-unknown-linux-musl)")
        if missing:
            detail = (
                f"missing Linux musl pa-helper asset(s): {', '.join(missing)}. "
                f"{SSH_HELPER_HINT}"
            )
            if strict:
                raise PackError(detail)
            print(f"warning: {detail}", file=sys.stderr)
    return helper_x86_64, helper_aarch64


def _ssh_plugin_expected(root: Path) -> bool:
    return (root / "plugins" / "ssh" / "plugin.json").is_file()


def _cargo_target_directory(root: Path, manifest_path: Path | None = None) -> Path:
    cmd = ["cargo", "metadata", "--no-deps", "--format-version", "1"]
    cwd = root
    if manifest_path is not None:
        cmd.extend(["--manifest-path", str(manifest_path)])
        cwd = manifest_path.parent
    output = _run_capture(cmd, cwd, "cargo metadata")
    try:
        metadata = json.loads(output)
    except json.JSONDecodeError as exc:
        raise PackError(f"cargo metadata returned invalid JSON: {exc}") from exc
    if not isinstance(metadata, dict):
        raise PackError("cargo metadata did not return a JSON object")
    target_raw = metadata.get("target_directory")
    if not isinstance(target_raw, str) or not target_raw:
        raise PackError("cargo metadata did not report target_directory")
    target_directory = Path(target_raw)
    if not target_directory.is_absolute():
        target_directory = cwd / target_directory
    return target_directory.resolve()


def _is_link_or_junction(st: os.stat_result) -> bool:
    if stat.S_ISLNK(st.st_mode):
        return True
    reparse = getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
    return bool(getattr(st, "st_file_attributes", 0) & reparse)


def _validate_existing_output(path: Path, is_dir: bool) -> None:
    if not os.path.lexists(path):
        return
    try:
        existing = os.lstat(path)
    except OSError as exc:
        raise PackError(f"cannot inspect existing release output {path}: {exc}") from exc
    if _is_link_or_junction(existing):
        raise PackError(
            f"refusing to replace a symlink or junction at release output path: {path}"
        )
    if is_dir:
        if not stat.S_ISDIR(existing.st_mode):
            raise PackError(
                f"refusing to replace release directory path that is not a directory: {path}"
            )
        manifest = path / "MANIFEST.json"
        if not manifest.is_file() or _is_link_or_junction(os.lstat(manifest)):
            raise PackError(
                f"refusing to replace non-package directory {path}: MANIFEST.json "
                "is missing. Move or remove that directory yourself."
            )
    elif not stat.S_ISREG(existing.st_mode):
        raise PackError(
            f"refusing to replace release output path that is not a regular file: {path}"
        )


def _write_sha256_sidecar(target: Path, digest: str) -> Path:
    sidecar = Path(f"{target}.sha256")
    tmp_sidecar = Path(f"{target}.sha256.tmp")
    try:
        tmp_sidecar.write_text(f"{digest}  {target.name}\n", encoding="utf-8")
        os.replace(tmp_sidecar, sidecar)
    except BaseException:
        tmp_sidecar.unlink(missing_ok=True)
        raise
    return sidecar


def _zip_directory(source_dir: Path, archive_root_name: str, dest_zip: Path) -> str:
    tmp_zip = dest_zip.with_suffix(".zip.tmp")
    try:
        with zipfile.ZipFile(tmp_zip, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
            for item in sorted(source_dir.rglob("*")):
                if item.is_file():
                    arcname = f"{archive_root_name}/{item.relative_to(source_dir).as_posix()}"
                    zf.write(item, arcname)
        os.replace(tmp_zip, dest_zip)
    except BaseException:
        tmp_zip.unlink(missing_ok=True)
        raise
    return _sha256_file(dest_zip)


def _cargo_build_workspace(root: Path, target: str, debug: bool, version: str) -> Path:
    target_directory = _cargo_target_directory(root)
    cmd = ["cargo", "build", "--locked", "--target", target, "--workspace", "--bins"]
    if not debug:
        cmd.append("--release")
    env = os.environ.copy()
    env["PA_BUILD_VERSION"] = version
    env["CARGO_BUILD_TARGET"] = target
    print("building workspace:", " ".join(cmd), file=sys.stderr)
    proc = subprocess.run(cmd, cwd=str(root), env=env, check=False)
    if proc.returncode != 0:
        raise PackError(f"cargo build workspace failed with exit code {proc.returncode}")
    profile = "debug" if debug else "release"
    return target_directory / target / profile


def _cargo_build_desktop_binary(root: Path, target: str, debug: bool, version: str) -> Path:
    manifest = root / "desktop" / "src-tauri" / "Cargo.toml"
    target_directory = _cargo_target_directory(root, manifest)
    cmd = [
        "cargo",
        "build",
        "--locked",
        "--manifest-path",
        str(manifest),
        "--target",
        target,
    ]
    if not debug:
        cmd.append("--release")
    env = os.environ.copy()
    env["PA_BUILD_VERSION"] = version
    env["TAURI_CONFIG"] = json.dumps({"version": version})
    env["TAURI_ENV_TARGET_TRIPLE"] = target
    env.pop("CARGO_BUILD_TARGET", None)
    print("building desktop binary:", " ".join(cmd), file=sys.stderr)
    proc = subprocess.run(cmd, cwd=str(manifest.parent), env=env, check=False)
    if proc.returncode != 0:
        raise PackError(f"cargo build desktop failed with exit code {proc.returncode}")
    profile = "debug" if debug else "release"
    exe = target_directory / target / profile / "progressive-agent-desktop.exe"
    if not exe.is_file():
        raise PackError(f"built desktop executable missing: {exe}")
    return exe


def _render_windows_toml(source_text: str) -> str:
    """Adapt a packaged TOML config for Windows releases.

    - Comment out Linux `/usr/bin/python3` and `/bin/sh` executor blocks so Windows
      core auto-discovers `python3`/`cmd`/`powershell` via `discover_env()`.
    - Ensure `data_dir = "../.progressive-agent"` stays commented out so Windows
      WebUI packages default to the per-user `%USERPROFILE%\\.progressive-agent`
      directory instead of storing tokens/keys next to an extracted folder.
    - Add `USERPROFILE` to `[ingress].env_allowlist`.
    """
    text = re.sub(
        r'(?m)^(\[tools\.executors\.(?:python3|sh)\]\r?\nprogram = "/[^"]+"\r?\nenv_allowlist = \[[^\]]+\])',
        lambda m: "\n".join(f"# {line}" for line in m.group(1).splitlines()),
        source_text,
    )
    text = re.sub(
        r'(?m)^(data_dir = "\.\./\.progressive-agent")',
        r"# \1",
        text,
    )
    text = text.replace(
        'env_allowlist = ["PATH", "HOME", "PA_DEBUG_UI_TOKEN"]',
        'env_allowlist = ["PATH", "HOME", "USERPROFILE", "PA_DEBUG_UI_TOKEN"]',
    )
    return text


def _stage_webui_package(
    root: Path,
    bin_dir: Path,
    out_dir: Path,
    release_dir_name: str,
    target: str,
    normalized_version: str,
    release_version: str,
    version_source: str,
    debug: bool,
    *,
    helper_x86_64: Path | str | None = None,
    helper_aarch64: Path | str | None = None,
    git_state: GitState | None = None,
    strict_helpers: bool = True,
) -> tuple[Path, Path, str]:
    core_bin = bin_dir / "progressive-agent.exe"
    webui_bin = bin_dir / "webui.exe"
    deepseek_bin = bin_dir / "pa-provider-deepseek.exe"
    openai_oauth_bin = bin_dir / "pa-provider-openai-oauth.exe"
    coding_plans_bin = bin_dir / "pa-provider-coding-plans.exe"
    browser_bin = bin_dir / "pa-browser.exe"
    ssh_bin = bin_dir / "pa-workspace-ssh.exe"
    ssh_manifest_src = root / "plugins" / "ssh" / "plugin.json"
    for label, path in (
        ("progressive-agent.exe", core_bin),
        ("webui.exe", webui_bin),
        ("pa-provider-deepseek.exe", deepseek_bin),
        ("pa-provider-openai-oauth.exe", openai_oauth_bin),
        ("pa-provider-coding-plans.exe", coding_plans_bin),
        ("pa-browser.exe", browser_bin),
    ):
        if not path.is_file():
            raise PackError(f"missing built binary {label}: {path}")
    ssh_included = ssh_manifest_src.is_file()
    if ssh_included and not ssh_bin.is_file():
        raise PackError(f"missing built binary pa-workspace-ssh.exe: {ssh_bin}")
    helper_x86_64, helper_aarch64 = _require_ssh_helper_assets(
        helper_x86_64,
        helper_aarch64,
        ssh_included=ssh_included,
        strict=strict_helpers,
    )
    if git_state is None:
        git_state = _collect_git_state(root)

    release_dir = out_dir / release_dir_name
    zip_path = out_dir / f"{release_dir_name}-{target}.zip"
    sidecar_path = Path(f"{zip_path}.sha256")
    _validate_existing_output(release_dir, is_dir=True)
    _validate_existing_output(zip_path, is_dir=False)
    _validate_existing_output(sidecar_path, is_dir=False)

    with tempfile.TemporaryDirectory(prefix=".pack-win-webui-", dir=str(out_dir)) as tmp:
        stage = Path(tmp) / release_dir_name
        stage.mkdir(parents=True, exist_ok=True)
        staged_files: dict[str, Path] = {}

        def copy_in(src: Path, rel: str) -> None:
            dst = stage / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src, dst)
            staged_files[rel] = dst

        for rel in ("LICENSE", "THIRD_PARTY_NOTICES.md", "Cargo.lock"):
            copy_in(root / rel, rel)

        for rel in ("config/default.toml", "config/example.toml"):
            rendered = _render_windows_toml((root / rel).read_text(encoding="utf-8"))
            dst = stage / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            dst.write_text(rendered, encoding="utf-8")
            staged_files[rel] = dst

        for plugin, binary in (
            ("deepseek", deepseek_bin),
            ("openai-oauth", openai_oauth_bin),
            ("coding-plans", coding_plans_bin),
            ("browser", browser_bin),
        ):
            copy_in(binary, f"plugins/{plugin}/{binary.name}")
            rel = f"plugins/{plugin}/plugin.json"
            source = root / rel
            if not source.is_file():
                raise PackError(f"missing {plugin} plugin manifest: {source}")
            manifest = json.loads(source.read_text(encoding="utf-8"))
            manifest["version"] = normalized_version
            dst = stage / rel
            dst.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
            staged_files[rel] = dst

        copy_in(core_bin, "progressive-agent.exe")
        copy_in(webui_bin, "plugins/webui/webui.exe")
        if ssh_included:
            copy_in(ssh_bin, "plugins/ssh/pa-workspace-ssh.exe")
            ssh_manifest = json.loads(ssh_manifest_src.read_text(encoding="utf-8"))
            ssh_manifest["version"] = normalized_version
            dst_manifest = stage / "plugins/ssh/plugin.json"
            dst_manifest.parent.mkdir(parents=True, exist_ok=True)
            dst_manifest.write_text(
                json.dumps(ssh_manifest, ensure_ascii=False, indent=2) + "\n",
                encoding="utf-8",
            )
            staged_files["plugins/ssh/plugin.json"] = dst_manifest
            if helper_x86_64 is not None:
                copy_in(helper_x86_64, "plugins/ssh/helpers/x86_64/pa-helper")
            if helper_aarch64 is not None:
                copy_in(helper_aarch64, "plugins/ssh/helpers/aarch64/pa-helper")

        readme = (
            f"# Progressive Agent {release_version} (Windows x64)\n\n"
            "[GitHub](https://github.com/chrindex-lanyan/progressive_agent) · [Releases](https://github.com/chrindex-lanyan/progressive_agent/releases)\n\n"
            f"- Target: `{target}`\n"
            f"- Profile: `{'debug' if debug else 'release'}`\n"
            "- OpenAI OAuth supports ChatGPT device sign-in for eligible Codex accounts.\n"
            "- Coding plans use subscription keys from the selected service.\n"
            "- The optional browser plugin uses an installed Chrome, Edge or Chromium browser.\n"
            "- Bundled SSH plugin (`plugins/ssh/`): includes Linux `x86_64` and `aarch64` static musl `pa-helper` binaries.\n\n"
            "## Quick Start\n\n"
            "```powershell\n"
            ".\\progressive-agent.exe\n"
            "```\n\n"
            "Open the printed local WebUI URL in your browser and sign in with the printed token.\n\n"
            "Local state is stored under `%USERPROFILE%\\.progressive-agent` by default "
            "(override with `--data-dir`, `PA_DATA_DIR`, or `data_dir` in `config/default.toml`). "
            "Remote SSH helpers are installed under `~/.progressive-agent-server/helper/<version>/pa-helper` on the remote Linux host.\n"
        )
        readme_path = stage / "README.md"
        readme_path.write_text(readme, encoding="utf-8")
        staged_files["README.md"] = readme_path

        manifest = {
            "product": PRODUCT,
            "version": release_version,
            "normalized_version": normalized_version,
            "version_source": version_source,
            "target": target,
            "profile": "debug" if debug else "release",
            "git_commit": git_state.head_commit,
            "dirty": git_state.dirty,
            "dirty_entry_count": git_state.dirty_entry_count,
            "built_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "files": {
                rel: {"sha256": _sha256_file(path), "size": path.stat().st_size}
                for rel, path in sorted(staged_files.items())
            },
        }
        (stage / "MANIFEST.json").write_text(
            json.dumps(manifest, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )

        if version_source == "explicit_rc":
            _recheck_head(
                root,
                git_state.head_commit,
                "before publishing WebUI package",
                require_clean=True,
                ignore_paths=(Path(tmp),),
            )

        digest = _zip_directory(stage, release_dir_name, zip_path)
        _write_sha256_sidecar(zip_path, digest)
        if release_dir.exists():
            shutil.rmtree(release_dir)
        shutil.move(str(stage), str(release_dir))

    return release_dir, zip_path, digest


def _stage_desktop_portable(
    root: Path,
    bin_dir: Path,
    desktop_exe: Path,
    out_dir: Path,
    release_dir_name: str,
    normalized_version: str,
    *,
    helper_x86_64: Path | str | None = None,
    helper_aarch64: Path | str | None = None,
    strict_helpers: bool = True,
    rc_head: str | None = None,
) -> tuple[Path, str]:
    ssh_bin = bin_dir / "pa-workspace-ssh.exe"
    ssh_included = (root / "plugins" / "ssh" / "plugin.json").is_file()
    if ssh_included and not ssh_bin.is_file():
        raise PackError(f"missing built binary pa-workspace-ssh.exe: {ssh_bin}")
    helper_x86_64, helper_aarch64 = _require_ssh_helper_assets(
        helper_x86_64,
        helper_aarch64,
        ssh_included=ssh_included,
        strict=strict_helpers,
    )
    sys.path.insert(0, str(root / "desktop" / "scripts"))
    import importlib.util

    spec = importlib.util.spec_from_file_location(
        "stage_runtime", root / "desktop" / "scripts" / "stage-runtime.py"
    )
    assert spec is not None and spec.loader is not None
    stage_mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(stage_mod)

    bundle_name = f"{release_dir_name}-desktop-windows-x86_64"
    zip_path = out_dir / f"{bundle_name}.zip"
    _validate_existing_output(zip_path, is_dir=False)
    _validate_existing_output(Path(f"{zip_path}.sha256"), is_dir=False)

    with tempfile.TemporaryDirectory(prefix=".pack-win-desktop-", dir=str(out_dir)) as tmp:
        stage = Path(tmp) / bundle_name
        stage.mkdir(parents=True, exist_ok=True)
        shutil.copy2(desktop_exe, stage / "progressive-agent-desktop.exe")
        shutil.copy2(root / "LICENSE", stage / "LICENSE")
        shutil.copy2(root / "THIRD_PARTY_NOTICES.md", stage / "THIRD_PARTY_NOTICES.md")

        stage_kwargs: dict[str, Path | None] = {
            "deepseek_plugin": bin_dir / "pa-provider-deepseek.exe",
            "openai_oauth_plugin": bin_dir / "pa-provider-openai-oauth.exe",
            "coding_plans_plugin": bin_dir / "pa-provider-coding-plans.exe",
            "browser_plugin": bin_dir / "pa-browser.exe",
            "helper_x86_64": helper_x86_64,
            "helper_aarch64": helper_aarch64,
        }
        if ssh_bin.is_file():
            stage_kwargs["ssh_plugin"] = ssh_bin
        stage_mod.stage_runtime(
            root,
            bin_dir / "progressive-agent.exe",
            bin_dir / "webui.exe",
            stage / "runtime",
            normalized_version,
            **stage_kwargs,
        )
        if rc_head is not None:
            _recheck_head(
                root,
                rc_head,
                "before publishing Desktop portable archive",
                require_clean=True,
                ignore_paths=(Path(tmp),),
            )
        digest = _zip_directory(stage, bundle_name, zip_path)
        _write_sha256_sidecar(zip_path, digest)

    return zip_path, digest


def _build_desktop_nsis(
    root: Path,
    bin_dir: Path,
    out_dir: Path,
    release_dir_name: str,
    target: str,
    normalized_version: str,
    debug: bool,
    *,
    helper_x86_64: Path | str | None = None,
    helper_aarch64: Path | str | None = None,
    strict_helpers: bool = True,
    rc_head: str | None = None,
) -> tuple[Path, str]:
    ssh_bin = bin_dir / "pa-workspace-ssh.exe"
    ssh_included = (root / "plugins" / "ssh" / "plugin.json").is_file()
    if ssh_included and not ssh_bin.is_file():
        raise PackError(f"missing built binary pa-workspace-ssh.exe: {ssh_bin}")
    helper_x86_64, helper_aarch64 = _require_ssh_helper_assets(
        helper_x86_64,
        helper_aarch64,
        ssh_included=ssh_included,
        strict=strict_helpers,
    )
    dest_exe = out_dir / f"{release_dir_name}-desktop-windows-x86_64-setup.exe"
    _validate_existing_output(dest_exe, is_dir=False)
    _validate_existing_output(Path(f"{dest_exe}.sha256"), is_dir=False)
    _run_capture(["cargo", "tauri", "--version"], root, "cargo tauri --version")

    stage_py = root / "desktop" / "scripts" / "stage-runtime.py"
    stage_cmd = [
        sys.executable,
        str(stage_py),
        "--core",
        str(bin_dir / "progressive-agent.exe"),
        "--webui",
        str(bin_dir / "webui.exe"),
        "--deepseek-plugin",
        str(bin_dir / "pa-provider-deepseek.exe"),
        "--openai-oauth-plugin",
        str(bin_dir / "pa-provider-openai-oauth.exe"),
        "--coding-plans-plugin",
        str(bin_dir / "pa-provider-coding-plans.exe"),
        "--browser-plugin",
        str(bin_dir / "pa-browser.exe"),
        "--dest",
        str(root / "desktop" / "runtime"),
        "--version",
        normalized_version,
    ]
    if ssh_bin.is_file():
        stage_cmd.extend(["--ssh-plugin", str(ssh_bin)])
    if helper_x86_64 is not None:
        stage_cmd.extend(["--helper-x86-64", str(helper_x86_64)])
    if helper_aarch64 is not None:
        stage_cmd.extend(["--helper-aarch64", str(helper_aarch64)])
    stage_env = os.environ.copy()
    for key in AMBIENT_STAGE_ENV_VARS:
        stage_env.pop(key, None)
    stage_env["PA_STAGE_NO_FALLBACK_HELPERS"] = "1"
    proc = subprocess.run(stage_cmd, cwd=str(root), env=stage_env, check=False)
    if proc.returncode != 0:
        raise PackError(f"desktop runtime staging failed (exit {proc.returncode})")

    tauri_dir = root / "desktop" / "src-tauri"
    target_directory = _cargo_target_directory(root, tauri_dir / "Cargo.toml")
    profile = "debug" if debug else "release"
    bundle_dir = target_directory / target / profile / "bundle" / "nsis"
    if bundle_dir.is_dir():
        for stale in bundle_dir.glob("*.exe"):
            stale.unlink(missing_ok=True)

    with tempfile.TemporaryDirectory(prefix="pa-tauri-win-") as tmp:
        override = Path(tmp) / "version-override.json"
        override.write_text(json.dumps({"version": normalized_version}) + "\n", encoding="utf-8")
        cmd = [
            "cargo",
            "tauri",
            "build",
            "--bundles",
            "nsis",
            "--config",
            str(override),
            "--target",
            target,
        ]
        if debug:
            cmd.append("--debug")
        cmd.extend(["--", "--locked"])
        env = os.environ.copy()
        env.pop("CARGO_BUILD_TARGET", None)
        env["PA_BUILD_VERSION"] = normalized_version
        print("building Windows NSIS installer:", " ".join(cmd), file=sys.stderr)
        proc = subprocess.run(cmd, cwd=str(tauri_dir), env=env, check=False)
        if proc.returncode != 0:
            raise PackError(f"cargo tauri build --bundles nsis failed (exit {proc.returncode})")

    installers = sorted(bundle_dir.glob("*.exe")) if bundle_dir.is_dir() else []
    if len(installers) != 1:
        raise PackError(f"expected exactly 1 NSIS installer in {bundle_dir}, found {len(installers)}")
    if rc_head is not None:
        _recheck_head(
            root,
            rc_head,
            "before publishing NSIS installer",
            require_clean=True,
        )
    tmp_exe = dest_exe.with_suffix(".exe.tmp")
    try:
        shutil.copy2(installers[0], tmp_exe)
        os.replace(tmp_exe, dest_exe)
    except BaseException:
        tmp_exe.unlink(missing_ok=True)
        raise
    digest = _sha256_file(dest_exe)
    _write_sha256_sidecar(dest_exe, digest)
    return dest_exe, digest


def main(argv: Sequence[str] | None = None, root: Path | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="pack.ps1",
        description="Build progressive_agent Windows x64 MSVC release packages (WebUI .zip + Desktop).",
    )
    parser.add_argument("--package", choices=PACKAGE_MODES, default="all")
    parser.add_argument(
        "--desktop-bundle",
        choices=DESKTOP_BUNDLES,
        default="portable",
        help="Desktop package format: portable (default .zip, no extra tools) or nsis (requires cargo-tauri).",
    )
    parser.add_argument("--target", default=DEFAULT_TARGET)
    parser.add_argument("--debug", action="store_true")
    parser.add_argument("--rc-version", default=None)
    parser.add_argument(
        "--helper-x86_64",
        default=None,
        help=(
            "Path to a Linux x86_64 musl pa-helper binary for the SSH plugin "
            "(falls back to PA_HELPER_X86_64)."
        ),
    )
    parser.add_argument(
        "--helper-aarch64",
        default=None,
        help=(
            "Path to a Linux aarch64 musl pa-helper binary for the SSH plugin "
            "(falls back to PA_HELPER_AARCH64)."
        ),
    )
    parser.add_argument(
        "--no-build-helpers",
        action="store_true",
        help="Do not auto-cross-compile Linux musl pa-helper binaries with rust-lld.",
    )
    parser.add_argument(
        "--linux-host",
        default=None,
        help=(
            "Optional SSH host (or PA_LINUX_BUILD_HOST) to also build Linux WebUI "
            ".tar.gz and Desktop .AppImage via ./pack.sh and download them locally."
        ),
    )
    parser.add_argument(
        "--linux-repo",
        default=None,
        help=(
            "Optional existing Git repo path on --linux-host to share Git objects "
            "and Cargo build caches (falls back to PA_LINUX_BUILD_REPO or auto-detect)."
        ),
    )
    parser.add_argument(
        "--linux-only",
        action="store_true",
        help="Skip local Windows build and only run the remote --linux-host build.",
    )
    parser.add_argument(
        "--linux-platform",
        choices=("linux", "linux-musl", "linux-gnu"),
        default="linux",
        help="Platform selector forwarded to remote ./pack.sh (default: linux).",
    )
    parser.add_argument(
        "--linux-arch",
        default=None,
        help="Optional architecture forwarded to remote ./pack.sh (e.g. x86_64, aarch64).",
    )
    args = parser.parse_args(argv)

    repo_root = (root or Path(__file__).resolve().parent.parent).resolve()
    try:
        linux_host = (args.linux_host or os.environ.get("PA_LINUX_BUILD_HOST") or "").strip() or None
        linux_repo = (args.linux_repo or os.environ.get("PA_LINUX_BUILD_REPO") or "").strip() or None
        if args.linux_only and not linux_host:
            raise PackError("--linux-only requires --linux-host (or PA_LINUX_BUILD_HOST)")

        out_dir = Path(os.environ["PACK_OUT_DIR"]).resolve() if os.environ.get("PACK_OUT_DIR") else repo_root
        out_dir.mkdir(parents=True, exist_ok=True)
        source = _resolve_build_source(repo_root, args.rc_version)
        normalized_version = source.normalized_version
        release_version = source.release_version
        version_source = source.version_source
        is_rc = args.rc_version is not None
        rc_head = source.git.head_commit if is_rc else None

        if not args.linux_only:
            release_dir_name = f"release-{release_version}-{PRODUCT}" + ("-debug" if args.debug else "")
            if args.package in ("all", "webui"):
                _validate_existing_output(out_dir / release_dir_name, is_dir=True)
                webui_zip = out_dir / f"{release_dir_name}-{args.target}.zip"
                _validate_existing_output(webui_zip, is_dir=False)
                _validate_existing_output(Path(f"{webui_zip}.sha256"), is_dir=False)
            if args.package in ("all", "desktop"):
                if args.desktop_bundle == "nsis":
                    dest_exe = out_dir / f"{release_dir_name}-desktop-windows-x86_64-setup.exe"
                    _validate_existing_output(dest_exe, is_dir=False)
                    _validate_existing_output(Path(f"{dest_exe}.sha256"), is_dir=False)
                    _run_capture(["cargo", "tauri", "--version"], repo_root, "cargo tauri --version")
                else:
                    desktop_zip = out_dir / f"{release_dir_name}-desktop-windows-x86_64.zip"
                    _validate_existing_output(desktop_zip, is_dir=False)
                    _validate_existing_output(Path(f"{desktop_zip}.sha256"), is_dir=False)
            ssh_expected = _ssh_plugin_expected(repo_root)
            helper_x86_64, helper_aarch64 = _resolve_helper_assets(
                args.helper_x86_64 or os.environ.get("PA_HELPER_X86_64"),
                args.helper_aarch64 or os.environ.get("PA_HELPER_AARCH64"),
            )
            if ssh_expected and not args.no_build_helpers:
                helper_x86_64, helper_aarch64 = _auto_build_linux_helpers(
                    repo_root,
                    helper_x86_64,
                    helper_aarch64,
                    debug=args.debug,
                    version=normalized_version,
                )
            helper_x86_64, helper_aarch64 = _require_ssh_helper_assets(
                helper_x86_64,
                helper_aarch64,
                ssh_included=ssh_expected,
                strict=True,
            )
            bin_dir = _cargo_build_workspace(repo_root, args.target, args.debug, normalized_version)
            if rc_head is not None:
                _recheck_head(repo_root, rc_head, "during workspace build", require_clean=True)

            if args.package in ("all", "webui"):
                rel_dir, webui_zip, webui_sha = _stage_webui_package(
                    repo_root,
                    bin_dir,
                    out_dir,
                    release_dir_name,
                    args.target,
                    normalized_version,
                    release_version,
                    version_source,
                    args.debug,
                    helper_x86_64=helper_x86_64,
                    helper_aarch64=helper_aarch64,
                    git_state=source.git,
                    strict_helpers=True,
                )
                print(f"webui release directory: {rel_dir}")
                print(f"webui archive: {webui_zip}")
                print(f"webui archive sha256: {webui_sha}")

            if args.package in ("all", "desktop"):
                if args.desktop_bundle == "nsis":
                    installer, sha = _build_desktop_nsis(
                        repo_root,
                        bin_dir,
                        out_dir,
                        release_dir_name,
                        args.target,
                        normalized_version,
                        args.debug,
                        helper_x86_64=helper_x86_64,
                        helper_aarch64=helper_aarch64,
                        strict_helpers=True,
                        rc_head=rc_head,
                    )
                    print(f"desktop installer: {installer}")
                    print(f"desktop installer sha256: {sha}")
                else:
                    desktop_exe = _cargo_build_desktop_binary(repo_root, args.target, args.debug, normalized_version)
                    if rc_head is not None:
                        _recheck_head(repo_root, rc_head, "during desktop build", require_clean=True)
                    desktop_zip, sha = _stage_desktop_portable(
                        repo_root,
                        bin_dir,
                        desktop_exe,
                        out_dir,
                        release_dir_name,
                        normalized_version,
                        helper_x86_64=helper_x86_64,
                        helper_aarch64=helper_aarch64,
                        strict_helpers=True,
                        rc_head=rc_head,
                    )
                    print(f"desktop portable archive: {desktop_zip}")
                    print(f"desktop portable sha256: {sha}")

        if linux_host:
            import importlib.util

            remote_script = Path(__file__).resolve().with_name("pack_remote_linux.py")
            spec = importlib.util.spec_from_file_location("pack_remote_linux", remote_script)
            if spec is None or spec.loader is None:
                raise PackError(f"cannot load remote Linux packager module: {remote_script}")
            remote_mod = importlib.util.module_from_spec(spec)
            sys.modules["pack_remote_linux"] = remote_mod
            spec.loader.exec_module(remote_mod)
            try:
                linux_artifacts = remote_mod.build_remote_linux(
                    repo_root,
                    out_dir,
                    remote_mod.RemoteLinuxOptions(
                        host=linux_host,
                        package=args.package,
                        platform=args.linux_platform,
                        arch=args.linux_arch,
                        debug=args.debug,
                        rc_version=args.rc_version,
                        remote_repo=linux_repo,
                    ),
                )
            except remote_mod.RemotePackError as exc:
                raise PackError(str(exc)) from exc
            for item in linux_artifacts:
                print(f"linux artifact: {item.path}")
                print(f"linux artifact sha256: {item.sha256}")
    except PackError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
