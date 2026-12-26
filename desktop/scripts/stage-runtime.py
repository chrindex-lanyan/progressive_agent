#!/usr/bin/env python3
"""Stage Core, WebUI, optional preset plugins + Linux pa-helper assets,
and a SHA-256 runtime-manifest.json for the Desktop shell (Windows & Linux).

Usage:
  python desktop/scripts/stage-runtime.py [--core PATH] [--webui PATH]
      [--ssh-plugin PATH] [--deepseek-plugin PATH] [--openai-oauth-plugin PATH] [--coding-plans-plugin PATH] [--browser-plugin PATH]
      [--helper-x86-64 PATH] [--helper-aarch64 PATH]
      [--dest DIR] [--version VERSION]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

VERSION_RE = re.compile(r"^[0-9A-Za-z._+-]+$")
CHUNK_SIZE = 1024 * 1024


def _sha256_file(path: Path) -> str:
    hasher = hashlib.sha256()
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(CHUNK_SIZE)
            if not chunk:
                break
            hasher.update(chunk)
    return hasher.hexdigest()


def _resolve_version(repo_dir: Path, explicit: str | None) -> str:
    if explicit:
        version = explicit.strip().lstrip("v")
    else:
        version = ""
        try:
            proc = subprocess.run(
                ["git", "-C", str(repo_dir), "describe", "--tags", "--abbrev=0"],
                capture_output=True,
                text=True,
                encoding="utf-8",
                check=False,
            )
            if proc.returncode == 0 and proc.stdout.strip():
                version = proc.stdout.strip().lstrip("v")
        except OSError:
            pass
        if not version:
            cargo_toml = (repo_dir / "Cargo.toml").read_text(encoding="utf-8")
            match = re.search(r'^version\s*=\s*"([^"]+)"', cargo_toml, re.MULTILINE)
            if match:
                version = match.group(1)
    if not version or len(version) > 64 or version.startswith(".") or not VERSION_RE.fullmatch(version):
        raise ValueError(f"unsafe version string: {version!r}")
    return version


def _copy_file(src: Path, dst: Path, executable: bool) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(src, dst)
    if os.name != "nt":
        os.chmod(dst, 0o755 if executable else 0o644)


def _load_plugin_manifest(path: Path) -> dict:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError(f"plugin manifest is not a JSON object: {path}")
    return data


def _is_link_or_junction(path: Path) -> bool:
    if not os.path.lexists(path):
        return False
    st = os.lstat(path)
    if stat.S_ISLNK(st.st_mode):
        return True
    reparse = getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
    return bool(getattr(st, "st_file_attributes", 0) & reparse)


def _write_manifest(dest: Path, manifest: dict) -> None:
    manifest_bytes = (json.dumps(manifest, ensure_ascii=False, indent=2) + "\n").encode("utf-8")
    fd, tmp_name = tempfile.mkstemp(prefix=".runtime-manifest-", suffix=".tmp", dir=str(dest))
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(manifest_bytes)
            handle.flush()
            os.fsync(handle.fileno())
        if os.name != "nt":
            os.chmod(tmp_path, 0o644)
        os.replace(tmp_path, dest / "runtime-manifest.json")
    except BaseException:
        if tmp_path.exists():
            tmp_path.unlink(missing_ok=True)
        raise


def stage_runtime(
    repo_dir: Path,
    core: Path,
    webui: Path,
    dest: Path,
    version: str,
    *,
    ssh_plugin: Path | None = None,
    deepseek_plugin: Path | None = None,
    openai_oauth_plugin: Path | None = None,
    coding_plans_plugin: Path | None = None,
    browser_plugin: Path | None = None,
    helper_x86_64: Path | None = None,
    helper_aarch64: Path | None = None,
) -> dict:
    if not core.is_file():
        raise FileNotFoundError(f"Core binary is missing: {core}")
    if not webui.is_file():
        raise FileNotFoundError(f"WebUI binary is missing: {webui}")
    if not version or len(version) > 64 or version.startswith(".") or not VERSION_RE.fullmatch(version):
        raise ValueError(f"unsafe version string: {version!r}")
    for required in (repo_dir / "LICENSE", repo_dir / "THIRD_PARTY_NOTICES.md"):
        if not required.is_file():
            raise FileNotFoundError(f"runtime file is missing: {required}")

    # Inspect the un-resolved destination first so symlinks/junctions are
    # rejected rather than silently followed.
    dest_raw = Path(os.path.abspath(dest))
    if dest_raw == dest_raw.parent:
        raise ValueError(f"unsafe staging destination: {dest_raw}")
    if _is_link_or_junction(dest_raw) or (os.path.lexists(dest_raw) and not dest_raw.is_dir()):
        raise ValueError(f"staging destination is not a directory: {dest_raw}")
    dest = dest_raw

    is_windows = core.suffix.lower() == ".exe" or os.name == "nt"
    exe_suffix = ".exe" if is_windows else ""
    core_rel = f"progressive-agent{exe_suffix}"
    webui_rel = f"plugins/webui/webui{exe_suffix}"
    ssh_rel = f"plugins/ssh/pa-workspace-ssh{exe_suffix}"

    # Validate every optional input before mutating the destination.
    if helper_x86_64 is not None and not helper_x86_64.is_file():
        raise FileNotFoundError(f"PA_HELPER_X86_64 is missing: {helper_x86_64}")
    if helper_aarch64 is not None and not helper_aarch64.is_file():
        raise FileNotFoundError(f"PA_HELPER_AARCH64 is missing: {helper_aarch64}")

    if ssh_plugin is None:
        candidate = core.parent / f"pa-workspace-ssh{exe_suffix}"
        if candidate.is_file():
            ssh_plugin = candidate
    ssh_manifest_src = repo_dir / "plugins" / "ssh" / "plugin.json"
    ssh_manifest_data = None
    if ssh_plugin is not None:
        if not ssh_plugin.is_file():
            raise FileNotFoundError(f"SSH plugin binary is missing: {ssh_plugin}")
        if not ssh_manifest_src.is_file():
            raise FileNotFoundError(f"SSH plugin manifest is missing: {ssh_manifest_src}")
        ssh_manifest_data = _load_plugin_manifest(ssh_manifest_src)
        ssh_manifest_data["version"] = version

    presets = []
    for name, command, explicit in (
        ("deepseek", "pa-provider-deepseek", deepseek_plugin),
        ("openai-oauth", "pa-provider-openai-oauth", openai_oauth_plugin),
        ("coding-plans", "pa-provider-coding-plans", coding_plans_plugin),
        ("browser", "pa-browser", browser_plugin),
    ):
        binary = explicit or core.parent / f"{command}{exe_suffix}"
        if not binary.is_file():
            if explicit is not None:
                raise FileNotFoundError(f"{name} plugin binary is missing: {binary}")
            continue
        rel = f"plugins/{name}/plugin.json"
        definition = _load_plugin_manifest(repo_dir / rel)
        definition["version"] = version
        presets.append((binary, f"plugins/{name}/{command}{exe_suffix}", rel, definition))

    dest.mkdir(parents=True, exist_ok=True)
    plugins_dir = dest / "plugins"
    if _is_link_or_junction(plugins_dir):
        raise ValueError(f"staging plugins path is a symlink or junction: {plugins_dir}")
    if plugins_dir.exists():
        shutil.rmtree(plugins_dir)

    _copy_file(core, dest / core_rel, executable=True)
    _copy_file(webui, dest / webui_rel, executable=True)
    _copy_file(repo_dir / "LICENSE", dest / "LICENSE", executable=False)
    _copy_file(
        repo_dir / "THIRD_PARTY_NOTICES.md",
        dest / "THIRD_PARTY_NOTICES.md",
        executable=False,
    )

    staged_paths = [core_rel, webui_rel]

    if ssh_plugin is not None:
        _copy_file(ssh_plugin, dest / ssh_rel, executable=True)
        manifest_dst = dest / "plugins" / "ssh" / "plugin.json"
        manifest_dst.parent.mkdir(parents=True, exist_ok=True)
        manifest_dst.write_text(
            json.dumps(ssh_manifest_data, ensure_ascii=False, indent=2) + "\n",
            encoding="utf-8",
        )
        if os.name != "nt":
            os.chmod(manifest_dst, 0o644)
        staged_paths.extend([ssh_rel, "plugins/ssh/plugin.json"])

        if helper_x86_64 is not None:
            rel = "plugins/ssh/helpers/x86_64/pa-helper"
            _copy_file(helper_x86_64, dest / rel, executable=False)
            staged_paths.append(rel)

        if helper_aarch64 is not None:
            rel = "plugins/ssh/helpers/aarch64/pa-helper"
            _copy_file(helper_aarch64, dest / rel, executable=False)
            staged_paths.append(rel)

    for binary, binary_rel, rel, definition in presets:
        _copy_file(binary, dest / binary_rel, executable=True)
        manifest_dst = dest / rel
        manifest_dst.write_text(
            json.dumps(definition, ensure_ascii=False, indent=2) + "\n",
            encoding="utf-8",
        )
        if os.name != "nt":
            os.chmod(manifest_dst, 0o644)
        staged_paths.extend([binary_rel, rel])

    manifest = {
        "schema": 1,
        "version": version,
        "files": [
            {"path": rel, "sha256": _sha256_file(dest / rel)}
            for rel in staged_paths
        ],
    }
    _write_manifest(dest, manifest)
    return manifest


def main(argv: list[str] | None = None) -> int:
    script_dir = Path(__file__).resolve().parent
    desktop_dir = script_dir.parent
    repo_dir = desktop_dir.parent

    default_target = "x86_64-pc-windows-msvc" if os.name == "nt" else "x86_64-unknown-linux-musl"
    exe_suffix = ".exe" if os.name == "nt" else ""
    target_bin_dir = repo_dir / "target" / default_target / "release"
    host_bin_dir = repo_dir / "target" / "release"
    target_core = target_bin_dir / f"progressive-agent{exe_suffix}"
    host_core = host_bin_dir / f"progressive-agent{exe_suffix}"
    if target_core.is_file() and host_core.is_file():
        default_bin_dir = host_bin_dir if host_core.stat().st_mtime > target_core.stat().st_mtime else target_bin_dir
    elif host_core.is_file():
        default_bin_dir = host_bin_dir
    else:
        default_bin_dir = target_bin_dir

    parser = argparse.ArgumentParser(description="Stage Desktop runtime binaries and manifest.")
    parser.add_argument("--core", type=Path, default=default_bin_dir / f"progressive-agent{exe_suffix}")
    parser.add_argument("--webui", type=Path, default=default_bin_dir / f"webui{exe_suffix}")
    parser.add_argument("--ssh-plugin", type=Path, default=None)
    parser.add_argument("--deepseek-plugin", type=Path, default=None)
    parser.add_argument("--openai-oauth-plugin", type=Path, default=None)
    parser.add_argument("--coding-plans-plugin", type=Path, default=None)
    parser.add_argument("--browser-plugin", type=Path, default=None)
    parser.add_argument("--helper-x86-64", type=Path, default=None)
    parser.add_argument("--helper-aarch64", type=Path, default=None)
    parser.add_argument(
        "--dest",
        type=Path,
        default=Path(os.environ["PA_STAGE_DEST"]) if os.environ.get("PA_STAGE_DEST") else desktop_dir / "runtime",
    )
    parser.add_argument("--version", default=None)
    args = parser.parse_args(argv)

    ssh_plugin = args.ssh_plugin or (Path(os.environ["PA_SSH_PLUGIN"]) if os.environ.get("PA_SSH_PLUGIN") else None)
    deepseek_plugin = args.deepseek_plugin or (
        Path(os.environ["PA_DEEPSEEK_PLUGIN"]) if os.environ.get("PA_DEEPSEEK_PLUGIN") else None
    )
    openai_oauth_plugin = args.openai_oauth_plugin or (
        Path(os.environ["PA_OPENAI_OAUTH_PLUGIN"]) if os.environ.get("PA_OPENAI_OAUTH_PLUGIN") else None
    )
    coding_plans_plugin = args.coding_plans_plugin or (
        Path(os.environ["PA_CODING_PLANS_PLUGIN"]) if os.environ.get("PA_CODING_PLANS_PLUGIN") else None
    )
    browser_plugin = args.browser_plugin or (
        Path(os.environ["PA_BROWSER_PLUGIN"]) if os.environ.get("PA_BROWSER_PLUGIN") else None
    )
    no_fallback_helpers = os.environ.get("PA_STAGE_NO_FALLBACK_HELPERS") == "1"
    helper_x64 = args.helper_x86_64 or (Path(os.environ["PA_HELPER_X86_64"]) if os.environ.get("PA_HELPER_X86_64") else None)
    helper_arm64 = args.helper_aarch64 or (Path(os.environ["PA_HELPER_AARCH64"]) if os.environ.get("PA_HELPER_AARCH64") else None)
    if not no_fallback_helpers:
        if helper_x64 is None:
            candidate = repo_dir / "target" / "x86_64-unknown-linux-musl" / "release" / "pa-helper"
            if candidate.is_file():
                helper_x64 = candidate
        if helper_arm64 is None:
            candidate = repo_dir / "target" / "aarch64-unknown-linux-musl" / "release" / "pa-helper"
            if candidate.is_file():
                helper_arm64 = candidate

    try:
        version = _resolve_version(repo_dir, args.version)
        manifest = stage_runtime(
            repo_dir,
            args.core,
            args.webui,
            args.dest,
            version,
            ssh_plugin=ssh_plugin,
            deepseek_plugin=deepseek_plugin,
            openai_oauth_plugin=openai_oauth_plugin,
            coding_plans_plugin=coding_plans_plugin,
            browser_plugin=browser_plugin,
            helper_x86_64=helper_x64,
            helper_aarch64=helper_arm64,
        )
    except Exception as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    print(f"staged runtime {manifest['version']} at {args.dest.resolve()} ({len(manifest['files'])} files)")
    for entry in manifest["files"]:
        print(f"  {entry['path']:<42} {entry['sha256']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
