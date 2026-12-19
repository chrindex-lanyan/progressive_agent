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
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import zipfile
from datetime import datetime, timezone
from pathlib import Path
from typing import Sequence

PRODUCT = "progressive_agent"
DEFAULT_TARGET = "x86_64-pc-windows-msvc"
PACKAGE_MODES = ("all", "webui", "desktop")
DESKTOP_BUNDLES = ("portable", "nsis")
CHUNK_SIZE = 1024 * 1024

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


def _resolve_version(root: Path, rc_version: str | None) -> tuple[str, str, str]:
    if rc_version is not None:
        if rc_version.startswith(("v", "V")):
            raise PackError(f"--rc-version must not start with 'v': {rc_version!r}")
        m = SEMVER_RE.fullmatch(rc_version)
        if m is None or m.group(4) is None:
            raise PackError(
                f"--rc-version must be a semver prerelease (e.g. 0.3.0-rc.1): {rc_version!r}"
            )
        status = _run_capture(
            ["git", "-C", str(root), "status", "--porcelain=v1"],
            root,
            "git status",
        ).strip()
        if status:
            raise PackError("--rc-version requires a clean Git worktree")
        return rc_version, f"v{rc_version}", "explicit_rc"

    tag = _run_capture(
        ["git", "-C", str(root), "describe", "--tags", "--abbrev=0"],
        root,
        "git describe --tags --abbrev=0",
    ).strip()
    m = SEMVER_RE.fullmatch(tag)
    if m is None:
        raise PackError(f"reachable Git tag {tag!r} is not valid semver")
    normalized = tag.lstrip("v")
    return normalized, f"v{normalized}", "git_tag"


def _write_sha256_sidecar(target: Path, digest: str) -> Path:
    sidecar = Path(f"{target}.sha256")
    sidecar.write_text(f"{digest}  {target.name}\n", encoding="utf-8")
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
    return root / "target" / target / profile


def _cargo_build_desktop_binary(root: Path, target: str, debug: bool, version: str) -> Path:
    manifest = root / "desktop" / "src-tauri" / "Cargo.toml"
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
    env.pop("CARGO_BUILD_TARGET", None)
    print("building desktop binary:", " ".join(cmd), file=sys.stderr)
    proc = subprocess.run(cmd, cwd=str(root), env=env, check=False)
    if proc.returncode != 0:
        raise PackError(f"cargo build desktop failed with exit code {proc.returncode}")
    profile = "debug" if debug else "release"
    exe = root / "desktop" / "src-tauri" / "target" / target / profile / "progressive-agent-desktop.exe"
    if not exe.is_file():
        raise PackError(f"built desktop executable missing: {exe}")
    return exe


def _render_windows_default_toml(source_text: str) -> str:
    """Adapt config/default.toml for Windows releases.

    - Comment out Linux `/usr/bin/python3` and `/bin/sh` executor blocks so Windows
      core auto-discovers `python3`/`cmd`/`powershell` via `discover_env()`.
    - Add `USERPROFILE` to `[ingress].env_allowlist`.
    """
    text = re.sub(
        r'(?m)^(\[tools\.executors\.(?:python3|sh)\]\r?\nprogram = "/[^"]+"\r?\nenv_allowlist = \[[^\]]+\])',
        lambda m: "\n".join(f"# {line}" for line in m.group(1).splitlines()),
        source_text,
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
) -> tuple[Path, Path, str]:
    core_bin = bin_dir / "progressive-agent.exe"
    webui_bin = bin_dir / "webui.exe"
    deepseek_bin = bin_dir / "pa-provider-deepseek.exe"
    ssh_bin = bin_dir / "pa-workspace-ssh.exe"
    for label, path in (
        ("progressive-agent.exe", core_bin),
        ("webui.exe", webui_bin),
        ("pa-provider-deepseek.exe", deepseek_bin),
    ):
        if not path.is_file():
            raise PackError(f"missing built binary {label}: {path}")

    release_dir = out_dir / release_dir_name
    zip_path = out_dir / f"{release_dir_name}-{target}.zip"

    with tempfile.TemporaryDirectory(prefix=".pack-win-webui-", dir=str(out_dir)) as tmp:
        stage = Path(tmp) / release_dir_name
        stage.mkdir(parents=True, exist_ok=True)
        staged_files: dict[str, Path] = {}

        def copy_in(src: Path, rel: str) -> None:
            dst = stage / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src, dst)
            staged_files[rel] = dst

        for rel in (
            "LICENSE",
            "THIRD_PARTY_NOTICES.md",
            "config/example.toml",
            "Cargo.lock",
        ):
            copy_in(root / rel, rel)

        copy_in(deepseek_bin, "plugins/deepseek/pa-provider-deepseek.exe")
        ds_manifest_src = root / "plugins" / "deepseek" / "plugin.json"
        if not ds_manifest_src.is_file():
            raise PackError(f"missing DeepSeek plugin manifest: {ds_manifest_src}")
        ds_manifest = json.loads(ds_manifest_src.read_text(encoding="utf-8"))
        ds_manifest["version"] = normalized_version
        dst_ds_manifest = stage / "plugins" / "deepseek" / "plugin.json"
        dst_ds_manifest.parent.mkdir(parents=True, exist_ok=True)
        dst_ds_manifest.write_text(
            json.dumps(ds_manifest, ensure_ascii=False, indent=2) + "\n",
            encoding="utf-8",
        )
        staged_files["plugins/deepseek/plugin.json"] = dst_ds_manifest

        win_default_toml = _render_windows_default_toml(
            (root / "config" / "default.toml").read_text(encoding="utf-8")
        )
        dst_default = stage / "config" / "default.toml"
        dst_default.parent.mkdir(parents=True, exist_ok=True)
        dst_default.write_text(win_default_toml, encoding="utf-8")
        staged_files["config/default.toml"] = dst_default

        copy_in(core_bin, "progressive-agent.exe")
        copy_in(webui_bin, "plugins/webui/webui.exe")
        if ssh_bin.is_file() and (root / "plugins" / "ssh" / "plugin.json").is_file():
            copy_in(ssh_bin, "plugins/ssh/pa-workspace-ssh.exe")
            ssh_manifest = json.loads(
                (root / "plugins" / "ssh" / "plugin.json").read_text(encoding="utf-8")
            )
            ssh_manifest["version"] = normalized_version
            dst_manifest = stage / "plugins/ssh/plugin.json"
            dst_manifest.parent.mkdir(parents=True, exist_ok=True)
            dst_manifest.write_text(
                json.dumps(ssh_manifest, ensure_ascii=False, indent=2) + "\n",
                encoding="utf-8",
            )
            staged_files["plugins/ssh/plugin.json"] = dst_manifest

        readme = (
            f"# Progressive Agent {release_version} (Windows x64)\n\n"
            f"- Target: `{target}`\n"
            f"- Profile: `{'debug' if debug else 'release'}`\n\n"
            "## Quick Start\n\n"
            "```powershell\n"
            ".\\progressive-agent.exe\n"
            "```\n\n"
            "Open the printed local WebUI URL in your browser and sign in with the printed token.\n"
        )
        readme_path = stage / "README.md"
        readme_path.write_text(readme, encoding="utf-8")
        staged_files["README.md"] = readme_path

        head = _run_capture(["git", "-C", str(root), "rev-parse", "HEAD"], root, "git rev-parse HEAD").strip()
        manifest = {
            "product": PRODUCT,
            "version": release_version,
            "normalized_version": normalized_version,
            "version_source": version_source,
            "target": target,
            "profile": "debug" if debug else "release",
            "git_commit": head,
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
) -> tuple[Path, str]:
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

    with tempfile.TemporaryDirectory(prefix=".pack-win-desktop-", dir=str(out_dir)) as tmp:
        stage = Path(tmp) / bundle_name
        stage.mkdir(parents=True, exist_ok=True)
        shutil.copy2(desktop_exe, stage / "progressive-agent-desktop.exe")
        shutil.copy2(root / "LICENSE", stage / "LICENSE")
        shutil.copy2(root / "THIRD_PARTY_NOTICES.md", stage / "THIRD_PARTY_NOTICES.md")

        stage_mod.stage_runtime(
            root,
            bin_dir / "progressive-agent.exe",
            bin_dir / "webui.exe",
            stage / "runtime",
            normalized_version,
            deepseek_plugin=bin_dir / "pa-provider-deepseek.exe",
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
) -> tuple[Path, str]:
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
        "--dest",
        str(root / "desktop" / "runtime"),
        "--version",
        normalized_version,
    ]
    proc = subprocess.run(stage_cmd, cwd=str(root), check=False)
    if proc.returncode != 0:
        raise PackError(f"desktop runtime staging failed (exit {proc.returncode})")

    tauri_dir = root / "desktop" / "src-tauri"
    profile = "debug" if debug else "release"
    bundle_dir = tauri_dir / "target" / target / profile / "bundle" / "nsis"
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
    dest_exe = out_dir / f"{release_dir_name}-desktop-windows-x86_64-setup.exe"
    shutil.copy2(installers[0], dest_exe)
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
    args = parser.parse_args(argv)

    repo_root = (root or Path(__file__).resolve().parent.parent).resolve()
    out_dir = Path(os.environ["PACK_OUT_DIR"]).resolve() if os.environ.get("PACK_OUT_DIR") else repo_root
    out_dir.mkdir(parents=True, exist_ok=True)

    try:
        normalized_version, release_version, version_source = _resolve_version(repo_root, args.rc_version)
        release_dir_name = f"release-{release_version}-{PRODUCT}" + ("-debug" if args.debug else "")
        bin_dir = _cargo_build_workspace(repo_root, args.target, args.debug, normalized_version)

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
            )
            print(f"webui release directory: {rel_dir}")
            print(f"webui archive: {webui_zip}")
            print(f"webui archive sha256: {webui_sha}")

        if args.package in ("all", "desktop"):
            if args.desktop_bundle == "nsis":
                installer, sha = _build_desktop_nsis(
                    repo_root, bin_dir, out_dir, release_dir_name, args.target, normalized_version, args.debug
                )
                print(f"desktop installer: {installer}")
                print(f"desktop installer sha256: {sha}")
            else:
                desktop_exe = _cargo_build_desktop_binary(repo_root, args.target, args.debug, normalized_version)
                desktop_zip, sha = _stage_desktop_portable(
                    repo_root, bin_dir, desktop_exe, out_dir, release_dir_name, normalized_version
                )
                print(f"desktop portable archive: {desktop_zip}")
                print(f"desktop portable sha256: {sha}")
    except PackError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
